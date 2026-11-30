#requires -Version 5.1
<#
.SYNOPSIS
Audits the locked Cargo dependency graph and writes the cargo-audit JSON report.

.DESCRIPTION
Fails when vulnerabilities are found. Unmaintained warnings are reported but do
not fail the command. Use -ReportOnly for an informational run.
#>
[CmdletBinding()]
param(
    [string]$WorkspacePath = '',
    [string]$ReportPath = '',
    [switch]$ReportOnly
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$scriptPath = $MyInvocation.MyCommand.Path
if ([string]::IsNullOrWhiteSpace($scriptPath)) {
    $scriptPath = Join-Path (Get-Location) 'scripts\audit-dependencies.ps1'
}
$scriptRoot = Split-Path -Parent $scriptPath
if ([string]::IsNullOrWhiteSpace($WorkspacePath)) {
    $WorkspacePath = Split-Path -Parent $scriptRoot
}
$WorkspacePath = [IO.Path]::GetFullPath($WorkspacePath).TrimEnd([char[]]@('\', '/'))
$lockPath = Join-Path $WorkspacePath 'Cargo.lock'
if (-not [IO.File]::Exists($lockPath)) { throw "Cargo.lock not found: $lockPath" }

$cargoAudit = Get-Command -Name 'cargo-audit' -CommandType Application -ErrorAction SilentlyContinue |
    Select-Object -First 1
$startInfo = New-Object System.Diagnostics.ProcessStartInfo
if ($null -ne $cargoAudit) {
    $startInfo.FileName = $cargoAudit.Source
    $startInfo.Arguments = "audit --file `"$lockPath`" --json"
} else {
    $cargo = Get-Command -Name 'cargo' -CommandType Application -ErrorAction Stop |
        Select-Object -First 1
    $startInfo.FileName = $cargo.Source
    $startInfo.Arguments = "audit --file `"$lockPath`" --json"
}
$startInfo.WorkingDirectory = $WorkspacePath
$startInfo.UseShellExecute = $false
$startInfo.CreateNoWindow = $true
$startInfo.RedirectStandardOutput = $true
$startInfo.RedirectStandardError = $true
$startInfo.StandardOutputEncoding = New-Object Text.UTF8Encoding($false)
$startInfo.StandardErrorEncoding = New-Object Text.UTF8Encoding($false)

$process = New-Object System.Diagnostics.Process
$process.StartInfo = $startInfo
if (-not $process.Start()) { throw "Unable to start $($startInfo.FileName)." }
$stdoutTask = $process.StandardOutput.ReadToEndAsync()
$stderrTask = $process.StandardError.ReadToEndAsync()
$process.WaitForExit()
$json = $stdoutTask.GetAwaiter().GetResult()
$stderr = $stderrTask.GetAwaiter().GetResult().Trim()

if (-not [string]::IsNullOrWhiteSpace($ReportPath)) {
    $resolvedReport = [IO.Path]::GetFullPath($ReportPath)
    [IO.File]::WriteAllText($resolvedReport, $json, (New-Object Text.UTF8Encoding($false)))
}
try {
    $report = $json | ConvertFrom-Json -ErrorAction Stop
} catch {
    throw "cargo-audit did not return valid JSON: $($_.Exception.Message) $stderr"
}

$vulnerabilities = @($report.vulnerabilities.list)
$warnings = @()
$warningProperty = $report.PSObject.Properties['warnings']
if ($null -ne $warningProperty -and $null -ne $warningProperty.Value) {
    foreach ($property in $warningProperty.Value.PSObject.Properties) {
        $warnings += @($property.Value)
    }
}

Write-Output "Dependencies: $($report.lockfile.'dependency-count')"
Write-Output "Vulnerabilities: $($vulnerabilities.Count)"
foreach ($finding in $vulnerabilities) {
    Write-Output ("  {0} {1} {2}: {3}" -f `
        $finding.advisory.id,
        $finding.package.name,
        $finding.package.version,
        $finding.advisory.title)
}
Write-Output "Warnings: $($warnings.Count)"
foreach ($finding in $warnings) {
    Write-Output ("  {0} {1} {2}: {3}" -f `
        $finding.advisory.id,
        $finding.package.name,
        $finding.package.version,
        $finding.advisory.title)
}

if ($vulnerabilities.Count -gt 0 -and -not $ReportOnly) {
    exit 1
}
if ($process.ExitCode -notin @(0, 1)) {
    if (-not [string]::IsNullOrWhiteSpace($stderr)) { Write-Error $stderr }
    exit $process.ExitCode
}
exit 0
