#!/usr/bin/env python3
"""End-to-end and chaos scenarios for segcap, at process level.

Every scenario starts the real binaries as processes of their own:

  store     segcap-e2e store   a local S3-compatible store (tools/segcap-e2e)
  server    segcap-server      the production binary, configured by environment
  recorder  segcap-rec         the Windows recorder capturing the desktop, or
            segcap-sim         the same segmenter, journal and recovery fed
                               from an H.264 file (any platform)
  uploader  segcap-e2e upload  the product's uploader over the recorder's
                               data directory

and then judges the result through the server's public HTTP API, the bytes
the store handed out, the local files of the recorder and ffmpeg. Nothing
is mocked and no database row is read.

Only the Python standard library is used. docs/testing.md says what each
scenario proves and what it cannot.

  python scripts/e2e/segcap_e2e.py happy --recorder sim --out /tmp/e2e
  python scripts/e2e/segcap_e2e.py all --recorder rec --bin-dir target/release
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shlex
import shutil
import socket
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
WINDOWS = os.name == "nt"
EXE = ".exe" if WINDOWS else ""

# Not secrets: they only ever guard a server on localhost that lives for
# one test run. The server refuses shorter values.
ENROLL_KEY = "e2e-enroll-key-0123456789"
VIEWER_TOKEN = "e2e-viewer-token-0123456789"
S3_ACCESS_KEY = "segcap-e2e-access"
S3_SECRET_KEY = "segcap-e2e-secret"
BUCKET = "segcap-e2e"

SESSION_LINE = re.compile(r"^session ([0-9a-f-]{36}) in ")
MEDIA_URI = re.compile(r"^segments/(\d+)/media$")


class Failure(Exception):
    """An assertion of a scenario that did not hold."""


def log(msg: str) -> None:
    print(f"[{time.strftime('%H:%M:%S')}] {msg}", flush=True)


def check(cond: bool, what: str) -> None:
    if not cond:
        raise Failure(what)


def not_checked(what: str) -> None:
    """Something this run could not check on this machine: said where it is
    seen, not only in the log."""
    if os.environ.get("GITHUB_ACTIONS") == "true":
        print(f"::warning title=NOT CHECKED::{what}", flush=True)
    summary(f"- NOT CHECKED: {what}")
    log(f"NOT CHECKED: {what}")


_summary_lines: list[str] = []


def summary(line: str) -> None:
    _summary_lines.append(line)


def flush_summary(out: Path) -> None:
    text = "\n".join(_summary_lines) + "\n"
    (out / "summary.md").write_text(text, encoding="utf-8")
    target = os.environ.get("GITHUB_STEP_SUMMARY")
    if target:
        with open(target, "a", encoding="utf-8") as f:
            f.write(text)


def wait_until(cond, timeout: float, what: str, every: float = 0.2):
    """Poll `cond` until it returns something true; fail after `timeout`."""
    deadline = time.monotonic() + timeout
    while True:
        value = cond()
        if value:
            return value
        if time.monotonic() >= deadline:
            raise Failure(f"timed out after {timeout:.0f} s waiting for: {what}")
        time.sleep(every)


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def have(tool: str) -> bool:
    return shutil.which(tool) is not None


# ---------------------------------------------------------------- processes


class Proc:
    """A child process whose output lines are kept, parsed as JSON where
    they are JSON, and copied to a log file."""

    def __init__(self, name: str, argv: list[str], log_dir: Path, env: dict | None = None):
        self.name = name
        self.argv = [str(a) for a in argv]
        self.lines: list[str] = []  # stdout
        self.err_lines: list[str] = []
        self.events: list[dict] = []
        self._lock = threading.Lock()
        full_env = dict(os.environ)
        # Local addresses never go through a proxy the machine may have set.
        for key in ("NO_PROXY", "no_proxy"):
            have_already = full_env.get(key, "")
            full_env[key] = ",".join(x for x in (have_already, "127.0.0.1", "localhost") if x)
        full_env.update(env or {})
        log_dir.mkdir(parents=True, exist_ok=True)
        n = 0
        while (log_dir / f"{name}.{n}.out.log").exists():
            n += 1
        self._out = open(log_dir / f"{name}.{n}.out.log", "w", encoding="utf-8")
        self._err = open(log_dir / f"{name}.{n}.err.log", "w", encoding="utf-8")
        self.p = subprocess.Popen(
            self.argv,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            stdin=subprocess.DEVNULL,
            env=full_env,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        self._threads = [
            threading.Thread(target=self._pump, args=(self.p.stdout, self._out, True), daemon=True),
            threading.Thread(target=self._pump, args=(self.p.stderr, self._err, False), daemon=True),
        ]
        for t in self._threads:
            t.start()

    def _pump(self, stream, sink, is_stdout: bool) -> None:
        for line in stream:
            line = line.rstrip("\r\n")
            sink.write(line + "\n")
            sink.flush()
            with self._lock:
                if is_stdout:
                    self.lines.append(line)
                    if line.startswith("{"):
                        try:
                            event = json.loads(line)
                        except ValueError:
                            event = None
                        if isinstance(event, dict):
                            # When the driver read it (Unix time): the
                            # same clock as the server's on this machine.
                            event["_seen"] = time.time()
                            self.events.append(event)
                else:
                    self.err_lines.append(line)

    def snapshot(self) -> list[dict]:
        with self._lock:
            return list(self.events)

    def stderr(self) -> list[str]:
        with self._lock:
            return list(self.err_lines)

    def running(self) -> bool:
        return self.p.poll() is None

    def kill(self) -> None:
        """Hard: TerminateProcess on Windows, SIGKILL elsewhere. The process
        gets no chance to flush or to say goodbye."""
        if self.running():
            self.p.kill()
        self.wait(30)

    def wait(self, timeout: float) -> int:
        try:
            code = self.p.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            raise Failure(f"{self.name} did not exit within {timeout:.0f} s")
        for t in self._threads:
            t.join(timeout=5)
        return code

    def close(self) -> None:
        if self.running():
            self.p.kill()
            try:
                self.p.wait(timeout=30)
            except subprocess.TimeoutExpired:
                pass
        for t in self._threads:
            t.join(timeout=5)
        self._out.close()
        self._err.close()

    def tail(self, n: int = 15) -> str:
        return "\n".join(f"    {self.name}: {l}" for l in (self.stderr()[-n:] or self.lines[-n:]))


# --------------------------------------------------------------------- HTTP


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a, **k):
        return None


_opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirect())


def http(method: str, url: str, token: str | None = None, body=None, timeout: float = 30,
         headers: dict | None = None):
    """One request. Returns (status, headers, body bytes); a redirect is an
    answer like any other, and an HTTP error status is not an exception."""
    data = None
    hdrs = dict(headers or {})
    if token:
        hdrs["Authorization"] = f"Bearer {token}"
    if body is not None:
        data = json.dumps(body).encode()
        hdrs["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, method=method, headers=hdrs)
    try:
        with _opener.open(req, timeout=timeout) as resp:
            return resp.status, resp.headers, resp.read()
    except urllib.error.HTTPError as e:
        return e.code, e.headers, e.read()


def get_json(url: str, token: str, timeout: float = 30):
    status, _, body = http("GET", url, token, timeout=timeout)
    if status != 200:
        raise Failure(f"GET {url} answered {status}: {body[:300]!r}")
    return json.loads(body)


def try_get_json(url: str, token: str, timeout: float = 5):
    """None when the server cannot be reached or does not answer 200."""
    try:
        status, _, body = http("GET", url, token, timeout=timeout)
    except (OSError, urllib.error.URLError):
        return None
    if status != 200:
        return None
    try:
        return json.loads(body)
    except ValueError:
        return None


# -------------------------------------------------------------------- proxy


class Proxy:
    """A TCP proxy in front of one or more servers, so that a scenario can
    take the network away without touching the server: `cut()` closes the
    listening port and every open connection, `restore()` listens again.
    New connections go to the backends in turn; one that does not accept
    is skipped."""

    def __init__(self, backends: list[int]):
        self.port = free_port()
        self.backends = list(backends)
        self._turn = 0
        self._lock = threading.Lock()
        self._conns: set[socket.socket] = set()
        self._listener: socket.socket | None = None
        self.accepted = 0
        self.restore()

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def set_backends(self, backends: list[int]) -> None:
        with self._lock:
            self.backends = list(backends)

    def restore(self) -> None:
        s = socket.socket()
        if not WINDOWS:
            s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind(("127.0.0.1", self.port))
        s.listen(64)
        self._listener = s
        threading.Thread(target=self._accept, args=(s,), daemon=True).start()

    def cut(self) -> None:
        listener, self._listener = self._listener, None
        if listener:
            # A thread blocked in accept() keeps the port open on some
            # systems until it is woken: shut the socket down first.
            try:
                listener.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            listener.close()
        with self._lock:
            conns, self._conns = self._conns, set()
        for c in conns:
            try:
                c.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            c.close()

    close = cut

    def _accept(self, listener: socket.socket) -> None:
        while True:
            try:
                client, _ = listener.accept()
            except OSError:
                return
            if self._listener is not listener:
                client.close()
                return
            threading.Thread(target=self._serve, args=(client,), daemon=True).start()

    def _connect(self) -> socket.socket | None:
        with self._lock:
            backends = list(self.backends)
            start = self._turn
            self._turn += 1
        for i in range(len(backends)):
            port = backends[(start + i) % len(backends)]
            try:
                return socket.create_connection(("127.0.0.1", port), timeout=5)
            except OSError:
                continue
        return None

    def _serve(self, client: socket.socket) -> None:
        upstream = self._connect()
        if upstream is None:
            client.close()
            return
        upstream.settimeout(None)
        with self._lock:
            self._conns.update((client, upstream))
            self.accepted += 1

        def pump(src: socket.socket, dst: socket.socket) -> None:
            try:
                while True:
                    data = src.recv(65536)
                    if not data:
                        break
                    dst.sendall(data)
            except OSError:
                pass
            finally:
                for s in (src, dst):
                    try:
                        s.shutdown(socket.SHUT_RDWR)
                    except OSError:
                        pass
                    s.close()
                with self._lock:
                    self._conns.discard(src)
                    self._conns.discard(dst)

        threading.Thread(target=pump, args=(client, upstream), daemon=True).start()
        pump(upstream, client)


# ---------------------------------------------------------- process metrics


def process_stats(pid: int) -> dict | None:
    """Resident memory (bytes) and open handles (file descriptors on Linux)
    of a process; None when it cannot be read."""
    if WINDOWS:
        shell = shutil.which("pwsh") or shutil.which("powershell")
        if not shell:
            return None
        cmd = (
            f"$p = Get-Process -Id {pid} -ErrorAction Stop; "
            "'{0} {1} {2}' -f $p.WorkingSet64, $p.PrivateMemorySize64, $p.HandleCount"
        )
        try:
            out = subprocess.run([shell, "-NoProfile", "-NonInteractive", "-Command", cmd],
                                 capture_output=True, text=True, timeout=30)
            ws, private, handles = out.stdout.split()
            return {"rss": int(ws), "private": int(private), "handles": int(handles)}
        except (OSError, ValueError, subprocess.TimeoutExpired):
            return None
    try:
        rss = None
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                rss = int(line.split()[1]) * 1024
        handles = len(os.listdir(f"/proc/{pid}/fd"))
        if rss is None:
            return None
        return {"rss": rss, "private": rss, "handles": handles}
    except OSError:
        return None


class Sampler:
    """Samples memory and handles of some processes at a fixed interval."""

    def __init__(self, procs: dict[str, Proc], every: float):
        self.procs = procs
        self.every = every
        self.series: dict[str, list[dict]] = {name: [] for name in procs}
        self._stop = threading.Event()
        self._t0 = time.monotonic()
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def _run(self) -> None:
        while not self._stop.is_set():
            for name, proc in self.procs.items():
                if proc.running():
                    s = process_stats(proc.p.pid)
                    if s:
                        s["t"] = time.monotonic() - self._t0
                        self.series[name].append(s)
            self._stop.wait(self.every)

    def stop(self) -> dict[str, list[dict]]:
        self._stop.set()
        self._thread.join(timeout=60)
        return self.series


# -------------------------------------------------------------------- stack


class Stack:
    """Everything one scenario runs, and where it keeps its files."""

    def __init__(self, args, name: str):
        self.args = args
        self.name = name
        self.out = Path(args.out).resolve() / name
        if self.out.exists():
            shutil.rmtree(self.out)
        self.logs = self.out / "logs"
        self.data = self.out / "data"
        self.faults = self.out / "faults"
        for d in (self.logs, self.data, self.faults, self.out / "tmp"):
            d.mkdir(parents=True, exist_ok=True)
        self.bin = Path(args.bin_dir).resolve()
        self.procs: list[Proc] = []
        self.proxies: list[Proxy] = []
        self.store: Proc | None = None
        self.stores: list[Proc] = []  # every store process of the scenario, in order
        self.store_port = free_port()
        self.servers: dict[int, Proc] = {}
        self.window: Proc | None = None
        self.window_front = False
        self.db_url = self._create_database()
        self.device_id = ""
        self.token = ""
        self.source = None  # (h264, aac) for the file-replay recorder

    # -- binaries

    def exe(self, name: str) -> Path:
        path = self.bin / f"{name}{EXE}"
        check(path.is_file(), f"missing {path} (build it first; see docs/testing.md)")
        return path

    def spawn(self, name: str, argv: list, env: dict | None = None) -> Proc:
        proc = Proc(name, argv, self.logs, env)
        self.procs.append(proc)
        return proc

    # -- database

    def _create_database(self) -> str:
        admin = self.args.database_url
        psql = shutil.which("psql")
        if not psql and os.environ.get("PGBIN"):
            candidate = Path(os.environ["PGBIN"]) / f"psql{EXE}"
            psql = str(candidate) if candidate.is_file() else None
        if not psql:
            log("psql not found: every scenario shares the database of --database-url")
            return admin
        db = f"segcap_e2e_{re.sub(r'[^a-z0-9]', '_', self.name)}_{os.getpid()}_{int(time.time())}"
        r = subprocess.run([psql, admin, "-v", "ON_ERROR_STOP=1", "-q", "-c", f"CREATE DATABASE {db}"],
                           capture_output=True, text=True)
        check(r.returncode == 0, f"could not create database {db}: {r.stderr.strip()}")
        self._psql, self._db = psql, db
        parts = urllib.parse.urlsplit(admin)
        return urllib.parse.urlunsplit(parts._replace(path=f"/{db}"))

    def _drop_database(self) -> None:
        if getattr(self, "_db", None):
            subprocess.run([self._psql, self.args.database_url, "-q", "-c",
                            f"DROP DATABASE IF EXISTS {self._db} WITH (FORCE)"],
                           capture_output=True, text=True)

    # -- store and server

    @property
    def store_url(self) -> str:
        return f"http://127.0.0.1:{self.store_port}"

    def start_store(self) -> Proc:
        self.store = self.spawn("store", [
            self.exe("segcap-e2e"), "store", "--dir", self.out / "store",
            "--bind", f"127.0.0.1:{self.store_port}", "--bucket", BUCKET,
            "--access-key", S3_ACCESS_KEY, "--secret-key", S3_SECRET_KEY,
            "--fault-dir", self.faults,
        ])
        self.stores.append(self.store)
        wait_until(lambda: any(e.get("event") == "listening" for e in self.store.snapshot())
                   or not self.store.running(), 30, "the store to listen")
        check(self.store.running(), "the store exited at once:\n" + self.store.tail())
        return self.store

    def store_log(self, event: str) -> list[dict]:
        """The access log of every store process this scenario ran."""
        return [e for store in self.stores for e in store.snapshot() if e.get("event") == event]

    def kill_store(self) -> None:
        self.store.kill()

    def arm_fault(self, name: str, times: int) -> None:
        (self.faults / name).write_text(str(times))

    def start_server(self, port: int | None = None, dashboard: Path | None = None,
                     db_url: str | None = None, extra_env: dict | None = None) -> int:
        port = port or free_port()
        env = {
            "DATABASE_URL": db_url or self.db_url,
            "S3_ENDPOINT": self.store_url,
            "S3_BUCKET": BUCKET,
            "S3_ACCESS_KEY_ID": S3_ACCESS_KEY,
            "S3_SECRET_ACCESS_KEY": S3_SECRET_KEY,
            "S3_REGION": "us-east-1",
            "S3_FORCE_PATH_STYLE": "true",
            "SEGCAP_ENROLL_KEY": ENROLL_KEY,
            "SEGCAP_VIEWER_TOKEN": VIEWER_TOKEN,
            "SEGCAP_BIND": f"127.0.0.1:{port}",
            "SEGCAP_PUBLIC_URL": f"http://127.0.0.1:{port}",
            "SEGCAP_TMP_DIR": str(self.out / "tmp"),
            # Nothing may be cleaned up behind the test's back.
            "SEGCAP_STORAGE_JOB": "off",
            "RUST_LOG": os.environ.get("RUST_LOG", "info,sqlx=warn,aws=warn,tower_http=warn"),
        }
        if dashboard:
            env["SEGCAP_DASHBOARD_DIR"] = str(dashboard)
        env.update(extra_env or {})
        proc = self.spawn(f"server-{port}", [self.exe("segcap-server")], env)
        self.servers[port] = proc

        def ready():
            if not proc.running():
                raise Failure(f"segcap-server exited at startup:\n{proc.tail()}")
            try:
                status, _, _ = http("GET", f"http://127.0.0.1:{port}/readyz", timeout=3)
            except (OSError, urllib.error.URLError):
                return False
            return status == 200

        wait_until(ready, 90, f"segcap-server on port {port} to be ready")
        return port

    def kill_server(self, port: int) -> None:
        self.servers.pop(port).kill()

    # -- device

    def enroll(self, server_url: str, name: str = "e2e-device") -> None:
        status, _, body = http("POST", f"{server_url}/v1/devices", ENROLL_KEY,
                               {"name": name, "os_version": sys.platform})
        check(status == 201, f"enrolment answered {status}: {body[:200]!r}")
        answer = json.loads(body)
        self.device_id, self.token = answer["device_id"], answer["token"]

    # -- recorder

    def prepare_source(self, big: bool = False) -> None:
        """The input of the file-replay recorder. With ffmpeg: a generated
        test picture with a tone (640x360, or 1280x720 at 12 Mbit/s for
        `big`); without it, the small files checked in for the unit tests."""
        fixtures = REPO / "crates" / "segcap-core" / "tests" / "fixtures"
        small = (fixtures / "testsrc2_160x90_30fps_10s.h264", fixtures / "sine440_22050_mono_10s.aac")
        if not have("ffmpeg"):
            check(not big, "this scenario needs ffmpeg to make segments larger than one upload part")
            self.source = small
            return
        h264 = self.out / "source.h264"
        aac = self.out / "source.aac"
        video = ["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30", "-t", "10",
                 "-c:v", "libx264", "-g", "30", "-bf", "0", "-x264-params", "aud=1"]
        if big:
            # Noise does not compress: the encoder really spends its bitrate.
            video = ["-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30,noise=alls=60:allf=t",
                     "-t", "10", "-c:v", "libx264", "-preset", "ultrafast", "-g", "30", "-bf", "0",
                     "-b:v", "12M", "-minrate", "12M", "-maxrate", "12M", "-bufsize", "6M",
                     "-x264-params", "aud=1:nal-hrd=cbr"]
        for argv in (["ffmpeg", "-v", "error", "-y", *video, "-f", "h264", str(h264)],
                     ["ffmpeg", "-v", "error", "-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=10",
                      "-c:a", "aac", "-f", "adts", str(aac)]):
            r = subprocess.run(argv, capture_output=True, text=True)
            check(r.returncode == 0, f"ffmpeg could not make the source: {r.stderr.strip()[:500]}")
        self.source = (h264, aac)

    def start_window(self, hold_seconds: int) -> None:
        """Windows, real recorder: a window of our own in front, so that the
        recording shows a real window and not the black frames the recorder
        writes when no window that can be named is in front
        (docs/privacy.md). Uses the helper of the capture job."""
        shell = shutil.which("pwsh") or shutil.which("powershell")
        if not shell:
            not_checked("no PowerShell to open the helper window: the picture may be black")
            return
        wlog = self.logs / "window.jsonl"
        self.window = self.spawn("window", [
            shell, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File",
            REPO / "scripts" / "ci-redaction-window.ps1", "-Log", wlog,
            "-HoldSeconds", str(hold_seconds), "-StopFile", self.logs / "window.stop",
        ])

        def clear():
            if not self.window.running():
                return "exited"
            try:
                return "clear" if '"clear"' in wlog.read_text(encoding="utf-8", errors="replace") else None
            except OSError:
                return None

        try:
            state = wait_until(clear, 60, "the helper window to be in front")
        except Failure:
            state = "timeout"
        self.window_front = state == "clear"
        if not self.window_front:
            not_checked("the helper window could not take the foreground on this machine: "
                        "the recorder may have written black frames, and the picture is not judged")

    def stop_window(self) -> None:
        if self.window:
            (self.logs / "window.stop").write_text("stop")
            try:
                self.window.wait(15)
            except Failure:
                self.window.kill()
            self.window = None

    def start_recorder(self, seconds: float, segment_secs: int = 4, realtime: bool = True,
                       data: Path | None = None) -> "Recording":
        data = data or self.data
        if self.args.recorder == "rec":
            argv = [self.exe("segcap-rec"), "record", "--data-dir", data, "--seconds", str(seconds),
                    "--fps", "30", "--encoder", self.args.encoder, "--segment-secs", str(segment_secs)]
            return Recording(self, self.spawn("recorder", argv), "rec", data)
        if self.source is None:
            self.prepare_source()
        argv = [self.exe("segcap-sim"), "record", "--data-dir", data, "--h264", self.source[0],
                "--aac", self.source[1], "--fps", "30", "--segment-secs", str(segment_secs),
                "--loop-secs", str(seconds)]
        if realtime:
            argv.append("--realtime")
        return Recording(self, self.spawn("recorder", argv), "sim", data)

    # -- uploader

    def start_uploader(self, server_url: str, bandwidth: int = 0, max_concurrent: int = 2,
                       data: Path | None = None) -> Proc:
        stop = self.logs / "uploader.stop"
        if stop.exists():
            stop.unlink()
        argv = [self.exe("segcap-e2e"), "upload", "--data-dir", data or self.data,
                "--server", server_url, "--device-id", self.device_id,
                "--bandwidth", str(bandwidth), "--max-concurrent", str(max_concurrent),
                "--stop-file", stop]
        proc = self.spawn("uploader", argv, {"SEGCAP_E2E_DEVICE_TOKEN": self.token})
        wait_until(lambda: any(e.get("event") == "started" for e in proc.snapshot())
                   or not proc.running(), 30, "the uploader to start")
        check(proc.running(), "the uploader exited at once:\n" + proc.tail())
        return proc

    def stop_uploader(self, proc: Proc) -> dict:
        """A clean stop. Returns the uploader's last word."""
        (self.logs / "uploader.stop").write_text("stop")
        code = proc.wait(60)
        check(code == 0, f"the uploader exited with {code}:\n{proc.tail()}")
        stopped = [e for e in proc.snapshot() if e.get("event") == "stopped"]
        check(len(stopped) == 1, "the uploader did not report how it stopped")
        return stopped[0]

    # -- end

    def close(self) -> None:
        for proxy in self.proxies:
            proxy.close()
        self.stop_window()
        for proc in reversed(self.procs):
            proc.close()
        self._drop_database()
        # The store's objects are copies of what is in data/ and media/.
        shutil.rmtree(self.out / "store", ignore_errors=True)
        shutil.rmtree(self.out / "tmp", ignore_errors=True)


