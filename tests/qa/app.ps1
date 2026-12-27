param([string]$Action, [string]$Arg = '', [string]$Arg2 = '', [switch]$EditControl)
# Drives the Manga Lens window of a QA folder through UI Automation, one action
# per call, for tests/qa/*.mjs (see tests/qa/README.md). Never used by the app.
#   start <MangaLens.exe>        start it and wait for its window
#   pick <file.gguf>             Chọn file GGUF… through the real file dialog
#   press <name pattern>         invoke/select/toggle the first element named like it
#   set <name pattern> <value>   write through ValuePattern (-EditControl searches only edit controls)
#   choose <combo> <item>        open a combo box and click a list item (posted mouse messages)
#   scroll down|up [count]       post mouse-wheel notches to the window
# The app exposes only what its page draws: scroll to a control before press / set.
#   texts                        every element name once, joined with " | "
#   captions                     what each step runs on, one line a step, also when two are the same
#   wait <pattern> <seconds>     until an element named like it exists
#   shot <file.png>              a picture of the window
#   close                        close the window and wait for the process to end
# Patterns are PowerShell -like patterns; keep them ASCII (Vietnamese letters as *).
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Drawing, System.Windows.Forms
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class Capture {
    [StructLayout(LayoutKind.Sequential)] public struct Rect { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hwnd, out Rect rect);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr hwnd, IntPtr hdc, uint flags);
}
'@
$A = [System.Windows.Automation.AutomationElement]
$Tree = [System.Windows.Automation.TreeScope]

# The app this QA run started (harness.mjs passes its PID and start time):
# never another Manga Lens window that happens to be open, such as the user's
# own. A PID alone is not enough: once the QA app has ended, Windows can give
# its number to another process, so the start time must match too.
function Window {
    if (-not $env:MANGA_LENS_QA_PID) { throw 'no QA app: MANGA_LENS_QA_PID is not set (start it first)' }
    if (-not $env:MANGA_LENS_QA_START) { throw 'no QA app: MANGA_LENS_QA_START is not set (start it first)' }
    $process = Get-Process -Id ([int]$env:MANGA_LENS_QA_PID) -ErrorAction SilentlyContinue
    if (-not $process -or "$($process.StartTime.ToFileTimeUtc())" -ne $env:MANGA_LENS_QA_START) { return $null }
    $A::RootElement.FindAll($Tree::Children, [System.Windows.Automation.Condition]::TrueCondition) |
        Where-Object { $_.Current.Name -eq 'Manga Lens' -and $_.Current.ClassName -eq 'Window Class' -and $_.Current.ProcessId -eq [int]$env:MANGA_LENS_QA_PID } |
        Select-Object -First 1
}
# A minimized or shrunk window draws nothing, and Slint then keeps its UI
# Automation tree as it was: later steps would act on, and read, a stale page.
# Fail at once with the state and the time, so a run can be matched with what
# happened on the machine then (charger, display, sleep).
function Shown($window) {
    if (-not $window) { throw 'the QA app window is gone' }
    $state = $window.GetCurrentPattern([System.Windows.Automation.WindowPattern]::Pattern).Current.WindowVisualState
    $r = $window.Current.BoundingRectangle
    if ("$state" -eq 'Minimized' -or $r.Width -lt 200 -or $r.Height -lt 200) {
        throw ('the QA app window is not usable at {0:HH:mm:ss}: {1}, {2}x{3} at {4},{5}' -f (Get-Date), $state, [int]$r.Width, [int]$r.Height, [int]$r.X, [int]$r.Y)
    }
    $window
}
function All($Root) { $Root.FindAll($Tree::Descendants, [System.Windows.Automation.Condition]::TrueCondition) }
function Texts($Root) { ((All $Root) | ForEach-Object { $_.Current.Name } | Where-Object { $_ } | Select-Object -Unique) -join ' | ' }
function Find($Root, [string]$Pattern) {
    $element = (All $Root) | Where-Object { $_.Current.Name -like $Pattern } | Select-Object -First 1
    if (-not $element) { throw "no element like '$Pattern'" }
    $element
}

