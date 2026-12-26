<#
.SYNOPSIS
    Derive the 'auto-test-gui' VMware snapshot from 'clean-with-runtimes' without modifying baseline snapshots.
.DESCRIPTION
    Configures persistent AutoAdminLogon for the specified guest user, disables lockscreen/sleep,
    installs offline host node.exe + playwright-core into C:\vm-tools, verifies auto-login
    after a clean reboot, shuts down cleanly, and captures snapshot 'auto-test-gui'.

    Required configuration can be supplied via parameters or environment variables:
      E2E_VMX_PATH, E2E_VMWARE_DIR, E2E_SHARED_HOST_DIR, E2E_GUEST_USER, E2E_GUEST_PASS
#>
[CmdletBinding()]
param(
    [string]$VmxPath = $env:E2E_VMX_PATH,
    [string]$VmwareDir = $env:E2E_VMWARE_DIR,
    [string]$SharedHostDir = $env:E2E_SHARED_HOST_DIR,
    [string]$GuestShareName = $(if ($env:E2E_GUEST_SHARE_NAME) { $env:E2E_GUEST_SHARE_NAME } else { 'shared' }),
    [string]$GuestUser = $env:E2E_GUEST_USER,
    [string]$GuestPass = $env:E2E_GUEST_PASS,
    [string]$BaseSnapshot = 'clean-with-runtimes',
    [string]$TargetSnapshot = 'auto-test-gui',
    [switch]$Force
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ([string]::IsNullOrWhiteSpace($VmxPath)) { throw 'Missing VMX path. Pass -VmxPath or set env E2E_VMX_PATH.' }
if ([string]::IsNullOrWhiteSpace($VmwareDir)) { throw 'Missing VMware directory. Pass -VmwareDir or set env E2E_VMWARE_DIR.' }
if ([string]::IsNullOrWhiteSpace($SharedHostDir)) { throw 'Missing shared host directory. Pass -SharedHostDir or set env E2E_SHARED_HOST_DIR.' }
if ([string]::IsNullOrWhiteSpace($GuestUser)) { throw 'Missing guest username. Pass -GuestUser or set env E2E_GUEST_USER.' }
if ([string]::IsNullOrWhiteSpace($GuestPass)) { throw 'Missing guest password. Pass -GuestPass or set env E2E_GUEST_PASS.' }

$vmrun = Join-Path $VmwareDir 'vmrun.exe'
$vmcli = Join-Path $VmwareDir 'vmcli.exe'
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$pwZip = Join-Path $repoRoot 'target\e2e-stage\playwright-core.zip'
$pwSourceDir = Join-Path $repoRoot 'e2e\node_modules\playwright-core'
$nodeSrc = (Get-Command node).Source

if (-not (Test-Path $vmrun)) { throw "vmrun not found: $vmrun" }
if (-not (Test-Path $VmxPath)) { throw "vmx not found: $VmxPath" }

# Auto-package playwright-core.zip when missing and local e2e/node_modules exists
if (-not (Test-Path $pwZip)) {
    if (Test-Path $pwSourceDir) {
        Write-Host "playwright-core.zip not found; packaging from $pwSourceDir..."
        New-Item -ItemType Directory -Force -Path (Split-Path $pwZip -Parent) | Out-Null
        Compress-Archive -Path $pwSourceDir -DestinationPath $pwZip -Force
    } else {
        throw "playwright-core.zip not found at '$pwZip' and source dir '$pwSourceDir' is missing. Run 'cd e2e; npm ci' first to install playwright-core locally, or pre-stage target\e2e-stage\playwright-core.zip."
    }
}

if ($TargetSnapshot -in @('clean-base', 'clean-with-runtimes')) {
    throw "Refusing to overwrite protected baseline snapshot: $TargetSnapshot"
}

function Invoke-VmRun {
    param([string[]]$Arguments)
    $out = & $vmrun @Arguments 2>&1
    $code = $LASTEXITCODE
    return @{ Output = ($out -join "`n"); ExitCode = $code }
}

function Wait-VmStopped {
    param([int]$TimeoutSec = 90)
    for ($i = 0; $i -lt $TimeoutSec; $i += 2) {
        $list = (Invoke-VmRun @('-T', 'ws', 'list')).Output
        if ($list -notmatch [regex]::Escape((Split-Path $VmxPath -Leaf))) {
            return
        }
        Start-Sleep -Seconds 2
    }
    throw "VM did not stop within $TimeoutSec seconds."
}

function Wait-ToolsRunning {
    param([int]$TimeoutSec = 90)
    for ($i = 0; $i -lt $TimeoutSec; $i += 2) {
        $st = (Invoke-VmRun @('-T', 'ws', 'checkToolsState', $VmxPath)).Output
        if ($st -match 'running') {
            return
        }
        $probe = Invoke-VmRun @('-T', 'ws', '-gu', $GuestUser, '-gp', $GuestPass, 'fileExistsInGuest', $VmxPath, 'C:\Windows\System32\cmd.exe')
        if ($probe.ExitCode -eq 0 -and $probe.Output -match 'exists') {
            return
        }
        Start-Sleep -Seconds 2
    }
    throw "VMware Guest Operations did not become ready within $TimeoutSec seconds."
}

$snaps = (Invoke-VmRun @('-T', 'ws', 'listSnapshots', $VmxPath)).Output
if ($snaps -notmatch "(?m)^$([regex]::Escape($BaseSnapshot))\r?$") {
    throw "Base snapshot '$BaseSnapshot' not found. Available:`n$snaps"
}
if ($snaps -match "(?m)^$([regex]::Escape($TargetSnapshot))\r?$") {
    if (-not $Force) {
        Write-Host "Snapshot '$TargetSnapshot' already exists. Pass -Force to recreate."
        exit 0
    }
    Write-Host "Deleting existing '$TargetSnapshot' snapshot..."
    $del = Invoke-VmRun @('-T', 'ws', 'deleteSnapshot', $VmxPath, $TargetSnapshot)
    if ($del.ExitCode -ne 0) { throw "Failed to delete snapshot: $($del.Output)" }
}

# Ensure VM is stopped before reverting
$running = (Invoke-VmRun @('-T', 'ws', 'list')).Output
if ($running -match [regex]::Escape((Split-Path $VmxPath -Leaf))) {
    Write-Host 'Stopping currently running VM...'
    [void](Invoke-VmRun @('-T', 'ws', 'stop', $VmxPath, 'soft'))
    Wait-VmStopped
}

$stageHost = Join-Path $SharedHostDir '_prep_snapshot'
$reportDir = Join-Path $repoRoot 'target\e2e-stage'
New-Item -ItemType Directory -Force -Path $stageHost | Out-Null
New-Item -ItemType Directory -Force -Path $reportDir | Out-Null

try {
    Write-Host 'Staging offline node.exe, playwright-core.zip, and transient guest config to VM shared folder...'
    Copy-Item -Force $nodeSrc (Join-Path $stageHost 'node.exe')
    Copy-Item -Force $pwZip (Join-Path $stageHost 'playwright-core.zip')

    # Pass guest credentials and share metadata via an ephemeral JSON file deleted in finally.
    $guestParamsJson = @{
        guestUser = $GuestUser
        guestPass = $GuestPass
        shareName = $GuestShareName
    } | ConvertTo-Json -Depth 2
    [System.IO.File]::WriteAllText((Join-Path $stageHost 'prep_params.json'), $guestParamsJson, [System.Text.UTF8Encoding]::new($false))

    $guestSetupScript = @'
param(
    [Parameter(Mandatory = $true)][string]$ShareName
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$share = "\\vmware-host\Shared Folders\$ShareName\_prep_snapshot"
$params = Get-Content (Join-Path $share 'prep_params.json') -Encoding UTF8 -Raw | ConvertFrom-Json
$guestUser = [string]$params.guestUser
$guestPass = [string]$params.guestPass
if ([string]::IsNullOrWhiteSpace($guestUser) -or [string]::IsNullOrWhiteSpace($guestPass)) {
    throw 'Missing guest credentials in prep_params.json'
}

$toolsRoot = 'C:\vm-tools'
$nodeDir = Join-Path $toolsRoot 'node'
$pwDir = Join-Path $toolsRoot 'pw'
$pwModDir = Join-Path $pwDir 'node_modules'

New-Item -ItemType Directory -Force -Path $nodeDir, $pwModDir | Out-Null
Copy-Item -Force (Join-Path $share 'node.exe') (Join-Path $nodeDir 'node.exe')

$pwTarget = Join-Path $pwModDir 'playwright-core'
if (Test-Path $pwTarget) { Remove-Item -Recurse -Force $pwTarget }
Expand-Archive -Force -Path (Join-Path $share 'playwright-core.zip') -DestinationPath $pwModDir

$pkgJson = '{"name":"vm-pw","private":true,"type":"module"}'
[System.IO.File]::WriteAllText((Join-Path $pwDir 'package.json'), $pkgJson, [System.Text.UTF8Encoding]::new($false))

# Configure persistent AutoAdminLogon for the configured guest user
$winlogon = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
Set-ItemProperty -Path $winlogon -Name 'AutoAdminLogon' -Value '1' -Type String
Set-ItemProperty -Path $winlogon -Name 'DefaultUserName' -Value $guestUser -Type String
Set-ItemProperty -Path $winlogon -Name 'DefaultPassword' -Value $guestPass -Type String
Set-ItemProperty -Path $winlogon -Name 'DefaultDomainName' -Value $env:COMPUTERNAME -Type String
Remove-ItemProperty -Path $winlogon -Name 'AutoLogonCount' -ErrorAction SilentlyContinue

# Disable lock screen and display/system sleep
$pers = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\Personalization'
New-Item -Path $pers -Force | Out-Null
Set-ItemProperty -Path $pers -Name 'NoLockScreen' -Value 1 -Type DWord
& powercfg /change monitor-timeout-ac 0 | Out-Null
& powercfg /change standby-timeout-ac 0 | Out-Null
& powercfg /change disk-timeout-ac 0 | Out-Null

# Verify Node + playwright-core import works offline
$nodeExe = Join-Path $nodeDir 'node.exe'
$ver = (& $nodeExe -v) -join ''
$pwCheck = (& $nodeExe -e "import('file:///C:/vm-tools/pw/node_modules/playwright-core/index.mjs').then(m => console.log(typeof m.chromium.connectOverCDP))") -join ''

$out = "Node=$ver`r`nPlaywrightCDP=$pwCheck`r`nAutoAdminLogon=1`r`n"
[System.IO.File]::WriteAllText((Join-Path $share 'prep_result.txt'), $out, [System.Text.UTF8Encoding]::new($false))
if ($pwCheck -ne 'function') {
    throw "Unexpected Playwright check output: $pwCheck"
}
'@

    $guestSetupHost = Join-Path $stageHost 'setup_guest.ps1'
    [System.IO.File]::WriteAllText($guestSetupHost, $guestSetupScript, [System.Text.UTF8Encoding]::new($true))

    $verifyLoginScript = @'
param(
    [Parameter(Mandatory = $true)][string]$ShareName,
    [Parameter(Mandatory = $true)][string]$GuestUser
)
$ErrorActionPreference = 'Stop'
$share = "\\vmware-host\Shared Folders\$ShareName\_prep_snapshot"
$active = $false
$lastOut = ''
$escapedUser = [regex]::Escape($GuestUser)
for ($i = 0; $i -lt 25; $i++) {
    $q = (& query session 2>&1) -join "`r`n"
    $lastOut = $q
    if ($q -match "console\s+$escapedUser\s+\d+\s+(Active|运行中)") {
        $active = $true
        break
    }
    Start-Sleep -Seconds 2
}
$msg = "ActiveDesktop=$active`r`n$lastOut`r`n"
[System.IO.File]::WriteAllText((Join-Path $share 'login_verify.txt'), $msg, [System.Text.UTF8Encoding]::new($false))
if (-not $active) {
    throw "Guest user '$GuestUser' interactive console session did not become Active:`r`n$lastOut"
}
'@
    $verifyLoginHost = Join-Path $stageHost 'verify_login.ps1'
    [System.IO.File]::WriteAllText($verifyLoginHost, $verifyLoginScript, [System.Text.UTF8Encoding]::new($true))

    Write-Host "Reverting to baseline snapshot '$BaseSnapshot'..."
    $rev = Invoke-VmRun @('-T', 'ws', 'revertToSnapshot', $VmxPath, $BaseSnapshot)
    if ($rev.ExitCode -ne 0) { throw "revertToSnapshot failed: $($rev.Output)" }

    Write-Host 'Starting VM (nogui) for provisioning...'
    $st = Invoke-VmRun @('-T', 'ws', 'start', $VmxPath, 'nogui')
    if ($st.ExitCode -ne 0) { throw "start failed: $($st.Output)" }
    Wait-ToolsRunning

    Write-Host 'Copying and executing setup_guest.ps1 inside guest...'
    [void](Invoke-VmRun @('-T', 'ws', '-gu', $GuestUser, '-gp', $GuestPass, 'runProgramInGuest', $VmxPath, 'C:\Windows\System32\cmd.exe', '/c', 'if not exist C:\vm-setup mkdir C:\vm-setup'))
    $cp = Invoke-VmRun @('-T', 'ws', '-gu', $GuestUser, '-gp', $GuestPass, 'copyFileFromHostToGuest', $VmxPath, $guestSetupHost, 'C:\vm-setup\setup_guest.ps1')
    if ($cp.ExitCode -ne 0) { throw "copyFileFromHostToGuest failed: $($cp.Output)" }

    $run = Invoke-VmRun @('-T', 'ws', '-gu', $GuestUser, '-gp', $GuestPass, 'runProgramInGuest', $VmxPath, 'C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe', '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', 'C:\vm-setup\setup_guest.ps1', '-ShareName', $GuestShareName)
    if ($run.ExitCode -ne 0) { throw "setup_guest.ps1 failed (exit $($run.ExitCode)): $($run.Output)" }

    $prepResult = Get-Content (Join-Path $stageHost 'prep_result.txt') -Encoding UTF8 -Raw
    Write-Host "Provisioning result:`n$prepResult"

    Write-Host 'Shutting down VM to verify persistent AutoLogon on cold boot...'
    [void](Invoke-VmRun @('-T', 'ws', 'stop', $VmxPath, 'soft'))
    Wait-VmStopped

    Write-Host 'Booting VM again (nogui) to verify interactive AutoLogon...'
    $st2 = Invoke-VmRun @('-T', 'ws', 'start', $VmxPath, 'nogui')
    if ($st2.ExitCode -ne 0) { throw "second start failed: $($st2.Output)" }
    Wait-ToolsRunning

    [void](Invoke-VmRun @('-T', 'ws', '-gu', $GuestUser, '-gp', $GuestPass, 'runProgramInGuest', $VmxPath, 'C:\Windows\System32\cmd.exe', '/c', 'if not exist C:\vm-setup mkdir C:\vm-setup'))
    $cp2 = Invoke-VmRun @('-T', 'ws', '-gu', $GuestUser, '-gp', $GuestPass, 'copyFileFromHostToGuest', $VmxPath, $verifyLoginHost, 'C:\vm-setup\verify_login.ps1')
    if ($cp2.ExitCode -ne 0) { throw "copy verify_login.ps1 failed: $($cp2.Output)" }

    $run2 = Invoke-VmRun @('-T', 'ws', '-gu', $GuestUser, '-gp', $GuestPass, 'runProgramInGuest', $VmxPath, 'C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe', '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', 'C:\vm-setup\verify_login.ps1', '-ShareName', $GuestShareName, '-GuestUser', $GuestUser)
    if ($run2.ExitCode -ne 0) {
        $vtext = if (Test-Path (Join-Path $stageHost 'login_verify.txt')) { Get-Content (Join-Path $stageHost 'login_verify.txt') -Encoding UTF8 -Raw } else { '' }
        throw "AutoLogon verification failed (exit $($run2.ExitCode)):`n$vtext`n$($run2.Output)"
    }

    $loginVerify = Get-Content (Join-Path $stageHost 'login_verify.txt') -Encoding UTF8 -Raw
    Write-Host "AutoLogon verification passed:`n$loginVerify"

    # Capture verification screenshot when vmcli is available
    if (Test-Path $vmcli) {
        $shotPath = Join-Path $reportDir 'auto-test-gui-desktop.png'
        & $vmcli $VmxPath MKS captureScreenshot $shotPath | Out-Null
    } else {
        Write-Warning "vmcli not found at '$vmcli'; skipping verification screenshot."
    }

    Write-Host 'Shutting down VM cleanly before taking snapshot...'
    [void](Invoke-VmRun @('-T', 'ws', 'stop', $VmxPath, 'soft'))
    Wait-VmStopped

    Write-Host "Taking shut-down snapshot '$TargetSnapshot'..."
    $snap = Invoke-VmRun @('-T', 'ws', 'snapshot', $VmxPath, $TargetSnapshot)
    if ($snap.ExitCode -ne 0) { throw "snapshot failed: $($snap.Output)" }

    Write-Host 'Current snapshots:'
    Write-Host (Invoke-VmRun @('-T', 'ws', 'listSnapshots', $VmxPath)).Output
    Write-Host "Snapshot '$TargetSnapshot' created successfully."
}
finally {
    # Always ensure VM is stopped and shared staging dir is cleaned up
    $runningEnd = (Invoke-VmRun @('-T', 'ws', 'list')).Output
    if ($runningEnd -match [regex]::Escape((Split-Path $VmxPath -Leaf))) {
        Write-Host 'Ensuring VM is stopped in finally block...'
        [void](Invoke-VmRun @('-T', 'ws', 'stop', $VmxPath, 'soft'))
        try { Wait-VmStopped -TimeoutSec 60 } catch {}
    }
    Remove-Item -Recurse -Force $stageHost -ErrorAction SilentlyContinue
}
