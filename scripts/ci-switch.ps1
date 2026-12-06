# Window switching while recording with the built-in "never recorded"
# list (docs/capture.md, "Identifying the window in front"). A plain
# window of this script stays behind everything as the base; ordinary
# programs are started over it, switched to and closed again: Notepad, a
# second Notepad and Alt+Tab between the two, a command prompt, an
# Explorer window, the Start menu, Character Map and Calculator, where
# the machine has them. None of them is on the list, so none of them may
# black out the video. Checked from the recording's own events: every
# `redaction_started` with the reason `unknown_app` after the first
# switch, and how long it lasted.
#
# The limit is -MaxBlackoutMs (100 ms by default, three frames at 30 fps):
# a window that is identified when the recorder first looks at it is
# never blacked out at all, so anything that is blacked out here was not
# identified for at least the 200 ms grace before a blackout starts, and
# a blackout of more than three frames is plainly visible in the video.
#
# Next to the recording, a probe in this script reads the foreground
# window every millisecond and logs each change (class, process), so a
# failure says what was in front while the video was black.
#
# Used by CI (the capture-windows job), runnable locally after
# cargo build --release -p segcap-capture:
#   powershell -File scripts/ci-switch.ps1
param(
    [string]$Encoder = "sw",
    [int]$Fps = 30,
    [int]$MaxBlackoutMs = 100,
    [string]$Out = "$env:TEMP\segcap-ci-switch"
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$rec = Join-Path $root "target\release\segcap-rec.exe"
if (-not (Test-Path -LiteralPath $rec)) { throw "missing $rec (run cargo build --release first)" }
$env:RUST_LOG = "info,segcap_capture::redaction=debug,segcap_capture::redact_win=debug"
Remove-Item -Recurse -Force $Out -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$Out\logs" | Out-Null
$data = "$Out\data"

function Format-Argument([string]$a) {
    if ($a -notmatch '[\s"]' -and $a -ne "") { return $a }
    $a = $a -replace '(\\*)"', '$1$1\"'
    $a = $a -replace '(\\+)$', '$1$1'
    return '"' + $a + '"'
}
function Read-Lines($path) {
    @(Get-Content -LiteralPath $path -ErrorAction SilentlyContinue | Where-Object { $_.Trim().StartsWith("{") })
}
function Summary([string]$line) {
    $line
    if ($env:GITHUB_STEP_SUMMARY) { Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY -Value $line }
}

Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Windows.Forms;
namespace SegcapSwitch {
  public class Change { public long Ms; public long Hwnd; public string Class; public int Pid; public string Process; }
  public static class Native {
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetClassName(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr h);
    [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint a, uint b, bool attach);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
    [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
    [DllImport("winmm.dll")] public static extern uint timeBeginPeriod(uint p);
    public static string ClassOf(IntPtr h) { var sb = new StringBuilder(256); GetClassName(h, sb, 256); return sb.ToString(); }
    public static int PidOf(IntPtr h) { uint pid; GetWindowThreadProcessId(h, out pid); return (int)pid; }
    public static void Key(byte vk, bool down) { keybd_event(vk, 0, down ? 0u : 2u, UIntPtr.Zero); }
    public static void Close(IntPtr h) { PostMessage(h, 0x0010, IntPtr.Zero, IntPtr.Zero); }
  }
  // Reads the foreground window every millisecond and keeps each change.
  public static class Probe {
    public static readonly Stopwatch Clock = Stopwatch.StartNew();
    static readonly List<Change> log = new List<Change>();
    static volatile bool stop;
    static Thread thread;
    public static void Start() {
      Native.timeBeginPeriod(1);
      thread = new Thread(Run);
      thread.IsBackground = true;
      thread.Priority = ThreadPriority.AboveNormal;
      thread.Start();
    }
    public static Change[] Finish() { stop = true; thread.Join(); lock (log) { return log.ToArray(); } }
    static void Run() {
      IntPtr last = new IntPtr(-1);
      while (!stop) {
        IntPtr h = Native.GetForegroundWindow();
        if (h != last) {
          last = h;
          var c = new Change();
          c.Ms = Clock.ElapsedMilliseconds;
          c.Hwnd = h.ToInt64();
          c.Class = "";
          c.Process = "";
          if (h != IntPtr.Zero) {
            c.Class = Native.ClassOf(h);
            c.Pid = Native.PidOf(h);
            try { c.Process = Process.GetProcessById(c.Pid).ProcessName; } catch { c.Process = "?"; }
          }
          lock (log) { log.Add(c); }
        }
        Thread.Sleep(1);
      }
    }
  }
  // The base window: plain, white, not topmost, on a thread of its own.
  public static class Base {
    static Form form;
    public static IntPtr Handle;
    public static void Start() {
      var ready = new ManualResetEvent(false);
      var t = new Thread(() => {
        form = new Form();
        form.Text = "segcap-switch-base";
        form.StartPosition = FormStartPosition.Manual;
        form.Location = new Point(0, 0);
        form.Size = new Size(1000, 700);
        form.BackColor = Color.White;
        form.Shown += (s, e) => { Handle = form.Handle; ready.Set(); };
        Application.Run(form);
      });
      t.SetApartmentState(ApartmentState.STA);
      t.IsBackground = true;
      t.Start();
      ready.WaitOne(30000);
    }
    public static bool InFront() { return Native.GetForegroundWindow() == Handle; }
    // Windows gives the foreground to a process that received the last
    // input, or whose thread shares the input state of the one in front.
    public static void Front() {
      form.Invoke((Action)(() => {
        Native.Key(0x7E, true);
        Native.Key(0x7E, false);
        IntPtr front = Native.GetForegroundWindow();
        uint own = Native.GetCurrentThreadId();
        uint other = 0;
        if (front != IntPtr.Zero) { uint pid; other = Native.GetWindowThreadProcessId(front, out pid); }
        bool attached = other != 0 && other != own && Native.AttachThreadInput(own, other, true);
        Native.BringWindowToTop(form.Handle);
        Native.SetForegroundWindow(form.Handle);
        if (attached) Native.AttachThreadInput(own, other, false);
        form.Activate();
      }));
    }
    public static void Close() { try { form.Invoke((Action)(() => form.Close())); } catch { } }
  }
}
"@

function Now { [SegcapSwitch.Probe]::Clock.ElapsedMilliseconds }
function Wait-For([scriptblock]$cond, [int]$ms) {
    $deadline = (Now) + $ms
    while ((Now) -lt $deadline) { $v = & $cond; if ($v) { return $v }; Start-Sleep -Milliseconds 20 }
    return $null
}
function Front-Base {
    for ($i = 0; $i -lt 5; $i++) {
        [SegcapSwitch.Base]::Front()
        if (Wait-For { [SegcapSwitch.Base]::InFront() } 600) { Start-Sleep -Milliseconds 800; return $true }
    }
    return $false
}
function Foreground-Pid { $h = [SegcapSwitch.Native]::GetForegroundWindow(); if ($h -eq [IntPtr]::Zero) { 0 } else { [SegcapSwitch.Native]::PidOf($h) } }
function Not-Base { $h = [SegcapSwitch.Native]::GetForegroundWindow(); if ($h -ne [IntPtr]::Zero -and $h -ne [SegcapSwitch.Base]::Handle) { $h } }

$script:actions = New-Object System.Collections.Generic.List[object]
function Mark([string]$name, [string]$what) {
    $script:actions.Add([pscustomobject]@{ name = $name; ms = (Now); what = $what })
}

# Starts a program over the base window, waits for its window to come to
# the front, leaves it there for a moment and closes it.
function Run-Program([string]$name, [string]$exe, [string[]]$arguments) {
    if (-not (Front-Base)) { Mark $name "skipped: the base window could not take the front"; return }
    Mark $name "start"
    try {
        if ($arguments) { $p = Start-Process -FilePath $exe -ArgumentList $arguments -PassThru } else { $p = Start-Process -FilePath $exe -PassThru }
    } catch {
        Mark $name "skipped: $($_.Exception.Message)"
        return
    }
    $h = Wait-For { Not-Base } 8000
    if (-not $h) { Mark $name "no window of it came to the front"; try { Stop-Process -Id $p.Id -Force } catch { }; return }
    Mark $name "in front: $([SegcapSwitch.Native]::ClassOf($h))"
    Start-Sleep -Milliseconds 2000
    [SegcapSwitch.Native]::Close($h)
    Wait-For { [SegcapSwitch.Base]::InFront() -or [SegcapSwitch.Native]::GetForegroundWindow() -ne $h } 3000 | Out-Null
    Start-Sleep -Milliseconds 1200
    Mark $name "closed"
    try { if (-not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue } } catch { }
}

[SegcapSwitch.Probe]::Start()
[SegcapSwitch.Base]::Start()
if ([SegcapSwitch.Base]::Handle -eq [IntPtr]::Zero -or -not (Front-Base)) {
    if ($env:GITHUB_ACTIONS -eq "true") { Write-Host "::error title=ENVIRONMENT::the base window could not take the foreground" }
    throw "ENVIRONMENT: the base window could not take the foreground; nothing could be measured"
}

"== record with the built-in list"
$recArgs = @("record", "--data-dir", $data, "--seconds", "75", "--fps", "$Fps", "--encoder", $Encoder, "--capture", "auto") | ForEach-Object { Format-Argument $_ }
$p = $null
$notepads = @()
try {
    $p = Start-Process -FilePath $rec -ArgumentList $recArgs -PassThru -NoNewWindow -RedirectStandardOutput "$Out\logs\record.jsonl" -RedirectStandardError "$Out\logs\record.log"
    $started = Wait-For { if (Read-Lines "$Out\logs\record.jsonl" | Where-Object { $_ -match '"event"\s*:\s*"started"' }) { $true } } 60000
    if (-not $started) { Get-Content "$Out\logs\record.log" -Tail 80; throw "the recorder did not start" }
    $sessionZero = Now
    Start-Sleep -Seconds 2
    $firstAction = Now

    Run-Program "notepad" "notepad.exe" $null

    # Two windows of one program and two switches between them.
    if (Front-Base) {
        Mark "alt-tab" "start"
        $notepads = @(Start-Process -FilePath "notepad.exe" -PassThru)
        $a = Wait-For { Not-Base } 8000
        $notepads += Start-Process -FilePath "notepad.exe" -PassThru
        $b = Wait-For { $h = Not-Base; if ($h -and $h -ne $a) { $h } } 8000
        Start-Sleep -Milliseconds 1500
        foreach ($i in 1..2) {
            Mark "alt-tab" "switch $i"
            [SegcapSwitch.Native]::Key(0x12, $true); Start-Sleep -Milliseconds 40
            [SegcapSwitch.Native]::Key(0x09, $true); Start-Sleep -Milliseconds 40
            [SegcapSwitch.Native]::Key(0x09, $false); Start-Sleep -Milliseconds 40
            [SegcapSwitch.Native]::Key(0x12, $false)
            Start-Sleep -Milliseconds 1500
        }
        foreach ($h in @($a, $b)) { if ($h) { [SegcapSwitch.Native]::Close($h) } }
        Start-Sleep -Milliseconds 1200
        Mark "alt-tab" "closed"
    }

    Run-Program "cmd" "cmd.exe" @("/k", "echo segcap")
    Run-Program "explorer" "explorer.exe" @("C:\Windows")
    Run-Program "charmap" "charmap.exe" $null
    Run-Program "calc" "calc.exe" $null

    if (Front-Base) {
        Mark "start-menu" "start"
        [SegcapSwitch.Native]::Key(0x5B, $true); Start-Sleep -Milliseconds 40; [SegcapSwitch.Native]::Key(0x5B, $false)
        Start-Sleep -Milliseconds 2000
        [SegcapSwitch.Native]::Key(0x1B, $true); Start-Sleep -Milliseconds 40; [SegcapSwitch.Native]::Key(0x1B, $false)
        Start-Sleep -Milliseconds 1500
        Mark "start-menu" "closed"
    }
    $lastAction = Now
    [void](Front-Base)
    if (-not $p.WaitForExit(120000)) { Stop-Process -Id $p.Id -Force; throw "the recorder did not stop" }
} finally {
    foreach ($n in $notepads) { try { if (-not $n.HasExited) { Stop-Process -Id $n.Id -Force -ErrorAction SilentlyContinue } } catch { } }
    if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
    $changes = [SegcapSwitch.Probe]::Finish()
    [SegcapSwitch.Base]::Close()
}

$ev = @(Read-Lines "$Out\logs\record.jsonl" | ForEach-Object { $_ | ConvertFrom-Json })
$summary = $ev | Where-Object event -eq "summary" | Select-Object -Last 1
if (-not $summary -or -not $summary.ok) { Get-Content "$Out\logs\record.log" -Tail 80; throw "record failed" }
$sealed = @($ev | Where-Object event -eq "segment_sealed" | Sort-Object index)
$events = @($sealed | ForEach-Object { Read-Lines $_.events_path } | ForEach-Object { $_ | ConvertFrom-Json })
"events: $($events.Count) in $($sealed.Count) segments"

"== what was in front (probe, ms since the session started)"
$prev = $null
foreach ($c in $changes) {
    $at = $c.Ms - $sessionZero
    $what = if ($c.Hwnd -eq 0) { "(no foreground window)" } else { "$($c.Process) [$($c.Class)]" }
    if ($prev -and $prev.Hwnd -eq 0) { "{0,8} ms   ... no foreground window for {1} ms" -f $at, ($c.Ms - $prev.Ms) }
    "{0,8} ms   {1}" -f $at, $what
    $prev = $c
}
"== actions"
$script:actions | ForEach-Object { "{0,8} ms   {1,-11} {2}" -f ($_.ms - $sessionZero), $_.name, $_.what }

# The action that was going on at a time (ms since the session started).
function Action-At([double]$ms) {
    $hit = $null
    foreach ($a in $script:actions) { if ($a.ms - $sessionZero -le $ms) { $hit = $a } }
    if ($hit) { $hit.name } else { "(before the first)" }
}

"== redactions"
$spans = New-Object System.Collections.Generic.List[object]
$open = $null
foreach ($e in $events) {
    if ($e.type -eq "redaction_started" -and -not $e.continued) { $open = $e }
    elseif ($e.type -eq "redaction_ended" -and $open) {
        $spans.Add([pscustomobject]@{ reason = $open.reason; scope = $open.scope; start_ms = $open.t_hns / 1e4; ms = ($e.t_hns - $open.t_hns) / 1e4 })
        $open = $null
    }
}
if ($open) { $spans.Add([pscustomobject]@{ reason = $open.reason; scope = $open.scope; start_ms = $open.t_hns / 1e4; ms = -1 }) }
$spans | ForEach-Object { "{0,8:n0} ms   {1,-15} {2,-4} {3,7:n0} ms   during {4}" -f $_.start_ms, $_.reason, $_.scope, $_.ms, (Action-At $_.start_ms) }
$stats = $summary.summary.stats
"recorder: $($stats.frames_redacted) black frames in $($stats.redaction_spans) redactions"

$from = $firstAction - $sessionZero
$to = $lastAction - $sessionZero
$blackouts = @($spans | Where-Object { $_.reason -eq "unknown_app" -and $_.scope -eq "all" -and $_.start_ms -ge $from -and $_.start_ms -le $to })
$inFront = @($script:actions | Where-Object { $_.what -like "in front*" -or $_.what -like "switch*" })
Summary "### Window switching (built-in list, $Fps fps)"
Summary "- programs brought to the front: $(@($inFront | ForEach-Object { $_.name } | Select-Object -Unique) -join ', ')"
foreach ($a in @($script:actions | Where-Object { $_.what -like "skipped*" -or $_.what -like "no window*" })) { Summary "- $($a.name): $($a.what)" }
if ($blackouts.Count -eq 0) {
    Summary "- unknown_app blackouts while switching: none"
} else {
    foreach ($b in $blackouts) { Summary ("- unknown_app blackout of {0:n0} ms during {1}" -f $b.ms, (Action-At $b.start_ms)) }
}
if ($inFront.Count -lt 3) { throw "fewer than three programs came to the front ($($inFront.Count)); nothing was measured" }
$over = @($blackouts | Where-Object { $_.ms -lt 0 -or $_.ms -gt $MaxBlackoutMs })
if ($over.Count -gt 0) {
    throw ("{0} unknown_app blackout(s) longer than {1} ms while switching between ordinary programs: {2}" -f $over.Count, $MaxBlackoutMs, (($over | ForEach-Object { "{0:n0} ms during {1}" -f $_.ms, (Action-At $_.start_ms) }) -join "; "))
}
"all switching checks passed"