switch ($Action) {
    'start' {
        $process = Start-Process -FilePath $Arg -PassThru
        # Wait for this process's own window, not one of an earlier start.
        $env:MANGA_LENS_QA_PID = "$($process.Id)"
        $env:MANGA_LENS_QA_START = "$($process.StartTime.ToFileTimeUtc())"
        for ($i = 0; $i -lt 60 -and -not (Window); $i++) { Start-Sleep -Milliseconds 500 }
        if (-not (Window)) {
            # Never leave it running: the run that started it is the only one that knows it.
            # Through the handle Start-Process returned: never a later process given the same id.
            if (-not $process.HasExited) { $process.Kill() }
            throw "the started app (pid $($process.Id)) showed no window in 30 s"
        }
        "started pid $($process.Id) at $env:MANGA_LENS_QA_START"
    }
    'pick' {
        $window = Shown (Window)
        $id = $window.Current.ProcessId
        $click = Start-Job -ScriptBlock { param($id) Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes; $A=[System.Windows.Automation.AutomationElement];
            $w=$A::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children,(New-Object System.Windows.Automation.PropertyCondition($A::ProcessIdProperty,$id))) | ? { $_.Current.ClassName -eq 'Window Class' } | select -First 1;
            $b=$w.FindAll([System.Windows.Automation.TreeScope]::Descendants,[System.Windows.Automation.Condition]::TrueCondition) | ? { $_.Current.Name -like 'Chọn file GGUF*' } | select -First 1;
            $b.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke() } -ArgumentList $id
        $dialog = $null
        for ($i = 0; $i -lt 240 -and -not $dialog; $i++) {
            Start-Sleep -Milliseconds 250
            # A dialog owned by the app window sits under it in the UI Automation tree.
            $dialog = $window.FindFirst($Tree::Children, (New-Object System.Windows.Automation.PropertyCondition($A::ClassNameProperty, '#32770')))
            if (-not $dialog) { $dialog = $A::RootElement.FindAll($Tree::Children, (New-Object System.Windows.Automation.PropertyCondition($A::ProcessIdProperty, $id))) | Where-Object { $_.Current.ClassName -eq '#32770' } | Select-Object -First 1 }
        }
        if (-not $dialog) { "job: $($click.State) $(Receive-Job $click 2>&1)"; throw 'file dialog did not open' }
        Start-Sleep -Milliseconds 1000
        # No keyboard: set the file name box and send OK to the dialog (works without
        # focus, and no input method can rewrite the path).
        $user32 = Add-Type -MemberDefinition @'
[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr SendMessage(IntPtr h, int msg, IntPtr w, string l);
[DllImport("user32.dll")] public static extern IntPtr PostMessage(IntPtr h, int msg, IntPtr w, IntPtr l);
[DllImport("user32.dll")] public static extern bool IsWindow(IntPtr h);
'@ -Name DlgMsg -PassThru
        $edit = $dialog.FindAll($Tree::Descendants, (New-Object System.Windows.Automation.PropertyCondition($A::AutomationIdProperty, '1148'))) | Where-Object { $_.Current.ClassName -eq 'Edit' } | Select-Object -First 1
        if (-not $edit) { throw 'file name box not found' }
        # A dialog still filling its list can drop the first try: again until it has closed.
        $box = [IntPtr]$edit.Current.NativeWindowHandle
        $frame = [IntPtr]$dialog.Current.NativeWindowHandle
        for ($i = 0; $i -lt 10 -and $user32::IsWindow($frame); $i++) {
            [void]$user32::SendMessage($box, 0x000C, [IntPtr]::Zero, $Arg)
            Start-Sleep -Milliseconds 400
            [void]$user32::PostMessage($frame, 0x0111, [IntPtr]1, [IntPtr]::Zero)
            for ($j = 0; $j -lt 10 -and $user32::IsWindow($frame); $j++) { Start-Sleep -Milliseconds 300 }
        }
        if ($user32::IsWindow($frame)) { throw 'file dialog did not close' }
        Wait-Job $click -Timeout 20 | Out-Null; Remove-Job $click -Force
        Start-Sleep -Seconds 2
        "picked: $(Texts $window)"
    }
    'press' {
        $element = Find (Shown (Window)) $Arg
        $patterns = $element.GetSupportedPatterns() | ForEach-Object { $_.ProgrammaticName }
        if ($patterns -contains 'InvokePatternIdentifiers.Pattern') { $element.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke() }
        elseif ($patterns -contains 'SelectionItemPatternIdentifiers.Pattern') { $element.GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern).Select() }
        elseif ($patterns -contains 'TogglePatternIdentifiers.Pattern') { $element.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Toggle() }
        else { throw "'$Arg' supports: $($patterns -join ', ')" }
        "pressed $Arg"
    }
    'set' {
        $window = Shown (Window)
        if ($EditControl) {
            # Slint can expose both the form's static label and the edit with the same name.
            $element = (All $window) | Where-Object { $_.Current.Name -like $Arg -and $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Edit } | Select-Object -First 1
            if (-not $element) { throw "no edit control like '$Arg' (scrolled out of view?)" }
        } else {
            $element = Find $window $Arg
        }
        $patterns = $element.GetSupportedPatterns() | ForEach-Object { $_.ProgrammaticName }
        if ($patterns -notcontains 'ValuePatternIdentifiers.Pattern') { throw "'$Arg' supports: $($patterns -join ', ')" }
        $element.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).SetValue($Arg2)
        "set $Arg"
    }
    'scroll' {
        # Mouse-wheel notches posted to the window (the user's pointer does not move):
        # first a move so the app knows what lies under the wheel, then Arg2 notches.
        $window = Shown (Window)
        $handle = [IntPtr]$window.Current.NativeWindowHandle
        Add-Type -TypeDefinition @'
using System; using System.Runtime.InteropServices;
public static class QaWheel {
    [StructLayout(LayoutKind.Sequential)] public struct Point { public int X, Y; }
    [DllImport("user32.dll")] public static extern IntPtr PostMessage(IntPtr h, int msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern bool ScreenToClient(IntPtr h, ref Point p);
}
'@
        $r = $window.Current.BoundingRectangle
        $point = New-Object QaWheel+Point
        $point.X = [int]($r.Left + $r.Width * 0.7); $point.Y = [int]($r.Top + $r.Height * 0.6)
        $screen = [IntPtr](($point.Y -shl 16) -bor ($point.X -band 0xFFFF))
        [void][QaWheel]::ScreenToClient($handle, [ref]$point)
        [void][QaWheel]::PostMessage($handle, 0x0200, [IntPtr]0, [IntPtr](($point.Y -shl 16) -bor ($point.X -band 0xFFFF)))
        Start-Sleep -Milliseconds 100
        $delta = switch ($Arg) { 'down' { -120 } 'up' { 120 } default { throw "scroll down|up [count], not '$Arg'" } }
        $notches = if ($Arg2) { [int]$Arg2 } else { 1 }
        for ($i = 0; $i -lt $notches; $i++) {
            [void][QaWheel]::PostMessage($handle, 0x020A, [IntPtr]((($delta) -band 0xFFFF) -shl 16), $screen)
            Start-Sleep -Milliseconds 40
        }
        Start-Sleep -Milliseconds 400
        "scrolled $Arg x $notches"
    }
    'texts' { Texts (Shown (Window)) }
    'captions' { (All (Shown (Window))) | ForEach-Object { $_.Current.Name } | Where-Object { $_ -match '^[^|]{3,20}: (CPU|GPU)( |$)' } }
    'wait' {
        $window = Shown (Window)
        for ($i = 0; $i -lt [int]$Arg2 * 2; $i++) {
            if ((All (Shown $window)) | Where-Object { $_.Current.Name -like $Arg }) { "found '$Arg' after $($i / 2) s"; return }
            Start-Sleep -Milliseconds 500
        }
        "TIMEOUT '$Arg': $(Texts $window)"
    }
    'shot' {
        $window = Window
        if (-not $window) { throw 'the QA app window is gone' }
        Start-Sleep -Milliseconds 700
        $handle = [IntPtr]$window.Current.NativeWindowHandle
        $rect = New-Object Capture+Rect
        [void][Capture]::GetWindowRect($handle, [ref]$rect)
        $bitmap = New-Object System.Drawing.Bitmap(($rect.Right - $rect.Left), ($rect.Bottom - $rect.Top))
        $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
        $hdc = $graphics.GetHdc()
        [void][Capture]::PrintWindow($handle, $hdc, 2)
        $graphics.ReleaseHdc($hdc)
        $bitmap.Save($Arg, [System.Drawing.Imaging.ImageFormat]::Png)
        $graphics.Dispose(); $bitmap.Dispose()
        "shot $Arg"
    }
    'close' {
        $window = Window
        $id = $window.Current.ProcessId
        # Before Close: the process can be gone by the time Close returns.
        $process = Get-Process -Id $id
        $window.GetCurrentPattern([System.Windows.Automation.WindowPattern]::Pattern).Close()
        if ($process.WaitForExit(30000)) { "exit $($process.ExitCode)" } else { 'still running after 30 s' }
    }
    'choose' {
        $window = Shown (Window)
        $handle = [IntPtr]$window.Current.NativeWindowHandle
        Add-Type -TypeDefinition @'
using System; using System.Runtime.InteropServices;
public static class QaChoose {
    [StructLayout(LayoutKind.Sequential)] public struct Point { public int X, Y; }
    [DllImport("user32.dll")] public static extern IntPtr PostMessage(IntPtr h, int msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern bool ScreenToClient(IntPtr h, ref Point p);
}
'@
        # Mouse messages posted to the window: the user's pointer does not move.
        $click = {
            param($element)
            $r = $element.Current.BoundingRectangle
            $point = New-Object QaChoose+Point
            $point.X = [int]($r.X + $r.Width / 2); $point.Y = [int]($r.Y + $r.Height / 2)
            [void][QaChoose]::ScreenToClient($handle, [ref]$point)
            $l = [IntPtr](($point.Y -shl 16) -bor ($point.X -band 0xFFFF))
            [void][QaChoose]::PostMessage($handle, 0x0200, [IntPtr]0, $l); Start-Sleep -Milliseconds 120
            [void][QaChoose]::PostMessage($handle, 0x0201, [IntPtr]1, $l); Start-Sleep -Milliseconds 150
            [void][QaChoose]::PostMessage($handle, 0x0202, [IntPtr]0, $l)
        }
        $box = (All $window) | Where-Object { $_.Current.Name -like $Arg -and $_.Current.ControlType.ProgrammaticName -eq 'ControlType.ComboBox' } | Select-Object -First 1
        if (-not $box) { throw "no combo box like '$Arg'" }
        # Open it through UI Automation (Slint exposes Expand): a posted click can
        # land while the window is busy and be lost. The click is the fallback.
        $boxPatterns = $box.GetSupportedPatterns() | ForEach-Object { $_.ProgrammaticName }
        if ($boxPatterns -contains 'ExpandCollapsePatternIdentifiers.Pattern') { $box.GetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern).Expand() }
        else { & $click $box }
        $entry = $null
        for ($i = 0; $i -lt 40 -and -not $entry; $i++) {
            $found = @((All $window) | Where-Object { $_.Current.Name -like $Arg2 -and $_.Current.ControlType.ProgrammaticName -eq 'ControlType.ListItem' -and -not $_.Current.IsOffscreen })
            # Never a silent first pick: two visible items alike is a QA error.
            if ($found.Count -gt 1) { throw "more than one visible list item like '$Arg2'" }
            $entry = $found | Select-Object -First 1
            if (-not $entry) { Start-Sleep -Milliseconds 300 }
        }
        if (-not $entry) { throw "no list item like '$Arg2'" }
        & $click $entry
        "chose $($entry.Current.Name)"
    }
    default { throw "unknown action $Action" }
}
