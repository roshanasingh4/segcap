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

"== record 20 s"
& $rec record --data-dir $data --seconds 20 --fps $Fps --encoder $Encoder --capture auto 2> "$Out\logs\record.log" | Tee-Object "$Out\logs\record.jsonl"
$code = $LASTEXITCODE
$ev = Read-Events "$Out\logs\record.jsonl"
$summary = $ev | Where-Object event -eq "summary" | Select-Object -Last 1
$sealed = @($ev | Where-Object event -eq "segment_sealed")
if ($code -ne 0 -or -not $summary -or -not $summary.ok) { Get-Content "$Out\logs\record.log" -Tail 80; throw "record failed (exit $code)" }
if ($sealed.Count -lt 4) { throw "expected at least 4 sealed segments in 20 s, got $($sealed.Count)" }
Assert-Segments "clean"

"== crash: kill the recorder mid-segment"
$crashArgs = @("record", "--data-dir", $data, "--seconds", "120", "--fps", "$Fps", "--encoder", $Encoder) | ForEach-Object { Format-Argument $_ }
$p = Start-Process -FilePath $rec -ArgumentList $crashArgs -PassThru -NoNewWindow -RedirectStandardOutput "$Out\logs\crash.jsonl" -RedirectStandardError "$Out\logs\crash.log"
Start-Sleep -Seconds 14
if ($p.HasExited) { Get-Content "$Out\logs\crash.log" -Tail 80; throw "recorder exited before it could be killed" }
Stop-Process -Id $p.Id -Force
$p.WaitForExit()
$before = @(Read-Events "$Out\logs\crash.jsonl" | Where-Object event -eq "segment_sealed").Count
"killed after $before sealed segments"
if ($before -lt 1) { throw "no segment sealed before the kill" }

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
