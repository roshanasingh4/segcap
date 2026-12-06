#!/usr/bin/env python3
"""The audio half of the Windows audio check (scripts/ci-audio.ps1).

Two commands:

  write-wav OUT [--freq HZ] [--seconds S]
      A 48 kHz stereo 16-bit WAV of a sine at -6 dBFS that loops without a
      click (a whole number of cycles), for the job to play through the
      default render device.

  check RECORD_JSONL --expect tone|silence [--freq HZ] [--ffmpeg PATH]
        [--ffprobe PATH]
      Reads the JSON lines segcap-rec printed, then for every sealed
      segment: ffprobe must find exactly one audio stream and it must be
      AAC; the segment's events must say the audio endpoint was opened.
      The audio of all segments, decoded by ffmpeg to 16 kHz mono and
      joined in order, must then be
        tone:    sounding (above -50 dBFS) in at least nine of every ten
                 quarter seconds, with the strongest frequency within 5 Hz of HZ
                 and most of the energy near it;
        silence: below -60 dBFS everywhere.

  self-test
      Runs the analysis on synthetic signals (no ffmpeg needed).

Only the standard library: the hosted Windows image has Python but not
numpy, and a radix-2 FFT of 16384 points is quick enough in pure Python.
"""

import argparse
import cmath
import json
import math
import os
import struct
import subprocess
import sys
import wave

RATE = 16_000  # analysis rate; the recording is 48 kHz, the tone is far below 8 kHz
WINDOW = RATE // 4  # quarter-second loudness windows
FFT_N = 16_384  # about one second at RATE, 0.98 Hz per bin
SOUNDING_DBFS = -50.0
SILENT_DBFS = -60.0
FREQ_TOLERANCE_HZ = 5.0
PURITY_BAND_HZ = 25.0
MIN_PURITY = 0.6


def dbfs(samples):
    if not samples:
        return float("-inf")
    power = sum(s * s for s in samples) / len(samples)
    if power <= 0:
        return float("-inf")
    return 10 * math.log10(power / (32768.0 * 32768.0))


def level(db):
    """A level for the JSON report: digital silence is null, not -Infinity."""
    return round(db, 1) if math.isfinite(db) else None


def fft(values):
    """Iterative radix-2 FFT of a list whose length is a power of two."""
    n = len(values)
    a = [complex(v) for v in values]
    j = 0
    for i in range(1, n):
        bit = n >> 1
        while j & bit:
            j ^= bit
            bit >>= 1
        j |= bit
        if i < j:
            a[i], a[j] = a[j], a[i]
    size = 2
    while size <= n:
        step = cmath.exp(-2j * math.pi / size)
        half = size // 2
        for start in range(0, n, size):
            w = 1 + 0j
            for k in range(start, start + half):
                t = w * a[k + half]
                a[k + half] = a[k] - t
                a[k] = a[k] + t
                w *= step
        size *= 2
    return a


