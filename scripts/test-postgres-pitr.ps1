[CmdletBinding()]
param(
    [string]$InitdbPath = 'initdb',
    [string]$PgCtlPath = 'pg_ctl',
    [string]$PgBasebackupPath = 'pg_basebackup',
    [string]$PsqlPath = 'psql',
    [string]$PgControlDataPath = 'pg_controldata'
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'postgres-pitr-common.ps1')

function Get-PitrFreeLoopbackPort {
    for ($attempt = 0; $attempt -lt 20; $attempt++) {
        $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
        try {
            $listener.Start()
            $port = [int]$listener.LocalEndpoint.Port
            $listener.Stop()
            return $port
        }
        finally { $listener.Stop() }
    }
    throw 'Unable to allocate a random loopback port for the temporary PostgreSQL cluster.'
}

function Remove-PitrOwnedDirectory([string]$Path, [string]$ExpectedTempParent, [string]$OwnedId) {
    $fullPath = Get-PitrFullPath $Path 'Owned temporary path'
    $expectedParent = Get-PitrFullPath $ExpectedTempParent 'Temporary parent'
    $expectedParent = $expectedParent.TrimEnd([char[]]@([System.IO.Path]::DirectorySeparatorChar, [System.IO.Path]::AltDirectorySeparatorChar))
    $name = [System.IO.Path]::GetFileName($fullPath.TrimEnd([char[]]@('\', '/')))
    if ($name -notmatch '^cablepilot-pitr-[0-9a-f]{32}$' -or $name -ne "cablepilot-pitr-$OwnedId") {
        throw "Refusing to clean a path outside the unique temporary-cluster naming boundary: $fullPath"
    }
    $actualParent = [System.IO.Path]::GetFullPath((Split-Path -Parent $fullPath))
    $actualParent = $actualParent.TrimEnd([char[]]@([System.IO.Path]::DirectorySeparatorChar, [System.IO.Path]::AltDirectorySeparatorChar))
    if (-not $actualParent.Equals($expectedParent, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "Refusing to clean a directory outside the system temporary parent: $fullPath"
    }
    if (-not (Test-Path -LiteralPath $fullPath -PathType Container)) { return }
    $root = Get-Item -LiteralPath $fullPath -Force
    if ($root.Attributes -band [System.IO.FileAttributes]::ReparsePoint) { throw "Refusing to recursively clean a link/reparse point: $fullPath" }
    $marker = Join-Path $fullPath '.cablepilot-pitr-owned'
    if (-not (Test-Path -LiteralPath $marker -PathType Leaf)) { throw "Owned-directory marker is missing; cleanup refused: $fullPath" }
    $markerInfo = Get-Item -LiteralPath $marker -Force
    if (($markerInfo.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -or (Get-Content -LiteralPath $marker -Raw).Trim() -ne $OwnedId) {
        throw "Owned-directory marker is invalid; cleanup refused: $fullPath"
    }
    Remove-Item -LiteralPath $fullPath -Recurse -Force
}

function Invoke-PitrDrillCommand([string]$FilePath, [string[]]$Arguments, [string]$FailureMessage) {
    $output = & $FilePath @Arguments 2>&1
    if ($LASTEXITCODE -ne 0) { throw "$FailureMessage`n$($output | Out-String)" }
    return ($output | Out-String).Trim()
}

function Invoke-PitrDrillPsql([string]$Url, [string]$Sql) {
    return Invoke-PitrDrillCommand $psql.Source @(
        '--no-psqlrc', '--quiet', '--set=ON_ERROR_STOP=1', '--tuples-only', '--no-align',
        '--dbname', $Url, '--command', $Sql
    ) 'Temporary-cluster psql command failed.'
}

$requiredTools = @(
    @{ Name = $InitdbPath; Parameter = 'InitdbPath' },
    @{ Name = $PgCtlPath; Parameter = 'PgCtlPath' },
    @{ Name = $PgBasebackupPath; Parameter = 'PgBasebackupPath' },
    @{ Name = $PsqlPath; Parameter = 'PsqlPath' },
    @{ Name = $PgControlDataPath; Parameter = 'PgControlDataPath' }
)
$resolvedTools = @{}
foreach ($tool in $requiredTools) {
    try { $resolvedTools[$tool.Parameter] = Get-Command -Name $tool.Name -CommandType Application -ErrorAction Stop }
    catch { throw "PITR drill prerequisite missing: $($tool.Parameter)=$($tool.Name). Install matching PostgreSQL server/client tools; no pass is claimed." }
}
$initdb = $resolvedTools['InitdbPath']
$pgCtl = $resolvedTools['PgCtlPath']
$pgBasebackup = $resolvedTools['PgBasebackupPath']
$psql = $resolvedTools['PsqlPath']
$pgControlData = $resolvedTools['PgControlDataPath']
$powerShell = Get-Process -Id $PID -ErrorAction Stop
$powerShellPath = $powerShell.Path
$powerShell.Dispose()
if ([string]::IsNullOrWhiteSpace($powerShellPath)) { throw 'Unable to determine the current PowerShell executable for nested script calls.' }

$platform = if ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT) { 'windows' } else { 'unix' }
$tempParent = [System.IO.Path]::GetTempPath()
$ownedId = [Guid]::NewGuid().ToString('N')
$ownedRoot = Join-Path $tempParent "cablepilot-pitr-$ownedId"
$sourceDirectory = Join-Path $ownedRoot 'source'
$sourceSocketDirectory = Join-Path $ownedRoot 'source-socket'
$archiveDirectory = Join-Path $ownedRoot 'archive'
$backupParent = Join-Path $ownedRoot 'backups'
$restoreDirectory = Join-Path $ownedRoot 'restored'
$sourceLog = Join-Path $ownedRoot 'source.log'
$restoreLog = Join-Path $ownedRoot 'restored.log'
$sourceStarted = $false
$restoreMayRun = $false
$sourcePort = 0
$restorePort = 0

try {
    if (Test-Path -LiteralPath $ownedRoot) { throw "Unique temporary path unexpectedly exists: $ownedRoot" }
    New-Item -ItemType Directory -Path $ownedRoot | Out-Null
    $utf8WithoutBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText((Join-Path $ownedRoot '.cablepilot-pitr-owned'), $ownedId, $utf8WithoutBom)
    New-Item -ItemType Directory -Path $archiveDirectory | Out-Null
    New-Item -ItemType Directory -Path $backupParent | Out-Null
    New-Item -ItemType Directory -Path $sourceSocketDirectory | Out-Null
    $sourcePort = Get-PitrFreeLoopbackPort
    $restorePort = Get-PitrFreeLoopbackPort
    while ($restorePort -eq $sourcePort) { $restorePort = Get-PitrFreeLoopbackPort }

    Invoke-PitrDrillCommand $initdb.Source @('-D', $sourceDirectory, '-U', 'postgres', '--auth=trust', '-E', 'UTF8', '--no-locale') 'initdb failed for the unique temporary cluster.'
    $archiveCommand = New-PitrArchiveCommand ('"' + $archiveDirectory + '"') $platform
    $sourceConfig = @(
        "listen_addresses = '127.0.0.1'"
        "port = $sourcePort"
        "wal_level = replica"
        "archive_mode = on"
        "archive_command = $(ConvertTo-PitrConfigString $archiveCommand)"
        "max_wal_senders = 5"
        "wal_keep_size = 64MB"
        "archive_timeout = 1s"
    )
    if ($platform -eq 'unix') { $sourceConfig += "unix_socket_directories = $(ConvertTo-PitrConfigString $sourceSocketDirectory)" }
    [System.IO.File]::AppendAllText((Join-Path $sourceDirectory 'postgresql.conf'), [Environment]::NewLine + ($sourceConfig -join [Environment]::NewLine) + [Environment]::NewLine, $utf8WithoutBom)

    Invoke-PitrDrillCommand $pgCtl.Source @('start', '-D', $sourceDirectory, '-l', $sourceLog, '-w', '-t', '30') 'Temporary source cluster failed to start.'
    $sourceStarted = $true
    $sourceUrl = "postgres://postgres@127.0.0.1:$sourcePort/postgres?sslmode=disable"
    $segmentSize = [long](Invoke-PitrDrillPsql $sourceUrl 'SHOW wal_segment_size;')
    $sourceTimeline = [int](Invoke-PitrDrillPsql $sourceUrl 'SELECT timeline_id::text FROM pg_control_checkpoint();')
    if ($segmentSize -le 0 -or $sourceTimeline -le 0) { throw 'Temporary source returned an invalid WAL segment size or timeline.' }
    Write-Host "TEMP_SOURCE_STARTED root=$ownedRoot port=$sourcePort"

    Invoke-PitrDrillCommand $powerShellPath @(
        '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', (Join-Path $PSScriptRoot 'backup-postgres-base.ps1'),
        '-DatabaseUrl', $sourceUrl, '-OutputDirectory', $backupParent, '-WalArchiveDirectory', $archiveDirectory,
        '-PgBasebackupPath', $pgBasebackup.Source, '-PsqlPath', $psql.Source
    ) 'Base backup script failed.'
    $baseDirectory = Get-ChildItem -LiteralPath $backupParent -Directory | Where-Object { $_.Name -like 'cablepilot-base-*' } | Select-Object -First 1
    if ($null -eq $baseDirectory) { throw 'Base backup script did not publish exactly one discoverable base directory.' }
    $baseManifest = Get-Content -LiteralPath "$($baseDirectory.FullName).manifest.json" -Raw | ConvertFrom-Json
    if ([string]::IsNullOrWhiteSpace($baseManifest.end_wal_lsn)) { throw 'Base backup manifest has no end WAL LSN.' }

    Invoke-PitrDrillPsql $sourceUrl 'CREATE TABLE public.pitr_marker (marker text PRIMARY KEY, created_at timestamptz NOT NULL DEFAULT clock_timestamp());' | Out-Null
    Invoke-PitrDrillPsql $sourceUrl "INSERT INTO public.pitr_marker(marker) VALUES ('before-target');" | Out-Null
    $targetTime = Invoke-PitrDrillPsql $sourceUrl 'SELECT clock_timestamp();'
    $markerLsn = Invoke-PitrDrillPsql $sourceUrl 'SELECT pg_current_wal_lsn();'
    $markerSegment = Get-PitrWalSegmentName $markerLsn $segmentSize $sourceTimeline
    Invoke-PitrDrillPsql $sourceUrl 'SELECT pg_switch_wal();' | Out-Null
    Invoke-PitrDrillPsql $sourceUrl "INSERT INTO public.pitr_marker(marker) VALUES ('after-target');" | Out-Null
    $afterLsn = Invoke-PitrDrillPsql $sourceUrl 'SELECT pg_current_wal_lsn();'
    $afterSegment = Get-PitrWalSegmentName $afterLsn $segmentSize $sourceTimeline
    Invoke-PitrDrillPsql $sourceUrl 'SELECT pg_switch_wal();' | Out-Null

    $archiveDeadline = [DateTime]::UtcNow.AddSeconds(30)
    while ([DateTime]::UtcNow -lt $archiveDeadline) {
        $markerFile = Join-Path $archiveDirectory $markerSegment
        $afterFile = Join-Path $archiveDirectory $afterSegment
        $markerReady = (Test-Path -LiteralPath $markerFile -PathType Leaf) -and (Get-Item -LiteralPath $markerFile).Length -eq $segmentSize
        $afterReady = (Test-Path -LiteralPath $afterFile -PathType Leaf) -and (Get-Item -LiteralPath $afterFile).Length -eq $segmentSize
        if ($markerReady -and $afterReady) { break }
        Start-Sleep -Milliseconds 200
    }
    if (-not $markerReady -or -not $afterReady) { throw "Archived WAL did not arrive in time; marker=$markerSegment after=$afterSegment archive=$archiveDirectory" }

    $planPath = Join-Path $ownedRoot 'restore-plan.json'
    Invoke-PitrDrillCommand $powerShellPath @(
        '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', (Join-Path $PSScriptRoot 'restore-postgres-pitr.ps1'),
        '-BaseBackupPath', $baseDirectory.FullName, '-WalArchiveDirectory', $archiveDirectory,
        '-TargetDataDirectory', $restoreDirectory, '-RecoveryTargetTime', $targetTime,
        '-Port', [string]$restorePort, '-PlanPath', $planPath,
        '-PsqlPath', $psql.Source, '-PgCtlPath', $pgCtl.Source, '-PgControlDataPath', $pgControlData.Source
    ) 'PITR restore DryRun failed.'
    if (Test-Path -LiteralPath $restoreDirectory) { throw 'PITR DryRun unexpectedly created the restore target.' }
    if (-not (Test-Path -LiteralPath $planPath -PathType Leaf)) { throw 'PITR DryRun did not create its requested local plan.' }

    $restoreMayRun = $true
    Invoke-PitrDrillCommand $powerShellPath @(
        '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', (Join-Path $PSScriptRoot 'restore-postgres-pitr.ps1'),
        '-BaseBackupPath', $baseDirectory.FullName, '-WalArchiveDirectory', $archiveDirectory,
        '-TargetDataDirectory', $restoreDirectory, '-RecoveryTargetTime', $targetTime,
        '-Port', [string]$restorePort, '-Apply',
        '-PsqlPath', $psql.Source, '-PgCtlPath', $pgCtl.Source, '-PgControlDataPath', $pgControlData.Source
    ) 'PITR restore Apply failed.'
    $restoreUrl = "postgres://postgres@127.0.0.1:$restorePort/postgres?sslmode=disable"
    $beforeCount = Invoke-PitrDrillPsql $restoreUrl "SELECT count(*) FROM public.pitr_marker WHERE marker = 'before-target';"
    $afterCount = Invoke-PitrDrillPsql $restoreUrl "SELECT count(*) FROM public.pitr_marker WHERE marker = 'after-target';"
    $inRecovery = Invoke-PitrDrillPsql $restoreUrl 'SELECT pg_is_in_recovery();'
    if ($beforeCount.Trim() -ne '1') { throw "PITR marker assertion failed: expected before-target=1, got $beforeCount." }
    if ($afterCount.Trim() -ne '0') { throw "PITR exclusion assertion failed: expected after-target=0, got $afterCount." }
    if ($inRecovery.Trim() -ne 'f') { throw "Restored cluster is still in recovery: $inRecovery" }
    if (Test-Path -LiteralPath (Join-Path $restoreDirectory 'recovery.signal')) { throw 'recovery.signal still exists after completed PITR.' }

    Write-Host "PITR_DRILL_PASSED base=$($baseDirectory.FullName) target_time=$targetTime before=1 after=0 recovery_complete=true"
    Write-Host 'Only the unique temporary cluster/directories created by this script will be cleaned.'
}
finally {
    $clustersStopped = $true
    if ($restoreMayRun -and (Test-Path -LiteralPath (Join-Path $restoreDirectory 'postmaster.pid'))) {
        try { Invoke-PitrDrillCommand $pgCtl.Source @('stop', '-D', $restoreDirectory, '-m', 'fast', '-w', '-t', '30') 'Failed to stop the temporary restored cluster.' | Out-Null }
        catch { $clustersStopped = $false; Write-Warning "Temporary restored cluster may still be running inside $ownedRoot; preserving the owned directory for inspection. $($_.Exception.Message)" }
    }
    if ($sourceStarted -or (Test-Path -LiteralPath (Join-Path $sourceDirectory 'postmaster.pid'))) {
        try { Invoke-PitrDrillCommand $pgCtl.Source @('stop', '-D', $sourceDirectory, '-m', 'fast', '-w', '-t', '30') 'Failed to stop the temporary source cluster.' | Out-Null }
        catch { $clustersStopped = $false; Write-Warning "Temporary source cluster may still be running inside $ownedRoot; preserving the owned directory for inspection. $($_.Exception.Message)" }
    }
    if ($clustersStopped) {
        try { Remove-PitrOwnedDirectory $ownedRoot $tempParent $ownedId }
        catch { Write-Warning "Safe cleanup failed; no broader deletion was attempted. $($_.Exception.Message)"; throw }
    } else {
        Write-Warning "Skipping recursive cleanup because a temporary PostgreSQL process may still be running: $ownedRoot"
    }
}
