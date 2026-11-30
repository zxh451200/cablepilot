[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$BaseBackupPath,
    [Parameter(Mandatory = $true)]
    [string]$TargetDataDirectory,
    [Parameter(Mandatory = $true)]
    [string]$WalArchiveDirectory,
    [string]$RecoveryTargetTime = '',
    [string]$RecoveryTargetXid = '',
    [string]$RecoveryTargetLsn = '',
    [ValidateSet('windows', 'unix')]
    [string]$RecoveryPlatform = '',
    [ValidateRange(1, 65535)]
    [int]$Port = 55432,
    [ValidateSet('127.0.0.1', '::1', 'localhost')]
    [string]$ListenAddress = '127.0.0.1',
    [string]$RecoveryAdminUser = 'postgres',
    [string]$RecoveryAdminDatabase = 'postgres',
    [ValidateRange(1, 3600)]
    [int]$RecoveryTimeoutSeconds = 300,
    [string]$PsqlPath = 'psql',
    [string]$PgCtlPath = 'pg_ctl',
    [string]$PgControlDataPath = 'pg_controldata',
    [string]$PlanPath = '',
    [switch]$Apply
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'postgres-pitr-common.ps1')

$resolvedTarget = Get-PitrFullPath $TargetDataDirectory 'TargetDataDirectory'
if (Test-Path -LiteralPath $resolvedTarget) { throw "Restore target already exists; refusing to overwrite: $resolvedTarget" }
$targetParent = Split-Path -Parent $resolvedTarget
if ([string]::IsNullOrWhiteSpace($targetParent) -or $resolvedTarget -eq $targetParent) { throw 'TargetDataDirectory must be a new, non-root data directory.' }

$resolvedBase = Get-PitrFullPath $BaseBackupPath 'BaseBackupPath'
$resolvedArchive = Get-PitrFullPath $WalArchiveDirectory 'WalArchiveDirectory'
if (-not (Test-Path -LiteralPath $resolvedBase -PathType Container)) { throw "Base backup directory is missing: $resolvedBase" }
if (-not (Test-Path -LiteralPath $resolvedArchive -PathType Container)) { throw "WAL archive directory is missing: $resolvedArchive" }
if ((Test-PitrPathInside $resolvedTarget $resolvedBase) -or (Test-PitrPathInside $resolvedTarget $resolvedArchive)) {
    throw 'Restore target must not be inside the base backup or WAL archive directory.'
}
if ((Test-PitrPathInside $resolvedBase $resolvedTarget) -or (Test-PitrPathInside $resolvedArchive $resolvedTarget)) {
    throw 'Restore target must not contain the base backup or WAL archive directory.'
}
$baseInfo = Get-Item -LiteralPath $resolvedBase -Force
if ($baseInfo.Attributes -band [System.IO.FileAttributes]::ReparsePoint) { throw 'Base backup directory must not be a link/reparse point.' }

$targetCount = 0
foreach ($value in @($RecoveryTargetTime, $RecoveryTargetXid, $RecoveryTargetLsn)) {
    if (-not [string]::IsNullOrWhiteSpace($value)) { $targetCount++ }
}
if ($targetCount -ne 1) { throw 'Specify exactly one of RecoveryTargetTime, RecoveryTargetXid, or RecoveryTargetLsn.' }
$targetName = ''
$targetValue = ''
if (-not [string]::IsNullOrWhiteSpace($RecoveryTargetTime)) {
    if ($RecoveryTargetTime -notmatch '^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,7})?(?:Z|[+-]\d{2}:\d{2})$') {
        throw 'RecoveryTargetTime must be ISO-8601 with an explicit UTC offset (Z or +/-HH:MM).'
    }
    try {
        $styles = [System.Globalization.DateTimeStyles]::AssumeUniversal -bor [System.Globalization.DateTimeStyles]::AdjustToUniversal
        $parsedTime = [DateTimeOffset]::Parse($RecoveryTargetTime, [Globalization.CultureInfo]::InvariantCulture, $styles)
        $targetValue = $parsedTime.UtcDateTime.ToString('o', [Globalization.CultureInfo]::InvariantCulture)
    }
    catch { throw "RecoveryTargetTime is invalid: $($_.Exception.Message)" }
    $targetName = 'recovery_target_time'
}
elseif (-not [string]::IsNullOrWhiteSpace($RecoveryTargetXid)) {
    if ($RecoveryTargetXid -notmatch '^[0-9]{1,20}$') { throw 'RecoveryTargetXid must be an unsigned decimal transaction ID.' }
    $targetValue = $RecoveryTargetXid
    $targetName = 'recovery_target_xid'
}
else {
    Get-PitrLsnParts $RecoveryTargetLsn 'RecoveryTargetLsn' | Out-Null
    $targetValue = $RecoveryTargetLsn.ToUpperInvariant()
    $targetName = 'recovery_target_lsn'
}

