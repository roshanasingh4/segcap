# End-to-end check of the native capture pipeline on a Windows machine.
# Used by CI (software encoder, no GPU) and runnable locally:
#   pwsh scripts/ci-capture.ps1 -Encoder auto -Fps 60
param(
    [string]$Encoder = "sw",
    [int]$Fps = 30,
    [string]$Out = "$env:TEMP\segcap-ci"
)
$ErrorActionPreference = "Stop"
# Absolute paths: Start-Process resolves a relative -FilePath against its
# own working directory, and the repository may live under a path with spaces.
$root = Split-Path -Parent $PSScriptRoot
$rec = Join-Path $root "target\release\segcap-rec.exe"
$sim = Join-Path $root "target\release\segcap-sim.exe"
foreach ($exe in @($rec, $sim)) {
    if (-not (Test-Path -LiteralPath $exe)) { throw "missing $exe (run cargo build --release first)" }
}
$env:RUST_LOG = "debug"
Remove-Item -Recurse -Force $Out -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$Out\logs" | Out-Null
$data = "$Out\data"

# Start-Process joins -ArgumentList with spaces and does no quoting of its
# own, so every argument is quoted here (a trailing backslash is doubled so
# that it does not escape the closing quote).
function Format-Argument([string]$a) {
    if ($a -notmatch '[\s"]' -and $a -ne "") { return $a }
    $a = $a -replace '(\\*)"', '$1$1\"'
    $a = $a -replace '(\\+)$', '$1$1'
    return '"' + $a + '"'
}

function Read-Events($path) {
    Get-Content $path | Where-Object { $_.Trim().StartsWith("{") } | ForEach-Object { $_ | ConvertFrom-Json }
}

# Something this script could not check on this machine. Said where it is
# seen: as a warning on the workflow run and in the step summary, not only
# in the log.
function Write-NotChecked([string]$what) {
    if ($env:GITHUB_ACTIONS -eq "true") { "::warning title=NOT CHECKED::$what" }
    if ($env:GITHUB_STEP_SUMMARY) { Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY -Value "- NOT CHECKED (capture): $what" }
    "NOT CHECKED: $what"
}

# A failure of the machine, not of the recorder: the helper window could
# not be the foreground window, so there was nothing this script could
# have recorded. Said in the same words every time and as an error on the
# workflow run, so that it is not mistaken for a broken capture.
function Stop-ForEnvironment([string]$detail) {
    $what = "the helper window could not take the foreground"
    if ($env:GITHUB_ACTIONS -eq "true") { Write-Host "::error title=ENVIRONMENT::$what ($detail)" }
    if ($env:GITHUB_STEP_SUMMARY) { Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY -Value "- ENVIRONMENT (capture): $what ($detail)" }
    Write-Host "ENVIRONMENT: $what"
    Write-Host "  $detail"
    throw "ENVIRONMENT: $what ($detail)"
}

