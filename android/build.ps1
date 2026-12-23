# Build Vela Android APK without Gradle / Android Studio.
# Toolchain lives in android/.toolchain (gitignored). See docs/ANDROID_WORKPLAN.md.
$ErrorActionPreference = 'Stop'

$HERE = $PSScriptRoot
$ROOT = Split-Path -Parent $HERE
$TC = Join-Path $HERE '.toolchain'

$BT = Join-Path $TC 'bt\android-14'
$JDK = Join-Path $TC 'jdk\jdk-17.0.2'
$JAR = Join-Path $TC 'plat\android-34-ext12\android.jar'
if (-not (Test-Path $JDK)) {
    $cand = Get-ChildItem (Join-Path $TC 'jdk') -Directory -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cand) { $JDK = $cand.FullName }
}
foreach ($p in @($BT, $JDK, $JAR)) {
    if (-not (Test-Path $p)) { throw "missing toolchain: $p (run the setup steps in docs/ANDROID_WORKPLAN.md)" }
}

$env:JAVA_HOME = $JDK
$env:PATH = (Join-Path $JDK 'bin') + ';' + $BT + ';' + $env:PATH

$JAVAC = Join-Path $JDK 'bin\javac.exe'
$KEYTOOL = Join-Path $JDK 'bin\keytool.exe'
$AAPT2 = Join-Path $BT 'aapt2.exe'
$D8 = Join-Path $BT 'd8.bat'
$ZIPALIGN = Join-Path $BT 'zipalign.exe'
$APKSIGNER = Join-Path $BT 'apksigner.bat'

$APP = Join-Path $HERE 'app'
$WEB = Join-Path $APP 'assets\web'
$RULES = Join-Path $APP 'assets\rules'
$WORK = Join-Path $HERE 'build'

function Run-Step([string]$name, [scriptblock]$block) {
    Write-Host ("== " + $name)
    $out = & $block 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0) {
        Write-Host $out
        throw ("FAILED: " + $name)
    }
    if ($out.Trim()) { Write-Host (($out.Trim() -split "`n") | Select-Object -Last 4) }
}

Write-Host "== 0/8 sync web assets"
New-Item -ItemType Directory -Path $WEB -Force | Out-Null
New-Item -ItemType Directory -Path $RULES -Force | Out-Null

# Transform index.html: mobile viewport + mobile.css + bridge.js (injected before theme-init.js, so __TAURI__ bridge exists when theme-init runs)
$html = [System.IO.File]::ReadAllText((Join-Path $ROOT 'src\index.html'), [System.Text.Encoding]::UTF8)
$viewportPattern = '<meta\s+name="viewport"[^>]*>'
if ($html -notmatch $viewportPattern) { throw 'viewport meta not found in src/index.html' }
$html = [regex]::Replace($html, $viewportPattern,
    '<meta name="viewport" content="width=device-width, initial-scale=1.0, maximum-scale=1.0, user-scalable=no, viewport-fit=cover" />')