class Recording:
    """One run of a recorder process: what it said it sealed."""

    def __init__(self, stack: Stack, proc: Proc, kind: str, data: Path):
        self.stack, self.proc, self.kind, self.data = stack, proc, kind, data
        self._session: str | None = None

    def session_id(self, timeout: float = 60) -> str:
        def find():
            if self.kind == "rec":
                for e in self.proc.snapshot():
                    if e.get("event") == "started":
                        return e["session_id"]
                    if e.get("event") == "error":
                        raise Failure(f"the recorder failed: {e.get('error')}")
            else:
                for line in self.proc.stderr():
                    m = SESSION_LINE.match(line)
                    if m:
                        return m.group(1)
            if not self.proc.running():
                raise Failure(f"the recorder exited before it started a session:\n{self.proc.tail()}")
            return None

        if self._session is None:
            self._session = wait_until(find, timeout, "the recorder to start a session")
        return self._session

    def sealed(self) -> dict[int, dict]:
        """Index to {path, events_path} of every segment the recorder
        announced as sealed."""
        out = {}
        for e in self.proc.snapshot():
            if self.kind == "rec" and e.get("event") != "segment_sealed":
                continue
            if "index" in e and "path" in e:
                out[int(e["index"])] = {"path": Path(e["path"]), "events_path": Path(e["events_path"])}
        return out

    def recovery_report(self) -> dict | None:
        """What this run's crash recovery did before it started recording."""
        if self.kind == "rec":
            for e in self.proc.snapshot():
                if e.get("event") == "recovery":
                    return e
            return None
        for line in self.proc.stderr():
            if line.startswith("recovered: "):
                return json.loads(line[len("recovered: "):])
        return None

    def session_dir(self) -> Path:
        sealed = self.sealed()
        if sealed:
            return next(iter(sealed.values()))["path"].parent
        return self.data / "sessions" / self.session_id()

    def finish(self, timeout: float) -> None:
        """Wait for a recorder that ends by itself, and require success."""
        code = self.proc.wait(timeout)
        check(code == 0, f"the recorder exited with {code}:\n{self.proc.tail()}")
        if self.kind == "rec":
            done = [e for e in self.proc.snapshot() if e.get("event") == "summary"]
            check(bool(done) and done[-1].get("ok") is True, "the recorder's summary does not say ok")


