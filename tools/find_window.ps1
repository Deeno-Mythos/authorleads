# Literal here-string: an expandable one (`@"`) would try to interpret the C#
# interpolated string `$"..."` as a PowerShell variable.
Add-Type @'
using System;
using System.Text;
using System.Collections.Generic;
using System.Runtime.InteropServices;

public class WinEnum {
  public delegate bool EnumProc(IntPtr hWnd, IntPtr lParam);

  [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc lpEnumFunc, IntPtr lParam);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hWnd);
  [DllImport("user32.dll")] static extern int GetWindowTextW(IntPtr hWnd, StringBuilder s, int n);
  [DllImport("user32.dll")] static extern int GetClassNameW(IntPtr hWnd, StringBuilder s, int n);
  [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr hWnd, out RECT r);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
  [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr hWnd);

  [StructLayout(LayoutKind.Sequential)]
  public struct RECT { public int Left, Top, Right, Bottom; }

  public class Entry {
    public IntPtr Hwnd; public string Title; public string Class;
    public bool Visible; public int L, T, W, H;
    public override string ToString() {
      return "hwnd=0x" + Hwnd.ToInt64().ToString("X")
        + " vis=" + Visible
        + " rect=" + L + "," + T + " " + W + "x" + H
        + " class=" + Class
        + " title='" + Title + "'";
    }
  }

  public static List<Entry> List(uint targetPid) {
    var found = new List<Entry>();
    EnumWindows(delegate(IntPtr h, IntPtr l) {
      uint pid; GetWindowThreadProcessId(h, out pid);
      if (pid != targetPid) return true;
      var t = new StringBuilder(512); GetWindowTextW(h, t, 512);
      var c = new StringBuilder(256); GetClassNameW(h, c, 256);
      RECT r; GetWindowRect(h, out r);
      var e = new Entry();
      e.Hwnd = h; e.Title = t.ToString(); e.Class = c.ToString();
      e.Visible = IsWindowVisible(h);
      e.L = r.Left; e.T = r.Top;
      e.W = r.Right - r.Left; e.H = r.Bottom - r.Top;
      found.Add(e);
      return true;
    }, IntPtr.Zero);
    return found;
  }

  // Pick the most plausible app window: visible and reasonably large.
  public static IntPtr Best(List<Entry> e) {
    IntPtr best = IntPtr.Zero; long area = 0;
    foreach (var x in e) {
      if (!x.Visible || x.W < 400 || x.H < 300) continue;
      long a = (long)x.W * x.H;
      if (a > area) { area = a; best = x.Hwnd; }
    }
    return best;
  }
}
'@

$pid2 = (Get-Process authorleads -ErrorAction SilentlyContinue | Select-Object -First 1).Id
$wins = [WinEnum]::List([uint32]$pid2)
Write-Output "windows for PID $pid2 :"
$wins | ForEach-Object { Write-Output "  $_" }

$hwnd = [WinEnum]::Best($wins)
if ($hwnd -eq [IntPtr]::Zero) { Write-Error "no suitable window"; exit 1 }
Write-Output ("chosen: 0x{0:X}" -f $hwnd.ToInt64())
