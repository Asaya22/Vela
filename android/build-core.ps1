# Build mihomo Go core (libgojni.so + Java bindings) into app/libs/clash.aar via gomobile.
# Prereqs: Go 1.26 + gomobile/gobind in .toolchain/gopath/bin, NDK in .toolchain/android-ndk-r26d.
$ErrorActionPreference = 'Stop'
$HERE = $PSScriptRoot
$TC = Join-Path $HERE '.toolchain'
$env:GOPATH = Join-Path $TC 'gopath'
$env:GOCACHE = Join-Path $TC 'gocache'
$env:GOBIN = Join-Path $env:GOPATH 'bin'
$env:GOSUMDB = 'off'
$env:GOPROXY = 'https://proxy.golang.org,https://goproxy.io,direct'
$env:GOFLAGS = '-mod=mod'
$env:ANDROID_NDK_HOME = Join-Path $TC 'android-ndk-r26d'
$env:ANDROID_HOME = $TC
$jdk = Join-Path $TC 'jdk\jdk-17.0.2'
if (-not (Test-Path $jdk)) {
    $cand = Get-ChildItem (Join-Path $TC 'jdk') -Directory -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cand) { $jdk = $cand.FullName }
}
$env:JAVA_HOME = $jdk
$env:PATH = (Join-Path $TC 'go\bin') + ';' + $env:GOBIN + ';' + (Join-Path $jdk 'bin') + ';' + $env:PATH

$gomobile = Join-Path $env:GOBIN 'gomobile.exe'
if (-not (Test-Path $gomobile)) { throw "missing gomobile: $gomobile" }

$libs = Join-Path $HERE 'app\libs'
New-Item -ItemType Directory -Force $libs | Out-Null
$out = Join-Path $libs 'clash.aar'
if (Test-Path $out) { Remove-Item $out -Force }

Push-Location (Join-Path $HERE 'core')
try {
    # 只打 64 位：近年的安卓机均为 arm64，32 位那份内核会让安装包体积翻倍
    $targets = 'android/arm64'
    # -tags cmfa: skip sing-tun's Android package manager (it reads /data/system/packages.xml,
    # which is not readable by normal apps); package names come from velacore.SetUidPackages instead.
    # -tags with_gvisor: StartTun uses the gvisor stack, which must be compiled in.
    # -tags no_tailscale/no_zerotier/no_easytier/no_fake_tcp: Vela 只用 SSR 订阅节点，裁掉用不到的协议以缩小内核体积。
    & $gomobile bind -v "-target=$targets" -androidapi 26 -tags 'cmfa with_gvisor no_tailscale no_zerotier no_easytier no_fake_tcp' -ldflags '-s -w' -o $out .
    if ($LASTEXITCODE -ne 0) { throw "gomobile bind failed ($LASTEXITCODE)" }
} finally {
    Pop-Location
}
if (-not (Test-Path $out)) { throw 'clash.aar not produced' }
Write-Host ("clash.aar: {0:N1} MB" -f ((Get-Item $out).Length / 1MB))