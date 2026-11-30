[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$DatabaseUrl,
    [Parameter(Mandatory = $true)]
    [string]$BackupPath,
    [Parameter(Mandatory = $true)]
    [string]$AttachmentTargetDirectory,
    [string]$PsqlPath = 'psql',
    [string]$PgRestorePath = 'pg_restore',
    [switch]$AllowNonEmptyTarget
)

$ErrorActionPreference = 'Stop'
$resolvedBackup = (Resolve-Path -LiteralPath $BackupPath -ErrorAction Stop).Path
$artifactName = [System.IO.Path]::GetFileName($resolvedBackup)
$manifestPath = "$resolvedBackup.json"
$sidecarPath = "$resolvedBackup.sha256"
$bundleChecksumPath = "$resolvedBackup.bundle.sha256"
$resolvedAttachmentTarget = [System.IO.Path]::GetFullPath($AttachmentTargetDirectory)
$tempAttachmentTarget = "$resolvedAttachmentTarget.tmp-$([Guid]::NewGuid().ToString('N'))"
$utf8WithoutBom = New-Object System.Text.UTF8Encoding($false)
$metadataFields = @(
    'id', 'tenant_id', 'organization_id', 'source_type', 'source_id', 'original_name',
    'object_key', 'sha256', 'size_bytes', 'mime_type', 'acl_visibility',
    'acl_read_permission', 'created_by', 'created_at'
)
$metadataSql = "SELECT COALESCE(json_agg(row_to_json(attachment) ORDER BY id), '[]'::json)::text FROM (SELECT id::text, tenant_id::text, organization_id::text, source_type, source_id::text, original_name, object_key, sha256, size_bytes, mime_type, acl_visibility, acl_read_permission, created_by::text, created_at FROM public.attachments ORDER BY id) AS attachment;"

function Get-JsonText([object]$Value) {
    return (ConvertTo-Json -InputObject $Value -Depth 8 -Compress)
}