# A window of our own in front for as long as this script records. Without
# one a hosted runner has no foreground window the recorder can name, and
# it then records black frames and no input at all (docs/privacy.md):
# every check below would pass on a recording of nothing.
$shell = (Get-Process -Id $PID).Path
$windowLog = "$Out\logs\window.jsonl"
$windowStop = "$Out\logs\window.stop"
$script:window = $null
function Start-Window {
    $windowArgs = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", (Join-Path $PSScriptRoot "ci-redaction-window.ps1"), "-Log", $windowLog, "-HoldSeconds", "600", "-StopFile", $windowStop) | ForEach-Object { Format-Argument $_ }
    $script:window = Start-Process -FilePath $shell -ArgumentList $windowArgs -PassThru -NoNewWindow -RedirectStandardOutput "$Out\logs\window.out" -RedirectStandardError "$Out\logs\window.err"
    # A process started this way only reports its exit code if its handle
    # was taken while it ran.
    $null = $script:window.Handle
    # The helper says "clear" once it is the foreground window. It gives up
    # by itself after a few tries (exit code 3), well inside this limit.
    $deadline = (Get-Date).AddSeconds(60)
    while (-not (Read-Window | Where-Object phase -eq "clear")) {
        if ($script:window.HasExited) {
            $script:window.WaitForExit()
            $helperExit = $script:window.ExitCode
            $script:window = $null
            if ($helperExit -eq 3) { Stop-ForEnvironment "it tried five times and gave up before anything was recorded" }
            Get-Content "$Out\logs\window.err" -Tail 20 -ErrorAction SilentlyContinue
            throw "the helper window script failed (exit $helperExit)"
        }
        if ((Get-Date) -gt $deadline) {
            Get-Content "$Out\logs\window.err" -Tail 20 -ErrorAction SilentlyContinue
            throw "the helper window did not come up within 60 s"
        }
        Start-Sleep -Milliseconds 200
    }
}
function Stop-Window {
    $w = $script:window
    $script:window = $null
    if (-not $w) { return }
    New-Item -ItemType File -Force $windowStop | Out-Null
    if (-not $w.WaitForExit(10000)) { Stop-Process -Id $w.Id -Force -ErrorAction SilentlyContinue }
}
# The helper's notes so far. It may be in the middle of writing one: a line
# that is not whole yet is left for the next look.
function Read-Window {
    @(Get-Content -LiteralPath $windowLog -ErrorAction SilentlyContinue | Where-Object { $_.Trim().StartsWith("{") } | ForEach-Object {
        try { $_ | ConvertFrom-Json } catch { }
    })
}
# Whether a recorder that is still running has said that it started. Its
# output is matched as text, because its last line may not be whole yet.
function Test-Started($path) {
    $null -ne (Get-Content -LiteralPath $path -ErrorAction SilentlyContinue | Where-Object { $_ -match '"event"\s*:\s*"started"' } | Select-Object -First 1)
}
# Whether the helper was the foreground window every time it looked,
# from its note number $from on.
function Test-WindowInFront([int]$from = 0) {
    $notes = @(Read-Window | Where-Object { $_.phase -ne "done" })
    if ($notes.Count -le $from) { return $false }
    @($notes | Select-Object -Skip $from | Where-Object { -not $_.foreground }).Count -eq 0
}
# The recorder that is killed on purpose further down, while it runs.
$script:crashRecorder = $null

function Assert-Segments($label) {
    $files = Get-ChildItem -Recurse $data -Filter "seg_*.mp4"
    if ($files.Count -eq 0) { throw "${label}: no segment files" }
    foreach ($f in $files) {
        $p = & $sim probe $f.FullName | ConvertFrom-Json
        if ($LASTEXITCODE -ne 0) { throw "${label}: probe failed for $($f.Name)" }
        if ($p.complete_len -ne $f.Length) { throw "${label}: $($f.Name) has a torn tail ($($p.complete_len) of $($f.Length) bytes)" }
        if ($p.video_samples -le 0) { throw "${label}: $($f.Name) has no video" }
        if (Get-Command ffprobe -ErrorAction SilentlyContinue) {
            $raw = & ffprobe -v error -select_streams v:0 -count_frames -show_entries stream=nb_read_frames -of csv=p=0 $f.FullName
            $ffcode = $LASTEXITCODE
            # ffprobe may print several lines (or a trailing comma); the count is the first non-empty one.
            $line = @($raw | ForEach-Object { "$_".Trim().TrimEnd(",") } | Where-Object { $_ -ne "" }) | Select-Object -First 1
            $n = 0
            if ($ffcode -ne 0 -or -not [int]::TryParse($line, [ref]$n) -or $n -ne $p.video_samples) {
                throw "${label}: ffprobe (exit $ffcode) decoded '$line' frames, probe says $($p.video_samples) in $($f.Name)"
            }
        }
        "{0}: {1} ok, {2} frames, {3:n1} s, {4} bytes" -f $label, $f.Name, $p.video_samples, ($p.duration_hns / 1e7), $f.Length
    }
}

