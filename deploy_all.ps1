param(
    [switch]$Release,
    [switch]$SkipPc,
    [switch]$SkipAndroid,
    [string]$V2rayNDir = "C:\c\programfiles\v2ray\7.21.3\v2rayN-windows-64(4)\v2rayN-windows-64",
    [string]$AndroidPkg = "com.v2ray.ang.fdroid",
    [string]$Device = ""
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
$NewDir = Join-Path $RepoRoot "new"
$AndroidBuildScript = Join-Path $RepoRoot "1\xray-rs-andriod\build.ps1"

if (-not $SkipPc) {
    Write-Host "=== [PC 1/3] Building mini-vless (Release=$Release) ===" -ForegroundColor Cyan
    Push-Location $NewDir
    try {
        $buildArgs = @("build", "--offline")
        if ($Release) { $buildArgs += "--release" }
        & cargo @buildArgs
        if ($LASTEXITCODE -ne 0) { throw "PC cargo build failed" }
    } finally {
        Pop-Location
    }

    $profileDir = if ($Release) { "release" } else { "debug" }
    $targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "C:\Users\abc15\.cargo\shared-target" }
    $builtExe = Join-Path $targetDir "$profileDir\mini-vless.exe"
    if (-not (Test-Path $builtExe)) {
        $builtExe = Join-Path $NewDir "target\$profileDir\mini-vless.exe"
    }
    if (-not (Test-Path $builtExe)) {
        throw "Built binary not found: $builtExe"
    }

    Write-Host "=== [PC 2/3] Stopping v2rayN & xray, replacing xray.exe ===" -ForegroundColor Cyan
    Get-Process -Name "v2rayN", "xray" -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 1200

    $dstXray = Join-Path $V2rayNDir "bin\xray\xray.exe"
    Copy-Item -Path $builtExe -Destination $dstXray -Force
    Write-Host "Replaced: $dstXray" -ForegroundColor Green

    Write-Host "=== [PC 3/3] Restarting v2rayN ===" -ForegroundColor Cyan
    $v2rayNExe = Join-Path $V2rayNDir "v2rayN.exe"
    Start-Process -FilePath $v2rayNExe -WorkingDirectory $V2rayNDir
    Write-Host "Started: $v2rayNExe" -ForegroundColor Green
}

if (-not $SkipAndroid) {
    Write-Host "=== [Android 1/2] Building & Installing v2rayNG APK (Release=$Release) ===" -ForegroundColor Cyan
    $androidArgs = @{ Install = $true }
    if ($Release) { $androidArgs.Release = $true }
    if ($Device) { $androidArgs.Device = $Device }
    & $AndroidBuildScript @androidArgs
    if ($LASTEXITCODE -ne 0) { throw "Android build/install failed" }

    Write-Host "=== [Android 2/2] Restarting $AndroidPkg ===" -ForegroundColor Cyan
    $adbBase = @()
    if ($Device) { $adbBase += @("-s", $Device) }
    & adb @adbBase shell am force-stop $AndroidPkg
    Start-Sleep -Milliseconds 500
    & adb @adbBase shell monkey -p $AndroidPkg -c android.intent.category.LAUNCHER 1 | Out-Null
    Write-Host "Restarted Android app: $AndroidPkg" -ForegroundColor Green
}

Write-Host "=== ALL DONE ===" -ForegroundColor Green
