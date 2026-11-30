[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$DatabaseUrl,
    [Parameter(Mandatory = $true)]
    [string]$OutputDirectory,
    [Parameter(Mandatory = $true)]
    [string]$WalArchiveDirectory,
    [string]$PgBasebackupPath = 'pg_basebackup',
    [string]$PsqlPath = 'psql',
    [ValidatePattern('^[A-Za-z0-9._-]{1,64}$')]
    [string]$BackupLabel = ''
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'postgres-pitr-common.ps1')

$resolvedOutput = Get-PitrFullPath $OutputDirectory 'OutputDirectory'
$resolvedArchive = Get-PitrFullPath $WalArchiveDirectory 'WalArchiveDirectory'
if (-not (Test-Path -LiteralPath $resolvedArchive -PathType Container)) { throw "WAL archive directory is missing: $resolvedArchive" }
$archiveInfo = Get-Item -LiteralPath $resolvedArchive -Force
if ($archiveInfo.Attributes -band [System.IO.FileAttributes]::ReparsePoint) { throw 'WAL archive directory must not be a link/reparse point.' }
if (-not (Test-Path -LiteralPath $resolvedOutput -PathType Container)) { New-Item -ItemType Directory -Path $resolvedOutput -Force | Out-Null }

$pgBasebackup = Get-Command -Name $PgBasebackupPath -CommandType Application -ErrorAction Stop
$psql = Get-Command -Name $PsqlPath -CommandType Application -ErrorAction Stop
$versionOutput = & $pgBasebackup.Source --version 2>&1
if ($LASTEXITCODE -ne 0) { throw 'Unable to determine pg_basebackup version.' }

function Invoke-BackupPsql([string]$Sql) {
    $arguments = @('--no-psqlrc', '--set=ON_ERROR_STOP=1', '--tuples-only', '--no-align', '--dbname', $DatabaseUrl, '--command', $Sql)
    $output = & $psql.Source @arguments 2>&1
    if ($LASTEXITCODE -ne 0) {
        $safeOutput = ($output | Out-String).Replace($DatabaseUrl, '[REDACTED]')
        throw "psql failed: $safeOutput"
    }
    return ($output | Out-String).Trim()
}

$settings = @{}
foreach ($name in @('wal_level', 'archive_mode', 'archive_command', 'wal_segment_size', 'server_version')) {
    $settings[$name] = Invoke-BackupPsql "SHOW $name;"
}
if ($settings['wal_level'] -notin @('replica', 'logical')) { throw "Source wal_level must be replica or logical; found $($settings['wal_level'])." }
if ($settings['archive_mode'] -ne 'on') { throw 'Source archive_mode must be on before taking a PITR base backup.' }
if ([string]::IsNullOrWhiteSpace($settings['archive_command'])) { throw 'Source archive_command is empty; archived WAL would not be available for PITR.' }
$segmentSize = [long]0
if (-not [long]::TryParse($settings['wal_segment_size'], [ref]$segmentSize) -or $segmentSize -le 0) { throw 'Unable to determine source WAL segment size.' }

$stamp = [DateTime]::UtcNow.ToString('yyyyMMddTHHmmssZ')
$name = "cablepilot-base-$stamp-$([Guid]::NewGuid().ToString('N').Substring(0, 8))"
$destination = Join-Path $resolvedOutput $name
$stage = "$destination.tmp-$([Guid]::NewGuid().ToString('N'))"
$manifestPath = "$destination.manifest.json"
$sidecarPath = "$destination.sha256"
foreach ($path in @($destination, $stage, $manifestPath, $sidecarPath)) {
    if (Test-Path -LiteralPath $path) { throw "Backup destination already exists: $path" }
}
if ([string]::IsNullOrWhiteSpace($BackupLabel)) { $BackupLabel = $name }