# ------------------------------------------------------------- server views


class View:
    """The server as a viewer sees it."""

    def __init__(self, base: str):
        self.base = base

    def watermark(self, session: str) -> dict:
        return get_json(f"{self.base}/v1/sessions/{session}/watermark", VIEWER_TOKEN)

    def try_watermark(self, session: str) -> dict | None:
        return try_get_json(f"{self.base}/v1/sessions/{session}/watermark", VIEWER_TOKEN)

    def segments(self, session: str) -> list[dict]:
        rows, start = [], 0
        while start is not None:
            page = get_json(f"{self.base}/v1/sessions/{session}/segments?from={start}&limit=1000", VIEWER_TOKEN)
            rows += page["segments"]
            start = page["next_from"]
        return rows

    def detail(self, session: str) -> dict:
        return get_json(f"{self.base}/v1/sessions/{session}", VIEWER_TOKEN)

    def playlist(self, session: str) -> str | None:
        try:
            status, _, body = http("GET", f"{self.base}/v1/sessions/{session}/playlist.m3u8", VIEWER_TOKEN, timeout=10)
        except (OSError, urllib.error.URLError):
            return None
        return body.decode() if status == 200 else None

    def ready(self) -> tuple[int, dict]:
        """GET /readyz: status and body; (0, {}) when nothing answers."""
        try:
            status, _, body = http("GET", f"{self.base}/readyz", timeout=10)
        except (OSError, urllib.error.URLError):
            return 0, {}
        try:
            return status, json.loads(body)
        except ValueError:
            return status, {}

    def metrics(self) -> dict[str, float]:
        status, _, body = http("GET", f"{self.base}/metrics", VIEWER_TOKEN)
        check(status == 200, f"/metrics answered {status}")
        out = {}
        for line in body.decode().splitlines():
            if line and not line.startswith("#"):
                name, _, value = line.rpartition(" ")
                try:
                    out[name] = float(value)
                except ValueError:
                    pass
        return out

    def wait_complete(self, session: str, timeout: float) -> dict:
        last = {}

        def done():
            nonlocal last
            last = self.try_watermark(session) or last
            return last if last.get("complete") else None

        try:
            return wait_until(done, timeout, f"session {session} to be complete on the server", every=0.5)
        except Failure as e:
            raise Failure(f"{e}; last watermark: {json.dumps(last)}")


class Monitor:
    """Watches a session from the outside while a scenario runs: the
    watermark must never go back and every rendering of the playlist must
    start with the previous one (docs/api.md, "Append-only"), whatever is
    killed meanwhile. A server that cannot be reached is not an answer."""

    def __init__(self, bases: list[str], session: str):
        self.views = [View(b) for b in bases]
        self.session = session
        self.samples: list[tuple[float, int]] = []
        self.errors: list[str] = []
        self.playlists = 0
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._t0 = time.monotonic()
        self._thread.start()

    def _run(self) -> None:
        through, playlist = 0, ""
        while not self._stop.is_set():
            for view in self.views:
                w = view.try_watermark(self.session)
                if w is not None:
                    f = w["final_through"]
                    if f < through:
                        self.errors.append(f"final_through went back from {through} to {f} ({view.base})")
                    through = max(through, f)
                    self.samples.append((time.monotonic() - self._t0, f))
                text = view.playlist(self.session)
                if text is not None:
                    self.playlists += 1
                    end = "#EXT-X-ENDLIST\n"
                    old = playlist[:-len(end)] if playlist.endswith(end) else playlist
                    new = text[:-len(end)] if text.endswith(end) else text
                    # Instances may be a moment apart: the shorter of two
                    # renderings must be the start of the longer one.
                    if not (new.startswith(old) or old.startswith(new)):
                        self.errors.append(f"the playlist rewrote history ({view.base})")
                    if len(new) >= len(old):
                        playlist = text
            self._stop.wait(0.5)

    def stop(self) -> None:
        self._stop.set()
        self._thread.join(timeout=30)
        check(not self.errors, "; ".join(self.errors[:3]))


# --------------------------------------------------------------- assertions


def parse_playlist(text: str) -> dict:
    """The parts of a segcap playlist a check needs."""
    lines = text.splitlines()
    header = lines[:5]
    entries, maps = [], {}
    pending: dict = {}
    for line in lines[5:]:
        if line.startswith("#EXT-X-MAP:"):
            m = re.fullmatch(r'#EXT-X-MAP:URI="segments/(\d+)/media",BYTERANGE="(\d+)@(\d+)"', line)
            check(m is not None, f"unexpected map line: {line}")
            maps[int(m.group(1))] = (int(m.group(2)), int(m.group(3)))
        elif line.startswith("#EXTINF:"):
            pending["duration"] = float(line[len("#EXTINF:"):].rstrip(","))
        elif line.startswith("#EXT-X-BYTERANGE:"):
            length, _, offset = line[len("#EXT-X-BYTERANGE:"):].partition("@")
            pending["range"] = (int(length), int(offset))
        elif line == "#EXT-X-GAP":
            pending["gap"] = True
        elif line == "#EXT-X-DISCONTINUITY" or line == "#EXT-X-ENDLIST":
            pass
        elif line.startswith("#"):
            raise Failure(f"unexpected playlist tag: {line}")
        elif line:
            pending["uri"] = line
            entries.append(pending)
            pending = {}
    return {"header": header, "entries": entries, "maps": maps,
            "ended": bool(lines) and lines[-1] == "#EXT-X-ENDLIST"}


