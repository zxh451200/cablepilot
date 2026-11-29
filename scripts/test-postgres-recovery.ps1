[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$SourceDatabaseUrl,
    [Parameter(Mandatory = $true)]
    [string]$BackupPath,
    [string]$AdminDatabaseUrl = 'postgres',
    [string]$CreatedbPath = 'createdb',
    [string]$DropdbPath = 'dropdb',
    [string]$PsqlPath = 'psql',
    [string]$PgRestorePath = 'pg_restore'
)

$ErrorActionPreference = 'Stop'
$createdb = Get-Command -Name $CreatedbPath -CommandType Application -ErrorAction Stop
$dropdb = Get-Command -Name $DropdbPath -CommandType Application -ErrorAction Stop
$psql = Get-Command -Name $PsqlPath -CommandType Application -ErrorAction Stop
$databaseName = 'cablepilot_drill_' + [Guid]::NewGuid().ToString('N')
$sourceUri = [Uri]$SourceDatabaseUrl
$builder = [UriBuilder]::new($sourceUri.Scheme, $sourceUri.Host, $sourceUri.Port, "/$databaseName")
$builder.Query = $sourceUri.Query.TrimStart('?')
$targetUrl = $builder.Uri.AbsoluteUri
$resolvedBackup = (Resolve-Path -LiteralPath $BackupPath -ErrorAction Stop).Path
$attachmentTarget = Join-Path ([System.IO.Path]::GetTempPath()) "$databaseName.attachments"
$created = $false

function Invoke-Sql([string]$Url, [string]$Sql) {
    $output = & $psql.Source --no-psqlrc --tuples-only --no-align --dbname $Url --command $Sql 2>&1
    if ($LASTEXITCODE -ne 0) {
        $safeOutput = ($output | Out-String).Replace($Url, '[REDACTED]')
        throw "psql failed: $safeOutput"
    }
    return ($output | Out-String).Trim()
}

try {
    & $createdb.Source --maintenance-db $AdminDatabaseUrl $databaseName
    if ($LASTEXITCODE -ne 0) { throw 'Unable to create isolated drill database.' }
    $created = $true
    & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'restore-postgres.ps1') -DatabaseUrl $targetUrl -BackupPath $resolvedBackup -AttachmentTargetDirectory $attachmentTarget -PsqlPath $psql.Source -PgRestorePath $PgRestorePath
    if ($LASTEXITCODE -ne 0) { throw 'Isolated restore failed.' }

    $tables = Invoke-Sql $SourceDatabaseUrl "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public' AND table_type = 'BASE TABLE' ORDER BY table_name;"
    $targetTables = Invoke-Sql $targetUrl "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public' AND table_type = 'BASE TABLE' ORDER BY table_name;"
    if ($tables -ne $targetTables) { throw 'Restored table set differs from source.' }
    $checked = 0
    foreach ($table in ($tables -split '\r?\n')) {
        if ([string]::IsNullOrWhiteSpace($table)) { continue }
        if ($table -notmatch '^[A-Za-z_][A-Za-z0-9_]*$') { throw "Unsafe table identifier: $table" }
        $sourceCount = Invoke-Sql $SourceDatabaseUrl "SELECT count(*) FROM public.""$table"";"
        $targetCount = Invoke-Sql $targetUrl "SELECT count(*) FROM public.""$table"";"
        if ($sourceCount -ne $targetCount) { throw "Row count mismatch for $table ($sourceCount != $targetCount)." }
        $checked++
    }
    $metadataSql = "SELECT COALESCE(json_agg(row_to_json(attachment) ORDER BY id), '[]'::json)::text FROM (SELECT id::text, tenant_id::text, organization_id::text, source_type, source_id::text, original_name, object_key, sha256, size_bytes, mime_type, acl_visibility, acl_read_permission, created_by::text, created_at FROM public.attachments ORDER BY id) AS attachment;"
    $sourceMetadata = Invoke-Sql $SourceDatabaseUrl $metadataSql
    $targetMetadata = Invoke-Sql $targetUrl $metadataSql
    if ($sourceMetadata -ne $targetMetadata) { throw 'Attachment metadata differs from source.' }
    $attachments = @($sourceMetadata | ConvertFrom-Json)
    $backupObjects = Join-Path "$resolvedBackup.attachments" 'objects'
    $targetObjects = Join-Path $attachmentTarget 'objects'
    foreach ($attachment in $attachments) {
        if ($attachment.object_key -notmatch '^objects/[0-9a-f]{32}$') { throw 'Unsafe source attachment object key.' }
        $objectName = $attachment.object_key.Substring('objects/'.Length)
        $backupHash = (Get-FileHash -LiteralPath (Join-Path $backupObjects $objectName) -Algorithm SHA256).Hash.ToLowerInvariant()
        $targetHash = (Get-FileHash -LiteralPath (Join-Path $targetObjects $objectName) -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($backupHash -ne $attachment.sha256 -or $targetHash -ne $attachment.sha256) {
            throw "Attachment object hash mismatch: $($attachment.object_key)"
        }
    }
    $targetObjectCount = @(Get-ChildItem -LiteralPath $targetObjects -Force).Count
    if ($targetObjectCount -ne $attachments.Count) { throw 'Restored attachment object count mismatch.' }
    Write-Host "DRILL PASSED database=$databaseName tables_checked=$checked attachments_checked=$($attachments.Count)"
    Write-Host 'Database row counts, attachment metadata, object set and SHA-256 hashes match. Perform application login and inventory/ledger reconciliation before production cutover.'
}
finally {
    if ($created) {
        & $dropdb.Source --maintenance-db $AdminDatabaseUrl --if-exists $databaseName
        if ($LASTEXITCODE -ne 0) { Write-Warning "Unable to drop drill database $databaseName; remove it manually after inspection." }
    }
    if (Test-Path -LiteralPath $attachmentTarget) { Remove-Item -LiteralPath $attachmentTarget -Recurse -Force }
}
