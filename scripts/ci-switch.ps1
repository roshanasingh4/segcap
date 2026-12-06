# Window switching while recording with the built-in "never recorded"
# list (docs/capture.md, "Identifying the window in front"). A plain
# window of this script stays behind everything as the base; ordinary
# programs are started over it, switched to and closed again: Notepad, a
# second Notepad and Alt+Tab between the two, a command prompt, an
# Explorer window, Character Map, Calculator and Settings (a Store
# application, shown in an ApplicationFrameHost frame) twice, and the
# shell's own surfaces: the Start menu, the notification centre, quick
# settings and the hidden icons of the notification area, where the
# machine has them. None of them is on the list, so none of them may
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
# Then the other direction: a recording with SystemSettings.exe on the
# list, while Settings (in the light theme) is started twice over a plain
# red window. Not one frame may show it: every decoded frame of that
# recording is either black (dark and flat) or the screen as it was
# before Settings started (compared as 16x12 thumbnails, the taskbar row
# left aside, where its button appears). Settings is named from its
# package before its own window exists, so this checks that path as
# well. A control recording first, with Settings not on the list: the
# same classifier must see Settings in it, or the result would prove
# nothing.
#
# The first recording also ends with no window in front on purpose, for
# 300 ms or more: the run fails if that stretch does not happen, if the
# recorder does not judge the windows on the screen during it, or if its
# verdict is not clear (only ordinary windows are on the screen), and a
# blackout during it counts against the same limit as any switch. Any
# other stretch of 300 ms or more without a foreground window must have
# the recorder judge the windows on the screen as well.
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
    [DllImport("user32.dll")] public static extern IntPtr GetDesktopWindow();
    [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr h);
    [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint a, uint b, bool attach);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, int dx, int dy, uint data, UIntPtr extra);
    [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
    [DllImport("winmm.dll")] public static extern uint timeBeginPeriod(uint p);
    public static string ClassOf(IntPtr h) { var sb = new StringBuilder(256); GetClassName(h, sb, 256); return sb.ToString(); }
    public static int PidOf(IntPtr h) { uint pid; GetWindowThreadProcessId(h, out pid); return (int)pid; }
    public static void Key(byte vk, bool down) { keybd_event(vk, 0, down ? 0u : 2u, UIntPtr.Zero); }
    public static void Close(IntPtr h) { PostMessage(h, 0x0010, IntPtr.Zero, IntPtr.Zero); }
    public static void Click(int x, int y) {
      SetCursorPos(x, y);
      Thread.Sleep(100);
      mouse_event(0x0002, 0, 0, 0, UIntPtr.Zero);
      Thread.Sleep(50);
      mouse_event(0x0004, 0, 0, 0, UIntPtr.Zero);
    }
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
    public static Change[] Snapshot() { lock (log) { return log.ToArray(); } }
    public static Change[] Finish() { stop = true; thread.Join(); return Snapshot(); }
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
    public static void SetColor(int r, int g, int b) { form.Invoke((Action)(() => { form.BackColor = Color.FromArgb(r, g, b); form.Refresh(); })); }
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
    // Hands the foreground to the desktop window, which leaves no window
    // in front on most systems.
    public static void Blank() { form.Invoke((Action)(() => { Native.SetForegroundWindow(Native.GetDesktopWindow()); })); }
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

function Press([byte[]]$vks) {
    foreach ($vk in $vks) { [SegcapSwitch.Native]::Key($vk, $true); Start-Sleep -Milliseconds 40 }
    [array]::Reverse($vks)
    foreach ($vk in $vks) { [SegcapSwitch.Native]::Key($vk, $false); Start-Sleep -Milliseconds 40 }
}

# A shell surface opened with keys over the base window, and closed with
# Escape.
function Run-Surface([string]$name, [byte[]]$keys) {
    if (-not (Front-Base)) { Mark $name "skipped: the base window could not take the front"; return }
    Mark $name "start"
    Press $keys
    $h = Wait-For { Not-Base } 3000
    if ($h) { Mark $name "in front: $([SegcapSwitch.Native]::ClassOf($h))" } else { Mark $name "nothing else came to the front" }
    Start-Sleep -Milliseconds 1500
    Press @(0x1B)
    Start-Sleep -Milliseconds 1200
    Mark $name "closed"
}

# The "show hidden icons" button of the taskbar, as UI Automation finds it.
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
function Find-Chevron {
    $AE = [System.Windows.Automation.AutomationElement]
    $Scope = [System.Windows.Automation.TreeScope]
    $taskbar = $AE::RootElement.FindFirst($Scope::Children, (New-Object System.Windows.Automation.PropertyCondition($AE::ClassNameProperty, "Shell_TrayWnd")))
    if (-not $taskbar) { return $null }
    $buttons = $taskbar.FindAll($Scope::Descendants, (New-Object System.Windows.Automation.PropertyCondition($AE::ControlTypeProperty, [System.Windows.Automation.ControlType]::Button)))
    foreach ($b in $buttons) { if ($b.Current.Name -match "hidden icons|Notification Chevron") { return $b } }
    return $null
}

# Starts a program over the base window, waits for its window to come to
# the front, leaves it there for a moment and closes it.
function Run-Program([string]$name, [string]$exe, [string[]]$arguments) {
    if (-not (Front-Base)) { Mark $name "skipped: the base window could not take the front"; return }
    Mark $name "start"
    try {
        # A URI (ms-settings:) is handed to the shell and starts no
        # process of its own here.
        if ($exe.EndsWith(":")) { Start-Process -FilePath $exe; $p = $null }
        elseif ($arguments) { $p = Start-Process -FilePath $exe -ArgumentList $arguments -PassThru }
        else { $p = Start-Process -FilePath $exe -PassThru }
    } catch {
        Mark $name "skipped: $($_.Exception.Message)"
        return
    }
    $h = Wait-For { Not-Base } 8000
    if (-not $h) { Mark $name "no window of it came to the front"; try { if ($p) { Stop-Process -Id $p.Id -Force } } catch { }; return }
    Mark $name "in front: $([SegcapSwitch.Native]::ClassOf($h))"
    Start-Sleep -Milliseconds 2000
    [SegcapSwitch.Native]::Close($h)
    Wait-For { [SegcapSwitch.Base]::InFront() -or [SegcapSwitch.Native]::GetForegroundWindow() -ne $h } 3000 | Out-Null
    Start-Sleep -Milliseconds 1200
    Mark $name "closed"
    try { if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue } } catch { }
}

