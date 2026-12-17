# Capture ONLY the AuthorLeads window. Never the whole desktop.
#
# UIA identifies the window (class "Tauri Window") and gives its native handle;
# Win32 then supplies the real rectangle (UIA's BoundingRectangle can report
# Empty for a minimised or freshly-created WebView2 host).
#
# Two capture strategies, in order:
#   1. Foreground + CopyFromScreen  -- true pixels, but only correct if the
#      window is actually on top. Windows refuses background focus, so we use
#      the ALT-key trick and SwitchToThisWindow, then VERIFY with
#      GetForegroundWindow before trusting the blit.
#   2. PrintWindow(PW_RENDERFULLCONTENT) -- reads the window's own surface even
#      when occluded. Needed when focus can't be stolen (e.g. a fullscreen
#      browser holds the foreground).
param(
  [string]$Out = "$env:TEMP\authorleads_ui.png",
  [ValidateSet("auto", "screen", "print")]
  [string]$Method = "auto"
)

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing

# Literal here-string: an expandable one would mangle the C# below.
Add-Type @'
using System;
using System.Runtime.InteropServices;
public class Cap {
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int c);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern void SwitchToThisWindow(IntPtr h, bool altTab);
  [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, int extra);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr hdc, uint flags);

  [StructLayout(LayoutKind.Sequential)]
  public struct RECT { public int Left, Top, Right, Bottom; }

  const uint KEYEVENTF_EXTENDEDKEY = 0x0001;
  const uint KEYEVENTF_KEYUP = 0x0002;
  const byte VK_MENU = 0x12;   // ALT: grants SetForegroundWindow permission

  public static void ForceForeground(IntPtr h) {
    // The ALT tap is the sanctioned way to allow a background process to
    // take foreground; without it SetForegroundWindow silently fails.
    keybd_event(VK_MENU, 0, KEYEVENTF_EXTENDEDKEY, 0);
    ShowWindow(h, 9);          // SW_RESTORE if minimised
    ShowWindow(h, 5);          // SW_SHOW
    BringWindowToTop(h);
    SwitchToThisWindow(h, true);
    SetForegroundWindow(h);
    keybd_event(VK_MENU, 0, KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP, 0);
  }

  public static bool IsForeground(IntPtr h) { return GetForegroundWindow() == h; }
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
if (-not $target) { Write-Error "AuthorLeads window not found"; exit 1 }

$h = [IntPtr]$target.Current.NativeWindowHandle
if ($h -eq [IntPtr]::Zero) { Write-Error "no native handle"; exit 1 }

[Cap]::ForceForeground($h)
# Retry: focus grants are racy, so poke it a few times.
for ($i = 0; $i -lt 4 -and -not [Cap]::IsForeground($h); $i++) {
  Start-Sleep -Milliseconds 400
  [Cap]::ForceForeground($h)
}
Start-Sleep -Milliseconds 500

$r = New-Object Cap+RECT
if (-not [Cap]::GetWindowRect($h, [ref]$r)) { Write-Error "GetWindowRect failed"; exit 1 }

$x = [int]$r.Left; $y = [int]$r.Top
$w2 = [int]($r.Right - $r.Left); $h2 = [int]($r.Bottom - $r.Top)
$fg = [Cap]::IsForeground($h)
Write-Output ("window '{0}' hwnd=0x{1:X} rect={2},{3} {4}x{5} foreground={6}" -f `
  $target.Current.Name, $h.ToInt64(), $x, $y, $w2, $h2, $fg)
if ($w2 -le 0 -or $h2 -le 0) { Write-Error "window is zero-sized"; exit 1 }

$captured = $false

if (($fg -and $Method -ne "print") -or $Method -eq "screen") {
  # --- strategy 1: blit the screen region while we own the foreground ---
  try {
    $vs = [System.Windows.Forms.SystemInformation]::VirtualScreen
    $sx = [Math]::Max([int]$vs.Left, $x)
    $sy = [Math]::Max([int]$vs.Top, $y)
    $ex = [Math]::Min([int]$vs.Right,  [int]($x + $w2))
    $ey = [Math]::Min([int]$vs.Bottom, [int]($y + $h2))
    # NB: named variables -- in PowerShell `,` binds tighter than `-`, so an
    # inline `Size($ex-$sx, $ey-$sy)` parses as array subtraction and throws.
    $cw = [int]($ex - $sx); $ch = [int]($ey - $sy)
    if ($cw -gt 0 -and $ch -gt 0) {
      $bmp = New-Object System.Drawing.Bitmap($cw, $ch)
      $g = [System.Drawing.Graphics]::FromImage($bmp)
      $g.CopyFromScreen($sx, $sy, 0, 0, (New-Object System.Drawing.Size($cw, $ch)))
      $g.Dispose()
      $bmp.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
      $bmp.Dispose()
      $captured = $true
      Write-Output "strategy: CopyFromScreen ${cw}x${ch} at ${sx},${sy}"
    }
  } catch {
    Write-Output "CopyFromScreen failed: $($_.Exception.Message)"
  }
}

if (-not $captured) {
  # --- strategy 2: PrintWindow reads our own surface, occlusion-proof ---
  # PW_RENDERFULLCONTENT (0x2) makes DWM hand back the composed frame, which
  # is what a WebView2 host needs.
  $bmp = New-Object System.Drawing.Bitmap($w2, $h2)
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $hdc = $g.GetHdc()
  $ok = [Cap]::PrintWindow($h, $hdc, 2)
  $g.ReleaseHdc($hdc)
  $g.Dispose()
  if (-not $ok) { $bmp.Dispose(); Write-Error "PrintWindow failed"; exit 1 }
  $bmp.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
  $bmp.Dispose()
  Write-Output "strategy: PrintWindow(PW_RENDERFULLCONTENT) ${w2}x${h2}"
}

Write-Output $Out