def check_playlist(text: str, rows: list[dict]) -> dict:
    p = parse_playlist(text)
    check(p["header"] == ["#EXTM3U", "#EXT-X-VERSION:7", "#EXT-X-TARGETDURATION:12",
                          "#EXT-X-MEDIA-SEQUENCE:0", "#EXT-X-PLAYLIST-TYPE:EVENT"],
          f"unexpected playlist header: {p['header']}")
    check(p["ended"], "the playlist of a complete session does not end with #EXT-X-ENDLIST")
    verified = {r["index"]: r for r in rows if r["state"] == "verified"}
    by_segment: dict[int, list[dict]] = {}
    order = []
    for e in p["entries"]:
        check(0 < e["duration"] <= 12.0, f"fragment of {e['duration']} s (the target duration is 12)")
        if e.get("gap"):
            continue
        m = MEDIA_URI.match(e["uri"])
        check(m is not None, f"unexpected media URI: {e['uri']}")
        index = int(m.group(1))
        if not order or order[-1] != index:
            order.append(index)
        by_segment.setdefault(index, []).append(e)
    check(order == sorted(verified), f"the playlist lists segments {order}, the verified ones are {sorted(verified)}")
    for index, row in verified.items():
        check(index in p["maps"], f"segment {index} has no #EXT-X-MAP")
        init_len, init_off = p["maps"][index]
        check(init_off == 0, f"segment {index}: the init section does not start at 0")
        at = init_len
        for e in by_segment[index]:
            length, offset = e["range"]
            check(offset == at, f"segment {index}: fragment at {offset}, expected {at}")
            at += length
        check(at == row["size_bytes"], f"segment {index}: byte ranges end at {at}, the file has {row['size_bytes']} bytes")
        total = sum(e["duration"] for e in by_segment[index])
        check(abs(total - row["duration_hns"] / 1e7) < 0.05,
              f"segment {index}: fragments last {total:.3f} s, the segment {row['duration_hns'] / 1e7:.3f} s")
    gaps = sum(1 for e in p["entries"] if e.get("gap"))
    lost = sum(1 for r in rows if r["state"] == "lost")
    check((gaps > 0) == (lost > 0), f"{lost} lost segments but {gaps} gap entries in the playlist")
    return {"fragments": len(p["entries"]) - gaps, "gap_entries": gaps}


def utc_seconds(stamp: str) -> float:
    """Unix time of an RFC 3339 timestamp from the server."""
    from datetime import datetime
    return datetime.fromisoformat(stamp.replace("Z", "+00:00")).timestamp()


def run_tool(argv: list, what: str, timeout: float = 300) -> subprocess.CompletedProcess:
    try:
        r = subprocess.run([str(a) for a in argv], capture_output=True, text=True, timeout=timeout,
                           encoding="utf-8", errors="replace")
    except subprocess.TimeoutExpired:
        raise Failure(f"{what}: no result after {timeout:.0f} s")
    check(r.returncode == 0, f"{what} failed ({r.returncode}): {r.stderr.strip()[-800:]}")
    return r


def long_poll_until_moved(view: View, session: str, where: str, timeout: float = 60) -> int:
    """Long polls of the watermark until final_through has moved past what
    it was at the start (or the session is complete). docs/api.md: a long
    poll comes back when final_through passes `after` or when anything
    else in the answer changes, so every answer that comes back before
    the wait is over must differ from the view it was asked against.
    Returns how many polls it took."""
    prev = view.watermark(session)
    now = prev["final_through"]
    deadline = time.monotonic() + timeout
    polls = 0
    while True:
        t0 = time.monotonic()
        w = get_json(f"{view.base}/v1/sessions/{session}/watermark?after={now}&wait=20", VIEWER_TOKEN, timeout=40)
        took = time.monotonic() - t0
        polls += 1
        check(w != prev or took >= 17,
              f"a long poll {where} came back after {took:.1f} s with nothing changed: {json.dumps(w)}")
        if w["final_through"] > now or w["complete"]:
            return polls
        check(time.monotonic() < deadline, f"long polls {where} never saw the watermark move: {json.dumps(w)}")
        prev = w


def check_session(stack: Stack, view: View, session: str, local: dict[int, dict], *,
                  state: str, lost: set[int] = frozenset(), recovered: set[int] = frozenset(),
                  label: str = "session", export: bool = True, picture: bool = True) -> dict:
    """Everything a finished session must satisfy, through the public API.

    `local`: index to {path, events_path} of the segment files the recorder
    has on disk. Every one of them must be verified on the server with
    exactly those bytes; `lost` are the indexes the recorder gave up.
    """
    w = view.watermark(session)
    count = len(local) + len(lost)
    check(w["complete"], f"{label}: the watermark is not complete: {json.dumps(w)}")
    check(w["state"] == state, f"{label}: session state {w['state']}, expected {state}")
    check(w["segment_count"] == count, f"{label}: segment_count {w['segment_count']}, the recorder has {count}")
    check(w["final_through"] == count, f"{label}: final_through {w['final_through']} of {count}")
    check(w["lost_in_prefix"] == len(lost), f"{label}: {w['lost_in_prefix']} lost on the server, {len(lost)} locally")
    check(w["blocked_on"] is None, f"{label}: a complete session is blocked on {w['blocked_on']}")

    rows = view.segments(session)
    check([r["index"] for r in rows] == list(range(count)),
          f"{label}: the server has segment rows {[r['index'] for r in rows]}, expected 0..{count - 1}")
    media_dir = stack.out / "media" / session
    media_dir.mkdir(parents=True, exist_ok=True)
    events_total = 0
    for r in rows:
        i = r["index"]
        if i in lost:
            check(r["state"] == "lost", f"{label}: segment {i} is {r['state']}, expected lost")
            continue
        check(r["state"] == "verified", f"{label}: segment {i} is {r['state']} ({r.get('error')}), expected verified")
        files = local[i]
        check(r["sha256"] == sha256_file(files["path"]), f"{label}: segment {i}: the server's SHA-256 is not the local file's")
        check(r["size_bytes"] == files["path"].stat().st_size, f"{label}: segment {i}: size differs from the local file")
        check(r["events_sha256"] == sha256_file(files["events_path"]),
              f"{label}: segment {i}: the server's events SHA-256 is not the local file's")
        check(r["recovered"] == (i in recovered), f"{label}: segment {i}: recovered is {r['recovered']}")

        # The bytes a viewer gets: redirect to storage, then the object.
        status, headers, _ = http("GET", f"{view.base}/v1/sessions/{session}/segments/{i}/media", VIEWER_TOKEN)
        check(status == 302, f"{label}: media of segment {i} answered {status}")
        status, _, body = http("GET", headers["Location"])
        check(status == 200, f"{label}: storage answered {status} for segment {i}")
        check(hashlib.sha256(body).hexdigest() == r["sha256"], f"{label}: segment {i}: the stored bytes are not the verified ones")
        (media_dir / f"seg_{i:06}.mp4").write_bytes(body)

        served = get_json(f"{view.base}/v1/sessions/{session}/segments/{i}/events", VIEWER_TOKEN)
        mine = [json.loads(l) for l in files["events_path"].read_text(encoding="utf-8").splitlines() if l.strip()]
        check(served == mine, f"{label}: segment {i}: the events the server serves are not the local events file")
        events_total += len(mine)

    text = view.playlist(session)
    check(text is not None, f"{label}: no playlist")
    (stack.out / f"{label}.m3u8").write_text(text, encoding="utf-8", newline="\n")
    facts = check_playlist(text, rows)
    check(view.playlist(session) == text, f"{label}: the settled playlist changed between two requests")

    verified = [r for r in rows if r["state"] == "verified"]
    facts.update(segments=count, verified=len(verified), lost=len(lost), events=events_total,
                 bytes=sum(r["size_bytes"] for r in verified))
    if verified:
        facts.update(check_decode(stack, session, label, text, verified, view.detail(session)["meta"], picture))
    if export:
        facts.update(check_export(stack, session, label, lost))
    return facts


def check_decode(stack: Stack, session: str, label: str, text: str, verified: list[dict], meta: dict,
                 picture: bool) -> dict:
    """ffmpeg must decode what the playlist describes, from the bytes the
    store served."""
    if not have("ffmpeg") or not have("ffprobe"):
        if stack.args.require_ffmpeg:
            raise Failure("ffmpeg and ffprobe are required and not on PATH")
        not_checked(f"{label}: ffmpeg is not installed, nothing was decoded")
        return {}
    media_dir = stack.out / "media" / session
    # The same playlist with the media route replaced by the files just
    # fetched from it. Gap entries name no file: they are left out.
    local, skip = [], 0
    for line in text.splitlines():
        if line == "#EXT-X-GAP":
            skip = 2
            continue
        if skip:
            skip -= 1
            continue
        local.append(re.sub(r"segments/(\d+)/media", lambda m: f"seg_{int(m.group(1)):06}.mp4", line))
    m3u8 = media_dir / "local.m3u8"
    m3u8.write_text("\n".join(local) + "\n", encoding="utf-8", newline="\n")
    for r in verified:
        run_tool(["ffmpeg", "-v", "error", "-i", media_dir / f"seg_{r['index']:06}.mp4", "-f", "null", "-"],
                 f"{label}: decoding segment {r['index']}")
    hls = ["-allowed_extensions", "ALL", "-i", m3u8]
    run_tool(["ffmpeg", "-v", "error", *hls, "-f", "null", "-"], f"{label}: decoding the playlist")
    probe = run_tool(["ffprobe", "-v", "error", *hls, "-count_frames", "-select_streams", "v:0",
                      "-show_entries", "stream=nb_read_frames", "-of", "csv=p=0"], f"{label}: counting frames")
    frames = int(probe.stdout.strip().split(",")[0].splitlines()[0])
    expected = sum(round(r["duration_hns"] * meta["fps"] / 1e7) for r in verified)
    slack = max(2, len(verified), round(expected * 0.02))
    check(abs(frames - expected) <= slack,
          f"{label}: ffmpeg decoded {frames} frames from the playlist, the segments hold about {expected}")

    frames_dir = stack.out / "frames" / label
    frames_dir.mkdir(parents=True, exist_ok=True)
    run_tool(["ffmpeg", "-v", "error", "-y", *hls, "-vf", "fps=1/4", "-frames:v", "5",
              frames_dir / "frame_%02d.png"], f"{label}: writing sample frames")
    stats = run_tool(["ffmpeg", "-v", "error", *hls, "-vf",
                      "fps=1,signalstats,metadata=print:key=lavfi.signalstats.YAVG:file=-", "-f", "null", "-"],
                     f"{label}: measuring brightness")
    luma = [float(v) for v in re.findall(r"YAVG=([0-9.]+)", stats.stdout)]
    brightest = max(luma, default=0.0)
    if picture:
        check(brightest > 24.0, f"{label}: every sampled frame is black (brightest mean luma {brightest:.1f})")
    return {"frames_decoded": frames, "frames_expected": expected, "brightest_luma": round(brightest, 1)}