try {
    "== probe"
    & $rec probe 2> "$Out\logs\probe.log" | Tee-Object "$Out\logs\probe.json"
    $probeCode = $LASTEXITCODE
    # Informational only: a machine without a usable capture path still runs the
    # record step, which is the one that decides the job.
    "probe exit code: $probeCode"
    if ($probeCode -ne 0) {
        "WARNING: segcap-rec probe failed (exit $probeCode); continuing. Last log lines:"
        Get-Content "$Out\logs\probe.log" -Tail 20 -ErrorAction SilentlyContinue
    }

    "== a window of our own in front"
    Start-Window
    "helper window in front: $(Test-WindowInFront)"

    "== record 20 s"
    & $rec record --data-dir $data --seconds 20 --fps $Fps --encoder $Encoder --capture auto 2> "$Out\logs\record.log" | Tee-Object "$Out\logs\record.jsonl"
    $code = $LASTEXITCODE
    $ev = Read-Events "$Out\logs\record.jsonl"
    $summary = $ev | Where-Object event -eq "summary" | Select-Object -Last 1
    $sealed = @($ev | Where-Object event -eq "segment_sealed")
    if ($code -ne 0 -or -not $summary -or -not $summary.ok) { Get-Content "$Out\logs\record.log" -Tail 80; throw "record failed (exit $code)" }
    if ($sealed.Count -lt 4) { throw "expected at least 4 sealed segments in 20 s, got $($sealed.Count)" }
    Assert-Segments "clean"

    "== clean capture: the screen, not black frames"
    # The recorder blacks every frame while it cannot name the window in
    # front. A few such frames at the start are normal (nothing is shown
    # before the first look at the foreground). More than a small share means
    # this run recorded nothing, and nothing below would be checking capture.
    $stats = $summary.summary.stats
    $windowInFront = Test-WindowInFront
    "frames: $($stats.frames_encoded) encoded, $($stats.frames_redacted) redacted in $($stats.redaction_spans) redactions; helper window in front throughout: $windowInFront"
    if ($stats.frames_encoded -le 0) { throw "the clean capture encoded no frames" }
    if ($stats.frames_redacted * 10 -gt $stats.frames_encoded) {
        $reasons = @($sealed | ForEach-Object { Read-Events ($_.events_path) | Where-Object type -eq "redaction_started" } | ForEach-Object reason | Sort-Object -Unique) -join ", "
        # Black because something else was in front: the machine, not the recorder.
        if (-not $windowInFront) { Stop-ForEnvironment "$($stats.frames_redacted) of $($stats.frames_encoded) frames of the clean capture are black (redactions: $reasons), and the helper window lost the foreground while they were recorded" }
        throw "$($stats.frames_redacted) of $($stats.frames_encoded) frames of the clean capture are black (redactions: $reasons; helper window in front: $windowInFront). The capture checks would be checking black frames."
    }
    if (-not $windowInFront) {
        Write-NotChecked "the pixels of the clean capture: the helper window was not in front the whole time, so what the frames should show is not known"
    } elseif (Get-Command ffmpeg -ErrorAction SilentlyContinue) {
        # Every frame of one segment from the middle as an 8x8 grey thumbnail.
        # The helper window is white and covers most of the runner's screen:
        # a frame that shows it has a bright pixel, a black frame has none.
        $mid = $sealed | Sort-Object index | Select-Object -Skip 1 -First 1
        $raw = "$Out\logs\clean-frames.raw"
        & ffmpeg -v error -y -i $mid.path -vf "scale=8:8:flags=area,format=gray" -f rawvideo -pix_fmt gray $raw
        if ($LASTEXITCODE -ne 0) { throw "ffmpeg could not decode $($mid.path)" }
        $bytes = [System.IO.File]::ReadAllBytes($raw)
        Remove-Item -LiteralPath $raw
        $total = 0; $bright = 0
        for ($o = 0; $o + 64 -le $bytes.Length; $o += 64) {
            $max = 0
            for ($k = $o; $k -lt $o + 64; $k++) { if ($bytes[$k] -gt $max) { $max = $bytes[$k] } }
            $total++
            if ($max -ge 160) { $bright++ }
        }
        "pixels: $bright of $total frames of segment $($mid.index) show the white helper window"
        if ($total -eq 0) { throw "ffmpeg decoded no frames from $($mid.path)" }
        if ($bright * 10 -lt $total * 9) { throw "only $bright of $total frames of segment $($mid.index) show the helper window that was in front" }
    } else {
        Write-NotChecked "the pixels of the clean capture: ffmpeg is not installed (the recorder's own count of black frames was checked)"
    }

    "== clean stop: reason, geometry, audio track"
    # A requested stop is reported as such (and is not restartable).
    if ($summary.stop_reason -ne "requested") { throw "clean stop reported stop_reason '$($summary.stop_reason)', expected 'requested'" }
    if ($summary.restartable) { throw "a requested stop must not be restartable" }
    "stop reason: $($summary.stop_reason)"

    # The first segment's events start with the display geometry. The runner has
    # one 1024x768 monitor at the desktop origin; a machine with another layout
    # (local runs) only has to report a sane rectangle.
    $first = $sealed | Where-Object index -eq 0 | Select-Object -First 1
    if (-not $first) { throw "segment 0 was not sealed" }
    $firstEvents = Read-Events ($first.events_path)
    $geo = $firstEvents | Where-Object type -eq "display_geometry" | Select-Object -First 1
    if (-not $geo) { throw "segment 0 has no display_geometry event" }
    $mr = $geo.monitor_rect
    "geometry: monitor $($geo.monitor_id) at $($mr.left),$($mr.top) $($mr.width)x$($mr.height), video $($geo.output_width)x$($geo.output_height), capture $($geo.capture_method), cursor_in_video $($geo.cursor_in_video)"
    if ($mr.width -le 0 -or $mr.height -le 0) { throw "display_geometry has an empty monitor rectangle" }
    if (-not $geo.monitor_id) { throw "display_geometry has no monitor id" }
    if (@($geo.topology).Count -lt 1) { throw "display_geometry lists no monitors" }
    if ($env:GITHUB_ACTIONS -eq "true") {
        if ($mr.left -ne 0 -or $mr.top -ne 0 -or $mr.width -ne 1024 -or $mr.height -ne 768) {
            throw "expected the runner's monitor at 0,0 1024x768, got $($mr.left),$($mr.top) $($mr.width)x$($mr.height)"
        }
    }
    if (-not $summary.geometry -or $summary.geometry.monitor_id -ne $geo.monitor_id) { throw "the summary geometry does not match the display_geometry event" }

    # The audio track exists whenever the AAC encoder does, with or without an
    # output device (the runner has none: the track is silence).
    $probe = $null
    try { $probe = Get-Content "$Out\logs\probe.json" -Raw | ConvertFrom-Json } catch { "probe output is not JSON; skipping the audio track check" }
    if ($probe -and $probe.aac_encoder.available) {
        if (-not $summary.summary.audio) { throw "the AAC encoder is available but the session has no audio track" }
        $seg0 = & $sim probe ($first.path) | ConvertFrom-Json
        if ($seg0.audio_samples -le 0) { throw "segment 0 has no audio samples although the session has an audio track" }
        $endpoint = $firstEvents | Where-Object type -eq "audio_endpoint" | Select-Object -First 1
        if (-not $endpoint) { throw "segment 0 has no audio_endpoint event" }
        "audio: track present ($($seg0.audio_samples) samples in segment 0), endpoint state '$($endpoint.state)'"
    } else {
        "audio: no AAC encoder on this machine; no audio track expected"
    }

    "== crash: kill the recorder mid-segment"
    $crashArgs = @("record", "--data-dir", $data, "--seconds", "120", "--fps", "$Fps", "--encoder", $Encoder) | ForEach-Object { Format-Argument $_ }
    $p = Start-Process -FilePath $rec -ArgumentList $crashArgs -PassThru -NoNewWindow -RedirectStandardOutput "$Out\logs\crash.jsonl" -RedirectStandardError "$Out\logs\crash.log"
    $script:crashRecorder = $p
    # While it records, synthesise key presses (F15: no application reacts to
    # it). Input created by software must be flagged as injected in the event
    # stream. One press can fall into the moment in which the recorder has not
    # yet judged the window in front, where it is counted and not recorded, so
    # several are sent, 300 ms apart, once the recorder says it has started.
    $deadline = (Get-Date).AddSeconds(60)
    while (-not (Test-Started "$Out\logs\crash.jsonl")) {
        if ($p.HasExited -or (Get-Date) -gt $deadline) { Get-Content "$Out\logs\crash.log" -Tail 80; throw "the recorder did not start" }
        Start-Sleep -Milliseconds 200
    }
    Start-Sleep -Seconds 3
    $notesBefore = @(Read-Window | Where-Object { $_.phase -ne "done" }).Count
    $pressesSent = 5
    Add-Type -Namespace SegcapCi -Name Input -MemberDefinition '[DllImport("user32.dll")] public static extern void keybd_event(byte bVk, byte bScan, uint dwFlags, System.UIntPtr dwExtraInfo);'
    foreach ($i in 1..$pressesSent) {
        [SegcapCi.Input]::keybd_event(0x7E, 0, 0, [UIntPtr]::Zero)
        Start-Sleep -Milliseconds 50
        [SegcapCi.Input]::keybd_event(0x7E, 0, 2, [UIntPtr]::Zero)
        Start-Sleep -Milliseconds 250
    }
    Start-Sleep -Seconds 8
    # In front from a second before the first key was sent until now.
    $crashWindowInFront = Test-WindowInFront ([Math]::Max($notesBefore - 1, 0))
    if ($p.HasExited) { Get-Content "$Out\logs\crash.log" -Tail 80; throw "recorder exited before it could be killed" }
    Stop-Process -Id $p.Id -Force
    $p.WaitForExit()
    $script:crashRecorder = $null
    $crashSealed = @(Read-Events "$Out\logs\crash.jsonl" | Where-Object event -eq "segment_sealed")
    $before = $crashSealed.Count
    "killed after $before sealed segments"
    if ($before -lt 1) { throw "no segment sealed before the kill" }
    $crashEvents = @($crashSealed | ForEach-Object { Read-Events ($_.events_path) })
    $keys = @($crashEvents | Where-Object { $_.type -eq "key" -and $_.vk -eq 126 })
    $pressesRecorded = @($keys | Where-Object down).Count
    $keysRedacted = ($crashEvents | Where-Object type -eq "input_redacted" | Measure-Object -Property keys -Sum).Sum
    if (-not $keysRedacted) { $keysRedacted = 0 }
    $why = @($crashEvents | Where-Object type -eq "redaction_started" | ForEach-Object reason | Sort-Object -Unique) -join ", "
    "injected input: $pressesSent presses sent, $pressesRecorded recorded, $keysRedacted key presses counted as redacted (redactions: $why); helper window in front: $crashWindowInFront"
    # Every one that was recorded carries the flag.
    $unflagged = @($keys | Where-Object { -not $_.injected })
    if ($unflagged.Count -gt 0) { throw "a synthetic key press was recorded without injected=true" }
    if ($pressesRecorded -eq 0) {
        # With the helper window in front the keys had somewhere to go, and
        # the recorder has to have at least one of them.
        if (-not $crashWindowInFront) { Stop-ForEnvironment "none of $pressesSent synthetic key presses was recorded, and the helper window lost the foreground while they were sent" }
        throw "none of $pressesSent synthetic key presses is in the recording ($keysRedacted counted as redacted; redactions: $why)"
    }
    "injected input: $($keys.Count) synthetic key events recorded, all flagged injected"

    "== restart: recovery, then record 6 s more"
    & $rec record --data-dir $data --seconds 6 --fps $Fps --encoder $Encoder 2> "$Out\logs\recover.log" | Tee-Object "$Out\logs\recover.jsonl"
    if ($LASTEXITCODE -ne 0) { Get-Content "$Out\logs\recover.log" -Tail 80; throw "restart after crash failed" }
    $rv = Read-Events "$Out\logs\recover.jsonl" | Where-Object event -eq "recovery" | Select-Object -First 1
    if (-not $rv -or @($rv.sessions_interrupted).Count -ne 1) { throw "recovery did not report exactly one interrupted session" }
    "recovery: salvaged $(@($rv.segments_salvaged).Count), lost $(@($rv.segments_lost).Count)"
    Assert-Segments "after recovery"

    "== second recovery pass must find nothing"
    $again = & $sim recover --data-dir $data | ConvertFrom-Json
    if (@($again.sessions_interrupted).Count -ne 0) { throw "recovery is not idempotent" }
    "all capture checks passed"
} finally {
    # Neither the helper window nor a recorder may outlive this script,
    # however it ends: the next step shows a window of its own.
    Stop-Window
    $left = $script:crashRecorder
    if ($left -and -not $left.HasExited) { Stop-Process -Id $left.Id -Force -ErrorAction SilentlyContinue }
}