try {
    $arguments = @(
        '--format=plain', '--pgdata', $stage, '--wal-method=stream', '--checkpoint=fast',
        '--label', $BackupLabel, '--no-password', '--dbname', $DatabaseUrl
    )
    $output = & $pgBasebackup.Source @arguments 2>&1
    if ($LASTEXITCODE -ne 0) {
        $safeOutput = ($output | Out-String).Replace($DatabaseUrl, '[REDACTED]')
        throw "pg_basebackup failed: $safeOutput"
    }
    if (-not (Test-Path -LiteralPath $stage -PathType Container)) { throw 'pg_basebackup did not create a base backup directory.' }

    $backupLabelPath = Join-Path $stage 'backup_label'
    $backupManifestPath = Join-Path $stage 'backup_manifest'
    Assert-PitrRegularFile $backupLabelPath | Out-Null
    Assert-PitrRegularFile $backupManifestPath | Out-Null
    $labelText = Get-Content -LiteralPath $backupLabelPath -Raw
    $startMatch = [regex]::Match($labelText, 'START WAL LOCATION: ([0-9A-Fa-f]+/[0-9A-Fa-f]+)')
    $timelineMatch = [regex]::Match($labelText, 'START TIMELINE: ([0-9]+)')
    if (-not $startMatch.Success -or -not $timelineMatch.Success) { throw 'backup_label does not contain a valid start WAL location/timeline.' }
    $startLsn = $startMatch.Groups[1].Value.ToUpperInvariant()
    $startTimeline = [int]$timelineMatch.Groups[1].Value
    Get-PitrLsnParts $startLsn 'Backup start WAL LSN' | Out-Null

    $baseManifest = Get-Content -LiteralPath $backupManifestPath -Raw | ConvertFrom-Json
    $walRanges = @($baseManifest.'WAL-Ranges')
    if ($walRanges.Count -lt 1) { throw 'PostgreSQL backup_manifest does not contain a WAL range/end LSN.' }
    $endLsn = [string]$walRanges[$walRanges.Count - 1].'End-LSN'
    if ([string]::IsNullOrWhiteSpace($endLsn)) { throw 'PostgreSQL backup_manifest end WAL LSN is missing.' }
    $endLsn = $endLsn.ToUpperInvariant()
    Get-PitrLsnParts $endLsn 'Backup end WAL LSN' | Out-Null
    if (-not (Test-PitrLsnAtLeast $endLsn $startLsn)) {
        throw 'Backup end WAL LSN is outside the base backup range.'
    }

    $pending = New-Object System.Collections.Generic.Stack[string]
    $pending.Push($stage)
    $files = New-Object System.Collections.Generic.List[object]
    while ($pending.Count -gt 0) {
        $directory = $pending.Pop()
        foreach ($entry in @(Get-ChildItem -LiteralPath $directory -Force)) {
            if ($entry.Attributes -band [System.IO.FileAttributes]::ReparsePoint) { throw "Base backup contains a link/reparse point: $($entry.FullName)" }
            if ($entry.PSIsContainer) {
                $pending.Push($entry.FullName)
            }
            else {
                if ($entry.Name -in @('postmaster.pid', 'postmaster.opts', 'recovery.signal', 'standby.signal')) {
                    throw "Base backup contains a live/recovery state file: $($entry.Name)"
                }
                $relative = Get-PitrRelativePath ($entry.FullName.Substring($stage.Length).TrimStart([char[]]@('\', '/')))
                $files.Add([ordered]@{ path = $relative; size_bytes = $entry.Length; sha256 = (Get-PitrSha256 $entry.FullName) })
            }
        }
    }
    if ($files.Count -eq 0) { throw 'Base backup contains no files.' }
    $sortedFiles = @($files | Sort-Object { $_.path })
    $totalBytes = [int64]0
    foreach ($file in $sortedFiles) { $totalBytes += [int64]$file.size_bytes }

    $manifest = [ordered]@{
        schema_version = 1
        product = 'CablePilot'
        backup_type = 'postgresql_base'
        database = 'postgresql'
        artifact = $name
        created_at_utc = [DateTime]::UtcNow.ToString('o')
        pg_basebackup = ($versionOutput | Out-String).Trim()
        server_version = $settings['server_version']
        wal_level = $settings['wal_level']
        archive_mode = $settings['archive_mode']
        archive_command = $settings['archive_command']
        wal_segment_size_bytes = $segmentSize
        start_timeline = $startTimeline
        start_wal_lsn = $startLsn
        end_wal_lsn = $endLsn
        wal_archive_directory = $resolvedArchive
        attachment_coverage = 'excluded'
        attachment_note = 'PITR covers the PostgreSQL cluster only. Attachment objects require a separate consistency mechanism/snapshot; this backup does not include them.'
        file_count = $sortedFiles.Count
        total_bytes = $totalBytes
        files = $sortedFiles
    }
    [System.IO.Directory]::Move($stage, $destination)
    $manifestHash = Write-PitrJsonFile $manifestPath $manifest
    $utf8WithoutBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($sidecarPath, "$manifestHash  $([System.IO.Path]::GetFileName($manifestPath))$([Environment]::NewLine)", $utf8WithoutBom)
    Write-Host "BASE_BACKUP=$destination"
    Write-Host "MANIFEST=$manifestPath"
    Write-Host "MANIFEST_SHA256=$manifestHash"
    Write-Host "START_WAL_LSN=$startLsn END_WAL_LSN=$endLsn TIMELINE=$startTimeline FILES=$($sortedFiles.Count)"
    Write-Host 'ATTACHMENTS_EXCLUDED=1 PITR covers only PostgreSQL; take an independent consistency snapshot for attachment objects.'
}
finally {
    if (Test-Path -LiteralPath $stage) {
        $stageInfo = Get-Item -LiteralPath $stage -Force
        if ($stageInfo.Attributes -band [System.IO.FileAttributes]::ReparsePoint) { throw "Refusing to clean a replaced staging link: $stage" }
        Remove-Item -LiteralPath $stage -Recurse -Force
    }
}
