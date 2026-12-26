<#
.SYNOPSIS
    End-to-end automated regression runner for BilibiliDown Rust (Windows Host + Win11 LTSC VM).
.DESCRIPTION
    VM configuration for profiles other than 'quick' can be passed via parameters or env vars:
      E2E_VMX_PATH, E2E_VMWARE_DIR, E2E_SHARED_HOST_DIR, E2E_GUEST_USER, E2E_GUEST_PASS
.PARAMETER Profile
    quick    : L0 host checks only (frontend tests/build, cargo fmt, clippy, cargo test --workspace)
    standard : L0 + L1 (Release CLI + NSIS installer) + L2 (VM clean-OS offline install/CLI/GUI/tray/portable/uninstall)
    release  : L0 + L1 + L2 + L3 (Live Bilibili Canary < 10 MB)
#>
[CmdletBinding()]
param(
    [ValidateSet('quick', 'standard', 'release')]
    [string]$Profile = 'standard',
    [switch]$SkipL0,
    [switch]$SkipBuild,
    [switch]$LiveCanary,
    [string]$LiveBv = 'BV1qW4y1a7fU',
    [string]$VmxPath = $env:E2E_VMX_PATH,
    [string]$VmwareDir = $env:E2E_VMWARE_DIR,
    [string]$SharedHostDir = $env:E2E_SHARED_HOST_DIR,
    [string]$GuestShareName = $(if ($env:E2E_GUEST_SHARE_NAME) { $env:E2E_GUEST_SHARE_NAME } else { 'shared' }),
    [string]$SnapshotName = 'auto-test-gui',
    [string]$GuestUser = $env:E2E_GUEST_USER,
    [string]$GuestPass = $env:E2E_GUEST_PASS
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$env:NO_PROXY = 'localhost,127.0.0.1,::1'
$env:no_proxy = 'localhost,127.0.0.1,::1'

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$desktopDir = Join-Path $repoRoot 'apps\desktop'
$timestamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$reportRoot = Join-Path $repoRoot "target\e2e-reports\windows-$timestamp"
New-Item -ItemType Directory -Force -Path $reportRoot | Out-Null

$enableLive = $LiveCanary -or ($Profile -eq 'release')
$stepLog = New-Object System.Collections.Generic.List[object]

function Write-Utf8NoBom {
    param([string]$Path, [string]$Content)
    [System.IO.File]::WriteAllText($Path, $Content, [System.Text.UTF8Encoding]::new($false))
}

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
    Write-Host "Loading MSVC environment from $vcvars..."
    $envLines = & cmd.exe /c "`"$vcvars`" >nul && set"
    foreach ($line in $envLines) {
        if ($line -match '^([^=]+)=(.*)$') {
            [Environment]::SetEnvironmentVariable($Matches[1], $Matches[2], 'Process')
        }
    }
}

Initialize-MsvcEnv

function Write-Section([string]$Title) {
    Write-Host "`n============================================================" -ForegroundColor Cyan
    Write-Host "  $Title" -ForegroundColor Cyan
    Write-Host "============================================================" -ForegroundColor Cyan
}

function Invoke-HostStep {
    param([string]$Id, [string]$Name, [scriptblock]$Action)
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    Write-Host ">>> [$Id] $Name" -ForegroundColor Yellow
    try {
        & $Action
        $sw.Stop()
        $stepLog.Add([pscustomobject]@{ id = $Id; name = $Name; status = 'PASS'; durationMs = $sw.ElapsedMilliseconds; error = '' })
        Write-Host "<<< PASS [$Id] ($($sw.ElapsedMilliseconds) ms)" -ForegroundColor Green
    } catch {
        $sw.Stop()
        $stepLog.Add([pscustomobject]@{ id = $Id; name = $Name; status = 'FAIL'; durationMs = $sw.ElapsedMilliseconds; error = $_.Exception.Message })
        Write-Host "<<< FAIL [$Id]: $($_.Exception.Message)" -ForegroundColor Red
        throw
    }
}