if ([string]::IsNullOrWhiteSpace($RecoveryPlatform)) {
    $RecoveryPlatform = if ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT) { 'windows' } else { 'unix' }
}
$restoreCommand = New-PitrRestoreCommand $resolvedArchive $RecoveryPlatform
$restoreCommandConfig = ConvertTo-PitrConfigString $restoreCommand
$recoveryTargetConfig = ConvertTo-PitrConfigString $targetValue

$baseName = [System.IO.Path]::GetFileName($resolvedBase.TrimEnd([char[]]@('\', '/')))
$manifestPath = Join-Path (Split-Path -Parent $resolvedBase) "$baseName.manifest.json"
$sidecarPath = Join-Path (Split-Path -Parent $resolvedBase) "$baseName.sha256"
Assert-PitrRegularFile $manifestPath | Out-Null
Assert-PitrRegularFile $sidecarPath | Out-Null
$checksumLine = (Get-Content -LiteralPath $sidecarPath -Raw).Trim()
$checksumParts = $checksumLine -split '\s+', 2
if ($checksumParts.Count -ne 2 -or $checksumParts[0] -notmatch '^[0-9A-Fa-f]{64}$' -or $checksumParts[1].Trim() -ne [System.IO.Path]::GetFileName($manifestPath)) {
    throw 'Invalid base backup manifest SHA-256 sidecar.'
}
$manifestHash = Get-PitrSha256 $manifestPath
if ($manifestHash -ne $checksumParts[0].ToLowerInvariant()) { throw 'Base backup manifest SHA-256 mismatch; restore refused.' }
$manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
if ([int]$manifest.schema_version -ne 1 -or $manifest.product -ne 'CablePilot' -or $manifest.backup_type -ne 'postgresql_base' -or $manifest.database -ne 'postgresql') {
    throw 'Unsupported base backup manifest schema/product/type.'
}
if ($manifest.artifact -ne $baseName) { throw 'Base backup manifest artifact name does not match the directory.' }
if ($manifest.attachment_coverage -ne 'excluded') { throw 'This manifest does not explicitly exclude attachment objects.' }
$segmentSize = [long]$manifest.wal_segment_size_bytes
if ($segmentSize -le 0) { throw 'Base backup manifest has an invalid WAL segment size.' }
$startLsn = [string]$manifest.start_wal_lsn
$endLsn = [string]$manifest.end_wal_lsn
$startTimeline = [int]$manifest.start_timeline
Get-PitrLsnParts $startLsn 'Manifest start_wal_lsn' | Out-Null
Get-PitrLsnParts $endLsn 'Manifest end_wal_lsn' | Out-Null
if (-not (Test-PitrLsnAtLeast $endLsn $startLsn)) { throw 'Manifest end WAL LSN precedes start WAL LSN.' }

$expectedFiles = @{}
$manifestFiles = @($manifest.files)
if ($manifestFiles.Count -ne [int]$manifest.file_count -or $manifestFiles.Count -eq 0) { throw 'Base backup manifest file count is invalid.' }
$expectedTotal = [int64]0
foreach ($file in $manifestFiles) {
    $relative = Get-PitrRelativePath ([string]$file.path)
    if ($expectedFiles.ContainsKey($relative)) { throw "Duplicate path in base backup manifest: $relative" }
    if ($file.sha256 -notmatch '^[0-9A-Fa-f]{64}$' -or [int64]$file.size_bytes -lt 0) { throw "Invalid size/hash in base backup manifest: $relative" }
    if ($relative -in @('postmaster.pid', 'postmaster.opts', 'recovery.signal', 'standby.signal')) { throw "Unsafe state file in base backup manifest: $relative" }
    $expectedFiles[$relative] = $file
    $expectedTotal += [int64]$file.size_bytes
}
if ($expectedTotal -ne [int64]$manifest.total_bytes) { throw 'Base backup manifest total byte count does not match its files.' }

$pending = New-Object System.Collections.Generic.Stack[string]
$pending.Push($resolvedBase)
$actualFiles = @{}
while ($pending.Count -gt 0) {
    $directory = $pending.Pop()
    foreach ($entry in @(Get-ChildItem -LiteralPath $directory -Force)) {
        if ($entry.Attributes -band [System.IO.FileAttributes]::ReparsePoint) { throw "Base backup contains a link/reparse point: $($entry.FullName)" }
        if ($entry.PSIsContainer) { $pending.Push($entry.FullName); continue }
        $relative = Get-PitrRelativePath ($entry.FullName.Substring($resolvedBase.Length).TrimStart([char[]]@('\', '/')))
        if (-not $expectedFiles.ContainsKey($relative)) { throw "Unexpected file in base backup: $relative" }
        if ($actualFiles.ContainsKey($relative)) { throw "Duplicate base backup path: $relative" }
        $actualFiles[$relative] = $entry
    }
}
if ($actualFiles.Count -ne $expectedFiles.Count) {
    foreach ($relative in $expectedFiles.Keys) { if (-not $actualFiles.ContainsKey($relative)) { throw "Base backup file is missing: $relative" } }
}
foreach ($relative in $expectedFiles.Keys) {
    $entry = $actualFiles[$relative]
    $expected = $expectedFiles[$relative]
    if ($entry.Length -ne [int64]$expected.size_bytes) { throw "Base backup size mismatch: $relative" }
    if ((Get-PitrSha256 $entry.FullName) -ne ([string]$expected.sha256).ToLowerInvariant()) { throw "Base backup SHA-256 mismatch: $relative" }
}

$walValidation = Assert-PitrWalArchive $resolvedArchive $startLsn $endLsn $startTimeline $segmentSize $(if ($targetName -eq 'recovery_target_lsn') { $targetValue } else { '' })

$recoveryConfig = @(
    '# Generated by restore-postgres-pitr.ps1 for an isolated target cluster.',
    "restore_command = $restoreCommandConfig"
    "recovery_target_inclusive = true"
    "$targetName = $recoveryTargetConfig"
    "recovery_target_action = 'promote'"
    "archive_mode = 'off'"
    "data_directory = $(ConvertTo-PitrConfigString $resolvedTarget)"
    "hba_file = $(ConvertTo-PitrConfigString (Join-Path $resolvedTarget 'pg_hba.conf'))"
    "ident_file = $(ConvertTo-PitrConfigString (Join-Path $resolvedTarget 'pg_ident.conf'))"
    "external_pid_file = ''"
    "logging_collector = 'off'"
    "ssl = 'off'"
    "port = $Port"
    "listen_addresses = $(ConvertTo-PitrConfigString $ListenAddress)"
) -join [Environment]::NewLine
if ($RecoveryPlatform -eq 'unix') {
    $socketDirectory = Join-Path $resolvedTarget '.socket'
    $recoveryConfig += [Environment]::NewLine + "unix_socket_directories = $(ConvertTo-PitrConfigString $socketDirectory)"
}

$plan = [ordered]@{
    schema_version = 1
    product = 'CablePilot'
    plan_type = 'postgresql_pitr_restore'
    dry_run = -not $Apply.IsPresent
    base_backup = $resolvedBase
    base_manifest = $manifestPath
    base_manifest_sha256 = $manifestHash
    base_files_verified = $expectedFiles.Count
    wal_archive = $walValidation
    target_data_directory = $resolvedTarget
    target_port = $Port
    listen_address = $ListenAddress
    recovery_platform = $RecoveryPlatform
    recovery_target_setting = $targetName
    recovery_target_value = $targetValue
    recovery_target_action = 'promote'
    restore_command = $restoreCommand
    postgresql_auto_conf_append = $recoveryConfig
    attachment_coverage = 'excluded'
    warnings = @(
        'PITR restores PostgreSQL only; attachment objects need an independent consistency snapshot.',
        'The restored cluster is writable after promotion and must remain isolated.',
        'Run as the PostgreSQL service account; pg_hba.conf/passwords are inherited from the base backup.'
    )
}
if (-not [string]::IsNullOrWhiteSpace($PlanPath)) {
    $resolvedPlan = Get-PitrFullPath $PlanPath 'PlanPath'
    Write-PitrJsonFile $resolvedPlan $plan
    Write-Host "RECOVERY_PLAN=$resolvedPlan"
}
Write-Host '--- RECOVERY PLAN ---'
Write-Host "BASE_BACKUP=$resolvedBase files_verified=$($expectedFiles.Count) manifest_sha256=$manifestHash"
Write-Host "WAL_ARCHIVE=$resolvedArchive required_segments_checked=$($walValidation.RequiredSegmentsChecked) total_segments=$($walValidation.SegmentCount)"
Write-Host "TARGET=$resolvedTarget PORT=$Port LISTEN=$ListenAddress"
Write-Host "RESTORE_COMMAND=$restoreCommand"
Write-Host "$targetName=$targetValue"
Write-Host 'POSTGRESQL.AUTO.CONF APPEND:'
Write-Host $recoveryConfig

if (-not $Apply) {
    Write-Host 'DRY_RUN=1 no target directory, recovery.signal, or PostgreSQL process was created/started.'
    Write-Host 'Use -Apply only after reviewing the plan. The target directory must still not exist; it will never be overwritten.'
    return
}

function Test-PitrPortAvailable([string]$Address, [int]$TcpPort) {
    $resolvedAddress = if ($Address -eq 'localhost') { '127.0.0.1' } else { $Address }
    $ip = $null
    if (-not [Net.IPAddress]::TryParse($resolvedAddress, [ref]$ip)) { throw "ListenAddress is not an IP address: $Address" }
    if (-not ([Net.IPAddress]::IsLoopback($ip))) { throw 'Restored clusters may listen only on a loopback address.' }
    $listener = [Net.Sockets.TcpListener]::new($ip, $TcpPort)
    try { $listener.Start() }
    catch { throw "Target port is already in use or unavailable: ${Address}:$TcpPort" }
    finally { $listener.Stop() }
}

function Invoke-RestorePsql([string]$Sql) {
    $arguments = @(
        '--no-psqlrc', '--set=ON_ERROR_STOP=1', '--tuples-only', '--no-align',
        '--host', $ListenAddress, '--port', [string]$Port, '--username', $RecoveryAdminUser,
        '--dbname', $RecoveryAdminDatabase, '--command', $Sql
    )
    $output = & $psql.Source @arguments 2>&1
    if ($LASTEXITCODE -ne 0) { throw "psql verification failed: $($output | Out-String)" }
    return ($output | Out-String).Trim()
}

Test-PitrPortAvailable $ListenAddress $Port
$pgCtl = Get-Command -Name $PgCtlPath -CommandType Application -ErrorAction Stop
$psql = Get-Command -Name $PsqlPath -CommandType Application -ErrorAction Stop
$pgControlData = Get-Command -Name $PgControlDataPath -CommandType Application -ErrorAction Stop
if (Test-Path -LiteralPath $resolvedTarget) { throw "Restore target appeared during validation; refusing to overwrite: $resolvedTarget" }
if (-not (Test-Path -LiteralPath $targetParent -PathType Container)) { New-Item -ItemType Directory -Path $targetParent -Force | Out-Null }
New-Item -ItemType Directory -Path $resolvedTarget | Out-Null
$started = $false
$logPath = Join-Path $resolvedTarget 'cablepilot-pitr-restore.log'
try {
    foreach ($relative in ($expectedFiles.Keys | Sort-Object)) {
        $source = Join-Path $resolvedBase ($relative.Replace('/', [System.IO.Path]::DirectorySeparatorChar))
        $destination = Join-Path $resolvedTarget ($relative.Replace('/', [System.IO.Path]::DirectorySeparatorChar))
        $destinationDirectory = Split-Path -Parent $destination
        if (-not (Test-Path -LiteralPath $destinationDirectory -PathType Container)) { New-Item -ItemType Directory -Path $destinationDirectory -Force | Out-Null }
        [System.IO.File]::Copy($source, $destination, $false)
        if ((Get-PitrSha256 $destination) -ne ([string]$expectedFiles[$relative].sha256).ToLowerInvariant()) {
            throw "Copied base backup file failed SHA-256 verification: $relative"
        }
    }

    $autoConfPath = Join-Path $resolvedTarget 'postgresql.auto.conf'
    if (Test-Path -LiteralPath $autoConfPath) {
        $existingAutoConf = Get-Content -LiteralPath $autoConfPath -Raw
        if ($existingAutoConf -match '(?im)^\s*(restore_command|recovery_target\w*|recovery_target_action|recovery_target_inclusive)\s*=') {
            throw 'Base backup already contains recovery settings; refusing ambiguous recovery configuration.'
        }
        $utf8WithoutBom = New-Object System.Text.UTF8Encoding($false)
        [System.IO.File]::AppendAllText($autoConfPath, [Environment]::NewLine + $recoveryConfig + [Environment]::NewLine, $utf8WithoutBom)
    }
    else {
        $utf8WithoutBom = New-Object System.Text.UTF8Encoding($false)
        [System.IO.File]::WriteAllText($autoConfPath, $recoveryConfig + [Environment]::NewLine, $utf8WithoutBom)
    }
    if ($RecoveryPlatform -eq 'unix') {
        $socketDirectory = Join-Path $resolvedTarget '.socket'
        if (-not (Test-Path -LiteralPath $socketDirectory -PathType Container)) { New-Item -ItemType Directory -Path $socketDirectory -Force | Out-Null }
    }
    $signalPath = Join-Path $resolvedTarget 'recovery.signal'
    if (Test-Path -LiteralPath $signalPath) { throw 'Unexpected recovery.signal before start.' }
    $utf8WithoutBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($signalPath, '', $utf8WithoutBom)

    $startArguments = @('start', '-D', $resolvedTarget, '-l', $logPath, '-w', '-t', '60')
    $startOutput = & $pgCtl.Source @startArguments 2>&1
    if ($LASTEXITCODE -ne 0) { throw "pg_ctl start failed: $($startOutput | Out-String)" }
    $started = $true
    Write-Host "RESTORE_STARTED target=$resolvedTarget port=$Port"

    $deadline = [DateTime]::UtcNow.AddSeconds($RecoveryTimeoutSeconds)
    $inRecovery = ''
    while ([DateTime]::UtcNow -lt $deadline) {
        try { $inRecovery = Invoke-RestorePsql 'SELECT pg_is_in_recovery()::text;' }
        catch {
            $message = $_.Exception.Message
            if ($message -match '(?i)password authentication failed|no pg_hba\.conf entry|role .* does not exist|database .* does not exist') {
                throw "Restored cluster is not ready for administrative verification: $message"
            }
            $statusOutput = & $pgCtl.Source status -D $resolvedTarget 2>&1
            if ($LASTEXITCODE -ne 0) {
                $logText = if (Test-Path -LiteralPath $logPath) { Get-Content -LiteralPath $logPath -Raw -Tail 80 } else { '' }
                throw "Restored PostgreSQL exited during recovery: $($statusOutput | Out-String)`n$logText"
            }
            Start-Sleep -Seconds 1
            continue
        }
        if ($inRecovery -eq 'f') { break }
        Start-Sleep -Seconds 1
    }
    if ($inRecovery -ne 'f') { throw "Recovery did not complete within $RecoveryTimeoutSeconds seconds; target left stopped for inspection." }

    $signalPath = Join-Path $resolvedTarget 'recovery.signal'
    if (Test-Path -LiteralPath $signalPath) { throw 'recovery.signal still exists after pg_is_in_recovery() returned false.' }
    $consistency = Invoke-RestorePsql "SELECT (pg_is_in_recovery() = false) AND (current_setting('port')::integer = $Port) AND (current_setting('data_directory') = '$($resolvedTarget.Replace("'", "''"))') AND ((SELECT count(*) FROM pg_database) > 0);"
    if ($consistency -ne 't') { throw 'Restored cluster consistency/isolation checks failed.' }
    $previousLocale = $env:LC_ALL
    try {
        $env:LC_ALL = 'C'
        $controlOutput = & $pgControlData.Source $resolvedTarget 2>&1
    }
    finally { $env:LC_ALL = $previousLocale }
    if ($LASTEXITCODE -ne 0) { throw "pg_controldata failed: $($controlOutput | Out-String)" }
    $controlText = $controlOutput | Out-String
    if ($controlText -notmatch 'Database cluster state:\s+in production') { throw 'pg_controldata does not report an in-production cluster state.' }
    $timelineMatch = [regex]::Match($controlText, 'Latest checkpoint''s TimeLineID:\s+([0-9]+)')
    if (-not $timelineMatch.Success -or [int]$timelineMatch.Groups[1].Value -lt $startTimeline) { throw 'Restored control data timeline is invalid.' }

    Write-Host 'RECOVERY_COMPLETE=1 pg_is_in_recovery=false recovery_signal_absent=1 consistency_checks=passed'
    Write-Host "RESTORED_CLUSTER=$resolvedTarget PORT=$Port USER=$RecoveryAdminUser DATABASE=$RecoveryAdminDatabase"
    Write-Host 'The restored cluster is running, writable, isolated to loopback, and was not deleted. Stop it explicitly when finished.'
}
catch {
    if ($started -or (Test-Path -LiteralPath (Join-Path $resolvedTarget 'postmaster.pid'))) {
        try {
            $stopOutput = & $pgCtl.Source stop -D $resolvedTarget -m fast -w -t 30 2>&1
            if ($LASTEXITCODE -ne 0) { Write-Warning "Unable to stop restored cluster; inspect $resolvedTarget manually. $($stopOutput | Out-String)" }
        }
        catch { Write-Warning "Unable to stop restored cluster; inspect $resolvedTarget manually. $($_.Exception.Message)" }
    }
    throw
}
