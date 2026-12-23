# Edge headless preview for Vela Android UI (no device needed).
# Prereq: run android/build.ps1 once so android/app/assets/web exists.
param([string]$OutDir = "")
$ErrorActionPreference = 'Stop'
$HERE = $PSScriptRoot
$ANDROID = Split-Path (Split-Path $HERE -Parent) -Parent
$ROOT = Split-Path $ANDROID -Parent
$WEB = Join-Path $ANDROID 'app\assets\web'
if (-not (Test-Path (Join-Path $WEB 'index.html'))) { throw "missing $WEB\index.html - run android/build.ps1 first" }
$EDGE = "C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"
if (-not $OutDir) { $OutDir = Join-Path $HERE "shots" }
New-Item -ItemType Directory -Force $OutDir | Out-Null

$PV = Join-Path $HERE "site"
if (Test-Path $PV) { Remove-Item $PV -Recurse -Force }
New-Item -ItemType Directory -Force $PV | Out-Null
Copy-Item (Join-Path $WEB "*") $PV -Recurse -Force
Copy-Item (Join-Path $HERE "stub_bridge.js") (Join-Path $PV "bridge.js") -Force

function Make-Html([int]$W, [int]$H) {
    $html = [System.IO.File]::ReadAllText((Join-Path $WEB "index.html"), [System.Text.Encoding]::UTF8)
    $lock = "<style id=`"pv-lock`">html,body{width:${W}px !important;height:${H}px !important;overflow:hidden;background:#444 !important;}#app{width:${W}px !important;height:${H}px !important;}</style>`n</head>"
    $html = $html.Replace("</head>", $lock)
    [System.IO.File]::WriteAllText((Join-Path $PV "index.html"), $html, (New-Object System.Text.UTF8Encoding($false)))
}

$cases = @(
    @{ n = "01_home_dark_393";  w = 393; h = 852; q = "p=home&theme=dark&conn=1" },
    @{ n = "02_home_light_393"; w = 393; h = 852; q = "p=home&theme=light&conn=1" },
    @{ n = "03_settings_dark_393";  w = 393; h = 852; q = "p=settings&theme=dark" },
    @{ n = "04_settings_light_393"; w = 393; h = 852; q = "p=settings&theme=light" },
    @{ n = "05_apps_light_393";     w = 393; h = 852; q = "p=apps&theme=light" },
    @{ n = "06_rules_light_393";    w = 393; h = 852; q = "p=rules&theme=light" },
    @{ n = "07_add_light_393";      w = 393; h = 852; q = "p=apps&theme=light&modal=add" },
    @{ n = "08_home_light_360";     w = 360; h = 780; q = "p=home&theme=light&conn=1" },
    @{ n = "09_settings_dark_360";  w = 360; h = 780; q = "p=settings&theme=dark" },
    @{ n = "10_settings_light_360"; w = 360; h = 780; q = "p=settings&theme=light" },
    @{ n = "11_apps_allow_empty_360"; w = 360; h = 780; q = "p=apps&theme=light&allow=empty" },
    @{ n = "12_home_allow_empty_360"; w = 360; h = 780; q = "p=home&theme=light&allow=empty" },
    @{ n = "13_settings_update_dark_393"; w = 393; h = 852; q = "p=settings&theme=dark&update=1" },
    @{ n = "14_settings_tip_light_393"; w = 393; h = 852; q = "p=settings&theme=light&tip=androidKeepRow" },
    @{ n = "15_rules_tip_light_393"; w = 393; h = 852; q = "p=rules&theme=light&tip=ruleModeRow" }
)

$python = "C:\Program Files\Python315\python.exe"
foreach ($c in $cases) {
    Make-Html $c.w $c.h
    $raw = Join-Path $OutDir ($c.n + "_raw.png")
    $url = "file:///" + ((Join-Path $PV "index.html") -replace "\\", "/") + "?" + $c.q
    $profile = Join-Path $env:TEMP ("vela_edge_" + [guid]::NewGuid().ToString("N").Substring(0, 8))
    & $EDGE --headless=new --disable-gpu --hide-scrollbars --force-device-scale-factor=1 `
        --user-data-dir="$profile" --no-first-run --window-size=560,1000 `
        --virtual-time-budget=3500 --screenshot="$raw" "$url" 2>$null | Out-Null
    Start-Sleep -Milliseconds 250
    if (-not (Test-Path $raw)) { Write-Host ("MISSING " + $c.n); continue }
    $crop = @"
from PIL import Image
im = Image.open(r'$raw')
im.crop((0, 0, $($c.w), $($c.h))).save(r'$OutDir\$($c.n).png')
"@
    $crop | & $python -
    Remove-Item $raw -Force -ErrorAction SilentlyContinue
    Remove-Item $profile -Recurse -Force -ErrorAction SilentlyContinue
    Write-Host ("shot " + $c.n)
}