# ==============================================================================
# L0: Host Static Analysis, Unit Tests & Workspace Integration Tests
# ==============================================================================
if (-not $SkipL0) {
    Write-Section 'L0: Host Static Analysis & Workspace Tests'

    Invoke-HostStep 'L0-FE-TEST' 'Frontend unit tests (node --test)' {
        Push-Location $desktopDir
        try {
            & npm.cmd test
            if ($LASTEXITCODE -ne 0) { throw "npm test failed with exit code $LASTEXITCODE" }
        } finally { Pop-Location }
    }

    Invoke-HostStep 'L0-FE-BUILD' 'Frontend TypeScript & Vite build' {
        Push-Location $desktopDir
        try {
            & npm.cmd run build
            if ($LASTEXITCODE -ne 0) { throw "npm run build failed with exit code $LASTEXITCODE" }
        } finally { Pop-Location }
    }

    Invoke-HostStep 'L0-RUST-FMT' 'Rust formatting check (cargo fmt)' {
        Push-Location $repoRoot
        try {
            & cargo fmt --all -- --check
            if ($LASTEXITCODE -ne 0) { throw "cargo fmt check failed with exit code $LASTEXITCODE" }
        } finally { Pop-Location }
    }

    Invoke-HostStep 'L0-RUST-CLIPPY' 'Rust Clippy lints (-D warnings)' {
        Push-Location $repoRoot
        try {
            & cargo clippy --workspace --all-targets -- -D warnings
            if ($LASTEXITCODE -ne 0) { throw "cargo clippy failed with exit code $LASTEXITCODE" }
        } finally { Pop-Location }
    }

    Invoke-HostStep 'L0-RUST-TEST' 'Rust workspace tests (bili-core robustness & reliability)' {
        Push-Location $repoRoot
        try {
            & cargo test --workspace
            if ($LASTEXITCODE -ne 0) { throw "cargo test failed with exit code $LASTEXITCODE" }
        } finally { Pop-Location }
    }
}

if ($Profile -eq 'quick') {
    Write-Section 'Profile=quick complete (L0 passed)'
    Write-Utf8NoBom -Path (Join-Path $reportRoot 'host-steps.json') -Content ($stepLog | ConvertTo-Json -Depth 4)
    exit 0
}

# Validate required VM parameters for L2/L3 profiles
if ([string]::IsNullOrWhiteSpace($VmxPath)) { throw 'Missing VMX path. Pass -VmxPath or set env E2E_VMX_PATH.' }
if ([string]::IsNullOrWhiteSpace($VmwareDir)) { throw 'Missing VMware directory. Pass -VmwareDir or set env E2E_VMWARE_DIR.' }
if ([string]::IsNullOrWhiteSpace($SharedHostDir)) { throw 'Missing shared host directory. Pass -SharedHostDir or set env E2E_SHARED_HOST_DIR.' }
if ([string]::IsNullOrWhiteSpace($GuestUser)) { throw 'Missing guest username. Pass -GuestUser or set env E2E_GUEST_USER.' }
if ([string]::IsNullOrWhiteSpace($GuestPass)) { throw 'Missing guest password. Pass -GuestPass or set env E2E_GUEST_PASS.' }

# ==============================================================================
# L1: Host Release Build (bili.exe + NSIS Installer)
# ==============================================================================
Write-Section 'L1: Release Artifacts (bili.exe + NSIS Installer)'

$cliExe = Join-Path $repoRoot 'target\release\bili.exe'
$nsisDir = Join-Path $repoRoot 'target\release\bundle\nsis'

if (-not $SkipBuild) {
    Invoke-HostStep 'L1-BUILD-CLI' 'Build Release bili-cli (bili.exe)' {
        Push-Location $repoRoot
        try {
            & cargo build --release -p bili-cli
            if ($LASTEXITCODE -ne 0) { throw "cargo build --release -p bili-cli failed ($LASTEXITCODE)" }
        } finally { Pop-Location }
    }

    Invoke-HostStep 'L1-BUILD-NSIS' 'Build Release Tauri NSIS Installer' {
        Push-Location $desktopDir
        try {
            & npm.cmd run tauri -- build --bundles nsis --config src-tauri/tauri.windows.conf.json
            if ($LASTEXITCODE -ne 0) { throw "tauri build nsis failed ($LASTEXITCODE)" }
        } finally { Pop-Location }
    }
}

