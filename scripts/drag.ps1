Add-Type @"
using System;
using System.Runtime.InteropServices;
public class DragW32 {
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT r);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int cmd);
  [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
  [DllImport("user32.dll")] public static extern int GetSystemMetrics(int idx);
}
"@
$p = Get-Process Vela -ErrorAction Stop | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
$h = $p.MainWindowHandle
# 解锁前台
[DragW32]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero)
[DragW32]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
[DragW32]::ShowWindow($h, 9) | Out-Null
[DragW32]::SetForegroundWindow($h) | Out-Null
Start-Sleep -Milliseconds 400
$r1 = New-Object DragW32+RECT
[DragW32]::GetWindowRect($h, [ref]$r1) | Out-Null
$sx = $r1.Left + 210; $sy = $r1.Top + 22
$ex = $sx + 130; $ey = $sy + 80
"screen=$([DragW32]::GetSystemMetrics(0))x$([DragW32]::GetSystemMetrics(1)) before=$($r1.Left),$($r1.Top),$($r1.Right),$($r1.Bottom)"
[DragW32]::SetCursorPos($sx, $sy) | Out-Null
Start-Sleep -Milliseconds 200
[DragW32]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)   # left down
Start-Sleep -Milliseconds 120
for ($i = 1; $i -le 12; $i++) {
  $nx = [int]($sx + ($ex - $sx) * $i / 12); $ny = [int]($sy + ($ey - $sy) * $i / 12)
  [DragW32]::SetCursorPos($nx, $ny) | Out-Null
  Start-Sleep -Milliseconds 35
}
Start-Sleep -Milliseconds 80
[DragW32]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)   # left up
Start-Sleep -Milliseconds 400
$r2 = New-Object DragW32+RECT
[DragW32]::GetWindowRect($h, [ref]$r2) | Out-Null
"after=$($r2.Left),$($r2.Top),$($r2.Right),$($r2.Bottom) moved=($($r2.Left-$r1.Left),$($r2.Top-$r1.Top)) foreground=$([DragW32]::GetForegroundWindow() -eq $h)"
