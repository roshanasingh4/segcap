# The tray app, driven the way a user drives it: through the notification
# area icon and its menu, the global pause shortcut and the window, with
# Windows UI Automation and synthetic mouse and key input. The tray menu
# is read with the Win32 menu calls (UI Automation shows it as an empty
# pane) and its items are clicked with the mouse. What each step did is
# checked on disk: the journal (read with scripts/ci/journal_state.py),
# the segment files (segcap-sim probe), settings.json and the app's log
# (logs\segcap.log in the data folder). The list of what is covered is in
# app/README.md, "Covered by CI".
#
# Used by CI (the tray-windows job) and runnable on a Windows PC with a
# debug build of the app (npx tauri build --debug --no-bundle in app/) and
# segcap-sim (cargo build --release -p segcap-core):
#   powershell -File scripts/ci-tray.ps1 -Fresh
# -Fresh deletes %APPDATA%\segcap and %LOCALAPPDATA%\segcap-data first:
# the settings and every local recording of this user. Without it the
# script refuses to run where either exists.
#
# Windows PowerShell 5.1: UI Automation (System.Windows.Automation) ships
# with it, so nothing is downloaded.
param(
    [string]$App = "",
    [string]$Sim = "",
    [string]$Out = "$env:TEMP\segcap-tray",
    [string]$Python = "python",
    # The longest video_gap allowed around an opening of the app's window
    # while it records (see Window-Open-Gaps).
    [int]$MaxOpenGapMs = 250,
    [switch]$Fresh
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
if (-not $App) { $App = Join-Path $root "app\src-tauri\target\debug\segcap-app.exe" }
if (-not $Sim) { $Sim = Join-Path $root "target\release\segcap-sim.exe" }
foreach ($exe in @($App, $Sim)) {
    if (-not (Test-Path -LiteralPath $exe)) { throw "missing $exe" }
}
$journalState = Join-Path $root "scripts\ci\journal_state.py"
$config = Join-Path $env:APPDATA "segcap"
$data = Join-Path $env:LOCALAPPDATA "segcap-data"
foreach ($dir in @($config, $data, (Join-Path $env:LOCALAPPDATA "segcap"))) {
    if (Test-Path -LiteralPath $dir) {
        if (-not $Fresh) { throw "$dir exists; run with -Fresh to delete it (settings and local recordings) and test from a fresh install" }
        Remove-Item -Recurse -Force -LiteralPath $dir
    }
}
Remove-Item -Recurse -Force $Out -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $Out | Out-Null

Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -Namespace SegcapTray -Name Native -MemberDefinition @"
[DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
[DllImport("user32.dll")] public static extern void mouse_event(uint flags, int dx, int dy, uint data, System.UIntPtr extra);
[DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, System.UIntPtr extra);
"@

$AE = [System.Windows.Automation.AutomationElement]
$Scope = [System.Windows.Automation.TreeScope]
$CT = [System.Windows.Automation.ControlType]
$TrueCond = [System.Windows.Automation.Condition]::TrueCondition

$script:failures = 0
$script:proc = $null
$script:covered = New-Object System.Collections.Generic.List[string]

function Step([string]$what) { "" ; "== $what" }
function Covered([string]$what) { $script:covered.Add($what); "ok: $what" }

function Wait-Until([scriptblock]$cond, [int]$seconds, [string]$what) {
    $deadline = (Get-Date).AddSeconds($seconds)
    while ($true) {
        $v = & $cond
        if ($v) { return $v }
        if ((Get-Date) -gt $deadline) { throw "timed out after $seconds s: $what" }
        Start-Sleep -Milliseconds 250
    }
}

function Journal {
    $raw = & $Python -I $journalState $data
    if ($LASTEXITCODE -ne 0) { throw "journal_state.py failed" }
    $raw | ConvertFrom-Json
}
function Sessions-In([string]$state) { @((Journal).sessions | Where-Object state -eq $state) }
function Segment-Files { @(Get-ChildItem -Recurse -LiteralPath $data -Filter "seg_*.mp4" -ErrorAction SilentlyContinue) }

# --- input ------------------------------------------------------------------

function Click-At([int]$x, [int]$y, [string]$button = "left") {
    [void][SegcapTray.Native]::SetCursorPos($x, $y)
    Start-Sleep -Milliseconds 150
    $down, $up = if ($button -eq "right") { 0x0008, 0x0010 } else { 0x0002, 0x0004 }
    [SegcapTray.Native]::mouse_event($down, 0, 0, 0, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds 60
    [SegcapTray.Native]::mouse_event($up, 0, 0, 0, [UIntPtr]::Zero)
}
function Click-Element($el, [string]$button = "left") {
    $r = $el.Current.BoundingRectangle
    if ($r.IsEmpty -or $r.Width -le 0) { throw "'$($el.Current.Name)' has no place on the screen" }
    Click-At ([int]($r.X + $r.Width / 2)) ([int]($r.Y + $r.Height / 2)) $button
}
function Press-Keys([byte[]]$vks) {
    foreach ($vk in $vks) { [SegcapTray.Native]::keybd_event($vk, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 30 }
    [array]::Reverse($vks)
    foreach ($vk in $vks) { [SegcapTray.Native]::keybd_event($vk, 0, 2, [UIntPtr]::Zero); Start-Sleep -Milliseconds 30 }
}

# --- the notification area --------------------------------------------------

# Top-level windows that hold notification area icons: the taskbar, and
# the overflow flyout (Windows 10 and Windows 11 class names).
$trayHosts = @("Shell_TrayWnd", "NotifyIconOverflowWindow", "TopLevelWindowForOverflowXamlIsland")

function Find-TrayIcon {
    foreach ($cls in $trayHosts) {
        $hostEls = $AE::RootElement.FindAll($Scope::Children, (New-Object System.Windows.Automation.PropertyCondition($AE::ClassNameProperty, $cls)))
        foreach ($h in $hostEls) {
            foreach ($b in $h.FindAll($Scope::Descendants, (New-Object System.Windows.Automation.PropertyCondition($AE::ControlTypeProperty, $CT::Button)))) {
                # "segcap:", the tooltip: the window's taskbar button
                # ("segcap - 1 running window") is not the tray icon.
                if ($b.Current.Name -like "segcap:*" -and -not $b.Current.BoundingRectangle.IsEmpty) { return $b }
            }
        }
    }
    return $null
}
function Find-Chevron {
    $taskbar = $AE::RootElement.FindFirst($Scope::Children, (New-Object System.Windows.Automation.PropertyCondition($AE::ClassNameProperty, "Shell_TrayWnd")))
    if (-not $taskbar) { return $null }
    foreach ($b in $taskbar.FindAll($Scope::Descendants, (New-Object System.Windows.Automation.PropertyCondition($AE::ControlTypeProperty, $CT::Button)))) {
        $n = $b.Current.Name
        if ($n -match "hidden icons|Notification Chevron") { return $b }
    }
    return $null
}
# Whether the overflow flyout is open on the screen.
function Overflow-Open {
    foreach ($cls in @("NotifyIconOverflowWindow", "TopLevelWindowForOverflowXamlIsland")) {
        $w = $AE::RootElement.FindFirst($Scope::Children, (New-Object System.Windows.Automation.PropertyCondition($AE::ClassNameProperty, $cls)))
        if ($w -and -not $w.Current.IsOffscreen -and -not $w.Current.BoundingRectangle.IsEmpty) { return $true }
    }
    return $false
}
# The icon on the screen: in the notification area, or in the overflow
# flyout, which is opened for it when the icon is there.
function Get-TrayIcon {
    $icon = Find-TrayIcon
    if ($icon) { return $icon }
    if (-not (Overflow-Open)) {
        $chevron = Find-Chevron
        if ($chevron) {
            Click-Element $chevron
            Start-Sleep -Milliseconds 800
        }
    }
    return Find-TrayIcon
}
# The icon's tooltip. The notification area of Windows 11 (and Server
# 2025) names the icon after its first tooltip and appends the current
# one ("segcap: not recording segcap: recording 00:01:00"), so the
# current tooltip is the text from the last "segcap:" on.
function Tray-Tooltip {
    $icon = Get-TrayIcon
    if (-not $icon) { return $null }
    $name = $icon.Current.Name
    $at = $name.LastIndexOf("segcap:")
    if ($at -lt 0) { return $name }
    return $name.Substring($at)
}
function Dump-Tree($el, [int]$depth, [int]$max) {
    if ($depth -gt $max) { return }
    $c = $el.Current
    ("  " * $depth) + "$($c.ControlType.ProgrammaticName) class='$($c.ClassName)' name='$($c.Name)' rect=$($c.BoundingRectangle)"
    foreach ($child in $el.FindAll($Scope::Children, $TrueCond)) { Dump-Tree $child ($depth + 1) $max }
}
function Dump-Tray {
    "notification area as UI Automation sees it:"
    foreach ($cls in $trayHosts) {
        foreach ($h in $AE::RootElement.FindAll($Scope::Children, (New-Object System.Windows.Automation.PropertyCondition($AE::ClassNameProperty, $cls)))) {
            Dump-Tree $h 0 12
        }
    }
}

# The open popup menu. UI Automation shows a tray popup menu ("#32768")
# on the hosted runner as an empty pane, without its items, so the menu
# is read with the Win32 menu calls instead (the same menu handle and
# item rectangles Windows itself uses), and its items are still clicked
# with the mouse where they are on the screen.
Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
namespace SegcapTray {
  public class MenuItemInfo { public string Name; public bool Enabled; public int X; public int Y; }
  public static class Menus {
    [StructLayout(LayoutKind.Sequential)] struct RECT { public int Left, Top, Right, Bottom; }
    delegate bool EnumProc(IntPtr hwnd, IntPtr lp);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr lp);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] static extern IntPtr SendMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] static extern int GetMenuItemCount(IntPtr m);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetMenuString(IntPtr m, uint item, StringBuilder s, int n, uint flags);
    [DllImport("user32.dll")] static extern uint GetMenuState(IntPtr m, uint item, uint flags);
    [DllImport("user32.dll")] static extern bool GetMenuItemRect(IntPtr h, IntPtr m, uint item, out RECT r);
    const uint MN_GETHMENU = 0x01E1, MF_BYPOSITION = 0x400, MF_GRAYED = 0x1, MF_DISABLED = 0x2, MF_SEPARATOR = 0x800;
    public static IntPtr OpenMenu() {
      IntPtr found = IntPtr.Zero;
      EnumWindows((h, lp) => {
        var sb = new StringBuilder(64);
        GetClassName(h, sb, 64);
        if (sb.ToString() == "#32768" && IsWindowVisible(h) && SendMessage(h, MN_GETHMENU, IntPtr.Zero, IntPtr.Zero) != IntPtr.Zero) { found = h; return false; }
        return true;
      }, IntPtr.Zero);
      return found;
    }
    public static MenuItemInfo[] Items(IntPtr hwnd) {
      var list = new List<MenuItemInfo>();
      IntPtr menu = SendMessage(hwnd, MN_GETHMENU, IntPtr.Zero, IntPtr.Zero);
      if (menu == IntPtr.Zero) return list.ToArray();
      int n = GetMenuItemCount(menu);
      for (uint i = 0; i < n; i++) {
        uint state = GetMenuState(menu, i, MF_BYPOSITION);
        if ((state & MF_SEPARATOR) != 0) continue;
        var sb = new StringBuilder(256);
        GetMenuString(menu, i, sb, 256, MF_BYPOSITION);
        RECT r;
        if (!GetMenuItemRect(IntPtr.Zero, menu, i, out r)) continue;
        list.Add(new MenuItemInfo { Name = sb.ToString(), Enabled = (state & (MF_GRAYED | MF_DISABLED)) == 0, X = (r.Left + r.Right) / 2, Y = (r.Top + r.Bottom) / 2 });
      }
      return list.ToArray();
    }
  }
}
"@
function Find-Menu {
    $h = [SegcapTray.Menus]::OpenMenu()
    if ($h -eq [IntPtr]::Zero) { return $null }
    $items = [SegcapTray.Menus]::Items($h)
    if ($items.Count -ge 3) { return , $items }
    return $null
}
function Dump-Menus {
    $h = [SegcapTray.Menus]::OpenMenu()
    if ($h -eq [IntPtr]::Zero) { "no popup menu is open"; return }
    "open popup menu: " + ((@([SegcapTray.Menus]::Items($h)) | ForEach-Object { "$($_.Name) (enabled $($_.Enabled)) at $($_.X),$($_.Y)" }) -join "; ")
}
# Right-clicks the tray icon and returns the menu's items.
function Open-TrayMenu {
    $icon = Get-TrayIcon
    if (-not $icon) { Dump-Tray; throw "the segcap icon is not in the notification area" }
    Click-Element $icon "right"
    try {
        $items = Wait-Until { Find-Menu } 10 "the tray menu to open"
    } catch {
        Dump-Menus
        throw
    }
    return , @($items)
}
function Menu-Names($items) { @($items | ForEach-Object { $_.Name }) }
function Close-Menu {
    if (Find-Menu) { Press-Keys ([byte[]]@(0x1B)) }
    Wait-Until { -not (Find-Menu) } 5 "the tray menu to close" | Out-Null
}
# Opens the tray menu, checks its first item reads $expectFirst, and
# clicks the item named $click (by mouse, where it is on the screen).
function Tray-Command([string]$click, [string]$expectFirst) {
    $items = Open-TrayMenu
    $names = Menu-Names $items
    "tray menu: $($names -join ' | ')"
    if ($expectFirst -and $names[0] -ne $expectFirst) { Close-Menu; throw "the tray menu's first item reads '$($names[0])', expected '$expectFirst'" }
    foreach ($want in @("Show segcap", "Quit segcap")) {
        if ($names -notcontains $want) { Close-Menu; throw "the tray menu has no '$want' item" }
    }
    $item = $items | Where-Object { $_.Name -eq $click } | Select-Object -First 1
    if (-not $item) { Close-Menu; throw "the tray menu has no '$click' item" }
    if (-not $item.Enabled) { Close-Menu; throw "'$click' is disabled" }
    Click-At $item.X $item.Y
    Wait-Until { -not (Find-Menu) } 5 "the tray menu to close after the click" | Out-Null
}

# --- the app and its window -------------------------------------------------

function App-Processes { @(Get-Process -Name "segcap-app" -ErrorAction SilentlyContinue) }
function Find-Window {
    $p = $script:proc
    if (-not $p) { return $null }
    $cond = New-Object System.Windows.Automation.AndCondition(
        (New-Object System.Windows.Automation.PropertyCondition($AE::ProcessIdProperty, $p.Id)),
        (New-Object System.Windows.Automation.PropertyCondition($AE::ControlTypeProperty, $CT::Window)))
    @($AE::RootElement.FindAll($Scope::Children, $cond) | Where-Object { $_.Current.Name -eq "segcap" })
}
function Wait-Window([string]$why) {
    $w = Wait-Until { $all = @(Find-Window); if ($all.Count -ge 1) { , $all } } 30 "the window to open ($why)"
    if ($w.Count -ne 1) { throw "$($w.Count) windows are open after $why, expected one" }
    return $w[0]
}
function Close-Window {
    $w = @(Find-Window)
    foreach ($x in $w) {
        $x.GetCurrentPattern([System.Windows.Automation.WindowPattern]::Pattern).Close()
    }
    Wait-Until { @(Find-Window).Count -eq 0 } 15 "the window to close" | Out-Null
}
# The window's page, as its accessibility tree shows it: the names of its
# buttons.
function Window-Buttons($w) {
    @($w.FindAll($Scope::Descendants, (New-Object System.Windows.Automation.PropertyCondition($AE::ControlTypeProperty, $CT::Button))) | ForEach-Object { $_.Current.Name })
}
function Assert-WindowShows([string]$button, [string]$why) {
    $w = Wait-Window $why
    try {
        Wait-Until { (Window-Buttons $w) -contains $button } 30 "the window to show a '$button' button" | Out-Null
    } catch {
        "buttons in the window: $((Window-Buttons $w) -join ' | ')"
        throw "after $why the window does not show '$button'"
    }
}
function WebView-Descendants([int]$appPid) {
    $all = @(Get-CimInstance Win32_Process -Property ProcessId, ParentProcessId, Name)
    $found = @()
    $frontier = @($appPid)
    while ($frontier.Count -gt 0) {
        $next = @()
        foreach ($p in $frontier) {
            foreach ($c in $all | Where-Object ParentProcessId -eq $p) { $found += $c; $next += $c.ProcessId }
        }
        $frontier = $next
    }
    @($found | Where-Object Name -eq "msedgewebview2.exe")
}

# What the app shows when something fails: the tray, the menu, the
# tooltip, the text of any window it has open, and the journal.
function Dump-Diagnostics {
    Dump-Tray
    Dump-Menus
    $icon = Get-TrayIcon
    if ($icon) { "tray icon name: '$($icon.Current.Name)'" }
    foreach ($w in @(Find-Window)) {
        "window text:"
        foreach ($t in $w.FindAll($Scope::Descendants, $TrueCond)) {
            $n = $t.Current.Name
            if ($n) { "  [$($t.Current.ControlType.ProgrammaticName)] $n" }
        }
    }
    "journal: $(& $Python -I $journalState $data)"
    if (Test-Path -LiteralPath (Join-Path $config "settings.json")) { "settings.json: $(Get-Content -Raw -LiteralPath (Join-Path $config 'settings.json'))" }
    "processes: $((App-Processes | ForEach-Object { $_.Id }) -join ', ')"
}
# settings.json, or the defaults that apply while there is none (a fresh
# install writes it at the first change).
function Read-Settings {
    $path = Join-Path $config "settings.json"
    if (-not (Test-Path -LiteralPath $path)) { return [pscustomobject]@{ input_logging = $true; defaults = $true } }
    Get-Content -LiteralPath $path -Raw | ConvertFrom-Json
}
function Events-Of($session) {
    @($session.segments | Where-Object state -ne "recording" | ForEach-Object {
        Get-Content -LiteralPath $_.events_path -ErrorAction SilentlyContinue | Where-Object { $_.Trim().StartsWith("{") } | ForEach-Object { $_ | ConvertFrom-Json }
    })
}
function Sealed-Count($session) { @($session.segments | Where-Object state -eq "sealed").Count }
# Windows PowerShell 5.1 gives a single object from JSON no Count: every
# list is made an array with @() before it is counted.
function Current-Session { $s = @(Sessions-In "recording"); if ($s.Count -eq 1) { $s[0] } }

# The app's log file (app/README.md, "The log file"): it exists, it says
# that each of these sessions started and stopped, and it holds no
# window title.
$appLog = Join-Path $data "logs\segcap.log"
function Assert-Log([string]$label, [string[]]$sessionIds, [string[]]$alsoLines) {
    if (-not (Test-Path -LiteralPath $appLog)) { throw "${label}: the app log $appLog does not exist" }
    $lines = @(Get-Content -LiteralPath $appLog)
    foreach ($id in $sessionIds) {
        $started = @($lines | Where-Object { $_ -match ": recording started( |$)" -and $_.Contains("session=$id") })
        $stopped = @($lines | Where-Object { $_ -match ": recording stopped( |$)" -and $_.Contains("session=$id") })
        if ($started.Count -ne 1) { $lines | Select-Object -Last 40; throw "${label}: the app log has $($started.Count) 'recording started' lines for session $id, expected one" }
        if ($stopped.Count -ne 1) { $lines | Select-Object -Last 40; throw "${label}: the app log has $($stopped.Count) 'recording stopped' lines for session $id, expected one" }
        "${label}: app log: $($started[0])"
        "${label}: app log: $($stopped[0])"
    }
    foreach ($want in $alsoLines) {
        if (-not @($lines | Where-Object { $_.Contains($want) }).Count) { $lines | Select-Object -Last 40; throw "${label}: the app log has no line with '$want'" }
    }
    $titles = @($lines | Where-Object { $_ -match "title=(?!\[withheld\])" })
    if ($titles.Count -gt 0) { $titles | Select-Object -First 3; throw "${label}: the app log holds a window title" }
    # The user's name never appears: paths are written with the profile
    # folders as %USERPROFILE%, %LOCALAPPDATA%, ... and any other user's
    # folder as [user].
    $named = @($lines | Where-Object { $_ -match '(?i)[a-z]:\\+users\\+(?!\[user\])[^\\"]' -or ($env:USERNAME.Length -ge 3 -and $_.IndexOf($env:USERNAME, [StringComparison]::OrdinalIgnoreCase) -ge 0) })
    if ($named.Count -gt 0) { $named | Select-Object -First 3; throw "${label}: the app log names the user ($env:USERNAME) or a folder under C:\Users" }
    if (-not @($lines | Where-Object { $_.Contains("data_dir=%LOCALAPPDATA%\segcap-data") }).Count) { $lines | Select-Object -Last 40; throw "${label}: the app log does not give the data folder as %LOCALAPPDATA%\segcap-data" }
    "${label}: app log $appLog, $($lines.Count) lines, $((Get-Item -LiteralPath $appLog).Length) bytes"
}

# The gaps in the video around each opening of the app's window while
# it recorded session $sessionId. The window is excluded from the capture
# (WDA_EXCLUDEFROMCAPTURE) and hosts a WebView2 page; on a laptop with an
# integrated GPU opening it was seen to hold the video up for about 2.3 s
# every time (whether as a declared video_gap or as the same frame
# repeated is not known; only the first is measured here). An opening is
# where the recording's own events show the app's window coming to the
# front: a focus_change to segcap-app after one to something else. The
# app's other windows count as well (the hidden window that owns the
# tray menu is in front while the menu is used), and an opening while
# another window of the app is in front is not counted. The session's
# first focus_change is not an opening: it says what was in front when
# the recording started, whose own start-up gaps are not the window's.
# Its stall is the
# largest video_gap that overlaps the time from 3 s before that (the
# window is created before it is shown) to 5 s after it (the page loads
# after it is shown). The largest gap anywhere else in the session is the
# baseline.
function Window-Open-Gaps([string]$sessionId) {
    $s = @((Journal).sessions | Where-Object id -eq $sessionId)[0]
    $events = @(Events-Of $s | Sort-Object { [int64]$_.t_hns })
    $gaps = @($events | Where-Object type -eq "video_gap" | ForEach-Object {
            [pscustomobject]@{ from = $_.start_hns / 1e4; to = ($_.start_hns + $_.duration_hns) / 1e4; ms = $_.duration_hns / 1e4 }
        })
    $opens = New-Object System.Collections.Generic.List[double]
    $wasOurs = $null
    foreach ($e in $events) {
        if ($e.type -ne "focus_change") { continue }
        $ours = "$($e.app)" -like "segcap-app*"
        if ($ours -and $wasOurs -eq $false) { $opens.Add($e.t_hns / 1e4) }
        $wasOurs = $ours
    }
    $near = New-Object System.Collections.Generic.HashSet[int]
    $rows = @(foreach ($t in $opens) {
            $largest = 0
            for ($k = 0; $k -lt $gaps.Count; $k++) {
                $g = $gaps[$k]
                if ($g.to -ge $t - 3000 -and $g.from -le $t + 5000) { [void]$near.Add($k); if ($g.ms -gt $largest) { $largest = $g.ms } }
            }
            [pscustomobject]@{ at_ms = $t; largest_ms = $largest }
        })
    $baseline = 0
    for ($k = 0; $k -lt $gaps.Count; $k++) { if (-not $near.Contains($k) -and $gaps[$k].ms -gt $baseline) { $baseline = $gaps[$k].ms } }
    [pscustomobject]@{ opens = $rows; gaps = $gaps; baseline_ms = $baseline }
}

function Assert-AllSealed([string]$label) {
    $j = Journal
    foreach ($s in $j.sessions) {
        if ($s.state -ne "stopped") { throw "${label}: session $($s.id) is '$($s.state)' in the journal, expected 'stopped'" }
        if ($s.segments.Count -eq 0) { throw "${label}: session $($s.id) has no segments" }
        foreach ($g in $s.segments) {
            if ($g.state -ne "sealed" -or -not $g.sha256) { throw "${label}: segment $($g.idx) of $($s.id) is '$($g.state)' (sha256 '$($g.sha256)'), expected sealed with a checksum" }
            if (-not $g.on_disk) { throw "${label}: $($g.path) is in the journal but not on disk" }
            $p = & $Sim probe $g.path | ConvertFrom-Json
            if ($LASTEXITCODE -ne 0) { throw "${label}: probe failed for $($g.path)" }
            $len = (Get-Item -LiteralPath $g.path).Length
            if ($p.complete_len -ne $len -or $len -ne $g.size_bytes) { throw "${label}: $($g.path) is $len bytes, complete to $($p.complete_len), journal says $($g.size_bytes)" }
            if ($p.video_samples -le 0) { throw "${label}: $($g.path) has no video" }
        }
        "${label}: session $($s.id): stopped, $($s.segments.Count) segments sealed, complete and hashed"
    }
}

try {
    Step "start the app"
    $script:proc = Start-Process -FilePath $App -PassThru -RedirectStandardOutput "$Out\app.out" -RedirectStandardError "$Out\app.err"
    $null = $script:proc.Handle
    $icon = Wait-Until { Get-TrayIcon } 60 "the tray icon to appear"
    "tray icon: '$($icon.Current.Name)' at $($icon.Current.BoundingRectangle)"
    $tip = Tray-Tooltip
    if ($tip -notlike "segcap: not recording*") { throw "the tooltip reads '$tip', expected 'segcap: not recording'" }
    $null = Wait-Window "start"
    Covered "starts, shows its window and a tray icon reading 'segcap: not recording'"

    Step "close the window: the app stays in the tray, its webview processes exit"
    $webviews = WebView-Descendants $script:proc.Id
    "webview processes while the window is open: $($webviews.Count)"
    if ($webviews.Count -eq 0) { throw "no msedgewebview2.exe belongs to segcap while its window is open: nothing to check" }
    Close-Window
    Wait-Until { (WebView-Descendants $script:proc.Id).Count -eq 0 } 30 "the webview processes to exit" | Out-Null
    Start-Sleep -Seconds 2
    if ($script:proc.HasExited) { throw "the app exited when its window closed" }
    if (-not (Get-TrayIcon)) { throw "the tray icon is gone after the window closed" }
    Covered "closing the window keeps the app in the tray and ends its msedgewebview2 processes"

    Step "start recording from the tray menu"
    Tray-Command "Start recording" "Start recording"
    $session = Wait-Until { Current-Session } 60 "a session in state 'recording' in the journal"
    "journal: session $($session.id) recording"
    $session = Wait-Until { $s = Current-Session; if ($s -and (Sealed-Count $s) -ge 2) { $s } } 60 "two sealed segments"
    $tip = Wait-Until { $t = Tray-Tooltip; if ($t -like "segcap: recording*") { $t } } 10 "the tooltip to say recording"
    "tooltip: '$tip'; segments sealed: $(Sealed-Count $session)"
    Covered "Start recording in the tray menu starts a session (journal: recording, segments sealed)"

    Step "the tray menu while recording"
    Tray-Command "Show segcap" "Stop recording"
    Assert-WindowShows "Stop recording" "Show segcap while recording"
    Covered "while recording the tray menu offers Stop recording, and Show segcap opens a window that shows the recording"

    Step "close the window while recording: recording continues"
    $before = Sealed-Count (Current-Session)
    Close-Window
    Wait-Until { (WebView-Descendants $script:proc.Id).Count -eq 0 } 30 "the webview processes to exit while recording" | Out-Null
    Wait-Until { $s = Current-Session; $s -and (Sealed-Count $s) -ge $before + 2 } 30 "two more sealed segments with the window closed" | Out-Null
    Covered "recording continues with the window closed, and its webview processes exit"

    Step "pause and resume input logging with the shortcut (Ctrl+Shift+F9), window closed"
    if (-not (Read-Settings).input_logging) { throw "input logging is off before the shortcut was pressed" }
    Press-Keys @(0x11, 0x10, 0x78)
    Wait-Until { -not (Read-Settings).input_logging } 10 "settings.json to say input logging is paused" | Out-Null
    $tip = Wait-Until { $t = Tray-Tooltip; if ($t -like "*input logging paused*") { $t } } 10 "the tooltip to say input logging is paused"
    "tooltip: '$tip'"
    $pausedAt = Sealed-Count (Current-Session)
    Wait-Until { $s = Current-Session; $s -and (Sealed-Count $s) -ge $pausedAt + 1 } 30 "a segment sealed while paused" | Out-Null
    Press-Keys @(0x11, 0x10, 0x78)
    Wait-Until { (Read-Settings).input_logging } 10 "settings.json to say input logging is on again" | Out-Null
    $tip = Wait-Until { $t = Tray-Tooltip; if ($t -like "segcap: recording*" -and $t -notlike "*paused*") { $t } } 10 "the tooltip to drop 'input logging paused'"
    "tooltip: '$tip'"
    $resumedAt = Sealed-Count (Current-Session)
    $session = Wait-Until { $s = Current-Session; if ($s -and (Sealed-Count $s) -ge $resumedAt + 1) { $s } } 30 "a segment sealed after resuming"
    $toggles = @(Events-Of $session | Where-Object type -eq "input_logging" | ForEach-Object { $_.enabled })
    "input_logging events in the recording: $($toggles -join ', ')"
    if (($toggles -join ",") -notmatch "False,True") { throw "the recording's events do not show input logging paused and then resumed (got: $($toggles -join ', '))" }
    Covered "the pause shortcut pauses and resumes input logging with the window closed (settings, tooltip and input_logging events)"

    Step "a second instance"
    $second = Start-Process -FilePath $App -PassThru
    $null = $second.Handle
    if (-not $second.WaitForExit(20000)) { Stop-Process -Id $second.Id -Force; throw "the second instance is still running after 20 s" }
    "second instance exited with code $($second.ExitCode)"
    Assert-WindowShows "Stop recording" "a second launch"
    $procs = App-Processes
    if ($procs.Count -ne 1 -or $procs[0].Id -ne $script:proc.Id) { throw "$($procs.Count) segcap-app processes run after a second launch, expected only the first" }
    $rec = @(Sessions-In "recording")
    if ($rec.Count -ne 1 -or $rec[0].id -ne $session.id) { throw "the journal has $($rec.Count) recording sessions after a second launch, expected the first one only" }
    Covered "a second launch exits, starts no second recorder and shows the running app's window"

    Step "the tray icon's left click, twice quickly: one window"
    Close-Window
    $icon = Get-TrayIcon
    Click-Element $icon
    Start-Sleep -Milliseconds 150
    $icon = Get-TrayIcon
    Click-Element $icon
    Start-Sleep -Seconds 3
    Assert-WindowShows "Stop recording" "two left clicks on the tray icon"
    Close-Window
    Covered "a left click on the tray icon opens the window; two quick clicks open one window"

    Step "stop recording from the tray menu"
    Tray-Command "Stop recording" "Stop recording"
    Wait-Until { @(Sessions-In "recording").Count -eq 0 -and @(Sessions-In "stopped").Count -eq 1 } 30 "the journal to show the session stopped" | Out-Null
    $tip = Wait-Until { $t = Tray-Tooltip; if ($t -like "segcap: not recording*") { $t } } 10 "the tooltip to say not recording"
    "tooltip: '$tip'"
    $files = (Segment-Files).Count
    Start-Sleep -Seconds 6
    if ((Segment-Files).Count -ne $files) { throw "segment files keep appearing after Stop" }
    Assert-AllSealed "after Stop"
    $openGaps = Window-Open-Gaps $session.id
    "video_gap events in session $($session.id): $($openGaps.gaps.Count)"
    $openGaps.gaps | ForEach-Object { "{0,9:n0} ms  gap of {1,6:n0} ms" -f $_.from, $_.ms }
    if (Test-Path -LiteralPath $appLog) {
        "the app log's slow frame slots and gaps:"
        Get-Content -LiteralPath $appLog | Where-Object { $_ -match "frame slot took long|video gap|blocked" } | Select-Object -Last 40
    }
    $script:openReport = New-Object System.Collections.Generic.List[string]
    foreach ($o in $openGaps.opens) { $script:openReport.Add(("a window of the app came to the front at {0:n0} ms: largest video_gap around it {1:n0} ms" -f $o.at_ms, $o.largest_ms)) }
    $script:openMax = ($openGaps.opens | Measure-Object -Property largest_ms -Maximum).Maximum
    $script:openReport.Add(("largest video_gap around a window of the app coming to the front: {0:n0} ms over {1} time(s); anywhere else in the session: {2:n0} ms (limit {3} ms)" -f $script:openMax, @($openGaps.opens).Count, $openGaps.baseline_ms, $MaxOpenGapMs))
    $script:openReport | ForEach-Object { "window open while recording: $_" }
    if (@($openGaps.opens).Count -lt 2) { throw "the recording shows the app's window coming to the front $(@($openGaps.opens).Count) time(s) while it recorded, expected at least two (Show segcap, a second launch, the tray icon's left click); the stall around an opening was not measured" }
    Covered ("opening the window while recording: the largest video_gap around an opening was measured ({0:n0} ms)" -f $script:openMax)
    Covered "Stop recording in the tray menu stops the session (journal: stopped, every segment sealed and hashed, no new files)"
    Assert-Log "after Stop" @($session.id) @(": segcap started", ": session created", ": segment sealed")
    Covered "the app log (logs\segcap.log in the data folder) says the session started and stopped, and holds no window title and not the user's name"

    Step "start again, then quit from the tray menu while recording"
    Tray-Command "Start recording" "Start recording"
    Wait-Until { $s = Current-Session; $s -and (Sealed-Count $s) -ge 1 } 60 "the second session to seal a segment" | Out-Null
    Tray-Command "Quit segcap" "Stop recording"
    if (-not $script:proc.WaitForExit(30000)) { throw "the app is still running 30 s after Quit" }
    "app exited with code $($script:proc.ExitCode)"
    if ($script:proc.ExitCode -ne 0) { throw "the app exited with code $($script:proc.ExitCode) after Quit" }
    if ((App-Processes).Count -ne 0) { throw "a segcap-app process is left after Quit" }
    Assert-AllSealed "after Quit"
    $all = @((Journal).sessions)
    $stopped = $all.Count
    if ($stopped -ne 2) { throw "expected two sessions in the journal, found $stopped" }
    Assert-Log "after Quit" @($all | ForEach-Object { $_.id }) @(": segcap exiting")
    Covered "after Quit the app log has the start and stop of both sessions and the app's exit"
    $recovery = & $Sim recover --data-dir $data | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) { throw "segcap-sim recover failed" }
    if (@($recovery.sessions_interrupted).Count -ne 0) { throw "crash recovery found an interrupted session after Quit" }
    # Gone from the taskbar and from the open overflow flyout.
    Wait-Until { -not (Get-TrayIcon) -and ((Overflow-Open) -or -not (Find-Chevron)) } 10 "the tray icon to go away" | Out-Null
    Covered "Quit while recording seals the tail and exits with code 0 (journal: stopped, no recovery needed, tray icon gone)"

    Step "launch again; start from the tray with the window open on enrollment"
    # Not enrolled and idle: the window opens on the enrollment page by
    # itself. A recording started from the tray while it is open must
    # take it to the recording, without the window being reopened.
    $script:proc = Start-Process -FilePath $App -PassThru -RedirectStandardOutput "$Out\app2.out" -RedirectStandardError "$Out\app2.err"
    $null = $script:proc.Handle
    Wait-Until { Get-TrayIcon } 60 "the tray icon to appear again" | Out-Null
    Assert-WindowShows "Record without a server" "the second launch from idle (enrollment page)"
    $opened = @(Find-Window)[0]
    Tray-Command "Start recording" "Start recording"
    Wait-Until { $s = Current-Session; $s -and (Sealed-Count $s) -ge 1 } 60 "the third session to seal a segment" | Out-Null
    Assert-WindowShows "Stop recording" "a recording started from the tray with the window open on enrollment"
    $now = @(Find-Window)
    if ($now.Count -ne 1 -or -not [System.Windows.Automation.Automation]::Compare($now[0], $opened)) { throw "the window was replaced; expected the one that was open to follow the recording" }
    Tray-Command "Quit segcap" "Stop recording"
    if (-not $script:proc.WaitForExit(30000)) { throw "the app is still running 30 s after the second Quit" }
    if ($script:proc.ExitCode -ne 0) { throw "the app exited with code $($script:proc.ExitCode) after the second Quit" }
    Assert-AllSealed "after the second Quit"
    $sessions = @((Journal).sessions).Count
    if ($sessions -ne 3) { throw "expected three sessions in the journal, found $sessions" }
    Covered "a window open on the enrollment page follows a recording started from the tray (shows its Stop button), and Quit seals it"

    ""
    "all tray checks passed:"
    $script:covered | ForEach-Object { "  - $_" }
    if ($env:GITHUB_STEP_SUMMARY) {
        Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY -Value "### Tray app (UI Automation)"
        $script:covered | ForEach-Object { Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY -Value "- $_" }
        Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY -Value "#### The window opened while recording"
        $script:openReport | ForEach-Object { Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY -Value "- $_" }
    }
    # Checked last, so that everything above has run and is in the summary.
    if ($script:openMax -gt $MaxOpenGapMs) { throw ("opening the window while recording held the video up: a video_gap of {0:n0} ms around an opening (limit {1} ms)" -f $script:openMax, $MaxOpenGapMs) }
} catch {
    "FAILED: $($_.Exception.Message)"
    "at: $($_.InvocationInfo.PositionMessage)"
    "checks that passed before:"
    $script:covered | ForEach-Object { "  - $_" }
    try { Dump-Diagnostics } catch { "could not gather diagnostics: $_" }
    throw
} finally {
    $p = $script:proc
    if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
    foreach ($f in @("app.out", "app.err", "app2.out", "app2.err")) {
        if (Test-Path "$Out\$f") { "--- $f (last 40 lines)"; Get-Content "$Out\$f" -Tail 40 }
    }
}