if (-not (Test-Path $cliExe)) { throw "Release CLI not found: $cliExe" }
$nsisInstaller = Get-ChildItem -Path $nsisDir -Filter '*_x64-setup.exe' -ErrorAction SilentlyContinue |
    Sort-Object LastWriteTime -Descending |
    Select-Object -First 1
if (-not $nsisInstaller) { throw "NSIS installer (*_x64-setup.exe) not found in $nsisDir" }
Write-Host "Using CLI      : $cliExe"
Write-Host "Using Installer: $($nsisInstaller.FullName)"

# ==============================================================================
# L2 (+ Optional L3): Win11 LTSC VM Full Clean-OS Regression
# ==============================================================================
Write-Section "L2: Win11 VM Full Clean-OS E2E (Snapshot=$SnapshotName, LiveCanary=$enableLive)"

$vmrun = Join-Path $VmwareDir 'vmrun.exe'
$vmcli = Join-Path $VmwareDir 'vmcli.exe'
if (-not (Test-Path $vmrun)) { throw "vmrun not found: $vmrun" }
if (-not (Test-Path $VmxPath)) { throw "vmx not found: $VmxPath" }

function Invoke-VmRun {
    param([string[]]$Arguments)
    $out = & $vmrun @Arguments 2>&1
    return @{ Output = ($out -join "`n"); ExitCode = $LASTEXITCODE }
}

function Wait-VmStopped {
    param([int]$TimeoutSec = 90)
    for ($i = 0; $i -lt $TimeoutSec; $i += 2) {
        $list = (Invoke-VmRun @('-T', 'ws', 'list')).Output
        if ($list -notmatch [regex]::Escape((Split-Path $VmxPath -Leaf))) { return }
        Start-Sleep -Seconds 2
    }
    throw "VM did not stop within $TimeoutSec seconds."
}

function Wait-GuestReady {
    param([int]$TimeoutSec = 90)
    for ($i = 0; $i -lt $TimeoutSec; $i += 2) {
        $st = (Invoke-VmRun @('-T', 'ws', 'checkToolsState', $VmxPath)).Output
        if ($st -match 'running') { return }
        $probe = Invoke-VmRun @('-T', 'ws', '-gu', $GuestUser, '-gp', $GuestPass, 'fileExistsInGuest', $VmxPath, 'C:\Windows\System32\cmd.exe')
        if ($probe.ExitCode -eq 0 -and $probe.Output -match 'exists') { return }
        Start-Sleep -Seconds 2
    }
    throw "VM Guest Operations did not become ready within $TimeoutSec seconds."
}

$snaps = (Invoke-VmRun @('-T', 'ws', 'listSnapshots', $VmxPath)).Output
if ($snaps -notmatch "(?m)^$([regex]::Escape($SnapshotName))\r?$") {
    throw "Snapshot '$SnapshotName' not found. Run e2e/windows/prepare-vm-snapshot.ps1 first.`nAvailable:`n$snaps"
}

$runTag = "e2e-run-$timestamp"
$shareRunHost = Join-Path $SharedHostDir $runTag
New-Item -ItemType Directory -Force -Path (Join-Path $shareRunHost 'mock') | Out-Null