def check_export(stack: Stack, session: str, label: str, lost: set[int]) -> dict:
    """The dataset export of the session (docs/dataset.md). The exporter
    verifies every segment against the journal before it uses it and
    refuses a session with holes unless told to export around them."""
    out = stack.out / "export" / label
    out.parent.mkdir(parents=True, exist_ok=True)
    argv = [stack.exe("segcap-sim"), "export", "--data-dir", stack.data, "--session", session, "--out", out]
    if lost:
        argv.append("--include-lost-gaps")
    result = json.loads(run_tool(argv, f"{label}: dataset export").stdout.strip().splitlines()[-1])
    manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
    check(manifest["format"] == "segcap-dataset", f"{label}: unexpected manifest format")
    check(manifest["session"]["session_id"] == session, f"{label}: the export is about another session")
    check(manifest["complete"] == (not lost), f"{label}: export complete={manifest['complete']} with {len(lost)} lost segments")
    check(result["complete"] == manifest["complete"], f"{label}: the exporter's answer and its manifest disagree")
    frames = 0
    for clip in manifest["clips"]:
        path = out / clip["file"]
        check(path.is_file(), f"{label}: clip {clip['file']} is missing")
        frames += clip["frame_count"]
        if have("ffprobe"):
            probe = run_tool(["ffprobe", "-v", "error", "-count_frames", "-select_streams", "v:0",
                              "-show_entries", "stream=nb_read_frames", "-of", "csv=p=0", path],
                             f"{label}: counting the frames of {clip['file']}")
            got = int(probe.stdout.strip().split(",")[0].splitlines()[0])
            check(got == clip["frame_count"],
                  f"{label}: {clip['file']} decodes to {got} frames, the manifest says {clip['frame_count']}")
    for name in ("events.jsonl", "actions.jsonl", "episodes.jsonl", "steps.parquet", "segments.jsonl",
                 "DATASET_CARD.md", "README.md"):
        check((out / name).is_file(), f"{label}: the export has no {name}")
    exported = [json.loads(l) for l in (out / "segments.jsonl").read_text(encoding="utf-8").splitlines() if l.strip()]
    # Clips are copies of the media; the frames directory and the manifest
    # are what an artifact needs.
    shutil.rmtree(out / "video", ignore_errors=True)
    return {"export_clips": len(manifest["clips"]), "export_frames": frames, "export_segments": len(exported)}


def one_complete_per_object(stack: Stack, sessions: list[str]) -> None:
    """No segment file was uploaded twice: the store completed exactly one
    multipart upload per segment object."""
    done: dict[str, int] = {}
    for e in stack.store_log("complete_multipart_upload"):
        if e["ok"]:
            done[e["key"]] = done.get(e["key"], 0) + 1
    for session in sessions:
        mine = {k: n for k, n in done.items() if k.startswith(f"sessions/{session}/")}
        twice = {k: n for k, n in mine.items() if n != 1}
        check(not twice, f"segment objects uploaded more than once: {twice}")


_reported = [False]


def report(title: str, facts: dict) -> None:
    _reported[0] = True
    summary(f"| {title} | " + ", ".join(f"{k} {v}" for k, v in facts.items()) + " |")


# ---------------------------------------------------------------- scenarios


