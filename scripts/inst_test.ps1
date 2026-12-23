Add-Type @"
using System;
using System.Runtime.InteropServices;
public class W2 {
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
}
"@
$exe = Join-Path (Split-Path -Parent $PSScriptRoot) "Vela.exe"
Get-Process Vela -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 600
Start-Process $exe
Start-Sleep -Seconds 4
$p = Get-Process Vela -ErrorAction SilentlyContinue | Select-Object -First 1
$h = $p.MainWindowHandle
"1) first start: processes=$((Get-Process Vela -ErrorAction SilentlyContinue | Measure-Object).Count) hwnd=$h title=$($p.MainWindowTitle)"

Start-Process $exe
Start-Sleep -Seconds 3
"2) second start: processes=$((Get-Process Vela -ErrorAction SilentlyContinue | Measure-Object).Count) (expect 1)"

[W2]::PostMessage($h, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
Start-Sleep -Seconds 1
"3) after close-to-tray: visible=$([W2]::IsWindowVisible($h)) processes=$((Get-Process Vela -ErrorAction SilentlyContinue | Measure-Object).Count)"

Start-Process $exe
Start-Sleep -Seconds 3
$cnt3 = (Get-Process Vela -ErrorAction SilentlyContinue | Measure-Object).Count
$fg = [W2]::GetForegroundWindow()
"4) restart while hidden: processes=$cnt3 visible=$([W2]::IsWindowVisible($h)) foreground=$($fg -eq $h)"

# 清理测试状态：关闭窗口隐藏即可，保持运行