[SegcapSwitch.Probe]::Start()
[SegcapSwitch.Base]::Start()
if ([SegcapSwitch.Base]::Handle -eq [IntPtr]::Zero -or -not (Front-Base)) {
    if ($env:GITHUB_ACTIONS -eq "true") { Write-Host "::error title=ENVIRONMENT::the base window could not take the foreground" }
    throw "ENVIRONMENT: the base window could not take the foreground; nothing could be measured"
}

"== record with the built-in list"
$recArgs = @("record", "--data-dir", $data, "--seconds", "110", "--fps", "$Fps", "--encoder", $Encoder, "--capture", "auto") | ForEach-Object { Format-Argument $_ }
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

    # A Store application, twice: started cold, and again.
    Run-Program "settings" "ms-settings:" $null
    Run-Program "settings-2" "ms-settings:" $null

    Run-Surface "start-menu" @(0x5B)
    Run-Surface "notifications" @(0x5B, 0x4E)
    Run-Surface "quick-set" @(0x5B, 0x41)
    if (Front-Base) {
        $chevron = Find-Chevron
        if ($chevron) {
            Mark "hidden-icons" "start"
            $r = $chevron.Current.BoundingRectangle
            [SegcapSwitch.Native]::Click([int]($r.X + $r.Width / 2), [int]($r.Y + $r.Height / 2))
            $h = Wait-For { Not-Base } 3000
            if ($h) { Mark "hidden-icons" "in front: $([SegcapSwitch.Native]::ClassOf($h))" } else { Mark "hidden-icons" "nothing else came to the front" }
            Start-Sleep -Milliseconds 1500
            Press @(0x1B)
            Start-Sleep -Milliseconds 1200
            Mark "hidden-icons" "closed"
        } else {
            Mark "hidden-icons" "skipped: no 'show hidden icons' button on the taskbar"
        }
    }
    # No window in front for longer than the grace, made on purpose, so
    # that judging the windows on the screen is exercised whatever the
    # shell's flyouts did. Only ordinary windows are on the screen, so the
    # verdict must be clear, and the switch to no window and back is held
    # to the same blackout limit as every other switch. If this step does
    # not leave the foreground empty (the base window cannot take the
    # front, or Windows puts some window in front instead), the check
    # below fails: the path must be exercised on every run.
    $noFg = $null
    if (Front-Base) {
        Mark "no-foreground" "start"
        $noFgFrom = Now
        $noFgWall = [DateTimeOffset]::UtcNow
        [SegcapSwitch.Base]::Blank()
        Start-Sleep -Milliseconds 1200
        $fg = [SegcapSwitch.Native]::GetForegroundWindow()
        $noFgWhat = if ($fg -eq [IntPtr]::Zero) { "nothing in front" } else { "in front: $([SegcapSwitch.Native]::ClassOf($fg))" }
        Mark "no-foreground" $noFgWhat
        $noFg = [pscustomobject]@{ from = $noFgFrom; wall = $noFgWall; what = $noFgWhat }
    } else {
        Mark "no-foreground" "skipped: the base window could not take the front"
    }
    [void](Front-Base)
    $lastAction = Now
    if (-not $p.WaitForExit(120000)) { Stop-Process -Id $p.Id -Force; throw "the recorder did not stop" }
} finally {
    foreach ($n in $notepads) { try { if (-not $n.HasExited) { Stop-Process -Id $n.Id -Force -ErrorAction SilentlyContinue } } catch { } }
    if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
    $changes = [SegcapSwitch.Probe]::Snapshot()
    $sessionEnd = Now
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
"== the recorder's own log of redactions and identification"
Get-Content -LiteralPath "$Out\logs\record.log" -ErrorAction SilentlyContinue | Where-Object { $_ -match "redaction (started|ended)|named from its package|lookup warmed up|package read ahead|judged the windows on the screen" }

$from = $firstAction - $sessionZero
$to = $lastAction - $sessionZero
$blackouts = @($spans | Where-Object { $_.reason -eq "unknown_app" -and $_.scope -eq "all" -and $_.start_ms -ge $from -and $_.start_ms -le $to })
$inFront = @($script:actions | Where-Object { $_.what -like "in front*" -and $_.name -ne "no-foreground" })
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
# Stretches without a foreground window long enough for the windows on
# the screen to be judged (the grace is 200 ms; 300 ms leaves room for
# the recorder's next look). When there was one, the recorder must have
# judged them.
$empty = New-Object System.Collections.Generic.List[double]
for ($i = 0; $i -lt $changes.Count; $i++) {
    if ($changes[$i].Hwnd -ne 0) { continue }
    $end = if ($i + 1 -lt $changes.Count) { $changes[$i + 1].Ms } else { $sessionEnd }
    if ($changes[$i].Ms -ge $sessionZero -and $end - $changes[$i].Ms -ge 300) { $empty.Add($end - $changes[$i].Ms) }
}
# The recorder writes its log to a file as plain text. Colour escapes, if
# any ever appear, are dropped before its fields are read, so that a
# field like verdict="clear" is still matched whole.
$judged = @(Get-Content -LiteralPath "$Out\logs\record.log" -ErrorAction SilentlyContinue |
    ForEach-Object { $_ -replace "$([char]27)\[[0-9;]*m", "" } |
    Where-Object { $_ -match "judged the windows on the screen" })
$longest = if ($empty.Count -gt 0) { ($empty | Measure-Object -Maximum).Maximum } else { 0 }
Summary ("- no foreground window for 300 ms or more: {0} time(s), the longest {1:n0} ms; the windows on the screen were judged {2} time(s)" -f $empty.Count, $longest, $judged.Count)
if ($empty.Count -gt 0 -and $judged.Count -eq 0) { throw "there was no foreground window for 300 ms or more, and the recorder never judged the windows on the screen" }

# The forced stretch itself: it must have happened, lasted 300 ms or
# more, and been judged clear while it lasted.
if (-not $noFg) { throw "the no-foreground step did not run (the base window could not take the front), so judging the windows on the screen was not exercised" }
if ($noFg.what -ne "nothing in front") { throw "the no-foreground step left a window in front ($($noFg.what)), so judging the windows on the screen was not exercised" }
$forced = $null
for ($i = 0; $i -lt $changes.Count; $i++) {
    if ($changes[$i].Hwnd -ne 0 -or $changes[$i].Ms -lt $noFg.from) { continue }
    $end = if ($i + 1 -lt $changes.Count) { $changes[$i + 1].Ms } else { $sessionEnd }
    if ($end - $changes[$i].Ms -ge 300) { $forced = [pscustomobject]@{ from = $changes[$i].Ms; to = $end }; break }
}
if (-not $forced) { throw "the no-foreground step left no stretch of 300 ms or more without a foreground window, so judging the windows on the screen was not exercised" }
# Log lines carry the wall clock; the probe's clock is mapped onto it
# from the moment the step started. A little slack on both sides for the
# two clocks' resolution and the recorder's next look.
$wallFrom = $noFg.wall.AddMilliseconds($forced.from - $noFg.from - 50)
$wallTo = $noFg.wall.AddMilliseconds($forced.to - $noFg.from + 250)
$forcedJudged = @($judged | Where-Object {
        if ($_ -match '^\s*(\S+)') {
            $at = [DateTimeOffset]::MinValue
            if ([DateTimeOffset]::TryParse($Matches[1], [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::AssumeUniversal, [ref]$at)) {
                $at -ge $wallFrom -and $at -le $wallTo
            }
        }
    })
$notClear = @($forcedJudged | Where-Object { $_ -notmatch 'verdict="clear"' })
Summary ("- forced stretch without a foreground window: {0:n0} ms, judged {1} time(s), {2} verdict(s) other than clear" -f ($forced.to - $forced.from), $forcedJudged.Count, $notClear.Count)
if ($forcedJudged.Count -eq 0) { throw ("there was no foreground window for {0:n0} ms on purpose, and the recorder did not judge the windows on the screen meanwhile" -f ($forced.to - $forced.from)) }
if ($notClear.Count -gt 0) { throw "only ordinary windows were on the screen with no foreground window, and the recorder's verdict was not clear: $($notClear -join ' | ')" }
"switching checks passed"

# Records Settings over a plain red window, with SystemSettings.exe on
# the list or not, and sorts every decoded frame into the screen as it
# was before Settings (r), black (b) or something else (X).
function Record-Settings([string]$label, [bool]$block, [int]$starts) {
    "== record with SystemSettings.exe $(if ($block) { 'on the list' } else { 'not on the list (the control)' })"
    Get-Process -Name SystemSettings -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    $recArgs = @("record", "--data-dir", "$Out\data-$label", "--seconds", "$(14 + 5 * $starts)", "--fps", "$Fps", "--encoder", $Encoder, "--capture", "auto")
    if ($block) { $recArgs += @("--block", "SystemSettings.exe") }
    $recArgs = $recArgs | ForEach-Object { Format-Argument $_ }
    if (-not (Front-Base)) { throw "ENVIRONMENT: the base window could not take the foreground" }
    $p = $null
    try {
        $p = Start-Process -FilePath $rec -ArgumentList $recArgs -PassThru -NoNewWindow -RedirectStandardOutput "$Out\logs\$label.jsonl" -RedirectStandardError "$Out\logs\$label.log"
        $started = Wait-For { if (Read-Lines "$Out\logs\$label.jsonl" | Where-Object { $_ -match '"event"\s*:\s*"started"' }) { $true } } 60000
        if (-not $started) { Get-Content "$Out\logs\$label.log" -Tail 80; throw "the recorder did not start" }
        $zero = Now
        Start-Sleep -Seconds 3
        for ($n = 1; $n -le $starts; $n++) { Run-Program "$label-$n" "ms-settings:" $null }
        [void](Front-Base)
        if (-not $p.WaitForExit(90000)) { Stop-Process -Id $p.Id -Force; throw "the recorder did not stop" }
    } finally {
        if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
    }
    $ev = @(Read-Lines "$Out\logs\$label.jsonl" | ForEach-Object { $_ | ConvertFrom-Json })
    $summary = $ev | Where-Object event -eq "summary" | Select-Object -Last 1
    if (-not $summary -or -not $summary.ok) { Get-Content "$Out\logs\$label.log" -Tail 80; throw "record failed" }
    $sealed = @($ev | Where-Object event -eq "segment_sealed" | Sort-Object index)
    $events = @($sealed | ForEach-Object { Read-Lines $_.events_path } | ForEach-Object { $_ | ConvertFrom-Json })
    $runs = @($script:actions | Where-Object { $_.name -like "$label-*" })
    $runs | ForEach-Object { "{0,8} ms   {1,-18} {2}" -f ($_.ms - $zero), $_.name, $_.what }
    "== redactions"
    $events | Where-Object { $_.type -like "redaction_*" } | ForEach-Object { "{0,8:n0} ms   {1,-18} {2,-15} {3}" -f ($_.t_hns / 1e4), $_.type, $_.reason, $_.scope }
    Get-Content -LiteralPath "$Out\logs\$label.log" -ErrorAction SilentlyContinue | Where-Object { $_ -match "named from its package|lookup warmed up|package read ahead" }

    if (-not (Get-Command ffmpeg -ErrorAction SilentlyContinue)) { throw "ffmpeg is needed to look at the frames" }
    $w = 16; $hgt = 12; $cell = $w * $hgt
    $frames = New-Object System.Collections.Generic.List[byte[]]
    foreach ($s in $sealed) {
        $raw = "$Out\logs\$label-$($s.index).raw"
        & ffmpeg -v error -y -i $s.path -vf "scale=$($w):$($hgt):flags=area,format=gray" -f rawvideo -pix_fmt gray $raw
        if ($LASTEXITCODE -ne 0) { throw "ffmpeg could not decode $($s.path)" }
        $bytes = [System.IO.File]::ReadAllBytes($raw)
        for ($o = 0; $o + $cell -le $bytes.Length; $o += $cell) { $frames.Add($bytes[$o..($o + $cell - 1)]) }
        Remove-Item -LiteralPath $raw
    }
    # The screen before Settings: the median of each cell over the frames
    # between 1 s and 2.5 s, when only the base window was in front.
    $refFrom = [int]($Fps * 1.0); $refTo = [int]($Fps * 2.5)
    if ($frames.Count -lt $refTo + $Fps) { throw "only $($frames.Count) frames decoded" }
    $ref = New-Object byte[] $cell
    for ($k = 0; $k -lt $cell; $k++) {
        $vals = @(for ($f = $refFrom; $f -lt $refTo; $f++) { $frames[$f][$k] }) | Sort-Object
        $ref[$k] = $vals[[int]($vals.Count / 2)]
    }
    $rows = $hgt - 1  # the taskbar row is left aside
    $kinds = New-Object System.Collections.Generic.List[string]
    $bad = New-Object System.Collections.Generic.List[string]
    for ($f = $refFrom; $f -lt $frames.Count; $f++) {
        $fr = $frames[$f]
        $max = 0; $min = 255
        foreach ($b in $fr) { if ($b -gt $max) { $max = $b }; if ($b -lt $min) { $min = $b } }
        # Black is dark and flat: a dark themed window is dark, not flat.
        if ($max -le 40 -and $max - $min -le 6) { $kinds.Add("b"); continue }
        $off = 0
        for ($k = 0; $k -lt $rows * $w; $k++) { if ([Math]::Abs([int]$fr[$k] - [int]$ref[$k]) -gt 40) { $off++ } }
        if ($off -le 3) { $kinds.Add("r"); continue }
        $kinds.Add("X")
        $bad.Add(("frame {0} ({1:n0} ms): {2} of {3} cells differ from the screen before Settings" -f $f, ($f * 1000 / $Fps), $off, ($rows * $w)))
    }
    $strip = -join $kinds
    "frames from 1 s on, r = the screen before Settings, b = black, X = something else:"
    for ($i = 0; $i -lt $strip.Length; $i += 100) { $strip.Substring($i, [Math]::Min(100, $strip.Length - $i)) }
    # Handed back through a variable: everything this function prints
    # would otherwise be part of what it returns.
    $script:recorded = [pscustomobject]@{
        shown   = @($runs | Where-Object { $_.what -like "in front*" }).Count
        blocked = @($events | Where-Object { $_.type -eq "redaction_started" -and $_.reason -eq "blocked_app" -and $_.scope -eq "all" }).Count
        frames  = $kinds.Count
        black   = @($kinds | Where-Object { $_ -eq "b" }).Count
        other   = $bad
    }
}

$personalize = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"
$themeBefore = Get-ItemProperty -Path $personalize -ErrorAction SilentlyContinue
try {
    # Settings in the light theme, as the classifier expects; the theme is
    # put back afterwards.
    if (-not (Test-Path $personalize)) { New-Item -Path $personalize -Force | Out-Null }
    Set-ItemProperty -Path $personalize -Name AppsUseLightTheme -Value 1 -Type DWord
    # A colour that is neither black nor anything Settings shows.
    [SegcapSwitch.Base]::SetColor(200, 40, 40)
    Record-Settings "control" $false 1
    $control = $script:recorded
    Record-Settings "blocked" $true 2
    $blocked = $script:recorded
} finally {
    if ($themeBefore -and $null -ne $themeBefore.AppsUseLightTheme) {
        Set-ItemProperty -Path $personalize -Name AppsUseLightTheme -Value $themeBefore.AppsUseLightTheme -Type DWord -ErrorAction SilentlyContinue
    } else {
        Remove-ItemProperty -Path $personalize -Name AppsUseLightTheme -ErrorAction SilentlyContinue
    }
    [void][SegcapSwitch.Probe]::Finish()
    [SegcapSwitch.Base]::Close()
}

Summary "### A blocked Store application (SystemSettings.exe on the list)"
Summary "- control, not on the list: Settings in front $($control.shown) time(s); $($control.frames) frames, $($control.other.Count) show Settings, $($control.black) black"
Summary "- on the list: Settings in front $($blocked.shown) time(s); blocked_app redactions: $($blocked.blocked); $($blocked.frames) frames, $($blocked.other.Count) show Settings, $($blocked.black) black"
if ($control.shown -eq 0 -or $blocked.shown -eq 0) { throw "ENVIRONMENT: Settings never came to the front; a blocked Store application could not be checked" }
# The control: the same frames classifier, with Settings recorded, must
# see it, or "nothing showed Settings" below would prove nothing.
if ($control.other.Count -lt $Fps) { throw "the control recording shows Settings in only $($control.other.Count) frames; the frame check cannot tell Settings from the screen behind it" }
if ($control.blocked -gt 0) { throw "Settings was blacked out (blocked_app) without SystemSettings.exe on the list" }
if ($blocked.blocked -eq 0) { throw "Settings was in front with SystemSettings.exe on the list, and no blocked_app redaction started" }
if ($blocked.other.Count -gt 0) {
    $blocked.other | Select-Object -First 20
    throw "$($blocked.other.Count) frame(s) of the recording with SystemSettings.exe on the list show something other than black or the screen before Settings"
}
if ($blocked.black -eq 0) { throw "Settings was in front and the video was never black" }
"all switching checks passed"