def scenario_happy(stack: Stack) -> None:
    """Record for about 20 s while the uploader sends segments; then every
    segment is verified, the watermark is at the end, the playlist is valid
    and decodes, events match and the dataset export is complete."""
    seconds = stack.args.seconds
    stack.start_store()
    dashboard = Path(stack.args.dashboard_dir).resolve() if stack.args.dashboard_dir else None
    port = stack.start_server(dashboard=dashboard)
    base = f"http://127.0.0.1:{port}"
    view = View(base)
    stack.enroll(base)
    uploader = stack.start_uploader(base)
    if stack.args.recorder == "rec" and WINDOWS:
        stack.start_window(int(seconds) + 120)
    rec = stack.start_recorder(seconds)
    session = rec.session_id()
    monitor = Monitor([base], session)
    rec.finish(seconds + 90)
    stack.stop_window()
    view.wait_complete(session, 120)
    monitor.stop()
    local = rec.sealed()
    check(len(local) >= max(2, int(seconds // 4) - 1), f"only {len(local)} segments were sealed in {seconds} s")
    picture = stack.args.recorder == "sim" or stack.window_front
    facts = check_session(stack, view, session, local, state="stopped", picture=picture)
    one_complete_per_object(stack, [session])
    m = view.metrics()
    check(m.get("segcap_segments_verified_total") == len(local),
          f"the server counted {m.get('segcap_segments_verified_total')} verifications for {len(local)} segments")
    last = stack.stop_uploader(uploader)
    check(last["backlog_segments"] == 0, f"the uploader stopped with a backlog of {last['backlog_segments']}")
    check(last["verified_segments"] == len(local), "the uploader did not see every segment verified")
    devices = get_json(f"{base}/v1/devices", VIEWER_TOKEN)["devices"]
    check([d["device_id"] for d in devices] == [stack.device_id], "the device list is not the one enrolled device")
    facts["watermark_samples"] = len(monitor.samples)
    report("happy path", facts)

    if stack.args.then:
        env = dict(os.environ, SEGCAP_E2E_URL=base, SEGCAP_E2E_VIEWER_TOKEN=VIEWER_TOKEN,
                   SEGCAP_E2E_SESSION=session, SEGCAP_E2E_DEVICE=stack.device_id)
        log(f"running: {' '.join(stack.args.then)}")
        code = subprocess.run(stack.args.then, env=env, shell=WINDOWS).returncode
        check(code == 0, f"the command after the scenario exited with {code}")


def scenario_kill_recorder(stack: Stack) -> None:
    """Kill the recorder hard in the middle of a segment and start it
    again. Nothing sealed may be lost; the unsealed tail is salvaged (cut
    to its last whole fragment, marked recovered) or tombstoned as lost;
    the watermark reaches the end of both sessions; nothing is uploaded
    twice."""
    stack.start_store()
    base = f"http://127.0.0.1:{stack.start_server()}"
    view = View(base)
    stack.enroll(base)
    uploader = stack.start_uploader(base)
    if stack.args.recorder == "rec" and WINDOWS:
        stack.start_window(240)
    first = stack.start_recorder(120)
    session1 = first.session_id()
    monitor = Monitor([base], session1)
    wait_until(lambda: len(first.sealed()) >= 2 or not first.proc.running(), 90, "two sealed segments")
    check(first.proc.running(), "the recorder ended before it was killed:\n" + first.proc.tail())
    # One and a half seconds into the next segment: it has a complete
    # fragment (one second) and half a group of pictures.
    time.sleep(1.5)
    first.proc.kill()
    sealed_before = first.sealed()
    session_dir = first.session_dir()
    log(f"killed the recorder with {len(sealed_before)} sealed segments")

    second = stack.start_recorder(10)
    session2 = second.session_id()
    second.finish(120)
    stack.stop_window()
    recovery = second.recovery_report()
    check(recovery is not None, "the restarted recorder reported no recovery")
    check([str(s) for s in recovery["sessions_interrupted"]] == [session1],
          f"recovery interrupted {recovery['sessions_interrupted']}, expected the killed session")
    check(not recovery["errors"], f"recovery reported errors: {recovery['errors']}")
    salvaged = {int(s["index"]) for s in recovery["segments_salvaged"]}
    lost = {int(s["index"]) for s in recovery["segments_lost"]}
    tail = len(sealed_before)
    check(salvaged | lost <= {tail}, f"recovery touched segments {sorted(salvaged | lost)}; only the unsealed tail ({tail}) may change")
    check(len(salvaged | lost) <= 1 and not (salvaged & lost), "the tail is either salvaged or lost, once")

    local1 = dict(sealed_before)
    for i in salvaged:
        local1[i] = {"path": session_dir / f"seg_{i:06}.mp4", "events_path": session_dir / f"seg_{i:06}.events.jsonl"}
        check(local1[i]["path"].is_file(), f"the salvaged segment {i} has no file")
    for i in lost:
        check(not (session_dir / f"seg_{i:06}.mp4").exists(), f"the lost segment {i} still has a file")

    view.wait_complete(session1, 120)
    view.wait_complete(session2, 120)
    monitor.stop()
    picture = stack.args.recorder == "sim" or stack.window_front
    facts = check_session(stack, view, session1, local1, state="interrupted", lost=lost, recovered=salvaged,
                          label="killed-session", picture=picture)
    facts2 = check_session(stack, view, session2, second.sealed(), state="stopped", label="next-session",
                           export=False, picture=picture)
    one_complete_per_object(stack, [session1, session2])
    kinds = [e["kind"] for e in view.detail(session1)["events"]]
    check("crash_recovered" in kinds, f"the server has no crash_recovered event for the killed session: {kinds}")
    check(kinds.count("segment_lost") == len(lost), f"{kinds.count('segment_lost')} segment_lost events for {len(lost)} lost segments")
    total = len(local1) + len(second.sealed())
    m = view.metrics()
    check(m.get("segcap_segments_verified_total") == total,
          f"the server counted {m.get('segcap_segments_verified_total')} verifications for {total} segments")
    stack.stop_uploader(uploader)
    facts.update(sealed_before_kill=len(sealed_before), tail="salvaged" if salvaged else "lost" if lost else "none",
                 next_session_segments=facts2["segments"])
    report("recorder killed mid-segment", facts)


def scenario_kill_uploader(stack: Stack) -> None:
    """Kill the uploader in the middle of a multipart upload and start it
    again: the upload is resumed under the same upload id, the part that
    was already stored is not sent again, and the checksums match."""
    stack.prepare_source(big=True)
    stack.args.recorder = "sim"  # see docs/testing.md: needs segments of several parts
    stack.start_store()
    base = f"http://127.0.0.1:{stack.start_server()}"
    view = View(base)
    stack.enroll(base)
    # Recorded before the uploader starts, as fast as the disk allows:
    # two segments of 10 s at 12 Mbit/s, about 15 MB each: two parts of
    # the uploader's 8 MiB part size.
    rec = stack.start_recorder(20, segment_secs=10, realtime=False)
    session = rec.session_id()
    rec.finish(120)
    local = rec.sealed()
    sizes = {i: f["path"].stat().st_size for i, f in local.items()}
    check(len(local) == 2 and min(sizes.values()) > 12 * 1024 * 1024,
          f"expected two segments of two parts each, got sizes {sizes}")

    # 2 MB/s: the first part (8 MiB) takes about 4 s, the second about 3 s.
    uploader = stack.start_uploader(base, bandwidth=2_000_000, max_concurrent=1)
    parts_ok = lambda: [e for e in stack.store_log("upload_part") if e["ok"]]
    wait_until(lambda: len(parts_ok()) >= 1 or not uploader.running(), 60, "the first part to be stored")
    check(uploader.running(), "the uploader ended before it was killed:\n" + uploader.tail())
    # Long enough for the uploader to have written the part to its journal,
    # short enough to be far inside the next part.
    time.sleep(0.4)
    uploader.kill()
    before = parts_ok()
    check(len(before) == 1, f"{len(before)} parts were stored before the kill, the scenario expects exactly one")
    check(not any(e["ok"] for e in stack.store_log("complete_multipart_upload")), "an upload was complete before the kill")
    w = view.watermark(session)
    check(w["final_through"] == 0, "a segment was final before the kill")
    log(f"killed the uploader after part {before[0]['part_number']} of {before[0]['key']}")

    uploader = stack.start_uploader(base, max_concurrent=1)
    view.wait_complete(session, 180)
    facts = check_session(stack, view, session, local, state="stopped", export=False)
    one_complete_per_object(stack, [session])
    stored: dict[tuple, int] = {}
    ids: dict[str, set] = {}
    for e in parts_ok():
        stored[(e["key"], e["part_number"])] = stored.get((e["key"], e["part_number"]), 0) + 1
        ids.setdefault(e["key"], set()).add(e["upload_id"])
    twice = {k: n for k, n in stored.items() if n != 1}
    check(not twice, f"parts stored more than once: {twice}")
    check(all(len(v) == 1 for v in ids.values()), f"an upload was started over instead of resumed: {ids}")
    expected_parts = sum(-(-s // (8 * 1024 * 1024)) for s in sizes.values())
    check(len(stored) == expected_parts, f"{len(stored)} parts stored, the two files have {expected_parts}")
    last = stack.stop_uploader(uploader)
    check(last["bytes_uploaded"] < sum(sizes.values()),
          "the restarted uploader sent as many bytes as both files have: it did not resume")
    facts.update(parts=len(stored), part_stored_before_kill=1,
                 resent_bytes_saved=sum(e["bytes"] for e in before))
    report("uploader killed mid-upload", facts)


def scenario_kill_server(stack: Stack) -> None:
    """Kill the server hard while a recording uploads, start it again,
    add a second instance on the same database, then kill the first one
    for good. The uploader is never restarted: its requests and long
    polls have to recover by themselves. Nothing is lost, the watermark
    never goes back and the playlist never rewrites what it has said."""
    stack.start_store()
    port_a = stack.start_server()
    proxy = Proxy([port_a])
    stack.proxies.append(proxy)
    direct_a = f"http://127.0.0.1:{port_a}"
    stack.enroll(direct_a)
    uploader = stack.start_uploader(proxy.url)
    if stack.args.recorder == "rec" and WINDOWS:
        stack.start_window(240)
    rec = stack.start_recorder(48)
    session = rec.session_id()
    port_b = free_port()
    direct_b = f"http://127.0.0.1:{port_b}"
    monitor = Monitor([direct_a, direct_b], session)
    through = lambda base: (View(base).try_watermark(session) or {}).get("final_through", -1)

    wait_until(lambda: through(direct_a) >= 2, 90, "two segments to be final")
    stack.kill_server(port_a)
    log("killed the server")
    at_kill = len(rec.sealed())
    # Down while at least one more segment is sealed and its upload fails.
    wait_until(lambda: len(rec.sealed()) > at_kill, 30, "a segment sealed while the server is down")
    time.sleep(1.0)
    stack.start_server(port_a)
    log("server is back")
    before = through(direct_a)
    wait_until(lambda: through(direct_a) > before, 90, "the watermark to advance after the restart")

    stack.start_server(port_b)
    proxy.set_backends([port_a, port_b])
    log("second instance on the same database")
    # A viewer's long poll on the new instance wakes for a change the
    # other instance may have made.
    polls = long_poll_until_moved(View(direct_b), session, "on the second instance")
    stack.kill_server(port_a)
    log("killed the first instance; the second one serves alone")

    rec.finish(120)
    stack.stop_window()
    view = View(direct_b)
    view.wait_complete(session, 180)
    monitor.stop()
    local = rec.sealed()
    picture = stack.args.recorder == "sim" or stack.window_front
    facts = check_session(stack, view, session, local, state="stopped", picture=picture)
    last = stack.stop_uploader(uploader)
    check(last["backlog_segments"] == 0, "the uploader stopped with a backlog")
    check(last["verified_segments"] == len(local),
          f"the uploader saw {last['verified_segments']} of {len(local)} segments verified without being restarted")
    facts.update(connections_through_proxy=proxy.accepted, watermark_samples=len(monitor.samples),
                 long_polls_on_second_instance=polls)
    report("server killed and restarted, second instance", facts)


def scenario_network_cut(stack: Stack) -> None:
    """Take the network between the uploader and the server away while the
    recording goes on: the backlog grows on the device and nothing reaches
    the server; when the network is back the backlog drains promptly and
    the session completes. Then the uploader is stopped while the
    recording goes on and started again: the live session's backlog must
    go newest segment first."""
    stack.start_store()
    port = stack.start_server()
    direct = f"http://127.0.0.1:{port}"
    view = View(direct)
    proxy = Proxy([port])
    stack.proxies.append(proxy)
    stack.enroll(direct)
    # One segment at a time, so that the order of uploads can be read off
    # the store's log.
    uploader = stack.start_uploader(proxy.url, max_concurrent=1)
    if stack.args.recorder == "rec" and WINDOWS:
        stack.start_window(300)
    # Long enough for the slowest drain the limits allow, and then four
    # segments of 4 s sealed while the uploader is stopped.
    rec_secs = 60 + stack.args.max_drain_secs
    rec = stack.start_recorder(rec_secs)
    rec_ends = time.monotonic() + rec_secs
    session = rec.session_id()
    monitor = Monitor([direct], session)
    wait_until(lambda: (view.try_watermark(session) or {}).get("final_through", 0) >= 2, 90, "two segments to be final")

    proxy.cut()
    cut_at = time.monotonic()
    sealed_at_cut = len(rec.sealed())
    log(f"network cut with {sealed_at_cut} segments sealed")
    backlog = lambda: max((e["backlog_segments"] for e in uploader.snapshot()[-3:] if e.get("event") == "stats"), default=0)
    wait_until(lambda: len(rec.sealed()) >= sealed_at_cut + 4, 60, "four more segments sealed during the cut")
    wait_until(lambda: backlog() >= 3, 20, "the uploader's backlog to reach three segments")
    peak = backlog()
    during = view.watermark(session)
    registered = [r for r in view.segments(session) if r["state"] in ("verified", "uploaded")]
    check(len(registered) <= sealed_at_cut + 1,
          f"{len(registered)} segments reached the server although the network was cut at {sealed_at_cut}")
    check(uploader.running(), "the uploader died during the cut:\n" + uploader.tail())
    cut_secs = time.monotonic() - cut_at

    proxy.restore()
    restored_at = time.time()
    backlog_at_restore = set(rec.sealed())
    log(f"network back after {cut_secs:.0f} s, backlog {peak} segments")

    # Live lane, newest first (crates/segcap-uploader, "Upload slots are
    # split in two lanes"). After a cut every segment of the backlog has
    # failed and waits on a retry timer of its own, so the order of that
    # drain says little. A stopped uploader keeps no timers: started again
    # with a backlog of the session being recorded, it must upload the
    # newest segment first and the rest in descending order (with one
    # slot, segments sealed meanwhile may come in between, never an older
    # one before a newer one of the backlog).
    wait_until(lambda: (view.try_watermark(session) or {}).get("final_through", 0) >= len(backlog_at_restore),
               stack.args.max_drain_secs + 5, "the backlog of the cut to be final")
    check(rec_ends - time.monotonic() >= 4 * 4 + 8,
          f"only {rec_ends - time.monotonic():.0f} s of the recording are left after the drain, "
          "too few to seal four segments with the uploader stopped")
    stack.stop_uploader(uploader)
    # What the server holds once the uploader is gone; a segment sealed
    # just before the stop may not have made it, and is held like the
    # ones sealed after.
    on_server = {r["index"] for r in view.segments(session) if r["state"] in ("uploaded", "verified")}
    waiting = lambda: sorted(i for i in rec.sealed() if i not in on_server)
    wait_until(lambda: len(waiting()) >= 4, 60, "four segments sealed that the stopped uploader holds back")
    check(rec.proc.running(), "the recording ended before the uploader came back")
    held = waiting()
    uploader = stack.start_uploader(proxy.url, max_concurrent=1)
    log(f"uploader started again with segments {held} waiting")
    rec.finish(120)
    stack.stop_window()
    view.wait_complete(session, 180)
    monitor.stop()
    local = rec.sealed()
    picture = stack.args.recorder == "sim" or stack.window_front
    facts = check_session(stack, view, session, local, state="stopped", picture=picture)
    one_complete_per_object(stack, [session])
    # The uploader keeps one lane for the session being recorded, newest
    # segment first, so that a backlog never holds up what is being
    # recorded now (crates/segcap-uploader, "Upload slots are split in
    # two lanes"). The order inside the backlog depends on each segment's
    # retry timer and is not checked. What is checked: the backlog was
    # gone soon after the network came back, and every segment sealed
    # after that reached the server soon after it was sealed.
    rows = {r["index"]: r for r in view.segments(session)}
    seen = {int(e["index"]): e["_seen"] for e in rec.proc.snapshot() if "index" in e and "path" in e}
    drained = max(utc_seconds(rows[i]["uploaded_at"]) for i in backlog_at_restore) - restored_at
    check(drained <= stack.args.max_drain_secs,
          f"the backlog of {len(backlog_at_restore)} segments took {drained:.0f} s to reach the server "
          f"after the network came back (limit {stack.args.max_drain_secs} s)")
    late = {i: utc_seconds(rows[i]["uploaded_at"]) - seen[i] for i in seen
            if i not in backlog_at_restore and i not in held}
    slow = {i: round(d, 1) for i, d in late.items() if d > stack.args.max_live_lag_secs}
    check(not slow, f"segments sealed after the network came back waited this long (s) to be uploaded: {slow}")
    order = []
    for e in stack.store_log("complete_multipart_upload"):
        m = re.search(r"/seg_(\d+)\.mp4$", e["key"])
        if e["ok"] and m and int(m.group(1)) in held and int(m.group(1)) not in order:
            order.append(int(m.group(1)))
    check(order == sorted(held, reverse=True),
          f"the live session's backlog {held} was uploaded in the order {order}, not newest first")
    last = stack.stop_uploader(uploader)
    check(last["backlog_segments"] == 0, "the uploader stopped with a backlog")
    facts.update(live_backlog_order=",".join(map(str, order)))
    facts.update(cut_seconds=round(cut_secs), backlog_peak=peak, final_through_during_cut=during["final_through"],
                 backlog_drained_secs=round(drained, 1),
                 live_upload_lag_max_secs=round(max(late.values(), default=0.0), 1))
    report("network cut while recording", facts)


def scenario_storage_faults(stack: Stack) -> None:
    """Faults of the object store: two part uploads that fail, and one
    object that the store holds truncated. The uploader sends the failed
    parts again; the server's verification rejects the truncated object
    and the uploader uploads that segment again."""
    stack.start_store()
    base = f"http://127.0.0.1:{stack.start_server()}"
    view = View(base)
    stack.enroll(base)
    rec = stack.start_recorder(12, realtime=stack.args.recorder == "rec")
    session = rec.session_id()
    rec.finish(120)
    local = rec.sealed()
    check(len(local) >= 3, f"expected at least three segments, got {len(local)}")
    stack.arm_fault("fail-upload-part", 2)
    stack.arm_fault("truncate-object", 1)
    uploader = stack.start_uploader(base, max_concurrent=1)
    view.wait_complete(session, 240)
    facts = check_session(stack, view, session, local, state="stopped", export=False,
                          picture=stack.args.recorder == "sim")
    failed_parts = [e for e in stack.store_log("upload_part") if e.get("fault")]
    check(len(failed_parts) == 2, f"{len(failed_parts)} part uploads were failed, expected 2")
    truncated = [e for e in stack.store_log("complete_multipart_upload") if e.get("truncated_to") is not None]
    check(len(truncated) == 1, f"{len(truncated)} objects were truncated, expected 1")
    completes: dict[str, int] = {}
    for e in stack.store_log("complete_multipart_upload"):
        if e["ok"]:
            completes[e["key"]] = completes.get(e["key"], 0) + 1
    key = truncated[0]["key"]
    check(completes.get(key) == 2, f"the truncated object was uploaded {completes.get(key)} times, expected 2")
    check(all(n == 1 for k, n in completes.items() if k != key), f"an intact object was uploaded again: {completes}")
    m = view.metrics()
    rejected = {k: v for k, v in m.items() if k.startswith("segcap_segments_failed_total") and v}
    check(sum(rejected.values()) == 1, f"the server rejected {rejected}, expected exactly one segment")
    check(m.get("segcap_segments_verified_total") == len(local), "not every segment was verified exactly once")
    stack.stop_uploader(uploader)
    facts.update(parts_failed=2, objects_truncated=1, rejected=",".join(rejected) or "none")
    report("storage faults", facts)


def outage_scenario(stack: Stack, view: View, uploader: Proc, rec: "Recording", session: str,
                    server: Proc, what: str, take_away, give_back) -> dict:
    """The common part of the outage scenarios: once two segments are
    final, take `what` away while the recording goes on, until two more
    segments are sealed and at least `--outage-secs` have passed (longer
    than the server's 10 s wait for a database connection); then give it
    back. Neither the server nor the uploader is restarted."""
    wait_until(lambda: (view.try_watermark(session) or {}).get("final_through", 0) >= 2, 90,
               "two segments to be final")
    pid = server.p.pid
    take_away()
    t0 = time.monotonic()
    sealed_at = len(rec.sealed())
    log(f"{what} taken away with {sealed_at} segments sealed")
    # docs/api.md, GET /readyz: 503, naming what is unavailable.
    status, body = wait_until(lambda: (lambda r: r if r[0] == 503 else None)(view.ready()), 30,
                              f"/readyz to report the {what} unavailable")
    check(body.get(what) == "unavailable", f"/readyz during the {what} outage: {status} {body}")
    status, _, text = http("GET", f"{view.base}/healthz", timeout=10)
    check(status == 200, f"/healthz during the {what} outage answered {status}")
    wait_until(lambda: len(rec.sealed()) >= sealed_at + 2 and time.monotonic() - t0 >= stack.args.outage_secs,
               stack.args.outage_secs + 60, f"two more segments sealed during the {what} outage")
    check(server.running() and server.p.pid == pid, f"the server died during the {what} outage:\n{server.tail()}")
    check(uploader.running(), f"the uploader died during the {what} outage:\n{uploader.tail()}")
    down = time.monotonic() - t0
    give_back()
    log(f"{what} back after {down:.0f} s")
    t1 = time.monotonic()
    wait_until(lambda: view.ready()[0] == 200, 60, f"/readyz to report ready again after the {what} outage")
    ready_after = time.monotonic() - t1
    # Long polls work again (the server listens for announcements on a
    # new connection).
    long_poll_until_moved(view, session, f"after the {what} outage")
    return {"outage_secs": round(down), "ready_again_secs": round(ready_after, 1)}


def scenario_db_outage(stack: Stack) -> None:
    """Postgres goes away under a running server while a recording
    uploads, for longer than the server waits for a connection, and comes
    back. Without --db-stop-cmd the database is taken away by cutting
    every connection between the server and Postgres (a proxy in front of
    it); with it, Postgres itself is stopped and started (CI does that).
    The server stays up, reports itself unready meanwhile and ready again
    after, and the session completes with nothing lost or uploaded twice."""
    a = stack.args
    stack.start_store()
    parts = urllib.parse.urlsplit(stack.db_url)
    proxy = None
    db_url = stack.db_url
    if a.db_stop_cmd:
        check(bool(a.db_start_cmd), "--db-stop-cmd needs --db-start-cmd")
        take_away = lambda: run_tool(shlex.split(a.db_stop_cmd), "stopping Postgres", timeout=120)
        give_back = lambda: run_tool(shlex.split(a.db_start_cmd), "starting Postgres", timeout=120)
    else:
        check(parts.hostname in ("localhost", "127.0.0.1"),
              "without --db-stop-cmd the database must be on this machine (a proxy is put in front of it)")
        proxy = Proxy([parts.port or 5432])
        stack.proxies.append(proxy)
        netloc = parts.netloc.rsplit("@", 1)
        host = f"127.0.0.1:{proxy.port}"
        db_url = urllib.parse.urlunsplit(parts._replace(netloc=f"{netloc[0]}@{host}" if len(netloc) == 2 else host))
        take_away, give_back = proxy.cut, proxy.restore
    port = stack.start_server(db_url=db_url)
    base = f"http://127.0.0.1:{port}"
    view = View(base)
    stack.enroll(base)
    uploader = stack.start_uploader(base)
    if a.recorder == "rec" and WINDOWS:
        stack.start_window(240)
    rec = stack.start_recorder(44)
    session = rec.session_id()
    monitor = Monitor([base], session)
    facts = outage_scenario(stack, view, uploader, rec, session, stack.servers[port], "postgres",
                            take_away, give_back)
    rec.finish(120)
    stack.stop_window()
    view.wait_complete(session, 180)
    monitor.stop()
    local = rec.sealed()
    picture = a.recorder == "sim" or stack.window_front
    facts.update(check_session(stack, view, session, local, state="stopped", export=False, picture=picture))
    one_complete_per_object(stack, [session])
    last = stack.stop_uploader(uploader)
    check(last["backlog_segments"] == 0, "the uploader stopped with a backlog")
    check(last["verified_segments"] == len(local),
          f"the uploader saw {last['verified_segments']} of {len(local)} segments verified without being restarted")
    facts["how"] = "postgres stopped" if a.db_stop_cmd else "connections cut"
    report("database outage", facts)


def scenario_storage_outage(stack: Stack) -> None:
    """The object store process is killed while a recording uploads
    (parts in flight fail, the server's bucket check fails) and started
    again on the same directory a while later. Uploads resume, the
    session completes, nothing is lost or uploaded twice."""
    stack.start_store()
    port = stack.start_server()
    base = f"http://127.0.0.1:{port}"
    view = View(base)
    stack.enroll(base)
    uploader = stack.start_uploader(base)
    if stack.args.recorder == "rec" and WINDOWS:
        stack.start_window(240)
    rec = stack.start_recorder(44)
    session = rec.session_id()
    monitor = Monitor([base], session)
    facts = outage_scenario(stack, view, uploader, rec, session, stack.servers[port], "bucket",
                            stack.kill_store, stack.start_store)
    rec.finish(120)
    stack.stop_window()
    view.wait_complete(session, 180)
    monitor.stop()
    local = rec.sealed()
    picture = stack.args.recorder == "sim" or stack.window_front
    facts.update(check_session(stack, view, session, local, state="stopped", export=False, picture=picture))
    one_complete_per_object(stack, [session])
    last = stack.stop_uploader(uploader)
    check(last["backlog_segments"] == 0, "the uploader stopped with a backlog")
    check(last["verified_segments"] == len(local),
          f"the uploader saw {last['verified_segments']} of {len(local)} segments verified without being restarted")
    report("storage outage", facts)


def scenario_load(stack: Stack) -> None:
    """Simulated devices uploading small sessions at once to two server
    instances behind one database: no request fails, every segment is
    verified exactly once, latency and server memory stay under limits."""
    a = stack.args
    stack.prepare_source()
    stack.start_store()
    # Devices enrol from addresses of their own, as behind a load
    # balancer (the server limits enrolment per client address).
    behind_proxy = {"SEGCAP_TRUSTED_PROXY": "true"}
    ports = [stack.start_server(extra_env=behind_proxy), stack.start_server(extra_env=behind_proxy)]
    bases = [f"http://127.0.0.1:{p}" for p in ports]
    sampler = Sampler({f"server-{p}": stack.servers[p] for p in ports}, 0.5)
    out = stack.out / "load.json"
    argv = [stack.exe("segcap-e2e"), "load", "--devices", str(a.devices), "--sessions", str(a.sessions),
            "--segments", str(a.segments), "--h264", stack.source[0], "--aac", stack.source[1], "--out", out,
            "--timeout-secs", "600", "--forwarded-for"]
    for b in bases:
        argv += ["--server", b]
    load = stack.spawn("load", argv, {"SEGCAP_E2E_ENROLL_KEY": ENROLL_KEY})
    code = load.wait(660)
    series = sampler.stop()
    check(out.is_file(), f"the load generator wrote no result (exit {code}):\n{load.tail()}")
    result = json.loads(out.read_text(encoding="utf-8"))
    lat = result["latency"]

    summary("")
    summary(f"### Load smoke test: {a.devices} devices x {a.sessions} sessions x {a.segments} segments, two server instances")
    summary("")
    summary(f"{result['segments_verified']} of {result['segments_expected']} segments verified in "
            f"{result['wall_secs']:.1f} s ({result['segments_per_sec']:.1f} per second), "
            f"{result['bytes_uploaded'] / 1e6:.1f} MB uploaded, {len(result['errors'])} errors.")
    summary("")
    summary("| Request | Count | p50 ms | p95 ms | max ms |")
    summary("| --- | ---: | ---: | ---: | ---: |")
    for kind, v in lat.items():
        summary(f"| {kind} | {v['count']} | {v['p50_ms']:.0f} | {v['p95_ms']:.0f} | {v['max_ms']:.0f} |")
    summary("")
    summary("| Server process | Samples | Resident memory at start, MB | Peak, MB | Open handles, peak |")
    summary("| --- | ---: | ---: | ---: | ---: |")
    peaks = {}
    for name, samples in series.items():
        if samples:
            peaks[name] = max(s["rss"] for s in samples)
            summary(f"| {name} | {len(samples)} | {samples[0]['rss'] / 2**20:.0f} | {peaks[name] / 2**20:.0f} | "
                    f"{max(s['handles'] for s in samples)} |")
    summary("")
    summary(f"Limits: no errors; p95 of every API request under {a.max_p95_ms} ms; p95 from accepted upload to "
            f"verified under {a.max_verify_p95_ms} ms; resident memory of each server under {a.max_server_rss_mb} MB.")

    check(code == 0 and not result["errors"], f"the load run had errors: {result['errors'][:5]}")
    check(result["segments_verified"] == result["segments_expected"], "not every segment became final")
    verified = failed = 0.0
    for b in bases:
        m = View(b).metrics()
        verified += m.get("segcap_segments_verified_total", 0)
        failed += sum(v for k, v in m.items() if k.startswith("segcap_segments_failed_total"))
        check(m.get("segcap_verify_queue_depth") == 0, f"{b}: the verification queue is not empty at the end")
    check(verified == result["segments_expected"],
          f"the two instances verified {verified:.0f} segments between them, {result['segments_expected']} were uploaded")
    check(failed == 0, f"{failed:.0f} segments failed verification")
    for kind, v in lat.items():
        limit = a.max_verify_p95_ms if kind == "verify_wait" else a.max_p95_ms
        check(v["p95_ms"] <= limit, f"p95 of {kind} is {v['p95_ms']:.0f} ms, over the limit of {limit} ms")
    if peaks:
        for name, peak in peaks.items():
            check(peak <= a.max_server_rss_mb * 2**20, f"{name} reached {peak / 2**20:.0f} MB resident, over the limit of {a.max_server_rss_mb} MB")
    else:
        not_checked("server memory could not be read on this machine")


def median(values: list[float]) -> float:
    s = sorted(values)
    return s[len(s) // 2] if s else 0.0


def scenario_soak(stack: Stack) -> None:
    """Record and upload for a long time, sampling the recorder's memory
    and handle count. Fails if either keeps growing, if a segment is not
    verified at the end, or if anything dies on the way."""
    a = stack.args
    seconds = a.minutes * 60
    stack.start_store()
    base = f"http://127.0.0.1:{stack.start_server()}"
    view = View(base)
    stack.enroll(base)
    uploader = stack.start_uploader(base)
    if a.recorder == "rec" and WINDOWS:
        stack.start_window(int(seconds) + 600)
    rec = stack.start_recorder(seconds)
    session = rec.session_id()
    sampler = Sampler({"recorder": rec.proc, "uploader": uploader, "server": next(iter(stack.servers.values()))},
                      a.sample_secs)
    deadline = time.monotonic() + seconds + 300
    while rec.proc.running():
        check(time.monotonic() < deadline, "the recorder did not end in time")
        check(uploader.running(), "the uploader died during the soak:\n" + uploader.tail())
        check(all(p.running() for p in stack.servers.values()), "the server died during the soak")
        time.sleep(2)
    series = sampler.stop()
    rec.finish(60)
    stack.stop_window()
    view.wait_complete(session, 600)
    local = rec.sealed()
    w = view.watermark(session)
    rows = view.segments(session)
    check(w["final_through"] == len(local) and w["lost_in_prefix"] == 0, f"watermark at the end: {json.dumps(w)}")
    check(all(r["state"] == "verified" for r in rows), "not every segment is verified")
    last = stack.stop_uploader(uploader)
    check(last["backlog_segments"] == 0, "the uploader stopped with a backlog")

    summary("")
    summary(f"### Soak: {a.minutes} minutes, recorder `{a.recorder}`, {len(local)} segments, all verified")
    summary("")
    verdicts = []
    for name, samples in series.items():
        check(len(samples) >= 8 or name != "recorder", f"only {len(samples)} samples of the recorder: nothing to judge")
        if len(samples) < 8:
            continue
        # The first quarter is warm-up (encoder buffers, caches filling).
        # After it, the second quarter is compared with the last.
        q = len(samples) // 4
        early, late = samples[q:2 * q], samples[3 * q:]
        mem_growth = median([s["private"] for s in late]) - median([s["private"] for s in early])
        handle_growth = median([s["handles"] for s in late]) - median([s["handles"] for s in early])
        summary(f"**{name}**: memory {median([s['private'] for s in early]) / 2**20:.1f} MB in the second quarter, "
                f"{median([s['private'] for s in late]) / 2**20:.1f} MB in the last ({mem_growth / 2**20:+.1f} MB); "
                f"handles {median([s['handles'] for s in early]):.0f} then {median([s['handles'] for s in late]):.0f} "
                f"({handle_growth:+.0f}).")
        summary("")
        summary("| Minute | Memory, MB | Resident, MB | Handles |")
        summary("| ---: | ---: | ---: | ---: |")
        step = max(1, len(samples) // 30)
        for s in samples[::step]:
            summary(f"| {s['t'] / 60:.1f} | {s['private'] / 2**20:.1f} | {s['rss'] / 2**20:.1f} | {s['handles']} |")
        summary("")
        if name == "recorder":
            verdicts.append((mem_growth <= a.max_memory_growth_mb * 2**20,
                             f"the recorder's memory grew by {mem_growth / 2**20:.1f} MB between the second and the last "
                             f"quarter, over the limit of {a.max_memory_growth_mb} MB"))
            verdicts.append((handle_growth <= a.max_handle_growth,
                             f"the recorder's handle count grew by {handle_growth:.0f} between the second and the last "
                             f"quarter, over the limit of {a.max_handle_growth}"))
    (stack.out / "soak-series.json").write_text(json.dumps(series), encoding="utf-8")
    summary(f"Limits (recorder, last quarter against second quarter, medians): memory {a.max_memory_growth_mb} MB, "
            f"handles {a.max_handle_growth}.")
    check("recorder" in series and len(series["recorder"]) >= 8, "the recorder could not be sampled")
    for ok, what in verdicts:
        check(ok, what)


SCENARIOS = {
    "happy": scenario_happy,
    "kill-recorder": scenario_kill_recorder,
    "kill-uploader": scenario_kill_uploader,
    "kill-server": scenario_kill_server,
    "network-cut": scenario_network_cut,
    "storage-faults": scenario_storage_faults,
    "db-outage": scenario_db_outage,
    "storage-outage": scenario_storage_outage,
    "load": scenario_load,
    "soak": scenario_soak,
}
# What `all` and `chaos` run. Load and soak are jobs of their own.
CHAOS = ["kill-recorder", "kill-uploader", "kill-server", "network-cut", "storage-faults",
         "db-outage", "storage-outage"]
GROUPS = {"chaos": CHAOS, "all": ["happy", *CHAOS]}


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("scenario", choices=[*SCENARIOS, *GROUPS])
    ap.add_argument("--recorder", choices=["rec", "sim"], default="rec" if WINDOWS else "sim",
                    help="rec: segcap-rec capturing the desktop (Windows); sim: segcap-sim replaying a file")
    ap.add_argument("--encoder", default="sw", help="encoder preference passed to segcap-rec (auto, hw, sw)")
    ap.add_argument("--bin-dir", default=str(REPO / "target" / "release"), help="where the built binaries are")
    ap.add_argument("--out", default=str(REPO / "target" / "e2e"), help="directory for logs, media and results")
    ap.add_argument("--database-url", default=os.environ.get("TEST_DATABASE_URL", "postgres://segcap:segcap@localhost:5432/segcap"),
                    help="a Postgres the run may create databases in (default: TEST_DATABASE_URL)")
    ap.add_argument("--seconds", type=float, default=20, help="happy: how long to record")
    ap.add_argument("--require-ffmpeg", action="store_true", help="fail instead of skipping the decode checks without ffmpeg")
    ap.add_argument("--dashboard-dir", help="happy: let the server serve this dashboard build at /")
    ap.add_argument("--max-drain-secs", type=float, default=45,
                    help="network-cut: the backlog must reach the server within this after the network is back")
    ap.add_argument("--max-live-lag-secs", type=float, default=10,
                    help="network-cut: a segment sealed after the network is back must be uploaded within this")
    ap.add_argument("--outage-secs", type=float, default=12,
                    help="db-outage, storage-outage: how long the database or the store is away at least")
    ap.add_argument("--db-stop-cmd", help="db-outage: command that stops Postgres (default: cut connections)")
    ap.add_argument("--db-start-cmd", help="db-outage: command that starts Postgres again")
    ap.add_argument("--devices", type=int, default=8)
    ap.add_argument("--sessions", type=int, default=3)
    ap.add_argument("--segments", type=int, default=5)
    ap.add_argument("--max-p95-ms", type=int, default=2000)
    ap.add_argument("--max-verify-p95-ms", type=int, default=15000)
    ap.add_argument("--max-server-rss-mb", type=int, default=512)
    ap.add_argument("--minutes", type=float, default=30, help="soak: how long to record")
    ap.add_argument("--sample-secs", type=float, default=15, help="soak: sampling interval")
    ap.add_argument("--max-memory-growth-mb", type=int, default=64)
    ap.add_argument("--max-handle-growth", type=int, default=100)
    ap.epilog = ("happy: everything after `--` is a command that is run while the server is still up, with "
                 "SEGCAP_E2E_URL, SEGCAP_E2E_VIEWER_TOKEN and SEGCAP_E2E_SESSION in its environment.")
    argv = sys.argv[1:]
    then: list[str] = []
    if "--" in argv:
        cut = argv.index("--")
        argv, then = argv[:cut], argv[cut + 1:]
    args = ap.parse_args(argv)
    args.then = then
    if args.recorder == "rec" and not WINDOWS:
        ap.error("--recorder rec needs Windows; use --recorder sim")

    out = Path(args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    names = GROUPS.get(args.scenario, [args.scenario])
    summary(f"### segcap end to end ({'real recorder' if args.recorder == 'rec' else 'file-replay recorder'}, {sys.platform})")
    summary("")
    summary("| Scenario | Result |")
    summary("| --- | --- |")
    failed = []
    for name in names:
        log(f"=== {name}")
        t0 = time.monotonic()
        recorder = args.recorder
        stack = None
        _reported[0] = False
        row_at = len(_summary_lines)
        try:
            stack = Stack(args, name)
            SCENARIOS[name](stack)
            log(f"=== {name}: ok in {time.monotonic() - t0:.0f} s")
            if not _reported[0]:
                # Before the sections the scenario wrote, in the table.
                _summary_lines.insert(row_at, f"| {name} | ok in {time.monotonic() - t0:.0f} s, details below |")
        except Failure as e:
            failed.append(name)
            log(f"=== {name}: FAILED: {e}")
            summary(f"| {name} | FAILED: {str(e)[:300]} |")
            if os.environ.get("GITHUB_ACTIONS") == "true":
                print(f"::error title=e2e {name}::{str(e)[:500]}", flush=True)
            if stack:
                for proc in stack.procs:
                    tail = proc.tail(8)
                    if tail:
                        print(tail, flush=True)
        finally:
            args.recorder = recorder
            if stack:
                stack.close()
    summary("")
    flush_summary(out)
    if failed:
        log(f"failed: {', '.join(failed)}")
        return 1
    log("all scenarios passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