$styleTag = '<link rel="stylesheet" href="style.css" />'
if (-not $html.Contains($styleTag)) {
    $styleTag = '<link rel="stylesheet" href="style.css">'
}
if (-not $html.Contains($styleTag)) { throw 'style.css link not found in src/index.html' }
$html = $html.Replace($styleTag, $styleTag + "`n  <link rel=`"stylesheet`" href=`"mobile.css`" />`n  <script src=`"bridge.js`"></script>")
$bodyPattern = '<body[^>]*>'
if ($html -notmatch $bodyPattern) { throw 'body tag not found in src/index.html' }
$html = [regex]::Replace($html, $bodyPattern, '<body class="android">', 1)
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText((Join-Path $WEB 'index.html'), $html, $utf8NoBom)

Copy-Item (Join-Path $ROOT 'src\style.css') (Join-Path $WEB 'style.css') -Force
Copy-Item (Join-Path $ROOT 'src\app.js') (Join-Path $WEB 'app.js') -Force
# PC v0.3.0 起主题初始化脚本外置为 theme-init.js（配合桌面端 CSP），Android 同样随包带入
Copy-Item (Join-Path $ROOT 'src\theme-init.js') (Join-Path $WEB 'theme-init.js') -Force
Copy-Item (Join-Path $ROOT 'src\icon.png') (Join-Path $WEB 'icon.png') -Force
Copy-Item (Join-Path $HERE 'web\mobile.css') (Join-Path $WEB 'mobile.css') -Force
Copy-Item (Join-Path $HERE 'web\bridge.js') (Join-Path $WEB 'bridge.js') -Force
Copy-Item (Join-Path $ROOT 'rules\domains_cn.txt') (Join-Path $RULES 'domains_cn.txt') -Force
# mihomo geo data (GEOSITE / GEOIP rules); large files, copied from repo core/ into generated assets
foreach ($geo in @('geosite.dat', 'geoip.metadb')) {
    $src = Join-Path $ROOT "core\$geo"
    if (-not (Test-Path $src)) { throw "missing geo data: $src (see README: core/geosite.dat & core/geoip.metadb)" }
    Copy-Item $src (Join-Path $RULES $geo) -Force
}

$aar = Join-Path $APP 'libs\clash.aar'
if (-not (Test-Path $aar)) { throw "missing clash.aar: $aar (run android/build-core.ps1 first)" }

if (Test-Path $WORK) { Remove-Item $WORK -Recurse -Force }
New-Item -ItemType Directory -Path $WORK | Out-Null

Run-Step "1/8 compile resources" {
    & $AAPT2 compile --dir (Join-Path $APP 'res') -o (Join-Path $WORK 'res.zip')
}

$baseApk = Join-Path $WORK 'base.apk'
$gen = Join-Path $WORK 'gen'
New-Item -ItemType Directory -Path $gen | Out-Null
Run-Step "2/8 link" {
    & $AAPT2 link -o $baseApk -I $JAR --manifest (Join-Path $APP 'AndroidManifest.xml') `
        -R (Join-Path $WORK 'res.zip') -A (Join-Path $APP 'assets') `
        --min-sdk-version 26 --target-sdk-version 34 --auto-add-overlay --java $gen
}

$classes = Join-Path $WORK 'classes'
New-Item -ItemType Directory -Path $classes | Out-Null
# unpack gomobile AAR: classes.jar (bindings) + jni/<abi>/libgojni.so
$aarDir = Join-Path $WORK 'aar'
New-Item -ItemType Directory -Path $aarDir | Out-Null
Copy-Item $aar (Join-Path $WORK 'clash.zip') -Force
Expand-Archive -Path (Join-Path $WORK 'clash.zip') -DestinationPath $aarDir -Force
$coreJar = Join-Path $aarDir 'classes.jar'
if (-not (Test-Path $coreJar)) { throw 'clash.aar has no classes.jar' }
$srcFiles = @(Get-ChildItem (Join-Path $APP 'src') -Recurse -Filter *.java | ForEach-Object { $_.FullName })
$genFiles = @(Get-ChildItem $gen -Recurse -Filter *.java -ErrorAction SilentlyContinue | ForEach-Object { $_.FullName })
$srcFiles = $srcFiles + $genFiles
Run-Step "3/8 javac" {
    & $JAVAC -encoding UTF-8 -nowarn -source 8 -target 8 -bootclasspath $JAR -classpath $coreJar -d $classes $srcFiles
}

$dexOut = Join-Path $WORK 'dex'
New-Item -ItemType Directory -Path $dexOut | Out-Null
$classFiles = @(Get-ChildItem $classes -Recurse -Filter *.class | ForEach-Object { $_.FullName })
Run-Step "4/8 d8" {
    & $D8 --lib $JAR --min-api 26 --output $dexOut ($classFiles + $coreJar)
}

Write-Host "== 5/8 pack dex + native libs"
Add-Type -AssemblyName System.IO.Compression.FileSystem
$zip = [System.IO.Compression.ZipFile]::Open($baseApk, 'Update')
# aapt2 on Windows writes -A asset entries with backslashes (e.g. assets\web\index.html);
# Android's AssetManager only resolves '/' paths, so rewrite them before packing.
$badAssets = @($zip.Entries | Where-Object { $_.FullName.Contains('\') })
foreach ($e in $badAssets) {
    $fixedName = $e.FullName.Replace('\', '/')
    if ($fixedName.EndsWith('/')) {
        $e.Delete()
        $zip.CreateEntry($fixedName) | Out-Null
        continue
    }
    $ms = New-Object System.IO.MemoryStream
    $rs = $e.Open(); $rs.CopyTo($ms); $rs.Close()
    $bytes = $ms.ToArray(); $ms.Dispose()
    $e.Delete()
    $ne = $zip.CreateEntry($fixedName, [System.IO.Compression.CompressionLevel]::Optimal)
    $ws = $ne.Open(); $ws.Write($bytes, 0, $bytes.Length); $ws.Close()
    Write-Host ("   fixed asset entry: " + $fixedName + " " + $bytes.Length + " bytes")
}
# remove placeholder dex entries from aapt2 (if any)
$stale = @($zip.Entries | Where-Object { $_.FullName -match '^classes\d*\.dex$' })
foreach ($e in $stale) { $e.Delete() }
$dexEntries = @(Get-ChildItem $dexOut -Filter *.dex | Sort-Object Name)
foreach ($d in $dexEntries) {
    $entry = $zip.CreateEntry($d.Name, [System.IO.Compression.CompressionLevel]::Optimal)
    $dexBytes = [System.IO.File]::ReadAllBytes($d.FullName)
    $es = $entry.Open(); $es.Write($dexBytes, 0, $dexBytes.Length); $es.Close()
    Write-Host ("   " + $d.Name + " " + $dexBytes.Length + " bytes")
}
foreach ($abi in @('arm64-v8a', 'armeabi-v7a')) {
    $so = Join-Path $aarDir "jni\$abi\libgojni.so"
    if (-not (Test-Path $so)) { throw "clash.aar missing $abi/libgojni.so" }
    $entryName = "lib/$abi/libgojni.so"
    $oldEntry = $zip.Entries | Where-Object { $_.FullName -eq $entryName }
    if ($oldEntry) { $oldEntry.Delete() }
    [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $so, $entryName, [System.IO.Compression.CompressionLevel]::Optimal) | Out-Null
    Write-Host ("   " + $entryName + " {0:N1} MB" -f ((Get-Item $so).Length / 1MB))
}
$zip.Dispose()

$aligned = Join-Path $WORK 'aligned.apk'
Run-Step "6/8 zipalign" {
    & $ZIPALIGN -f -p 4 $baseApk $aligned
}

$ks = Join-Path $HERE 'release.jks'
if (-not (Test-Path $ks)) {
    Write-Host "== create keystore"
    & $KEYTOOL -genkeypair -keystore $ks -storepass android -keypass android -alias vela `
        -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=Vela, OU=Android, O=Vela, C=CN" 2>&1 | Out-Null
}

$outDir = Join-Path $ROOT 'release'
New-Item -ItemType Directory -Path $outDir -Force | Out-Null
$mfText = [System.IO.File]::ReadAllText((Join-Path $APP 'AndroidManifest.xml'), [System.Text.Encoding]::UTF8)
if ($mfText -notmatch 'android:versionName="([^"]+)"') { throw 'versionName not found in AndroidManifest.xml' }
$verName = $Matches[1]
$outApk = Join-Path $outDir ("Vela-Android-v" + $verName + ".apk")
if (Test-Path $outApk) { Remove-Item $outApk -Force }
Run-Step "7/8 sign" {
    & $APKSIGNER sign --ks $ks --ks-key-alias vela --ks-pass pass:android --key-pass pass:android `
        --v1-signing-enabled true --v2-signing-enabled true --out $outApk $aligned
}

Write-Host "== 8/8 verify"
& $APKSIGNER verify --print-certs $outApk 2>&1 | Select-Object -First 3

Write-Host ""
Write-Host ("APK : " + $outApk)
Write-Host ("size: {0:N2} MB" -f ((Get-Item $outApk).Length / 1MB))