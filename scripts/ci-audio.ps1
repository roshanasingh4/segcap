# System audio, end to end, on a Windows machine with an audio output
# device: segcap-rec records the screen and WASAPI loopback of the
# default render endpoint while this script plays a known tone through
# that endpoint, then scripts/ci/audio_tone.py checks the segments with
# ffprobe and ffmpeg (an AAC track in every segment, the tone's frequency
# in the decoded audio). A recording made before the tone starts must be
# silent, so a check that passes on anything cannot pass here.
#
# Used by CI (the audio-windows job installs a virtual audio device
# first: hosted runners have none) and runnable locally on any PC whose
# default output device is not playing anything else:
#   pwsh scripts/ci-audio.ps1
#
# The recorder records loopback only; it has no microphone input, so
# there is no capture endpoint to check.
param(
    [string]$Out = "$env:TEMP\segcap-audio",
    # Part of the default render endpoint's name that must be present (the
    # job's virtual device), or empty to accept any device.
    [string]$ExpectDevice = "",
    [double]$Freq = 997,
    [string]$Ffmpeg = "ffmpeg",
    [string]$Ffprobe = "ffprobe",
    [string]$Python = "python"
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$rec = Join-Path $root "target\release\segcap-rec.exe"
$tone = Join-Path $root "scripts\ci\audio_tone.py"
if (-not (Test-Path -LiteralPath $rec)) { throw "missing $rec (run cargo build --release -p segcap-capture first)" }
$env:RUST_LOG = "info"
Remove-Item -Recurse -Force $Out -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$Out\logs" | Out-Null

function Format-Argument([string]$a) {
    if ($a -notmatch '[\s"]' -and $a -ne "") { return $a }
    $a = $a -replace '(\\*)"', '$1$1\"'
    $a = $a -replace '(\\+)$', '$1$1'
    return '"' + $a + '"'
}

# A window of our own in front while recording: the recorder mutes the
# audio (and blacks the video) while it cannot name the window in front
# (docs/privacy.md), and a hosted runner has no foreground window.
$shell = (Get-Process -Id $PID).Path
$windowLog = "$Out\logs\window.jsonl"
$windowStop = "$Out\logs\window.stop"
$script:window = $null
$script:player = $null
function Start-Window {
    Remove-Item -LiteralPath $windowStop, $windowLog -ErrorAction SilentlyContinue
    $windowArgs = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", (Join-Path $PSScriptRoot "ci-redaction-window.ps1"), "-Log", $windowLog, "-HoldSeconds", "300", "-StopFile", $windowStop) | ForEach-Object { Format-Argument $_ }
    $script:window = Start-Process -FilePath $shell -ArgumentList $windowArgs -PassThru -NoNewWindow
    $null = $script:window.Handle
    $deadline = (Get-Date).AddSeconds(60)
    while ($true) {
        $notes = @(Get-Content -LiteralPath $windowLog -ErrorAction SilentlyContinue | Where-Object { $_.Trim().StartsWith("{") } | ForEach-Object { try { $_ | ConvertFrom-Json } catch { } })
        if ($notes | Where-Object phase -eq "clear") { return }
        if ($script:window.HasExited) {
            $script:window.WaitForExit()
            $code = $script:window.ExitCode
            $script:window = $null
            if ($code -eq 3) {
                if ($env:GITHUB_ACTIONS -eq "true") { Write-Host "::error title=ENVIRONMENT::the helper window could not take the foreground" }
                throw "ENVIRONMENT: the helper window could not take the foreground"
            }
            throw "the helper window script failed (exit $code)"
        }
        if ((Get-Date) -gt $deadline) { throw "the helper window did not come up within 60 s" }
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

# The peak meter of the default render endpoint (the one the recorder
# records in loopback), through IAudioMeterInformation: what the audio
# engine is actually sending to the device right now, 0.0 to 1.0.
$meterSource = @'
using System;
using System.Runtime.InteropServices;

namespace SegcapCi
{
    [ComImport, Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IMMDeviceEnumerator
    {
        [PreserveSig] int EnumAudioEndpoints(int dataFlow, int stateMask, out IntPtr devices);
        [PreserveSig] int GetDefaultAudioEndpoint(int dataFlow, int role, out IMMDevice endpoint);
    }

    [ComImport, Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IMMDevice
    {
        [PreserveSig] int Activate(ref Guid iid, int clsCtx, IntPtr activationParams, [MarshalAs(UnmanagedType.IUnknown)] out object iface);
    }

    [ComImport, Guid("C02216F6-8C67-4B5B-9D00-D008E73E0064"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IAudioMeterInformation
    {
        [PreserveSig] int GetPeakValue(out float peak);
    }

    public static class RenderMeter
    {
        const int eRender = 0;
        const int eConsole = 0;
        const int CLSCTX_ALL = 23;
        static IAudioMeterInformation meter;

        public static float Peak()
        {
            if (meter == null)
            {
                Type type = Type.GetTypeFromCLSID(new Guid("BCDE0395-E52F-467C-8E3D-C4579291692E"));
                IMMDeviceEnumerator devices = (IMMDeviceEnumerator)Activator.CreateInstance(type);
                IMMDevice device;
                Marshal.ThrowExceptionForHR(devices.GetDefaultAudioEndpoint(eRender, eConsole, out device));
                Guid iid = typeof(IAudioMeterInformation).GUID;
                object activated;
                Marshal.ThrowExceptionForHR(device.Activate(ref iid, CLSCTX_ALL, IntPtr.Zero, out activated));
                meter = (IAudioMeterInformation)activated;
            }
            float peak;
            Marshal.ThrowExceptionForHR(meter.GetPeakValue(out peak));
            return peak;
        }
    }
}
'@
function Get-RenderPeak {
    try {
        if (-not ("SegcapCi.RenderMeter" -as [type])) { Add-Type -TypeDefinition $meterSource -Language CSharp }
        return [SegcapCi.RenderMeter]::Peak()
    } catch {
        throw "could not read the peak meter of the default render endpoint: $_"
    }
}

# The tone is at half of full scale; silence reads 0.
$toneMinPeak = 0.01

# Plays the WAV in a loop through the default render device (winmm,
# like any desktop program) until stopped. Returns once the tone is
# actually reaching the device, so that the whole recording that follows
# hears it: a cold PowerShell can take seconds to load the player, and
# the audio engine starts mixing a moment after PlayLooping() returns.
function Start-Tone([string]$wav) {
    $marker = "$Out\logs\tone.playing"
    Remove-Item -LiteralPath $marker -ErrorAction SilentlyContinue
    $cmd = "`$p = New-Object System.Media.SoundPlayer '$wav'; `$p.Load(); `$p.PlayLooping(); Set-Content -LiteralPath '$marker' -Value playing; Start-Sleep -Seconds 600"
    $script:player = Start-Process -FilePath "powershell.exe" -ArgumentList @("-NoProfile", "-Command", (Format-Argument $cmd)) -PassThru -WindowStyle Hidden
    $null = $script:player.Handle
    $deadline = (Get-Date).AddSeconds(60)
    while (-not (Test-Path -LiteralPath $marker)) {
        if ($script:player.HasExited) { throw "the tone player exited before it started playing (exit $($script:player.ExitCode))" }
        if ((Get-Date) -gt $deadline) { throw "the tone player did not start playing within 60 s" }
        Start-Sleep -Milliseconds 100
    }
    $started = Get-Date
    $deadline = $started.AddSeconds(20)
    while ($true) {
        $peak = Get-RenderPeak
        if ($peak -ge $toneMinPeak) { break }
        if ($script:player.HasExited) { throw "the tone player exited while waiting for the tone (exit $($script:player.ExitCode))" }
        if ((Get-Date) -gt $deadline) { throw "the default render endpoint stayed silent for 20 s after the tone player started (peak $peak, expected at least $toneMinPeak): the tone does not reach the device the recorder records" }
        Start-Sleep -Milliseconds 50
    }
    "tone playing: render endpoint peak $([math]::Round($peak, 3)), $([int](((Get-Date) - $started).TotalMilliseconds)) ms after the player started"
    # Settle, then make sure it still plays.
    Start-Sleep -Milliseconds 500
    if ($script:player.HasExited) { throw "the tone player exited (exit $($script:player.ExitCode))" }
    $peak = Get-RenderPeak
    if ($peak -lt $toneMinPeak) { throw "the tone stopped reaching the render endpoint (peak $peak)" }
}
function Stop-Tone {
    $p = $script:player
    $script:player = $null
    if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue; $p.WaitForExit() }
}

function Invoke-Record([string]$name, [int]$seconds) {
    $data = "$Out\$name"
    & $rec record --data-dir $data --seconds $seconds --fps 15 --encoder sw --capture auto --no-input 2> "$Out\logs\$name.log" | Tee-Object "$Out\logs\$name.jsonl" | Out-Null
    $code = $LASTEXITCODE
    if ($code -ne 0) { Get-Content "$Out\logs\$name.log" -Tail 60; throw "$name recording failed (exit $code)" }
    "$name recording: $(@(Get-Content "$Out\logs\$name.jsonl" | Where-Object { $_ -match '"segment_sealed"' }).Count) segments"
}

function Read-Json([string]$path) {
    if (-not $path -or -not (Test-Path -LiteralPath $path)) { return }
    @(Get-Content -LiteralPath $path -ErrorAction SilentlyContinue | Where-Object { $_.Trim().StartsWith("{") } | ForEach-Object { try { $_ | ConvertFrom-Json } catch { } })
}

# What helps to tell why a recording did not hold what was expected: the
# recorder's summary, every redaction (the recorder mutes the audio while
# it redacts) and audio endpoint event in its segments, the helper
# window's log and the end of the recorder's log.
function Show-Diagnosis([string]$name) {
    "== diagnosis: $name"
    $lines = Read-Json "$Out\logs\$name.jsonl"
    $summary = @($lines | Where-Object event -eq "summary") | Select-Object -Last 1
    if ($summary) { "summary: $($summary | ConvertTo-Json -Depth 8 -Compress)" }
    $shown = 0
    foreach ($seg in @($lines | Where-Object event -eq "segment_sealed")) {
        foreach ($ev in @(Read-Json "$($seg.events_path)" | Where-Object { "$($_.type)" -like "redaction_*" -or "$($_.type)" -eq "audio_endpoint" })) {
            "segment $($seg.index): $($ev | ConvertTo-Json -Depth 4 -Compress)"
            $shown++
        }
    }
    if ($shown -eq 0) { "no redaction or audio endpoint events in the segments" }
    "-- helper window log (last 20 lines)"
    Get-Content -LiteralPath $windowLog -Tail 20 -ErrorAction SilentlyContinue
    "-- recorder log (last 80 lines)"
    Get-Content -LiteralPath "$Out\logs\$name.log" -Tail 80 -ErrorAction SilentlyContinue
}

function Invoke-Check([string]$name, [string]$expect) {
    "== check: $name ($expect)"
    & $Python -I $tone check "$Out\logs\$name.jsonl" --expect $expect --freq $Freq --ffmpeg $Ffmpeg --ffprobe $Ffprobe
    if ($LASTEXITCODE -ne 0) {
        Show-Diagnosis $name
        throw "the $name recording failed the audio check"
    }
}

try {
    "== analysis self-test"
    & $Python -I $tone self-test
    if ($LASTEXITCODE -ne 0) { throw "audio_tone.py self-test failed" }

    "== probe: a render endpoint and the AAC encoder"
    & $rec probe 2> "$Out\logs\probe.log" | Tee-Object "$Out\logs\probe.json" | Out-Null
    if ($LASTEXITCODE -ne 0) { Get-Content "$Out\logs\probe.log" -Tail 40; throw "segcap-rec probe failed (exit $LASTEXITCODE)" }
    $probe = Get-Content "$Out\logs\probe.json" -Raw | ConvertFrom-Json
    $endpoint = $probe.audio_render_endpoint
    if (-not $endpoint) { throw "no default audio render endpoint: there is nothing to record (is a virtual audio device installed and the Windows Audio service running?)" }
    "render endpoint: '$($endpoint.name)', mix $($endpoint.mix_rate) Hz $($endpoint.mix_channels) ch $($endpoint.mix_format)"
    if ($ExpectDevice -and "$($endpoint.name)" -notlike "*$ExpectDevice*") { throw "the default render endpoint is '$($endpoint.name)', expected one named like '$ExpectDevice'" }
    if (-not $probe.aac_encoder.available) { throw "the Media Foundation AAC encoder is not available: no audio track can be recorded" }

    "== a window of our own in front"
    Start-Window

    "== silent control: record 6 s with nothing playing"
    Invoke-Record "silent" 6

    "== tone: play $Freq Hz and record 12 s"
    $wav = "$Out\tone.wav"
    & $Python -I $tone write-wav $wav --freq $Freq --seconds 5
    if ($LASTEXITCODE -ne 0) { throw "could not write the tone" }
    Start-Tone $wav
    Invoke-Record "tone" 12
    Stop-Tone
    Stop-Window

    Invoke-Check "silent" "silence"
    Invoke-Check "tone" "tone"
    "all audio checks passed"
} finally {
    Stop-Tone
    Stop-Window
}
