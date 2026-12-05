#!/usr/bin/env python3
"""Installs, starts and removes a built segcap installer on Windows.

Used by the smoke job of .github/workflows/release.yml; nothing is
published unless it passes. It can also be run by hand on a Windows PC
that does not have segcap installed:

    python scripts/release/smoke.py --installer segcap_0.1.0_x64-setup.exe --version 0.1.0

Steps: silent install (/S); the uninstall entry names the right version;
the installed program exists and its version resource matches;
`--version` prints the version and channel; the app starts and is still
running after a few seconds; silent uninstall removes the program, the
uninstaller and the uninstall entry.

The app's own files are kept out of the way: while it runs, APPDATA and
LOCALAPPDATA point at a temporary folder, so the test leaves no settings
or recordings behind and never reads a real install's. It also checks there
that the app keeps its data out of the folder name the installer uses
for the program.
"""

import argparse
import os
import subprocess
import sys
import tempfile
import time

UNINSTALL_KEY = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\segcap"
INSTALL_TIMEOUT = 300
UNINSTALL_TIMEOUT = 120
RUN_SECONDS = 10


class SmokeFailure(Exception):
    pass


def log(message):
    print(message, flush=True)


def version_line_matches(line, version, channel):
    """Whether `segcap-app --version` printed this version (and channel)."""
    line = line.strip()
    if not line.startswith(f"segcap {version} ("):
        return False
    return not channel or line[len(f"segcap {version} ("):].split(",")[0].rstrip(")") == channel


def read_uninstall_entry():
    """The installer's uninstall entry for the current user, or None."""
    import winreg

    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, UNINSTALL_KEY) as key:
            entry = {}
            for name in ("DisplayName", "DisplayVersion", "InstallLocation", "MainBinaryName"):
                try:
                    entry[name] = str(winreg.QueryValueEx(key, name)[0]).strip().strip('"')
                except FileNotFoundError:
                    entry[name] = ""
            return entry
    except FileNotFoundError:
        return None


def product_version(exe):
    """The ProductVersion string of the exe's version resource."""
    env = dict(os.environ, SMOKE_EXE=exe)
    out = subprocess.run(
        [
            "powershell",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-Item -LiteralPath $env:SMOKE_EXE).VersionInfo.ProductVersion",
        ],
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
        check=True,
    )
    return out.stdout.strip()


def wait_until(condition, timeout, what):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if condition():
            return
        time.sleep(1)
    raise SmokeFailure(f"{what} (waited {timeout} s)")


def kill_tree(pid):
    subprocess.run(
        ["taskkill", "/PID", str(pid), "/T", "/F"], capture_output=True, check=False
    )


def install(installer):
    log(f"installing {installer} silently")
    code = subprocess.run([installer, "/S"], timeout=INSTALL_TIMEOUT, check=False).returncode
    if code != 0:
        raise SmokeFailure(f"the installer exited with code {code}")
    wait_until(lambda: read_uninstall_entry() is not None, 30, "no uninstall entry was written")


def check_installed(version, channel, scratch):
    entry = read_uninstall_entry()
    log(f"uninstall entry: {entry}")
    if entry["DisplayVersion"] != version:
        raise SmokeFailure(
            f"the uninstall entry says version {entry['DisplayVersion']!r}, expected {version}"
        )
    location = entry["InstallLocation"]
    exe = os.path.join(location, entry["MainBinaryName"] or "segcap-app.exe")
    if not os.path.isfile(exe):
        raise SmokeFailure(f"the installed program {exe} does not exist")
    if not os.path.isfile(os.path.join(location, "uninstall.exe")):
        raise SmokeFailure("the uninstaller was not installed")

    resource = product_version(exe)
    log(f"version resource: {resource}")
    if resource != version:
        raise SmokeFailure(f"the version resource says {resource!r}, expected {version}")

    # A GUI program has no console; its output is read from a file.
    out_path = os.path.join(scratch, "version.txt")
    with open(out_path, "wb") as out:
        code = subprocess.run(
            [exe, "--version"], stdout=out, stderr=subprocess.STDOUT, timeout=60, check=False
        ).returncode
    with open(out_path, encoding="utf-8", errors="replace") as f:
        line = f.read().strip()
    log(f"--version: {line!r} (exit code {code})")
    if code != 0:
        raise SmokeFailure(f"--version exited with code {code}")
    if not version_line_matches(line, version, channel):
        raise SmokeFailure(
            f"--version printed {line!r}, expected 'segcap {version} ({channel or '...'}...'"
        )
    return location, exe


