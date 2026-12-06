# End-to-end check of capture-time redaction (docs/privacy.md) on a Windows
# machine with a desktop. Records while scripts/ci-redaction-window.ps1
# shows a window that types into a plain text box, types into a password
# box, and then takes a title that is on the blocklist. Checks that
#   - keys typed into the password box and into the blocked window are not
#     in the event stream, and are counted instead;
#   - the blocked title appears nowhere in the events;
#   - the video is black while the window is blocked and shows the window
#     before and after (needs ffmpeg; skipped without it).
# Runnable locally:
#   pwsh scripts/ci-redaction.ps1 -Encoder auto
# What it cannot check: audio (a hosted runner has no output device), and
# anything at all when the machine does not let the helper window take the
# foreground. In that case it passes, and says NOT CHECKED as a warning on
# the workflow run and in the step summary: a pass that checked nothing
# must not look like one that did.
param(
    [string]$Encoder = "sw",
    [int]$Fps = 30,
    [string]$Out = "$env:TEMP\segcap-ci-redaction"
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$rec = Join-Path $root "target\release\segcap-rec.exe"
if (-not (Test-Path -LiteralPath $rec)) { throw "missing $rec (run cargo build --release first)" }
$env:RUST_LOG = "debug"
Remove-Item -Recurse -Force $Out -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$Out\logs" | Out-Null
$data = "$Out\data"

function Format-Argument([string]$a) {
    if ($a -notmatch '[\s"]' -and $a -ne "") { return $a }
    $a = $a -replace '(\\*)"', '$1$1\"'
    $a = $a -replace '(\\+)$', '$1$1'
    return '"' + $a + '"'
}

# Something this script could not check on this machine. Said where it is
# seen, not only in the log.
function Write-NotChecked([string]$what) {
    if ($env:GITHUB_ACTIONS -eq "true") { "::warning title=NOT CHECKED::$what" }
    if ($env:GITHUB_STEP_SUMMARY) { Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY -Value "- NOT CHECKED (redaction): $what" }
    "NOT CHECKED: $what"
}

function Read-Lines($path) {
    @(Get-Content -LiteralPath $path -ErrorAction SilentlyContinue | Where-Object { $_.Trim().StartsWith("{") })
}

function Read-Events($path) {
    Read-Lines $path | ForEach-Object { $_ | ConvertFrom-Json }
}

# The helper runs in the same PowerShell as this script; the rule names
# that program and the title the helper takes for a while.
$shell = (Get-Process -Id $PID).Path
$rule = "$(Split-Path -Leaf $shell):segcap-ci-blocked"
"== record with --block $rule"
$recArgs = @("record", "--data-dir", $data, "--seconds", "45", "--fps", "$Fps", "--encoder", $Encoder, "--capture", "auto", "--block", $rule) | ForEach-Object { Format-Argument $_ }
$p = $null
$w = $null
try {
    $p = Start-Process -FilePath $rec -ArgumentList $recArgs -PassThru -NoNewWindow -RedirectStandardOutput "$Out\logs\record.jsonl" -RedirectStandardError "$Out\logs\record.log"
    $deadline = (Get-Date).AddSeconds(60)
    # Matched as text: the recorder is still writing, and its last line may not
    # be whole yet.
    while (-not (Read-Lines "$Out\logs\record.jsonl" | Where-Object { $_ -match '"event"\s*:\s*"started"' })) {
        if ($p.HasExited -or (Get-Date) -gt $deadline) { Get-Content "$Out\logs\record.log" -Tail 80; throw "the recorder did not start" }
        Start-Sleep -Milliseconds 200
    }
    Start-Sleep -Seconds 2

    $helperLog = "$Out\logs\window.jsonl"
    $helperArgs = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", (Join-Path $PSScriptRoot "ci-redaction-window.ps1"), "-Log", $helperLog) | ForEach-Object { Format-Argument $_ }
    $w = Start-Process -FilePath $shell -ArgumentList $helperArgs -PassThru -NoNewWindow -RedirectStandardOutput "$Out\logs\window.out" -RedirectStandardError "$Out\logs\window.err"
    if (-not $w.WaitForExit(60000)) { Stop-Process -Id $w.Id -Force; "WARNING: the helper window did not close by itself" }
    if (-not $p.WaitForExit(90000)) { Stop-Process -Id $p.Id -Force; throw "the recorder did not stop" }
} finally {
    # Neither process may outlive this script, however it ends.
    foreach ($left in @($w, $p)) {
        if ($left -and -not $left.HasExited) { Stop-Process -Id $left.Id -Force -ErrorAction SilentlyContinue }
    }
}

$ev = Read-Events "$Out\logs\record.jsonl"
$summary = $ev | Where-Object event -eq "summary" | Select-Object -Last 1
if (-not $summary -or -not $summary.ok) { Get-Content "$Out\logs\record.log" -Tail 80; throw "record failed" }
$sealed = @($ev | Where-Object event -eq "segment_sealed" | Sort-Object index)

$steps = @(Read-Events $helperLog)
"helper window: $($steps.Count) steps"
$steps | ForEach-Object { "  {0,6} ms  {1,-18} foreground={2}" -f $_.ms, $_.phase, $_.foreground }
$behind = @($steps | Where-Object { $_.phase -ne "done" -and -not $_.foreground })
if ($steps.Count -lt 11 -or $behind.Count -gt 0) {
    Get-Content "$Out\logs\window.err" -Tail 20 -ErrorAction SilentlyContinue
    Write-NotChecked "redaction, all of it: the helper window did not run in the foreground on this machine"
    exit 0
}

# Every event of the session, in the order it was written.
$lines = @($sealed | ForEach-Object { Read-Lines $_.events_path })
$events = @($lines | ForEach-Object { $_ | ConvertFrom-Json })
"events: $($events.Count) in $($sealed.Count) segments"

"== the blocked title is nowhere in the events"
$leaks = @($lines | Where-Object { $_ -match "segcap-ci-blocked" })
if ($leaks.Count -gt 0) { $leaks | Select-Object -First 3; throw "the title of the blocked window was recorded" }

function Index-Of([scriptblock]$test, [int]$from = 0) {
    for ($i = $from; $i -lt $events.Count; $i++) { if (& $test $events[$i]) { return $i } }
    return -1
}
function Keys([int]$vk) { @($events | Where-Object { $_.type -eq "key" -and $_.vk -eq $vk }) }

"== redacted keys are counted, not recorded"
$a = Keys 65; $b = Keys 66; $c = Keys 67; $d = Keys 68; $e = Keys 69
"keys recorded: A $($a.Count), B (password box) $($b.Count), C $($c.Count), D (blocked window) $($d.Count), E $($e.Count)"
if ($b.Count -gt 0) { throw "keys typed into the password box were recorded" }
if ($d.Count -gt 0) { throw "keys typed into the blocked window were recorded" }
$counted = @($events | Where-Object type -eq "input_redacted")
$countedKeys = ($counted | Measure-Object -Property keys -Sum).Sum
if (-not $countedKeys) { $countedKeys = 0 }
$keysChecked = $true
if (($a.Count + $c.Count + $e.Count) -eq 0 -and $countedKeys -eq 0) {
    # Same caveat as in ci-capture.ps1: a session without an input desktop.
    Write-NotChecked "that keys typed into a password box or a blocked window are left out: synthetic key presses did not reach the recorder on this machine"
    $keysChecked = $false
} else {
    foreach ($set in @(@("A", $a), @("C", $c), @("E", $e))) {
        $downs = @($set[1] | Where-Object down).Count
        if ($downs -ne 3) { throw "expected 3 recorded presses of $($set[0]) typed into the plain text box, got $downs (redactions: $(@($events | Where-Object type -eq 'redaction_started' | ForEach-Object reason) -join ', '))" }
        if (@($set[1] | Where-Object { -not $_.injected }).Count -gt 0) { throw "a synthetic key press was recorded without injected=true" }
    }
    if ($countedKeys -lt 6) { throw "expected at least 6 redacted key presses to be counted, got $countedKeys" }
    "counted in input_redacted events: $countedKeys key presses"
}

"== redaction spans"
$afterC = if ($keysChecked) { Index-Of { param($x) $x.type -eq "key" -and $x.vk -eq 67 -and -not $x.down } } else { 0 }
if ($keysChecked) {
    $lastA = Index-Of { param($x) $x.type -eq "key" -and $x.vk -eq 65 }
    $pw = Index-Of { param($x) $x.type -eq "redaction_started" -and $x.reason -eq "password_field" } $lastA
    $pwEnd = if ($pw -ge 0) { Index-Of { param($x) $x.type -eq "redaction_ended" -and $x.reason -eq "password_field" } $pw } else { -1 }
    $firstC = Index-Of { param($x) $x.type -eq "key" -and $x.vk -eq 67 }
    if ($pw -lt 0 -or $pwEnd -lt 0 -or $pwEnd -gt $firstC) { throw "no password_field redaction between the keys typed before and after the password box" }
    if ($events[$pw].scope -ne "keys") { throw "a password_field redaction must have scope 'keys', got '$($events[$pw].scope)'" }
    "password_field: started at event $pw, ended at event $pwEnd"
}
$blocked = Index-Of { param($x) $x.type -eq "redaction_started" -and $x.reason -eq "blocked_app" } ([Math]::Max($afterC, 0))
$blockedEnd = if ($blocked -ge 0) { Index-Of { param($x) $x.type -eq "redaction_ended" -and $x.reason -eq "blocked_app" } $blocked } else { -1 }
if ($blocked -lt 0 -or $blockedEnd -lt 0) { throw "no blocked_app redaction that starts and ends" }
if ($events[$blocked].scope -ne "all") { throw "a blocked_app redaction must have scope 'all', got '$($events[$blocked].scope)'" }
$span = ($events[$blockedEnd].t_hns - $events[$blocked].t_hns) / 1e7
"blocked_app: {0:n2} s" -f $span
if ($span -lt 3 -or $span -gt 6) { throw "the window was blocked for 4 s; the redaction lasted $span s" }
if ($keysChecked) {
    $firstE = Index-Of { param($x) $x.type -eq "key" -and $x.vk -eq 69 }
    if ($blockedEnd -gt $firstE) { throw "the blocked_app redaction ended after keys were recorded in the clear" }
    $named = @($events | Where-Object { $_.type -eq "focus_change" -and $_.title -eq "segcap-ci-clear" })
    if ($named.Count -eq 0) { throw "the window was never recorded by its clear title" }
    $hidden = Index-Of { param($x) $x.type -eq "focus_change" -and $x.app -eq "[redacted]" } $blocked
    if ($hidden -lt 0 -or $hidden -gt $blockedEnd) { throw "no focus_change with the redaction marker while the window was blocked" }
}

"== black frames"
$stats = $summary.summary.stats
"recorder: $($stats.frames_redacted) black frames in $($stats.redaction_spans) redactions"
if ($stats.frames_redacted -lt ($Fps * 2)) { throw "expected at least $($Fps * 2) black frames, the recorder reports $($stats.frames_redacted)" }
if (Get-Command ffmpeg -ErrorAction SilentlyContinue) {
    # Every frame as an 8x8 grey thumbnail: the brightest value tells a
    # black frame from one that shows the white helper window.
    $kinds = New-Object System.Collections.Generic.List[string]
    foreach ($s in $sealed) {
        $raw = "$Out\logs\frames-$($s.index).raw"
        & ffmpeg -v error -y -i $s.path -vf "scale=8:8:flags=area,format=gray" -f rawvideo -pix_fmt gray $raw
        if ($LASTEXITCODE -ne 0) { throw "ffmpeg could not decode $($s.path)" }
        $bytes = [System.IO.File]::ReadAllBytes($raw)
        for ($o = 0; $o + 64 -le $bytes.Length; $o += 64) {
            $max = 0
            for ($k = $o; $k -lt $o + 64; $k++) { if ($bytes[$k] -gt $max) { $max = $bytes[$k] } }
            $kinds.Add($(if ($max -le 40) { "b" } elseif ($max -ge 160) { "w" } else { "-" }))
        }
        Remove-Item -LiteralPath $raw
    }
    $strip = -join $kinds
    # The longest black run that has the window on both sides of it.
    $m = [regex]::Matches($strip, "(?<=w)b+(?=w)") | Sort-Object Length -Descending | Select-Object -First 1
    if (-not $m) { throw "the video never goes from the window to black and back" }
    "video: $($kinds.Count) frames decoded, black for $($m.Length) frames between frames that show the window"
    if ($m.Length -lt ($Fps * 3) -or $m.Length -gt ($Fps * 6)) { throw "the window was blocked for 4 s; the video is black for $($m.Length) frames at $Fps fps" }
} else {
    Write-NotChecked "that the video is black while the window is blocked, by its pixels: ffmpeg is not installed (the recorder's own count of black frames was checked)"
}
"all redaction checks passed"
