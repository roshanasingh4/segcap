# A window that is left out of the capture, opened while recording: does
# the video keep going? The recorder app's own window is excluded from
# every capture (SetWindowDisplayAffinity with WDA_EXCLUDEFROMCAPTURE, set
# before the window is first shown; see crates/segcap-capture/src/host/
# window.rs). On a laptop with an integrated GPU and a hardware encoder,
# opening that window while recording was seen to hold the video up for
# about 2.3 s every time (whether as a declared video_gap or as the same
# frame repeated is not known). Only a declared video_gap is measured
# here: a capture source that stops delivering new frames repeats the
# last one, which declares nothing.
#
# This script records with segcap-rec and opens a window of its own the
# same way, several times: affinity set when the window's handle is
# created, before it is shown. As a control it opens the same window
# without the affinity just as often. For every open it takes the largest
# video_gap of the recording that overlaps the time from 1 s before the
# open to 3 s after it, and it reports the largest gap anywhere else in
# the recording as the baseline. The run fails when a gap around an
# excluded window's open is longer than -MaxGapMs (250 ms: fifteen frame
# slots at 60 fps, plainly visible).
#
# The app's window (a WebView2 page) is opened the same way by the tray
# job (scripts/ci-tray.ps1), which measures the gaps around it as well.
#
# Used by CI (the capture-windows job), runnable locally after
# cargo build --release -p segcap-capture:
#   powershell -File scripts/ci-excluded-window.ps1
param(
    [string]$Encoder = "sw",
    [int]$Fps = 30,
    [int]$Opens = 4,
    [int]$MaxGapMs = 250,
    [string]$Out = "$env:TEMP\segcap-ci-excluded"
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$rec = Join-Path $root "target\release\segcap-rec.exe"
if (-not (Test-Path -LiteralPath $rec)) { throw "missing $rec (run cargo build --release first)" }
Remove-Item -Recurse -Force $Out -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$Out\logs" | Out-Null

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
using System.Diagnostics;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Threading;
using System.Windows.Forms;
namespace SegcapExcluded {
  public static class Native {
    [DllImport("user32.dll", SetLastError = true)] public static extern bool SetWindowDisplayAffinity(IntPtr h, uint affinity);
    [DllImport("user32.dll")] public static extern bool GetWindowDisplayAffinity(IntPtr h, out uint affinity);
  }
  // A window like the app's: 420 x 640, centred, with the affinity set
  // when its handle is created, before it is first shown.
  public class Probe : Form {
    public const uint WDA_EXCLUDEFROMCAPTURE = 0x11;
    readonly bool exclude;
    public bool Applied;
    public uint Affinity;
    public Probe(bool exclude) {
      this.exclude = exclude;
      Text = exclude ? "segcap-excluded-window" : "segcap-plain-window";
      StartPosition = FormStartPosition.CenterScreen;
      Size = new Size(420, 640);
      BackColor = exclude ? Color.FromArgb(30, 120, 200) : Color.FromArgb(200, 120, 30);
      var label = new Label();
      label.Text = Text;
      label.Dock = DockStyle.Fill;
      label.Font = new Font(FontFamily.GenericSansSerif, 18);
      Controls.Add(label);
    }
    protected override void OnHandleCreated(EventArgs e) {
      base.OnHandleCreated(e);
      if (exclude) Applied = Native.SetWindowDisplayAffinity(Handle, WDA_EXCLUDEFROMCAPTURE);
      uint a; if (Native.GetWindowDisplayAffinity(Handle, out a)) Affinity = a;
    }
  }
  public static class Windows {
    public static readonly Stopwatch Clock = Stopwatch.StartNew();
    static Probe form;
    static Thread thread;
    // Opens a window on a thread of its own and returns once it is shown:
    // the ms (on Clock) the open began and the window was shown.
    public static long[] Open(bool exclude) {
      var shown = new ManualResetEvent(false);
      long began = Clock.ElapsedMilliseconds, at = -1;
      thread = new Thread(() => {
        form = new Probe(exclude);
        form.Shown += (s, e) => { at = Clock.ElapsedMilliseconds; shown.Set(); };
        Application.Run(form);
      });
      thread.SetApartmentState(ApartmentState.STA);
      thread.IsBackground = true;
      thread.Start();
      if (!shown.WaitOne(30000)) return new long[] { began, -1 };
      return new long[] { began, at };
    }
    public static bool Applied() { return form != null && form.Applied; }
    public static uint Affinity() { return form == null ? 0 : form.Affinity; }
    public static void Close() {
      try { form.Invoke((Action)(() => form.Close())); } catch { }
      if (thread != null) thread.Join(10000);
    }
  }
}
"@

function Now { [SegcapExcluded.Windows]::Clock.ElapsedMilliseconds }

$data = "$Out\data"
$seconds = 6 + 2 * $Opens * 5
$recArgs = @("record", "--data-dir", $data, "--seconds", "$seconds", "--fps", "$Fps", "--encoder", $Encoder, "--capture", "auto") | ForEach-Object { Format-Argument $_ }
$opened = New-Object System.Collections.Generic.List[object]
$p = $null
try {
    $p = Start-Process -FilePath $rec -ArgumentList $recArgs -PassThru -NoNewWindow -RedirectStandardOutput "$Out\logs\record.jsonl" -RedirectStandardError "$Out\logs\record.log"
    $deadline = (Now) + 60000
    while (-not (Read-Lines "$Out\logs\record.jsonl" | Where-Object { $_ -match '"event"\s*:\s*"started"' })) {
        if ((Now) -gt $deadline -or $p.HasExited) { Get-Content "$Out\logs\record.log" -Tail 80; throw "the recorder did not start" }
        Start-Sleep -Milliseconds 10
    }
    $sessionZero = Now
    Start-Sleep -Seconds 3
    # Excluded and plain in turn, so that whatever the runner does in the
    # background falls on both alike.
    for ($i = 0; $i -lt 2 * $Opens; $i++) {
        $exclude = ($i % 2) -eq 0
        $t = [SegcapExcluded.Windows]::Open($exclude)
        if ($t[1] -lt 0) { throw "the $(if ($exclude) { 'excluded' } else { 'plain' }) window was not shown within 30 s; nothing was measured" }
        $opened.Add([pscustomobject]@{
                excluded = $exclude
                began_ms = $t[0] - $sessionZero
                shown_ms = $t[1] - $sessionZero
                applied  = [SegcapExcluded.Windows]::Applied()
                affinity = [SegcapExcluded.Windows]::Affinity()
            })
        Start-Sleep -Milliseconds 2500
        [SegcapExcluded.Windows]::Close()
        Start-Sleep -Milliseconds 2500
    }
    if (-not $p.WaitForExit(($seconds + 60) * 1000)) { Stop-Process -Id $p.Id -Force; throw "the recorder did not stop" }
} finally {
    if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
}

$ev = @(Read-Lines "$Out\logs\record.jsonl" | ForEach-Object { $_ | ConvertFrom-Json })
$summary = $ev | Where-Object event -eq "summary" | Select-Object -Last 1
if (-not $summary -or -not $summary.ok) { Get-Content "$Out\logs\record.log" -Tail 80; throw "record failed" }
$sealed = @($ev | Where-Object event -eq "segment_sealed" | Sort-Object index)
$events = @($sealed | ForEach-Object { Read-Lines $_.events_path } | ForEach-Object { $_ | ConvertFrom-Json })
$gaps = @($events | Where-Object type -eq "video_gap" | ForEach-Object {
        [pscustomobject]@{ from = $_.start_hns / 1e4; to = ($_.start_hns + $_.duration_hns) / 1e4; ms = $_.duration_hns / 1e4; frames = $_.dropped_frames }
    })
"video_gap events: $($gaps.Count) in $($sealed.Count) segments"
$gaps | ForEach-Object { "{0,9:n0} ms  gap of {1,6:n0} ms ({2} slots)" -f $_.from, $_.ms, $_.frames }
"== the recorder's log of slow frame slots and gaps"
Get-Content -LiteralPath "$Out\logs\record.log" -ErrorAction SilentlyContinue | Where-Object { $_ -match "frame slot took long|video gap|blocked" }

# The largest gap overlapping [open - 1 s, open + 3 s], per open; the
# largest of the others is the baseline.
$near = New-Object System.Collections.Generic.HashSet[int]
$rows = foreach ($o in $opened) {
    $from = $o.began_ms - 1000; $to = $o.began_ms + 3000
    $largest = 0
    for ($k = 0; $k -lt $gaps.Count; $k++) {
        $g = $gaps[$k]
        if ($g.to -ge $from -and $g.from -le $to) { [void]$near.Add($k); if ($g.ms -gt $largest) { $largest = $g.ms } }
    }
    [pscustomobject]@{ excluded = $o.excluded; at_ms = $o.began_ms; show_ms = $o.shown_ms - $o.began_ms; applied = $o.applied; affinity = $o.affinity; largest_ms = $largest }
}
$baseline = 0
for ($k = 0; $k -lt $gaps.Count; $k++) { if (-not $near.Contains($k) -and $gaps[$k].ms -gt $baseline) { $baseline = $gaps[$k].ms } }

$ex = @($rows | Where-Object excluded)
$plain = @($rows | Where-Object { -not $_.excluded })
$exMax = 0
if ($ex.Count -gt 0) { $exMax = ($ex | Measure-Object -Property largest_ms -Maximum).Maximum }
$plainMax = "none (no plain window was opened)"
if ($plain.Count -gt 0) { $plainMax = "{0:n0} ms" -f ($plain | Measure-Object -Property largest_ms -Maximum).Maximum }
Summary "### A capture-excluded window opened while recording ($Fps fps, encoder $Encoder)"
foreach ($r in $rows) {
    $kind = if ($r.excluded) { "excluded (affinity 0x{0:x}, set before show: {1})" -f $r.affinity, $r.applied } else { "plain (control)" }
    Summary ("- {0} window opened at {1:n0} ms (shown after {2} ms): largest video_gap around it {3:n0} ms" -f $kind, $r.at_ms, $r.show_ms, $r.largest_ms)
}
Summary ("- largest video_gap around an excluded window's open: {0:n0} ms; around a plain window's: {1}; anywhere else: {2:n0} ms (limit {3} ms)" -f $exMax, $plainMax, $baseline, $MaxGapMs)
if ($ex.Count -eq 0) { throw "no excluded window was opened" }
$notApplied = @($ex | Where-Object { -not $_.applied -or $_.affinity -ne 0x11 })
if ($notApplied.Count -gt 0) { throw "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) did not take on $($notApplied.Count) excluded window(s); nothing was measured" }
if ($exMax -gt $MaxGapMs) { throw ("opening a capture-excluded window held the video up: a video_gap of {0:n0} ms around an open (limit {1} ms; plain window: {2}; elsewhere: {3:n0} ms)" -f $exMax, $MaxGapMs, $plainMax, $baseline) }
"excluded window checks passed"
