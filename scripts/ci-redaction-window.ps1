# The window scripts/ci-redaction.ps1 records: a white form with a plain
# text box and a password box. On a fixed schedule it moves the focus,
# renames itself to a title that is on the recorder's blocklist and back,
# and types three letters in every phase (A, B, C, D, E), so the event
# stream shows which phase each recorded or missing key belongs to.
# Every step is written to -Log with whether the form was the foreground
# window at that moment.
param([Parameter(Mandatory)][string]$Log)
$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type -Namespace SegcapCi -Name Win -MemberDefinition @"
[DllImport("user32.dll")] public static extern void keybd_event(byte bVk, byte bScan, uint dwFlags, System.UIntPtr dwExtraInfo);
[DllImport("user32.dll")] public static extern System.IntPtr GetForegroundWindow();
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(System.IntPtr hWnd);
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
$script:next = 0
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 50
$timer.Add_Tick({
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
    [void][SegcapCi.Win]::SetForegroundWindow($form.Handle)
    $form.Activate()
    $clock.Restart()
    $timer.Start()
})
[System.Windows.Forms.Application]::Run($form)
