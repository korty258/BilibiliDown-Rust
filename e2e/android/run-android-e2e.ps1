<#
.SYNOPSIS
    End-to-end automated regression runner for BilibiliDown Rust Android (Host + Android AVD Emulator).
.DESCRIPTION
    Safe for multi-agent use: strictly targets Android Emulator (emulator-*) and NEVER wipes or touches physical phones.
    SDK and JDK locations are read from parameters or environment variables:
      ANDROID_HOME / ANDROID_SDK_ROOT / E2E_ANDROID_SDK
      JAVA_HOME / E2E_JAVA_HOME
.PARAMETER Profile
    quick    : Rust Android check + bili-core tests + Gradle JVM unit tests (no emulator required)
    standard : quick + Debug APK build + headless AVD boot + Gradle androidTest + APK install/launch smoke + screenshot + emulator shutdown
    release  : standard + APK zipalign/apksigner verification
#>
[CmdletBinding()]
param(
    [ValidateSet('quick', 'standard', 'release')]
    [string]$Profile = 'standard',
    [string]$AvdName = '',
    [string]$AndroidSdk = $(if ($env:E2E_ANDROID_SDK) { $env:E2E_ANDROID_SDK } elseif ($env:ANDROID_HOME) { $env:ANDROID_HOME } elseif ($env:ANDROID_SDK_ROOT) { $env:ANDROID_SDK_ROOT } else { '' }),
    [string]$JavaHome = $(if ($env:E2E_JAVA_HOME) { $env:E2E_JAVA_HOME } else { $env:JAVA_HOME }),
    [switch]$SkipBuild,
    [switch]$KeepEmulatorRunning
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$env:NO_PROXY = 'localhost,127.0.0.1,::1'
$env:no_proxy = 'localhost,127.0.0.1,::1'

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$desktopDir = Join-Path $repoRoot 'apps\desktop'
$androidDir = Join-Path $desktopDir 'src-tauri\gen\android'
$timestamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$reportRoot = Join-Path $repoRoot "target\e2e-reports\android-$timestamp"
New-Item -ItemType Directory -Force -Path $reportRoot | Out-Null

function Write-Utf8NoBom {
    param([string]$Path, [string]$Content)
    [System.IO.File]::WriteAllText($Path, $Content, [System.Text.UTF8Encoding]::new($false))
}

# Resolve Android SDK / JDK from parameters, env vars, or standard OS locations
if ([string]::IsNullOrWhiteSpace($AndroidSdk)) {
    $defaultSdk = if ($env:LOCALAPPDATA) { Join-Path $env:LOCALAPPDATA 'Android\Sdk' } else { '' }
    if ($defaultSdk -and (Test-Path $defaultSdk)) {
        $AndroidSdk = $defaultSdk
    } else {
        throw 'Android SDK path not found. Pass -AndroidSdk or set ANDROID_HOME / ANDROID_SDK_ROOT / E2E_ANDROID_SDK.'
    }
}
if (-not (Test-Path $AndroidSdk)) { throw "Android SDK directory does not exist: $AndroidSdk" }

if ([string]::IsNullOrWhiteSpace($JavaHome)) {
    $jbrCandidate = if ($env:ProgramFiles) { Join-Path $env:ProgramFiles 'Android\Android Studio\jbr' } else { '' }
    if ($jbrCandidate -and (Test-Path $jbrCandidate)) {
        $JavaHome = $jbrCandidate
    } else {
        throw 'JAVA_HOME not found. Pass -JavaHome or set JAVA_HOME / E2E_JAVA_HOME.'
    }
}
if (-not (Test-Path $JavaHome)) { throw "JAVA_HOME directory does not exist: $JavaHome" }

$sdk = $AndroidSdk
$env:JAVA_HOME = $JavaHome
$env:ANDROID_HOME = $sdk
$env:ANDROID_SDK_ROOT = $sdk
function Sort-BySemanticVersionDesc {
    param([System.IO.DirectoryInfo[]]$Dirs)
    if (-not $Dirs) { return }
    return ($Dirs | Sort-Object -Descending -Property @{
        Expression = {
            $parsed = $null
            if ([version]::TryParse(($_.Name -replace '[-+].*$', ''), [ref]$parsed)) {
                $parsed
            } else {
                [version]'0.0.0'
            }
        }
    }, @{
        Expression = {
            if ($_.Name -match '[-+]') { 0 } else { 1 }
        }
    }, Name)
}

$ndkDirs = @(Sort-BySemanticVersionDesc (Get-ChildItem -Path (Join-Path $sdk 'ndk') -Directory -ErrorAction SilentlyContinue))
if ($ndkDirs.Count -eq 0) { throw "Android NDK not found under $sdk\ndk" }
$env:NDK_HOME = $ndkDirs[0].FullName
$env:ANDROID_NDK_HOME = $env:NDK_HOME
$llvm = Join-Path $env:NDK_HOME 'toolchains\llvm\prebuilt\windows-x86_64\bin'
$env:Path = "$env:JAVA_HOME\bin;$sdk\platform-tools;$sdk\cmdline-tools\latest\bin;$sdk\emulator;$env:Path"

foreach ($arch in 'aarch64', 'x86_64') {
    $triple = "$arch-linux-android"
    $key = $triple.Replace('-', '_')
    $target = "CARGO_TARGET_$($key.ToUpperInvariant())"
    [Environment]::SetEnvironmentVariable("${target}_LINKER", "$llvm\clang.exe", 'Process')
    [Environment]::SetEnvironmentVariable("${target}_RUSTFLAGS", "-C link-arg=--target=${triple}31", 'Process')
    [Environment]::SetEnvironmentVariable("CC_$key", "$llvm\${triple}31-clang.cmd", 'Process')
    [Environment]::SetEnvironmentVariable("AR_$key", "$llvm\llvm-ar.exe", 'Process')
}

$results = New-Object System.Collections.Generic.List[object]

function Initialize-MsvcEnv {
    if (Get-Command link.exe -ErrorAction SilentlyContinue) { return }
    $programFilesX86 = if (${env:ProgramFiles(x86)}) { ${env:ProgramFiles(x86)} } else { 'C:\Program Files (x86)' }
    $programFiles = if ($env:ProgramFiles) { $env:ProgramFiles } else { 'C:\Program Files' }
    $vswhere = Join-Path $programFilesX86 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vcvars = $null
    if (Test-Path $vswhere) {
        $inst = (& $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null) -join ''
        if ($inst) {
            $cand = Join-Path $inst 'VC\Auxiliary\Build\vcvars64.bat'
            if (Test-Path $cand) { $vcvars = $cand }
        }
    }
    if (-not $vcvars) {
        $candidates = @(
            (Join-Path $programFilesX86 'Microsoft Visual Studio\18\BuildTools\VC\Auxiliary\Build\vcvars64.bat'),
            (Join-Path $programFiles 'Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat'),
            (Join-Path $programFiles 'Microsoft Visual Studio\2022\Community\VC\Auxiliary\Build\vcvars64.bat')
        )
        $vcvars = $candidates | Where-Object { Test-Path $_ } | Select-Object -First 1
    }
    if (-not $vcvars) { return }
    $envLines = & cmd.exe /c "`"$vcvars`" >nul && set"
    foreach ($line in $envLines) {
        if ($line -match '^([^=]+)=(.*)$') {
            [Environment]::SetEnvironmentVariable($Matches[1], $Matches[2], 'Process')
        }
    }
}

Initialize-MsvcEnv

function Run-Step {
    param([string]$Id, [string]$Name, [scriptblock]$Body)
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    Write-Host ">>> [$Id] $Name" -ForegroundColor Yellow
    try {
        $detail = & $Body
        $sw.Stop()
        $results.Add([pscustomobject]@{ id = $Id; name = $Name; status = 'PASS'; durationMs = $sw.ElapsedMilliseconds; detail = "$detail" })
        Write-Host "<<< PASS [$Id] ($($sw.ElapsedMilliseconds) ms) $detail" -ForegroundColor Green
    } catch {
        $sw.Stop()
        $results.Add([pscustomobject]@{ id = $Id; name = $Name; status = 'FAIL'; durationMs = $sw.ElapsedMilliseconds; detail = $_.Exception.Message })
        Write-Host "<<< FAIL [$Id]: $($_.Exception.Message)" -ForegroundColor Red
        throw
    }
}

$startedEmulatorSerial = $null
$emulatorProc = $null
$overallFailed = $false
$fatalError = ''

try {
    Run-Step 'AND-L0-FE' 'Frontend unit tests & build' {
        Push-Location $desktopDir
        try {
            & npm.cmd test | Out-Host
            if ($LASTEXITCODE -ne 0) { throw "npm test failed ($LASTEXITCODE)" }
            & npm.cmd run build | Out-Host
            if ($LASTEXITCODE -ne 0) { throw "npm run build failed ($LASTEXITCODE)" }
        } finally { Pop-Location }
        return 'frontend ok'
    }

    Run-Step 'AND-L0-RUST' 'Rust Android x86_64 check & bili-core client tests' {
        Push-Location $repoRoot
        try {
            & cargo check --locked -p bili-desktop --target x86_64-linux-android | Out-Host
            if ($LASTEXITCODE -ne 0) { throw "cargo check x86_64-linux-android failed ($LASTEXITCODE)" }
            & cargo test --locked -p bili-core --lib client::tests | Out-Host
            if ($LASTEXITCODE -ne 0) { throw "bili-core client tests failed ($LASTEXITCODE)" }
        } finally { Pop-Location }
        return 'cargo check + client::tests ok'
    }

    $tauriGradleSettings = Join-Path $androidDir 'tauri.settings.gradle'

    if ($Profile -eq 'quick') {
        if (Test-Path $tauriGradleSettings) {
            Run-Step 'AND-L0-JVM' 'Gradle JVM unit tests (testDebugUnitTest)' {
                Push-Location $androidDir
                try {
                    & .\gradlew.bat :app:testUniversalDebugUnitTest -x rustBuildArm64Debug -x rustBuildArmDebug -x rustBuildX86Debug -x rustBuildX86_64Debug --no-daemon | Out-Host
                    if ($LASTEXITCODE -ne 0) { throw "testDebugUnitTest failed ($LASTEXITCODE)" }
                } finally { Pop-Location }
                return 'JVM unit tests ok'
            }
        } else {
            Write-Host 'Note: tauri.settings.gradle not yet generated; run -Profile standard once to generate Gradle bindings and run JVM/instrumented tests.' -ForegroundColor Yellow
        }
        Write-Host 'Profile=quick finished (no emulator run).' -ForegroundColor Green
    } else {
        if (-not $SkipBuild) {
            Run-Step 'AND-L1-APK' 'Build Universal Debug APK (x86_64 + aarch64)' {
                Push-Location $desktopDir
                try {
                    & npm.cmd run tauri -- android build --debug --apk --ci --target x86_64 aarch64 | Out-Host
                    if ($LASTEXITCODE -ne 0) { throw "tauri android build failed ($LASTEXITCODE)" }
                } finally { Pop-Location }
                return 'universal debug apk built'
            }
        } else {
            # Verify prebuilt native .so libraries exist before skipping rustBuild* tasks
            $jniLibsRoot = Join-Path $androidDir 'app\src\main\jniLibs'
            $expectedSo = @(
                (Join-Path $jniLibsRoot 'x86_64\libbili_desktop_lib.so'),
                (Join-Path $jniLibsRoot 'arm64-v8a\libbili_desktop_lib.so')
            )
            $existingSo = @($expectedSo | Where-Object { Test-Path $_ })
            if ($existingSo.Count -eq 0) {
                throw "No prebuilt JNI .so libraries found under '$jniLibsRoot'. Cannot use -SkipBuild; run once without -SkipBuild to generate native libraries."
            }
            Write-Host "Using prebuilt JNI libraries: $($existingSo -join ', ')"
        }

        Run-Step 'AND-L0-JVM' 'Gradle JVM unit tests (testDebugUnitTest)' {
            Push-Location $androidDir
            try {
                & .\gradlew.bat :app:testUniversalDebugUnitTest -x rustBuildArm64Debug -x rustBuildArmDebug -x rustBuildX86Debug -x rustBuildX86_64Debug --no-daemon | Out-Host
                if ($LASTEXITCODE -ne 0) { throw "testDebugUnitTest failed ($LASTEXITCODE)" }
            } finally { Pop-Location }
            return 'JVM unit tests ok'
        }

        $apkPath = Join-Path $androidDir 'app\build\outputs\apk\universal\debug\app-universal-debug.apk'
        if (-not (Test-Path $apkPath)) { throw "APK not found: $apkPath" }

        # Find running emulator or boot headless AVD (strictly emulator-*, never physical device)
        $emuSerial = $null
        $adbOut = (& adb devices) -join "`n"
        if ($adbOut -match '(emulator-\d+)\s+device') {
            $emuSerial = $Matches[1]
            Write-Host "Reusing already-running emulator: $emuSerial"
        } else {
            if (-not $AvdName) {
                $avds = @(& (Join-Path $sdk 'emulator\emulator.exe') -list-avds 2>$null | Where-Object { $_.Trim() -ne '' })
                if (-not $avds -or $avds.Count -eq 0) { throw 'No Android AVD found via emulator -list-avds.' }
                $AvdName = $avds[0].Trim()
            }
            Write-Host "Starting headless Android emulator AVD '$AvdName'..."
            $emuOutLog = Join-Path $reportRoot 'emulator.out.log'
            $emuErrLog = Join-Path $reportRoot 'emulator.err.log'
            $emulatorProc = Start-Process -FilePath (Join-Path $sdk 'emulator\emulator.exe') `
                -ArgumentList @('-avd', $AvdName, '-no-window', '-no-audio', '-no-boot-anim', '-no-snapshot-save', '-gpu', 'swiftshader_indirect') `
                -RedirectStandardOutput $emuOutLog -RedirectStandardError $emuErrLog -PassThru -NoNewWindow

            $booted = $false
            for ($i = 0; $i -lt 90; $i++) {
                Start-Sleep -Seconds 2
                if ($emulatorProc.HasExited) {
                    throw "Android emulator '$AvdName' exited prematurely with code $($emulatorProc.ExitCode). Check $emuErrLog"
                }
                $devs = (& adb devices) -join "`n"
                if ($devs -match '(emulator-\d+)\s+device') {
                    $cand = $Matches[1]
                    $bc = ((& adb -s $cand shell getprop sys.boot_completed 2>$null) -join '').Trim()
                    if ($bc -eq '1') {
                        $emuSerial = $cand
                        $startedEmulatorSerial = $cand
                        $booted = $true
                        break
                    }
                }
            }
            if (-not $booted) { throw "Android emulator '$AvdName' did not finish booting within 180s." }
            # Dismiss keyguard & wait briefly for PackageManager
            & adb -s $emuSerial shell input keyevent 82 2>$null | Out-Null
            Start-Sleep -Seconds 3
        }

        $env:ANDROID_SERIAL = $emuSerial

        Run-Step 'AND-L2-INSTRUMENT' 'Gradle Android instrumented tests (SessionVault / MediaBridge / Notification)' {
            Push-Location $androidDir
            try {
                & .\gradlew.bat :app:connectedUniversalDebugAndroidTest -x rustBuildArm64Debug -x rustBuildArmDebug -x rustBuildX86Debug -x rustBuildX86_64Debug --no-daemon | Out-Host
                if ($LASTEXITCODE -ne 0) { throw "connectedDebugAndroidTest failed ($LASTEXITCODE)" }
            } finally { Pop-Location }
            return "passed on $emuSerial"
        }

        Run-Step 'AND-L2-SMOKE' 'Install APK, cold launch MainActivity, verify alive & zero crash' {
            & adb -s $emuSerial uninstall com.bilibilidown.rust 2>$null | Out-Null
            & adb -s $emuSerial install -r $apkPath | Out-Host
            if ($LASTEXITCODE -ne 0) { throw "adb install failed ($LASTEXITCODE)" }

            & adb -s $emuSerial logcat -c
            & adb -s $emuSerial shell am start -W -n com.bilibilidown.rust/.MainActivity | Out-Host
            if ($LASTEXITCODE -ne 0) { throw "am start failed ($LASTEXITCODE)" }
            Start-Sleep -Seconds 5

            $pidOut = ((& adb -s $emuSerial shell pidof com.bilibilidown.rust 2>$null) -join '').Trim()
            if (-not $pidOut) {
                $crashLog = (& adb -s $emuSerial logcat -d -s AndroidRuntime:E RustStdoutStderr:E) -join "`n"
                throw "App process died after launch!`n$crashLog"
            }

            $shotFile = Join-Path $reportRoot 'android-launch.png'
            & cmd.exe /c "adb -s $emuSerial exec-out screencap -p > `"$shotFile`""
            $logcatText = (& adb -s $emuSerial logcat -d -t 200) -join "`n"
            Write-Utf8NoBom -Path (Join-Path $reportRoot 'logcat.txt') -Content $logcatText

            $fatal = (& adb -s $emuSerial logcat -d -s AndroidRuntime:E) -join "`n"
            if ($fatal -match 'FATAL EXCEPTION') {
                throw "Detected FATAL EXCEPTION in logcat:`n$fatal"
            }
            return "pid=$pidOut, screenshot=android-launch.png"
        }

        if ($Profile -eq 'release') {
            $releaseApkDir = Join-Path $androidDir 'app\build\outputs\apk\universal\release'
            if (-not $SkipBuild) {
                Run-Step 'AND-L2-RELEASE-APK' 'Build Universal Release APK (x86_64 + aarch64)' {
                    Push-Location $desktopDir
                    try {
                        & npm.cmd run tauri -- android build --apk --ci --target x86_64 aarch64 | Out-Host
                        if ($LASTEXITCODE -ne 0) { throw "tauri android release build failed ($LASTEXITCODE)" }
                    } finally { Pop-Location }
                    return 'universal release apk built'
                }
            }

            Run-Step 'AND-L2-ALIGN' 'Verify Release APK signature & 16 KB ZIP alignment' {
                $releaseApks = @(Get-ChildItem -Path $releaseApkDir -Filter 'app-universal-release*.apk' -File -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending)
                if ($releaseApks.Count -eq 0) {
                    throw "Release APK not found under $releaseApkDir"
                }
                $releaseApkPath = $releaseApks[0].FullName
                $isUnsigned = $releaseApks[0].Name -like '*-unsigned.apk'

                $buildToolsDirs = @(Sort-BySemanticVersionDesc (Get-ChildItem -Path (Join-Path $sdk 'build-tools') -Directory -ErrorAction SilentlyContinue))
                if ($buildToolsDirs.Count -eq 0) { throw 'Android build-tools not found' }
                $buildTools = $buildToolsDirs[0]
                $zipalign = Join-Path $buildTools.FullName 'zipalign.exe'
                $apksigner = Join-Path $buildTools.FullName 'apksigner.bat'
                if (-not (Test-Path $zipalign)) { throw "zipalign not found: $zipalign" }
                & $zipalign -c -P 16 -v 4 $releaseApkPath | Out-Null
                if ($LASTEXITCODE -ne 0) { throw "zipalign 16KB check failed ($LASTEXITCODE)" }
                if ($isUnsigned) {
                    Write-Warning "Release APK is unsigned ($releaseApkPath); skipped apksigner verify."
                    return 'release apk 16KB aligned (unsigned; apksigner skipped)'
                }
                if (-not (Test-Path $apksigner)) { throw "apksigner not found: $apksigner" }
                & $apksigner verify $releaseApkPath | Out-Host
                if ($LASTEXITCODE -ne 0) { throw "apksigner verify failed ($LASTEXITCODE)" }
                return 'release apk 16KB aligned + signature valid'
            }
        }
    }
} catch {
    $overallFailed = $true
    $fatalError = $_.Exception.ToString()
    Write-Host "FATAL ERROR: $($_.Exception.Message)" -ForegroundColor Red
} finally {
    if ($startedEmulatorSerial -and (-not $KeepEmulatorRunning)) {
        Write-Host "Stopping emulator $startedEmulatorSerial..."
        & adb -s $startedEmulatorSerial emu kill 2>$null | Out-Null
        Start-Sleep -Seconds 3
    }
    if ($emulatorProc -and (-not $emulatorProc.HasExited) -and (-not $KeepEmulatorRunning)) {
        Stop-Process -Id $emulatorProc.Id -Force -ErrorAction SilentlyContinue
    }

    $passed = @($results | Where-Object { $_.status -eq 'PASS' }).Count
    $failed = @($results | Where-Object { $_.status -eq 'FAIL' }).Count
    $summaryObj = [pscustomobject]@{
        timestamp  = (Get-Date).ToString('o')
        profile    = $Profile
        total      = $results.Count
        passed     = $passed
        failed     = $failed
        fatalError = $fatalError
        results    = $results
    }
    Write-Utf8NoBom -Path (Join-Path $reportRoot 'results.json') -Content ($summaryObj | ConvertTo-Json -Depth 5)

    $md = @(
        '# Android AVD Automated Regression Report',
        '',
        "- **Time**: $($summaryObj.timestamp)",
        "- **Profile**: $Profile",
        "- **Summary**: **$passed/$($results.Count) PASS**, **$failed FAIL**"
    )
    if ($fatalError) {
        $fatalLine = ($fatalError -split '\r?\n' | Select-Object -First 1) -replace '\|', '\|'
        $md += "- **Fatal Error**: $fatalLine"
    }
    $md += @(
        '',
        '| ID | Step | Status | Duration | Notes |',
        '| --- | --- | --- | --- | --- |'
    )
    foreach ($r in $results) {
        $note = ($r.detail -replace '\r?\n', ' ' -replace '\|', '\|')
        $md += "| $($r.id) | $($r.name) | **$($r.status)** | $($r.durationMs) ms | $note |"
    }
    Write-Utf8NoBom -Path (Join-Path $reportRoot 'summary.md') -Content ($md -join "`n")
    Write-Host "`nAndroid Report: $reportRoot"
    Write-Host ($md -join "`n")
}

if ($overallFailed) { exit 1 }
exit 0