def run_briefly(exe, scratch):
    """Starts the app and requires it to still be running after a while."""
    env = dict(os.environ)
    for name in ("APPDATA", "LOCALAPPDATA"):
        env[name] = os.path.join(scratch, name.lower())
        os.makedirs(env[name], exist_ok=True)
    log(f"starting {exe} for {RUN_SECONDS} s")
    app = subprocess.Popen([exe], env=env)
    try:
        time.sleep(RUN_SECONDS)
        code = app.poll()
        if code is not None:
            raise SmokeFailure(f"the app exited on its own with code {code} within {RUN_SECONDS} s")
        log("the app is still running; stopping it")
    finally:
        kill_tree(app.pid)
        try:
            app.wait(timeout=30)
        except subprocess.TimeoutExpired:
            pass
    # Under the real LOCALAPPDATA the folder `segcap` is where the installer
    # puts the program. A fresh install must keep its recordings out of it
    # (its default data folder is `segcap-data`).
    misplaced = os.path.join(env["LOCALAPPDATA"], "segcap")
    if os.path.exists(misplaced):
        raise SmokeFailure(
            f"the app created {misplaced}: a new install must not put data into the program folder's name"
        )


def uninstall(location, exe):
    uninstaller = os.path.join(location, "uninstall.exe")
    log(f"uninstalling silently with {uninstaller}")
    # The uninstaller copies itself to a temporary folder and returns at
    # once, so the result is awaited by looking, not by the exit code.
    subprocess.run([uninstaller, "/S"], timeout=UNINSTALL_TIMEOUT, check=False)
    wait_until(
        lambda: not os.path.exists(exe)
        and not os.path.exists(uninstaller)
        and read_uninstall_entry() is None,
        UNINSTALL_TIMEOUT,
        "the uninstaller left the program, itself or its uninstall entry behind",
    )
    # The folder is removed when it is empty. Give that a moment, then
    # anything still in it is something the uninstaller forgot.
    time.sleep(3)
    if os.path.isdir(location):
        left = []
        for root, _dirs, files in os.walk(location):
            left += [os.path.relpath(os.path.join(root, f), location) for f in files]
        if left:
            raise SmokeFailure(f"the uninstaller left files in {location}: {left[:20]}")
    log("uninstalled; nothing left behind")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--installer", required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--channel", default="")
    args = parser.parse_args(argv)

    if sys.platform != "win32":
        log("the smoke test needs Windows")
        return 2
    installer = os.path.abspath(args.installer)
    if not os.path.isfile(installer):
        log(f"::error title=smoke::{installer} does not exist")
        return 1
    if read_uninstall_entry() is not None:
        log("::error title=smoke::segcap is already installed for this user; the smoke test needs a clean account")
        return 1

    location = exe = None
    try:
        with tempfile.TemporaryDirectory(prefix="segcap-smoke-", ignore_cleanup_errors=True) as scratch:
            install(installer)
            location, exe = check_installed(args.version, args.channel, scratch)
            run_briefly(exe, scratch)
            uninstall(location, exe)
    except (SmokeFailure, subprocess.SubprocessError, OSError) as e:
        text = str(e).replace("%", "%25").replace("\r", " ").replace("\n", " ")
        log(f"::error title=smoke::{text}")
        # Leave the runner as it was found, as far as that is possible.
        entry = read_uninstall_entry()
        if entry and entry.get("InstallLocation"):
            leftover = os.path.join(entry["InstallLocation"], "uninstall.exe")
            if os.path.isfile(leftover):
                subprocess.run([leftover, "/S"], timeout=UNINSTALL_TIMEOUT, check=False)
        return 1
    log(f"smoke test passed for {args.version}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
