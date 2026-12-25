<#
.SYNOPSIS
    Unified automated regression entry point for BilibiliDown Rust (Windows VM + Android AVD).
.EXAMPLE
    # Daily fast check (host L0)
    .\e2e\run-all.ps1 -Target windows -Profile quick

    # Full Windows replacement for manual testing (L0 + L1 + VM L2)
    .\e2e\run-all.ps1 -Target windows -Profile standard

    # Full Windows + Android pre-release verification (including Live Canary)
    .\e2e\run-all.ps1 -Target all -Profile release
#>
[CmdletBinding()]
param(
    [ValidateSet('windows', 'android', 'all')]
    [string]$Target = 'windows',
    [ValidateSet('quick', 'standard', 'release')]
    [string]$Profile = 'standard',
    [switch]$SkipL0,
    [switch]$SkipBuild,
    [switch]$LiveCanary
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$winScript = Join-Path $PSScriptRoot 'windows\run-windows-e2e.ps1'
$andScript = Join-Path $PSScriptRoot 'android\run-android-e2e.ps1'

$exitCode = 0

if ($Target -in @('windows', 'all')) {
    $winArgs = @{ Profile = $Profile }
    if ($SkipL0) { $winArgs.SkipL0 = $true }
    if ($SkipBuild) { $winArgs.SkipBuild = $true }
    if ($LiveCanary) { $winArgs.LiveCanary = $true }
    & $winScript @winArgs
    if ($LASTEXITCODE -ne 0) {
        $exitCode = $LASTEXITCODE
        Write-Host "Windows E2E failed with exit code $exitCode" -ForegroundColor Red
        if ($Target -eq 'all') {
            Write-Host 'Aborting Android run because Windows E2E failed.' -ForegroundColor Red
        }
        exit $exitCode
    }
}

if ($Target -in @('android', 'all')) {
    $andArgs = @{ Profile = $Profile }
    if ($SkipBuild) { $andArgs.SkipBuild = $true }
    & $andScript @andArgs
    if ($LASTEXITCODE -ne 0) {
        $exitCode = $LASTEXITCODE
        Write-Host "Android E2E failed with exit code $exitCode" -ForegroundColor Red
        exit $exitCode
    }
}

Write-Host "`nALL REQUESTED E2E TARGETS PASSED ($Target / $Profile)." -ForegroundColor Green
exit 0
