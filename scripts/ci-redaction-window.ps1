# The window scripts/ci-redaction.ps1 records: a white form with a plain
# text box and a password box. On a fixed schedule it moves the focus,
# renames itself to a title that is on the recorder's blocklist and back,
# and types three letters in every phase (A, B, C, D, E), so the event
# stream shows which phase each recorded or missing key belongs to.
# Every step is written to -Log with whether the form was the foreground
# window at that moment.
#
# With -HoldSeconds the form does none of that. It only stays in front,
# with the focus in the plain text box, until the file -StopFile exists
# or the time is up, and notes once per second whether it still is the
# foreground window. scripts/ci-capture.ps1 and the benchmark step use it
# so that what they record is a real window and not the black frames of
# "no window that can be named is in front". If the form cannot take the
# foreground at all (five tries, 300 ms apart) it notes "no-foreground"
# and exits with code 3: that is a fact about the machine, and the caller
# reports it as one instead of recording.
param(
    [Parameter(Mandatory)][string]$Log,
    [int]$HoldSeconds = 0,
    [string]$StopFile = ""
)
$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type -Namespace SegcapCi -Name Win -MemberDefinition @"
[DllImport("user32.dll")] public static extern void keybd_event(byte bVk, byte bScan, uint dwFlags, System.UIntPtr dwExtraInfo);
[DllImport("user32.dll")] public static extern System.IntPtr GetForegroundWindow();
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(System.IntPtr hWnd);
[DllImport("user32.dll")] public static extern bool BringWindowToTop(System.IntPtr hWnd);
[DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(System.IntPtr hWnd, System.IntPtr processId);
[DllImport("user32.dll")] public static extern bool AttachThreadInput(uint idAttach, uint idAttachTo, bool fAttach);
[DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
"@

$form = New-Object System.Windows.Forms.Form
$form.Text = "segcap-ci-clear"
$form.StartPosition = [System.Windows.Forms.FormStartPosition]::Manual
$form.Location = New-Object System.Drawing.Point(0, 0)
$form.Size = New-Object System.Drawing.Size(800, 600)
$form.BackColor = [System.Drawing.Color]::White
$form.TopMost = $true
$plain = New-Object System.Windows.Forms.TextBox
$plain.Location = New-Object System.Drawing.Point(20, 20)
$plain.Width = 300
$secret = New-Object System.Windows.Forms.TextBox
$secret.Location = New-Object System.Drawing.Point(20, 60)
$secret.Width = 300
$secret.UseSystemPasswordChar = $true
$form.Controls.Add($plain)
$form.Controls.Add($secret)

$clock = [System.Diagnostics.Stopwatch]::StartNew()

function Tap([byte]$vk) {
    foreach ($i in 1..3) {
        [SegcapCi.Win]::keybd_event($vk, 0, 0, [UIntPtr]::Zero)
        Start-Sleep -Milliseconds 40
        [SegcapCi.Win]::keybd_event($vk, 0, 2, [UIntPtr]::Zero)
        Start-Sleep -Milliseconds 40
    }
}

function Note([string]$phase) {
    $front = [SegcapCi.Win]::GetForegroundWindow() -eq $form.Handle
    $line = @{ phase = $phase; ms = $clock.ElapsedMilliseconds; foreground = $front } | ConvertTo-Json -Compress
    Add-Content -LiteralPath $Log -Value $line
}

$steps = @(
    @{ at = 500; name = "clear"; run = { $form.Activate(); [void]$plain.Focus() } },
    @{ at = 2500; name = "type-plain"; run = { Tap 0x41 } },
    @{ at = 4000; name = "password"; run = { [void]$secret.Focus() } },
    @{ at = 5500; name = "type-password"; run = { Tap 0x42 } },
    @{ at = 7000; name = "plain-again"; run = { [void]$plain.Focus() } },
    @{ at = 8500; name = "type-plain-again"; run = { Tap 0x43 } },
    @{ at = 10000; name = "blocked"; run = { $form.Text = "segcap-ci-blocked" } },
    @{ at = 11500; name = "type-blocked"; run = { Tap 0x44 } },
    @{ at = 14000; name = "clear-again"; run = { $form.Text = "segcap-ci-clear" } },
    @{ at = 15500; name = "type-clear-again"; run = { Tap 0x45 } },
    @{ at = 17500; name = "done"; run = { } }
)
# Take the foreground. Windows refuses SetForegroundWindow to a process
# that is not in front already, unless its thread shares the input state
# of the thread that is.
function Take-Foreground {
    $front = [SegcapCi.Win]::GetForegroundWindow()
    if ($front -eq $form.Handle) { return }
    $own = [SegcapCi.Win]::GetCurrentThreadId()
    $other = 0
    if ($front -ne [IntPtr]::Zero) { $other = [SegcapCi.Win]::GetWindowThreadProcessId($front, [IntPtr]::Zero) }
    $attached = $false
    if ($other -ne 0 -and $other -ne $own) { $attached = [SegcapCi.Win]::AttachThreadInput($own, $other, $true) }
    [void][SegcapCi.Win]::BringWindowToTop($form.Handle)
    [void][SegcapCi.Win]::SetForegroundWindow($form.Handle)
    if ($attached) { [void][SegcapCi.Win]::AttachThreadInput($own, $other, $false) }
    $form.Activate()
}

$script:next = 0
$script:held = $false
$script:nextNote = 1500
$script:tries = 0
$script:nextTry = 500
$script:exitCode = 0
$maxTries = 5
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 50
$timer.Add_Tick({
    if ($HoldSeconds -gt 0) {
        $ms = $clock.ElapsedMilliseconds
        $stop = $ms -ge ($HoldSeconds * 1000) -or ($StopFile -ne "" -and (Test-Path -LiteralPath $StopFile))
        if ($stop) {
            Note "done"
            $timer.Stop()
            $form.Close()
            return
        }
        if (-not $script:held) {
            if ($ms -lt $script:nextTry) { return }
            if ([SegcapCi.Win]::GetForegroundWindow() -eq $form.Handle) {
                $script:held = $true
                $script:nextNote = $ms + 1000
                [void]$plain.Focus()
                Note "clear"
            } elseif ($script:tries -ge $maxTries) {
                Note "no-foreground"
                $script:exitCode = 3
                $timer.Stop()
                $form.Close()
            } else {
                $script:tries++
                $script:nextTry = $ms + 300
                Take-Foreground
            }
        } elseif ($script:held -and $ms -ge $script:nextNote) {
            $script:nextNote += 1000
            # Something else came to the front: take it back, and say so.
            $wasFront = [SegcapCi.Win]::GetForegroundWindow() -eq $form.Handle
            if (-not $wasFront) { Take-Foreground; [void]$plain.Focus() }
            $line = @{ phase = "hold"; ms = $ms; foreground = $wasFront } | ConvertTo-Json -Compress
            Add-Content -LiteralPath $Log -Value $line
        }
        return
    }
    while ($script:next -lt $steps.Count -and $clock.ElapsedMilliseconds -ge $steps[$script:next].at) {
        $step = $steps[$script:next]
        $script:next++
        & $step.run
        Note $step.name
        if ($step.name -eq "done") {
            $timer.Stop()
            $form.Close()
            return
        }
    }
})
$form.Add_Shown({
    # Windows lets a process take the foreground when it was the last to
    # receive input. F15 is a key no application reacts to.
    [SegcapCi.Win]::keybd_event(0x7E, 0, 0, [UIntPtr]::Zero)
    [SegcapCi.Win]::keybd_event(0x7E, 0, 2, [UIntPtr]::Zero)
    Take-Foreground
    $clock.Restart()
    $timer.Start()
})
[System.Windows.Forms.Application]::Run($form)
exit $script:exitCode
