param([int]$X, [int]$Y, [int]$Wait = 600)
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class ClickW32 {
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT r);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int cmd);
  [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
}
"@
$p = Get-Process Vela -ErrorAction Stop | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
$h = $p.MainWindowHandle
# Alt key tap unlocks SetForegroundWindow
[ClickW32]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero)
[ClickW32]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
[ClickW32]::ShowWindow($h, 9) | Out-Null
[ClickW32]::SetForegroundWindow($h) | Out-Null
Start-Sleep -Milliseconds 350
$fg = [ClickW32]::GetForegroundWindow()
$r = New-Object ClickW32+RECT
[ClickW32]::GetWindowRect($h, [ref]$r) | Out-Null
$ax = $r.Left + $X; $ay = $r.Top + $Y
[ClickW32]::SetCursorPos($ax, $ay) | Out-Null
Start-Sleep -Milliseconds 150
[ClickW32]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
Start-Sleep -Milliseconds 70
[ClickW32]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
Start-Sleep -Milliseconds $Wait
"clicked $ax,$ay rel=$X,$Y fgIsTarget=$($fg -eq $h) rect=$($r.Left),$($r.Top)"