def spectrum_peak(samples):
    """Strongest frequency of one FFT_N block (Hann window), and the share
    of the block's energy within PURITY_BAND_HZ of it."""
    block = samples[:FFT_N]
    hann = [0.5 - 0.5 * math.cos(2 * math.pi * i / (FFT_N - 1)) for i in range(FFT_N)]
    spec = fft([s * w for s, w in zip(block, hann)])
    power = [abs(c) ** 2 for c in spec[: FFT_N // 2]]
    power[0] = 0.0  # DC
    peak = max(range(len(power)), key=power.__getitem__)
    # Parabolic interpolation between the neighbouring bins.
    offset = 0.0
    if 0 < peak < len(power) - 1:
        l, c, r = (math.log(p + 1e-12) for p in power[peak - 1 : peak + 2])
        denom = l - 2 * c + r
        if denom != 0:
            offset = 0.5 * (l - r) / denom
    hz_per_bin = RATE / FFT_N
    freq = (peak + offset) * hz_per_bin
    band = int(PURITY_BAND_HZ / hz_per_bin)
    total = sum(power) or 1.0
    near = sum(power[max(peak - band, 0) : peak + band + 1])
    return freq, near / total


def analyse(samples, expect, freq):
    """Returns a list of failures (empty: passed) and a report dict."""
    failures = []
    windows = [samples[i : i + WINDOW] for i in range(0, len(samples) - WINDOW + 1, WINDOW)]
    levels = [dbfs(w) for w in windows]
    report = {
        "seconds": round(len(samples) / RATE, 2),
        "level_dbfs": level(dbfs(samples)),
        "windows": len(windows),
    }
    if not windows:
        return ["no decoded audio (less than a quarter second)"], report
    sounding = [i for i, lv in enumerate(levels) if lv > SOUNDING_DBFS]
    report["sounding_windows"] = len(sounding)
    report["loudest_window_dbfs"] = level(max(levels))
    if expect == "silence":
        loud = [i for i, lv in enumerate(levels) if lv > SILENT_DBFS]
        if loud:
            failures.append(
                f"expected silence, but {len(loud)} of {len(windows)} quarter seconds are above "
                f"{SILENT_DBFS} dBFS (loudest {max(levels):.1f} dBFS, first at {loud[0] / 4:.2f} s)"
            )
        return failures, report
    if len(sounding) * 10 < len(windows) * 9:
        failures.append(
            f"the tone should sound throughout, but only {len(sounding)} of {len(windows)} quarter "
            f"seconds are above {SOUNDING_DBFS} dBFS"
        )
    if len(samples) < FFT_N:
        failures.append(f"less than {FFT_N / RATE:.2f} s of audio: no frequency measured")
        return failures, report
    # The loudest one-second block, on a quarter-second grid.
    best = max(
        range(0, len(samples) - FFT_N + 1, WINDOW),
        key=lambda i: dbfs(samples[i : i + FFT_N]),
    )
    peak, purity = spectrum_peak(samples[best : best + FFT_N])
    report["block_start_s"] = round(best / RATE, 2)
    report["peak_hz"] = round(peak, 1)
    report["purity"] = round(purity, 3)
    if abs(peak - freq) > FREQ_TOLERANCE_HZ:
        failures.append(f"the strongest frequency is {peak:.1f} Hz, expected {freq:.1f} Hz (within {FREQ_TOLERANCE_HZ} Hz)")
    if purity < MIN_PURITY:
        failures.append(
            f"only {purity:.0%} of the energy is within {PURITY_BAND_HZ} Hz of the peak "
            f"(at least {MIN_PURITY:.0%} expected for a pure tone)"
        )
    return failures, report


def judge(pcm, expect, freq):
    """The verdict on the audio of all segments: a track that decodes to no
    samples fails, whatever was expected (silence too: an empty track is
    not a silent one)."""
    if not pcm:
        return ["no decoded audio: the segments' audio tracks decode to zero samples"], None
    return analyse(pcm, expect, freq)


def write_wav(path, freq, seconds):
    rate = 48_000
    frames = int(rate * seconds)
    # A whole number of cycles, so that looping makes no click.
    cycles = max(1, round(freq * frames / rate))
    amp = 0.5 * 32767
    with wave.open(path, "wb") as w:
        w.setnchannels(2)
        w.setsampwidth(2)
        w.setframerate(rate)
        data = bytearray()
        for i in range(frames):
            v = int(round(amp * math.sin(2 * math.pi * cycles * i / frames)))
            data += struct.pack("<hh", v, v)
        w.writeframes(bytes(data))
    print(f"wrote {path}: {cycles * rate / frames:.3f} Hz, {seconds} s, 48 kHz stereo, -6 dBFS")


def read_jsonl(path):
    out = []
    with open(path, encoding="utf-8", errors="replace") as f:
        for line in f:
            line = line.strip()
            if line.startswith("{"):
                try:
                    out.append(json.loads(line))
                except json.JSONDecodeError:
                    pass
    return out


def run(cmd):
    return subprocess.run(cmd, capture_output=True, check=False)


def check(args):
    records = read_jsonl(args.record_jsonl)
    summary = next((r for r in reversed(records) if r.get("event") == "summary"), None)
    sealed = sorted((r for r in records if r.get("event") == "segment_sealed"), key=lambda r: r["index"])
    failures = []
    if not summary or not summary.get("ok"):
        failures.append("the recorder did not report a successful session")
    elif not summary.get("summary", {}).get("audio"):
        failures.append("the session has no audio track")
    if not sealed:
        failures.append("no sealed segments")
    pcm = []
    for seg in sealed:
        path = seg["path"]
        name = os.path.basename(path)
        probe = run([args.ffprobe, "-v", "error", "-show_streams", "-of", "json", path])
        if probe.returncode != 0:
            failures.append(f"{name}: ffprobe failed: {probe.stderr.decode(errors='replace').strip()}")
            continue
        streams = json.loads(probe.stdout or b"{}").get("streams", [])
        audio = [s for s in streams if s.get("codec_type") == "audio"]
        codecs = [s.get("codec_name") for s in audio]
        if codecs != ["aac"]:
            failures.append(f"{name}: expected one AAC audio stream, ffprobe found {codecs or 'none'}")
            continue
        a = audio[0]
        decoded = run([args.ffmpeg, "-v", "error", "-i", path, "-map", "0:a:0", "-ac", "1", "-ar", str(RATE), "-f", "s16le", "-"])
        if decoded.returncode != 0:
            failures.append(f"{name}: ffmpeg could not decode the audio: {decoded.stderr.decode(errors='replace').strip()}")
            continue
        n = len(decoded.stdout) // 2
        samples = list(struct.unpack(f"<{n}h", decoded.stdout[: n * 2]))
        pcm.extend(samples)
        endpoint = [e for e in read_jsonl(seg["events_path"]) if e.get("type") == "audio_endpoint"]
        states = [e.get("state") for e in endpoint]
        print(
            f"{name}: {a.get('codec_name')} {a.get('profile', '')} {a.get('sample_rate')} Hz "
            f"{a.get('channels')} ch, {n / RATE:.2f} s, {dbfs(samples):.1f} dBFS"
            + (f", audio_endpoint {states}" if states else "")
        )
        if seg["index"] == 0:
            opened = [e for e in endpoint if e.get("state") == "opened"]
            if not opened:
                failures.append(f"{name}: no audio_endpoint 'opened' event (states: {states or 'none'}): no render endpoint was captured")
            else:
                print(f"endpoint: device {opened[0].get('device')}, format {opened[0].get('format')}")
    if sealed:
        more, report = judge(pcm, args.expect, args.freq)
        failures.extend(more)
        if report:
            print("analysis: " + json.dumps(report))
    for f in failures:
        print(f"FAIL: {f}")
    if failures:
        return 1
    print(f"audio check passed ({args.expect})")
    return 0


def self_test():
    def sine(freq, seconds, level=0.5):
        n = int(RATE * seconds)
        return [int(level * 32767 * math.sin(2 * math.pi * freq * i / RATE)) for i in range(n)]

    failures, report = analyse(sine(997, 3), "tone", 997)
    assert not failures, (failures, report)
    assert abs(report["peak_hz"] - 997) < 1, report
    failures, _ = analyse(sine(440, 3), "tone", 997)
    assert any("strongest frequency" in f for f in failures), failures
    failures, _ = analyse([0] * RATE * 3, "tone", 997)
    assert any("throughout" in f for f in failures), failures
    failures, _ = analyse([0] * RATE * 3, "silence", 997)
    assert not failures, failures
    failures, _ = analyse(sine(997, 3, 0.01), "silence", 997)
    assert failures, "a -40 dBFS tone is not silence"
    # White-ish noise is loud but not a tone.
    seed = 1
    noise = []
    for _ in range(RATE * 3):
        seed = (seed * 1103515245 + 12345) & 0x7FFFFFFF
        noise.append((seed % 20000) - 10000)
    failures, _ = analyse(noise, "tone", 997)
    assert failures, "noise passed as a tone"
    # A quarter second of silence at the start (the recorder mutes until
    # it has judged the window in front) still passes; half the time silent
    # does not.
    failures, _ = analyse([0] * (RATE // 4) + sine(997, 3), "tone", 997)
    assert not failures, failures
    failures, _ = analyse([0] * (RATE * 3) + sine(997, 3), "tone", 997)
    assert any("throughout" in f for f in failures), failures
    # An audio track with no samples fails both checks.
    for expect in ("tone", "silence"):
        failures, _ = judge([], expect, 997)
        assert any("no decoded audio" in f for f in failures), (expect, failures)
    failures, _ = judge(sine(997, 3), "tone", 997)
    assert not failures, failures
    print("self-test passed")
    return 0


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    w = sub.add_parser("write-wav")
    w.add_argument("out")
    w.add_argument("--freq", type=float, default=997.0)
    w.add_argument("--seconds", type=float, default=5.0)
    c = sub.add_parser("check")
    c.add_argument("record_jsonl")
    c.add_argument("--expect", choices=["tone", "silence"], required=True)
    c.add_argument("--freq", type=float, default=997.0)
    c.add_argument("--ffmpeg", default="ffmpeg")
    c.add_argument("--ffprobe", default="ffprobe")
    sub.add_parser("self-test")
    args = p.parse_args()
    if args.cmd == "write-wav":
        write_wav(args.out, args.freq, args.seconds)
        return 0
    if args.cmd == "check":
        return check(args)
    return self_test()


if __name__ == "__main__":
    sys.exit(main())
