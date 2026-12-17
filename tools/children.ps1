# Enumerate child windows of the AuthorLeads host + their rects.
$ErrorActionPreference = "Stop"
Add-Type @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public class CW {
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr p, EnumProc f, IntPtr l);
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern int GetWindowTextW(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern IntPtr GetParent(IntPtr h);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }

  public static string D(IntPtr h) {
    var t = new StringBuilder(512); GetWindowTextW(h, t, 512);
    var c = new StringBuilder(256); GetClassNameW(h, c, 256);
    RECT wr, cr; GetWindowRect(h, out wr); GetClientRect(h, out cr);
    return string.Format("hwnd=0x{0:X} class={1} vis={2} win={3}x{4} client={5}x{6} title='{7}'",
      h.ToInt64(), c, IsWindowVisible(h),
      wr.Right - wr.Left, wr.Bottom - wr.Top,
      cr.Right - cr.Left, cr.Bottom - cr.Top, t);
  }

  public static List<IntPtr> Children(IntPtr parent) {
    var res = new List<IntPtr>();
    EnumChildWindows(parent, delegate(IntPtr h, IntPtr l) { res.Add(h); return true; }, IntPtr.Zero);
    return res;
  }

  public static List<IntPtr> Toplevels(uint pid) {
    var res = new List<IntPtr>();
    EnumWindows(delegate(IntPtr h, IntPtr l) {
      uint p; GetWindowThreadProcessId(h, out p);
      if (p == pid) res.Add(h);
      return true;
    }, IntPtr.Zero);
    return res;
  }
}
'@

$proc = Get-Process authorleads -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $proc) { Write-Error "not running"; exit 1 }
Write-Output "PID $($proc.Id)"

$tops = [CW]::Toplevels([uint32]$proc.Id)
foreach ($t in $tops) {
  Write-Output ("TOP  " + [CW]::D($t))
  foreach ($c in [CW]::Children($t)) {
    Write-Output ("  child " + [CW]::D($c))
    foreach ($g in [CW]::Children($c)) {
      Write-Output ("    grandchild " + [CW]::D($g))
    }
  }
}