$guestExitCode = 1
try {
    # Stage artifacts into VM shared folder
    Copy-Item -Force $nsisInstaller.FullName (Join-Path $shareRunHost 'installer.exe')
    Copy-Item -Force $cliExe (Join-Path $shareRunHost 'bili.exe')
    Copy-Item -Force (Join-Path $PSScriptRoot 'guest-suite.mjs') (Join-Path $shareRunHost 'guest-suite.mjs')
    Copy-Item -Force (Join-Path $PSScriptRoot '..\mock\*.mjs') (Join-Path $shareRunHost 'mock\')

    $escapedLiveBv = $LiveBv -replace "'", "''"
    $liveAppendBlock = if ($enableLive) {
        "`$nodeArgs += @('--live-canary', '--live-bv', '$escapedLiveBv')"
    } else {
        ''
    }
    $waitDesktopCode = @'
param(
    [Parameter(Mandatory = $true)][string]$GuestUser
)
$ErrorActionPreference = 'Stop'
$escapedUser = [regex]::Escape($GuestUser)
for ($i = 0; $i -lt 45; $i++) {
    $q = (& query session 2>&1) -join "`r`n"
    $exp = @(Get-Process -Name explorer -ErrorAction SilentlyContinue | Where-Object { $_.SessionId -ge 1 }).Count
    $vmusr = @(Get-Process -Name vmtoolsd -ErrorAction SilentlyContinue | Where-Object { $_.SessionId -ge 1 }).Count
    if (($q -match "console\s+$escapedUser\s+\d+\s+(Active|运行中)") -and ($exp -gt 0) -and ($vmusr -gt 0)) {
        Start-Sleep -Seconds 2
        exit 0
    }
    Start-Sleep -Seconds 2
}
throw "Interactive desktop session ($GuestUser + explorer.exe + vmtoolsd user session) did not become ready."
'@
    $waitDesktopHost = Join-Path $shareRunHost 'wait-desktop.ps1'
    [System.IO.File]::WriteAllText($waitDesktopHost, $waitDesktopCode, [System.Text.UTF8Encoding]::new($true))

    $launchGuestCode = @"
`$ErrorActionPreference = 'Stop'
`$ProgressPreference = 'SilentlyContinue'
`$share = '\\vmware-host\Shared Folders\$GuestShareName\$runTag'
`$binDir = 'C:\vm-test\bin'
`$reportLocal = 'C:\vm-test\report'
`$doneFile = 'C:\vm-test\done.exitcode'
New-Item -ItemType Directory -Force -Path "`$binDir\mock", `$reportLocal | Out-Null

Copy-Item -Force (Join-Path `$share 'installer.exe') (Join-Path `$binDir 'installer.exe')
Copy-Item -Force (Join-Path `$share 'bili.exe') (Join-Path `$binDir 'bili.exe')
Copy-Item -Force (Join-Path `$share 'guest-suite.mjs') (Join-Path `$binDir 'guest-suite.mjs')
Copy-Item -Force (Join-Path `$share 'mock\*.mjs') (Join-Path `$binDir 'mock\')

`$nodeExe = 'C:\vm-tools\node\node.exe'
`$nodeArgs = @(
    (Join-Path `$binDir 'guest-suite.mjs'),
    '--installer', (Join-Path `$binDir 'installer.exe'),
    '--cli', (Join-Path `$binDir 'bili.exe'),
    '--mock-script', (Join-Path `$binDir 'mock\bili-mock-proxy.mjs'),
    '--report-dir', `$reportLocal
)
$liveAppendBlock

`$exitCode = 1
try {
    & `$nodeExe @nodeArgs
    `$exitCode = `$LASTEXITCODE
} catch {
    `$errTxt = `$_.Exception.ToString()
    [System.IO.File]::WriteAllText((Join-Path `$reportLocal 'launcher-error.txt'), `$errTxt, [System.Text.UTF8Encoding]::new(`$false))
    `$exitCode = 99
} finally {
    `$shareReport = Join-Path `$share 'report'
    New-Item -ItemType Directory -Force -Path `$shareReport | Out-Null
    Copy-Item -Recurse -Force "`$reportLocal\*" `$shareReport -ErrorAction SilentlyContinue
    [System.IO.File]::WriteAllText(`$doneFile, "`$exitCode", [System.Text.UTF8Encoding]::new(`$false))
}
exit `$exitCode
"@
    $launchGuestHost = Join-Path $shareRunHost 'launch-guest.ps1'
    [System.IO.File]::WriteAllText($launchGuestHost, $launchGuestCode, [System.Text.UTF8Encoding]::new($true))

    # Wrapper run via standard runProgramInGuest that dispatches launch-guest.ps1 into
    # the guest user's active interactive Session 1 via Scheduled Task (works reliably in nogui mode).
    $dispatchCode = @'
param(
    [Parameter(Mandatory = $true)][string]$GuestUser
)
$ErrorActionPreference = 'Stop'
$taskName = 'BiliE2EInteractiveRunner'
$doneFile = 'C:\vm-test\done.exitcode'
if (Test-Path 'C:\vm-test') { Remove-Item -Recurse -Force 'C:\vm-test' -ErrorAction SilentlyContinue }
New-Item -ItemType Directory -Force -Path 'C:\vm-test' | Out-Null
& icacls 'C:\vm-test' /grant "${GuestUser}:(OI)(CI)F" /Q | Out-Null

Unregister-ScheduledTask -TaskName $taskName -Confirm:$false -ErrorAction SilentlyContinue
$action = New-ScheduledTaskAction `
    -Execute 'C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe' `
    -Argument '-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File C:\vm-setup\launch-guest.ps1'
$principal = New-ScheduledTaskPrincipal -UserId $GuestUser -LogonType Interactive -RunLevel Limited
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Minutes 20)
Register-ScheduledTask -TaskName $taskName -Action $action -Principal $principal -Settings $settings -Force | Out-Null

Start-ScheduledTask -TaskName $taskName

$exitCode = 1
$finished = $false
for ($i = 0; $i -lt 360; $i++) {
    Start-Sleep -Seconds 2
    if (Test-Path $doneFile) {
        $raw = (Get-Content $doneFile -Raw -Encoding UTF8).Trim()
        if ($raw -match '^-?\d+$') { $exitCode = [int]$raw }
        $finished = $true
        break
    }
    $info = Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue
    if ($info -and $info.State -eq 'Ready' -and $i -gt 5) {
        if (Test-Path $doneFile) {
            $raw = (Get-Content $doneFile -Raw -Encoding UTF8).Trim()
            if ($raw -match '^-?\d+$') { $exitCode = [int]$raw }
            $finished = $true
        }
        break
    }
}
Unregister-ScheduledTask -TaskName $taskName -Confirm:$false -ErrorAction SilentlyContinue
if (-not $finished) {
    throw "Interactive guest suite did not produce done.exitcode (timeout or early crash)."
}
exit $exitCode
'@
    $dispatchHost = Join-Path $shareRunHost 'dispatch-interactive.ps1'
    [System.IO.File]::WriteAllText($dispatchHost, $dispatchCode, [System.Text.UTF8Encoding]::new($true))

    # Stop VM if running, revert to clean auto-test-gui snapshot, start nogui
    $running = (Invoke-VmRun @('-T', 'ws', 'list')).Output
    if ($running -match [regex]::Escape((Split-Path $VmxPath -Leaf))) {
        Write-Host 'Stopping currently running VM...'
        [void](Invoke-VmRun @('-T', 'ws', 'stop', $VmxPath, 'soft'))
        Wait-VmStopped
    }

    Write-Host "Reverting VM to snapshot '$SnapshotName'..."
    $rev = Invoke-VmRun @('-T', 'ws', 'revertToSnapshot', $VmxPath, $SnapshotName)
    if ($rev.ExitCode -ne 0) { throw "revertToSnapshot failed: $($rev.Output)" }

    Write-Host 'Starting VM (nogui)...'
    $st = Invoke-VmRun @('-T', 'ws', 'start', $VmxPath, 'nogui')
    if ($st.ExitCode -ne 0) { throw "vm start failed: $($st.Output)" }
    Wait-GuestReady

    # Ensure target directory exists in guest before copying setup scripts
    [void](Invoke-VmRun @('-T', 'ws', '-gu', $GuestUser, '-gp', $GuestPass, 'runProgramInGuest', $VmxPath, 'C:\Windows\System32\cmd.exe', '/c', 'if not exist C:\vm-setup mkdir C:\vm-setup'))

    # Wait until guest interactive desktop is fully loaded
    Write-Host "Waiting for guest user '$GuestUser' interactive desktop session..."
    $cpW = Invoke-VmRun @('-T', 'ws', '-gu', $GuestUser, '-gp', $GuestPass, 'copyFileFromHostToGuest', $VmxPath, $waitDesktopHost, 'C:\vm-setup\wait-desktop.ps1')
    if ($cpW.ExitCode -ne 0) { throw "copy wait-desktop.ps1 failed: $($cpW.Output)" }
    $runW = Invoke-VmRun @('-T', 'ws', '-gu', $GuestUser, '-gp', $GuestPass, 'runProgramInGuest', $VmxPath, 'C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe', '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', 'C:\vm-setup\wait-desktop.ps1', '-GuestUser', $GuestUser)
    if ($runW.ExitCode -ne 0) { throw "Desktop session did not become ready: $($runW.Output)" }

    # Copy launch-guest.ps1 + dispatch-interactive.ps1 and execute inside guest Session 1
    Write-Host 'Running full Windows E2E suite inside guest interactive session (Scheduled Task Session 1)...'
    $cpL = Invoke-VmRun @('-T', 'ws', '-gu', $GuestUser, '-gp', $GuestPass, 'copyFileFromHostToGuest', $VmxPath, $launchGuestHost, 'C:\vm-setup\launch-guest.ps1')
    if ($cpL.ExitCode -ne 0) { throw "copy launch-guest.ps1 failed: $($cpL.Output)" }
    $cpD = Invoke-VmRun @('-T', 'ws', '-gu', $GuestUser, '-gp', $GuestPass, 'copyFileFromHostToGuest', $VmxPath, $dispatchHost, 'C:\vm-setup\dispatch-interactive.ps1')
    if ($cpD.ExitCode -ne 0) { throw "copy dispatch-interactive.ps1 failed: $($cpD.Output)" }

    $runL = Invoke-VmRun @('-T', 'ws', '-gu', $GuestUser, '-gp', $GuestPass, 'runProgramInGuest', $VmxPath, 'C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe', '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', 'C:\vm-setup\dispatch-interactive.ps1', '-GuestUser', $GuestUser)
    $guestExitCode = $runL.ExitCode
    if ($runL.Output) { Write-Host $runL.Output }

    # Capture final VM screen when vmcli is available
    if (Test-Path $vmcli) {
        & $vmcli $VmxPath MKS captureScreenshot (Join-Path $reportRoot 'vm-final-screen.png') 2>$null | Out-Null
    } else {
        Write-Warning "vmcli not found at '$vmcli'; skipping final VM screenshot."
    }
}
finally {
    # Copy guest reports to host reportRoot
    $shareReport = Join-Path $shareRunHost 'report'
    if (Test-Path $shareReport) {
        Copy-Item -Recurse -Force "$shareReport\*" $reportRoot -ErrorAction SilentlyContinue
    }
    Write-Utf8NoBom -Path (Join-Path $reportRoot 'host-steps.json') -Content ($stepLog | ConvertTo-Json -Depth 4)

    # Always shut down VM to release RAM and clean shared dir
    $runningEnd = (Invoke-VmRun @('-T', 'ws', 'list')).Output
    if ($runningEnd -match [regex]::Escape((Split-Path $VmxPath -Leaf))) {
        Write-Host 'Shutting down VM cleanly to release host RAM...'
        [void](Invoke-VmRun @('-T', 'ws', 'stop', $VmxPath, 'soft'))
        try { Wait-VmStopped -TimeoutSec 90 } catch {
            Write-Warning 'Soft stop timed out; issuing hard stop.'
            [void](Invoke-VmRun @('-T', 'ws', 'stop', $VmxPath, 'hard'))
        }
    }
    Remove-Item -Recurse -Force $shareRunHost -ErrorAction SilentlyContinue
}

Write-Section "Windows E2E Report: $reportRoot"
$summaryMd = Join-Path $reportRoot 'summary.md'
if (Test-Path $summaryMd) {
    Get-Content $summaryMd -Encoding UTF8 | Write-Host
} else {
    Write-Warning "Guest summary.md not found! Check logs in $reportRoot"
}

if ($guestExitCode -ne 0) {
    Write-Host "Windows E2E FAILED (guest exit code $guestExitCode). Full artifacts: $reportRoot" -ForegroundColor Red
    exit 1
}

Write-Host "Windows E2E ALL PASSED! Full artifacts: $reportRoot" -ForegroundColor Green
exit 0