function Get-Sha256([string]$Path) {
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Read-BundleChecksums([string]$Path, [string]$ExpectedArtifact, [string]$ExpectedManifest) {
    $entries = @{}
    foreach ($line in (Get-Content -LiteralPath $Path -ErrorAction Stop)) {
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        $parts = $line -split '\s+', 2
        if ($parts.Count -ne 2 -or $parts[0] -notmatch '^[0-9a-fA-F]{64}$') {
            throw "Invalid bundle checksum line in $Path."
        }
        $name = $parts[1].Trim()
        if ([System.IO.Path]::GetFileName($name) -ne $name -or $entries.ContainsKey($name)) {
            throw "Unsafe or duplicate bundle checksum entry: $name"
        }
        $entries[$name] = $parts[0].ToLowerInvariant()
    }
    if ($entries.Count -ne 2 -or -not $entries.ContainsKey($ExpectedArtifact) -or -not $entries.ContainsKey($ExpectedManifest)) {
        throw 'Bundle checksum must cover exactly the dump and manifest.'
    }
    return $entries
}

function Assert-AttachmentManifest($Manifest, [string]$BundleRoot) {
    if ([int]$Manifest.schema_version -ne 2 -or $Manifest.product -ne 'CablePilot' -or $Manifest.database -ne 'postgresql') {
        throw 'Only CablePilot PostgreSQL schema-2 attachment bundles can be restored.'
    }
    if ($Manifest.artifact -ne $artifactName -or $Manifest.attachment_directory -ne "$artifactName.attachments") {
        throw 'Manifest artifact or attachment directory name does not match the backup.'
    }
    if ([int64]$Manifest.size_bytes -ne (Get-Item -LiteralPath $resolvedBackup).Length -or $Manifest.sha256 -ne (Get-Sha256 $resolvedBackup)) {
        throw 'Backup size or SHA-256 does not match the manifest.'
    }
    $checksums = Read-BundleChecksums $bundleChecksumPath $artifactName ([System.IO.Path]::GetFileName($manifestPath))
    if ($checksums[$artifactName] -ne (Get-Sha256 $resolvedBackup) -or $checksums[[System.IO.Path]::GetFileName($manifestPath)] -ne (Get-Sha256 $manifestPath)) {
        throw 'Bundle checksum mismatch; restore refused.'
    }

    $attachments = @($Manifest.attachments)
    if ($attachments.Count -ne [int]$Manifest.attachment_count) {
        throw 'Attachment manifest count mismatch.'
    }
    $manifestHash = [System.BitConverter]::ToString(
        [System.Security.Cryptography.SHA256]::Create().ComputeHash($utf8WithoutBom.GetBytes((Get-JsonText -Value $attachments)))
    ).Replace('-', '').ToLowerInvariant()
    if ($manifestHash -ne $Manifest.attachment_manifest_sha256) {
        throw 'Attachment metadata manifest SHA-256 mismatch.'
    }
    if ($Manifest.tenant_id -notmatch '^[0-9a-fA-F-]{36}$' -or $Manifest.organization_id -notmatch '^[0-9a-fA-F-]{36}$') {
        throw 'Manifest tenant/organization identifiers are invalid.'
    }
    $expectedObjects = @{}
    $expectedIds = @{}
    $totalBytes = [int64]0
    foreach ($attachment in $attachments) {
        foreach ($field in $metadataFields) {
            if ($null -eq $attachment.$field) { throw "Attachment metadata field is missing: $field" }
        }
        if ($attachment.tenant_id -ne $Manifest.tenant_id -or $attachment.organization_id -ne $Manifest.organization_id) {
            throw "Attachment $($attachment.id) is outside the bundle tenant/organization."
        }
        if ($attachment.object_key -notmatch '^objects/[0-9a-f]{32}$' -or $attachment.sha256 -notmatch '^[0-9a-f]{64}$') {
            throw "Unsafe object key or SHA-256 for attachment $($attachment.id)."
        }
        if ([int64]$attachment.size_bytes -le 0 -or [int64]$attachment.size_bytes -gt 26214400) {
            throw "Invalid object size for attachment $($attachment.id)."
        }
        if ($expectedObjects.ContainsKey($attachment.object_key) -or $expectedIds.ContainsKey([string]$attachment.id)) {
            throw 'Attachment manifest contains duplicate objects or identifiers.'
        }
        $expectedObjects[$attachment.object_key] = $attachment
        $expectedIds[[string]$attachment.id] = $true
        $totalBytes += [int64]$attachment.size_bytes
    }
    if ($totalBytes -ne [int64]$Manifest.attachment_total_bytes) {
        throw 'Attachment total byte count does not match the manifest.'
    }
    $bundleObjects = Join-Path $BundleRoot 'objects'
    foreach ($path in @($BundleRoot, $bundleObjects)) {
        if (-not (Test-Path -LiteralPath $path -PathType Container)) { throw "Attachment bundle directory is missing: $path" }
        if ((Get-Item -LiteralPath $path -Force).Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
            throw "Attachment bundle directory must not be a link: $path"
        }
    }
    $actualObjects = @{}
    foreach ($entry in (Get-ChildItem -LiteralPath $bundleObjects -Force)) {
        if (-not $entry.PSIsContainer -or ($entry.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -or $entry.Name -notmatch '^[0-9a-f]{32}$') {
            throw "Unexpected attachment bundle entry: $($entry.Name)"
        }
        $key = "objects/$($entry.Name)"
        if (-not $expectedObjects.ContainsKey($key)) { throw "Unexpected attachment object: $key" }
        $actualObjects[$key] = $true
        $expected = $expectedObjects[$key]
        if ($entry.Length -ne [int64]$expected.size_bytes) { throw "Attachment object size mismatch: $key" }
        if ((Get-Sha256 $entry.FullName) -ne $expected.sha256) { throw "Attachment object SHA-256 mismatch: $key" }
    }
    foreach ($key in $expectedObjects.Keys) {
        if (-not $actualObjects.ContainsKey($key)) { throw "Attachment object is missing: $key" }
    }
    return $attachments
}

function Assert-RestoredMetadata([object[]]$Expected, [string]$ActualJson) {
    $actual = @($ActualJson | ConvertFrom-Json)
    if ($actual.Count -ne $Expected.Count) {
        throw "Restored attachment metadata count mismatch ($($actual.Count) != $($Expected.Count))."
    }
    $actualById = @{}
    foreach ($attachment in $actual) { $actualById[[string]$attachment.id] = $attachment }
    foreach ($expected in $Expected) {
        if (-not $actualById.ContainsKey([string]$expected.id)) {
            throw "Restored attachment metadata is missing $($expected.id)."
        }
        $restored = $actualById[[string]$expected.id]
        foreach ($field in $metadataFields) {
            if ([string]$restored.$field -ne [string]$expected.$field) {
                throw "Restored attachment metadata mismatch for $($expected.id) field $field."
            }
        }
        if ($restored.tenant_id -ne $Manifest.tenant_id -or $restored.organization_id -ne $Manifest.organization_id) {
            throw 'Restored attachment metadata crosses the bundle tenant/organization.'
        }
    }
}

$psql = Get-Command -Name $PsqlPath -CommandType Application -ErrorAction Stop
$pgRestore = Get-Command -Name $PgRestorePath -CommandType Application -ErrorAction Stop
if (-not (Test-Path -LiteralPath $sidecarPath -PathType Leaf)) { throw 'Backup SHA-256 sidecar is missing.' }
if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) { throw 'Schema-2 backup manifest is missing.' }
if (-not (Test-Path -LiteralPath $bundleChecksumPath -PathType Leaf)) { throw 'Bundle checksum sidecar is missing.' }
$checksumLine = (Get-Content -LiteralPath $sidecarPath -Raw).Trim()
$parts = $checksumLine -split '\s+', 2
if ($parts.Count -ne 2 -or $parts[0] -notmatch '^[0-9a-fA-F]{64}$' -or $parts[1].Trim() -ne $artifactName) {
    throw 'Invalid backup SHA-256 sidecar.'
}
if ((Get-Sha256 $resolvedBackup) -ne $parts[0].ToLowerInvariant()) { throw 'Backup SHA-256 mismatch; restore refused.' }
if (Test-Path -LiteralPath $resolvedAttachmentTarget) { throw 'Attachment restore target must not exist; refusing to overwrite.' }
if (Test-Path -LiteralPath $tempAttachmentTarget) { throw 'Attachment staging target already exists.' }
$Manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
$attachmentDirectoryName = [System.IO.Path]::GetFileName($Manifest.attachment_directory)
if ($attachmentDirectoryName -ne $Manifest.attachment_directory) { throw 'Unsafe attachment directory in manifest.' }
$bundleRoot = Join-Path (Split-Path -Parent $resolvedBackup) $attachmentDirectoryName
$expectedAttachments = Assert-AttachmentManifest $Manifest $bundleRoot

$listing = & $pgRestore.Source --list $resolvedBackup 2>&1
if ($LASTEXITCODE -ne 0) { throw "Backup archive is unreadable: $($listing | Out-String)" }
if (-not $AllowNonEmptyTarget) {
    $nonEmptySql = @'
SELECT count(*) FROM (
  SELECT n.nspname AS name FROM pg_namespace n
    WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname <> 'public'
  UNION ALL
  SELECT c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
  UNION ALL
  SELECT p.proname::text FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
    WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
  UNION ALL
  SELECT t.typname::text FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
    WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
) AS target_objects;
'@
    $targetObjectCount = & $psql.Source --no-psqlrc --tuples-only --no-align --dbname $DatabaseUrl --command $nonEmptySql 2>&1
    if ($LASTEXITCODE -ne 0) {
        $safeOutput = ($targetObjectCount | Out-String).Replace($DatabaseUrl, '[REDACTED]')
        throw "Unable to inspect restore target: $safeOutput"
    }
    if (($targetObjectCount | Out-String).Trim() -ne '0') { throw 'Restore target is not empty; use a new isolated database.' }
}
else {
    $scopeJson = & $psql.Source --no-psqlrc --tuples-only --no-align --dbname $DatabaseUrl --command "SELECT CASE WHEN to_regclass('public.organizations') IS NULL THEN '[]'::json ELSE COALESCE((SELECT json_agg(json_build_object('tenant_id', tenant_id::text, 'organization_id', organization_id::text)) FROM public.organizations), '[]'::json) END;" 2>&1
    if ($LASTEXITCODE -ne 0) { throw 'Unable to inspect existing restore tenant/organization.' }
    $existingScopes = @(($scopeJson | Out-String).Trim() | ConvertFrom-Json)
    foreach ($scope in $existingScopes) {
        if ($scope.tenant_id -ne $Manifest.tenant_id -or $scope.organization_id -ne $Manifest.organization_id) {
            throw 'Restore target contains another tenant/organization; cross-tenant restore refused.'
        }
    }
}

# Stage a fully verified copy before touching the target database. It is published only after
# restored metadata has been compared field-by-field with the manifest.
try {
$targetParent = Split-Path -Parent $resolvedAttachmentTarget
if (-not (Test-Path -LiteralPath $targetParent)) { New-Item -ItemType Directory -Path $targetParent -Force | Out-Null }
New-Item -ItemType Directory -Path (Join-Path $tempAttachmentTarget 'objects') -Force | Out-Null
foreach ($attachment in $expectedAttachments) {
    $objectName = $attachment.object_key.Substring('objects/'.Length)
    [System.IO.File]::Copy((Join-Path $bundleRoot $objectName), (Join-Path $tempAttachmentTarget $objectName), $false)
    if ((Get-Sha256 (Join-Path $tempAttachmentTarget $objectName)) -ne $attachment.sha256) {
        throw "Staged attachment object failed hash verification: $($attachment.object_key)"
    }
}

$output = & $pgRestore.Source --exit-on-error --single-transaction --no-owner --no-privileges --dbname $DatabaseUrl $resolvedBackup 2>&1
if ($LASTEXITCODE -ne 0) {
    $safeOutput = ($output | Out-String).Replace($DatabaseUrl, '[REDACTED]')
    throw "pg_restore failed: $safeOutput"
}
$restoredCount = & $psql.Source --no-psqlrc --tuples-only --no-align --dbname $DatabaseUrl --command "SELECT count(*) FROM pg_tables WHERE schemaname = 'public';" 2>&1
if ($LASTEXITCODE -ne 0) { throw 'Restore completed but table verification failed.' }
$restoredMetadata = & $psql.Source --no-psqlrc --tuples-only --no-align --dbname $DatabaseUrl --command $metadataSql 2>&1
if ($LASTEXITCODE -ne 0) { throw 'Restore completed but attachment metadata verification failed.' }
Assert-RestoredMetadata $expectedAttachments (($restoredMetadata | Out-String).Trim())
$restoredScopes = & $psql.Source --no-psqlrc --tuples-only --no-align --dbname $DatabaseUrl --command "SELECT COALESCE(json_agg(json_build_object('tenant_id', tenant_id::text, 'organization_id', organization_id::text)), '[]'::json) FROM public.organizations;" 2>&1
if ($LASTEXITCODE -ne 0) { throw 'Restore completed but tenant/organization verification failed.' }
$restoredScopeList = @((($restoredScopes | Out-String).Trim() | ConvertFrom-Json))
if ($restoredScopeList.Count -ne 1 -or $restoredScopeList[0].tenant_id -ne $Manifest.tenant_id -or $restoredScopeList[0].organization_id -ne $Manifest.organization_id) {
    throw 'Restored database tenant/organization does not match the bundle; attachment publication refused.'
}
$restoredTenantCount = & $psql.Source --no-psqlrc --tuples-only --no-align --dbname $DatabaseUrl --command "SELECT count(*) FROM public.tenants;" 2>&1
if ($LASTEXITCODE -ne 0 -or ($restoredTenantCount | Out-String).Trim() -ne '1') {
    throw 'Restored database must contain exactly the bundle tenant; attachment publication refused.'
}
[System.IO.Directory]::Move($tempAttachmentTarget, $resolvedAttachmentTarget)
Write-Host "RESTORED artifact=$resolvedBackup public_tables=$($restoredCount | Out-String) attachments=$($expectedAttachments.Count)"
Write-Host "ATTACHMENTS=$resolvedAttachmentTarget"
Write-Host 'Attachment metadata, object set, sizes and SHA-256 hashes were verified before publication.'
}
catch {
    if (Test-Path -LiteralPath $tempAttachmentTarget) {
        $stagingInfo = Get-Item -LiteralPath $tempAttachmentTarget -Force
        if ($stagingInfo.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
            throw 'Refusing to recursively clean a replaced attachment staging link.'
        }
        Remove-Item -LiteralPath $tempAttachmentTarget -Recurse -Force
    }
    throw
}
