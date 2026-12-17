# Restore + focus the AuthorLeads window, then report its real Win32 rect.
$ErrorActionPreference = "Stop"
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes

Add-Type @'
using System;
using System.Runtime.InteropServices;
public class W {
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int c);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [StructLayout(LayoutKind.Sequential)]
  public struct RECT { public int Left, Top, Right, Bottom; }
}
'@

$root = [System.Windows.Automation.AutomationElement]::RootElement
$all = $root.FindAll(
  [System.Windows.Automation.TreeScope]::Children,
  [System.Windows.Automation.Condition]::TrueCondition)

$target = $null
foreach ($w in $all) {
  if ($w.Current.ClassName -eq "Tauri Window") { $target = $w; break }
}
if (-not $target) { Write-Error "Tauri Window not found"; exit 1 }

$h = [IntPtr]$target.Current.NativeWindowHandle
Write-Output ("hwnd=0x{0:X}" -f $h.ToInt64())
Write-Output ("uia rect={0}  iconic={1} visible={2}" -f `
  $target.Current.BoundingRectangle, [W]::IsIconic($h), [W]::IsWindowVisible($h))

if ([W]::IsIconic($h)) {
  [W]::ShowWindow($h, 9) | Out-Null   # SW_RESTORE
  Write-Output "restored from minimised"
}
[W]::ShowWindow($h, 5) | Out-Null     # SW_SHOW
[W]::BringWindowToTop($h) | Out-Null
[W]::SetForegroundWindow($h) | Out-Null
Start-Sleep -Milliseconds 900

$r = New-Object W+RECT
[void][W]::GetWindowRect($h, [ref]$r)
$w2 = $r.Right - $r.Left; $h2 = $r.Bottom - $r.Top
Write-Output ("win32 rect={0},{1} {2}x{3} iconic={4}" -f `
  $r.Left, $r.Top, $w2, $h2, [W]::IsIconic($h))

if ($w2 -le 0 -or $h2 -le 0) { Write-Error "still zero-sized"; exit 1 }
