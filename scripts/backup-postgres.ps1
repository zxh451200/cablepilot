[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$DatabaseUrl,
    [Parameter(Mandatory = $true)]
    [string]$OutputDirectory,
    [Parameter(Mandatory = $true)]
    [string]$AttachmentDirectory,
    [string]$PgDumpPath = 'pg_dump',
    [string]$PsqlPath = 'psql'
)

$ErrorActionPreference = 'Stop'
$resolvedOutput = [System.IO.Path]::GetFullPath($OutputDirectory)
$resolvedAttachments = [System.IO.Path]::GetFullPath($AttachmentDirectory)
$objectsRoot = Join-Path $resolvedAttachments 'objects'
if (-not (Test-Path -LiteralPath $objectsRoot -PathType Container)) {
    throw "Attachment object directory is missing: $objectsRoot"
}
$rootInfo = Get-Item -LiteralPath $objectsRoot -Force
if ($rootInfo.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
    throw 'Attachment object directory must not be a link.'
}
New-Item -ItemType Directory -Path $resolvedOutput -Force | Out-Null
$pgDump = Get-Command -Name $PgDumpPath -CommandType Application -ErrorAction Stop
$psql = Get-Command -Name $PsqlPath -CommandType Application -ErrorAction Stop
$stamp = [DateTime]::UtcNow.ToString('yyyyMMddTHHmmssZ')
$name = "cablepilot-$stamp.dump"
$destination = Join-Path $resolvedOutput $name
$attachmentBundle = "$destination.attachments"
$manifestPath = "$destination.json"
$sidecarPath = "$destination.sha256"
$bundleChecksumPath = "$destination.bundle.sha256"
$tempAttachments = "$attachmentBundle.tmp-$([Guid]::NewGuid().ToString('N'))"
foreach ($path in @($destination, $attachmentBundle, $manifestPath, $sidecarPath, $bundleChecksumPath)) {
    if (Test-Path -LiteralPath $path) { throw "Backup destination already exists: $path" }
}
$published = $false
$utf8WithoutBom = New-Object System.Text.UTF8Encoding($false)

function Get-JsonText([object]$Value) {
    return (ConvertTo-Json -InputObject $Value -Depth 8 -Compress)
}

function Start-PsqlSnapshot {
    $startInfo = [System.Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = $psql.Source
    $startInfo.Arguments = '--no-psqlrc --quiet --tuples-only --no-align --set=ON_ERROR_STOP=1'
    $startInfo.UseShellExecute = $false
    $startInfo.RedirectStandardInput = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $startInfo.EnvironmentVariables['PGDATABASE'] = $DatabaseUrl
    $process = [System.Diagnostics.Process]::new()
    $process.StartInfo = $startInfo
    if (-not $process.Start()) { throw 'Unable to start psql snapshot session.' }
    $process.StandardInput.AutoFlush = $true
    try {
        $process.StandardInput.WriteLine('BEGIN ISOLATION LEVEL REPEATABLE READ;')
        # Uploads publish their immutable object before committing metadata. This lock waits for
        # those transactions and prevents new attachment commits for the whole exported snapshot.
        $process.StandardInput.WriteLine('LOCK TABLE public.attachments IN SHARE MODE;')
        $process.StandardInput.WriteLine('SELECT pg_export_snapshot();')
        $process.StandardInput.WriteLine('\echo __CABLEPILOT_DONE__')
        $lines = New-Object System.Collections.Generic.List[string]
        while ($true) {
            $line = $process.StandardOutput.ReadLine()
            if ($null -eq $line) {
                $errorText = $process.StandardError.ReadToEnd().Replace($DatabaseUrl, '[REDACTED]')
                throw "psql snapshot session ended unexpectedly: $errorText"
            }
            if ($line -eq '__CABLEPILOT_DONE__') { break }
            $lines.Add($line)
        }
        $snapshot = ($lines | Where-Object { $_ -match '^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{8}-[0-9A-F]+$' } | Select-Object -First 1)
        if (-not $snapshot) { throw 'PostgreSQL did not export a valid snapshot.' }
        return @{ Process = $process; Snapshot = $snapshot }
    }
    catch {
        if (-not $process.HasExited) { $process.Kill() }
        $process.Dispose()
        throw
    }
}

function Invoke-SnapshotQuery($Session, [string]$Sql) {
    $marker = '__CABLEPILOT_DONE_' + [Guid]::NewGuid().ToString('N') + '__'
    $Session.Process.StandardInput.WriteLine($Sql)
    $Session.Process.StandardInput.WriteLine("\echo $marker")
    $lines = New-Object System.Collections.Generic.List[string]
    while ($true) {
        $line = $Session.Process.StandardOutput.ReadLine()
        if ($null -eq $line) {
            $errorText = $Session.Process.StandardError.ReadToEnd().Replace($DatabaseUrl, '[REDACTED]')
            throw "psql query session ended unexpectedly: $errorText"
        }
        if ($line -eq $marker) { break }
        $lines.Add($line)
    }
    return ($lines -join "`n")
}

function Close-PsqlSnapshot($Session) {
    if ($null -eq $Session) { return }
    if (-not $Session.Process.HasExited) {
        $Session.Process.StandardInput.WriteLine('COMMIT;')
        $Session.Process.StandardInput.WriteLine('\q')
        $Session.Process.StandardInput.Close()
    }
    if (-not $Session.Process.WaitForExit(30000)) {
        $Session.Process.Kill()
        throw 'psql snapshot session did not exit.'
    }
    if ($Session.Process.ExitCode -ne 0) {
        $errorText = $Session.Process.StandardError.ReadToEnd().Replace($DatabaseUrl, '[REDACTED]')
        throw "psql snapshot session failed: $errorText"
    }
    $Session.Process.Dispose()
}

$session = $null
try {
    $session = Start-PsqlSnapshot
    $scopeJson = Invoke-SnapshotQuery $session "SELECT COALESCE(json_agg(json_build_object('tenant_id', tenant_id::text, 'organization_id', organization_id::text) ORDER BY tenant_id, organization_id), '[]'::json) FROM public.organizations;"
    $tenantCount = Invoke-SnapshotQuery $session "SELECT count(*) FROM public.tenants;"
    if (($tenantCount | Out-String).Trim() -ne '1') {
        throw "Business backup requires exactly one tenant; found $($tenantCount | Out-String)."
    }
    $scopes = @($scopeJson | ConvertFrom-Json)
    if ($scopes.Count -ne 1) {
        throw "Business backup requires exactly one tenant/organization; found $($scopes.Count)."
    }
    $tenantId = $scopes[0].tenant_id
    $organizationId = $scopes[0].organization_id
    if ($tenantId -notmatch '^[0-9a-fA-F-]{36}$' -or $organizationId -notmatch '^[0-9a-fA-F-]{36}$') {
        throw 'Business backup tenant/organization identifiers are invalid.'
    }
    $metadataSql = "SELECT COALESCE(json_agg(row_to_json(attachment) ORDER BY id), '[]'::json)::text FROM (SELECT id::text, tenant_id::text, organization_id::text, source_type, source_id::text, original_name, object_key, sha256, size_bytes, mime_type, acl_visibility, acl_read_permission, created_by::text, created_at FROM public.attachments ORDER BY id) AS attachment;"
    $metadataJson = Invoke-SnapshotQuery $session $metadataSql
    $attachments = @($metadataJson | ConvertFrom-Json)
    $seenKeys = @{}
    $seenIds = @{}
    $totalBytes = [int64]0
    foreach ($attachment in $attachments) {
        if ($attachment.tenant_id -ne $tenantId -or $attachment.organization_id -ne $organizationId) {
            throw "Attachment $($attachment.id) is outside the backup tenant/organization."
        }
        if ($attachment.object_key -notmatch '^objects/[0-9a-f]{32}$') {
            throw "Unsafe attachment object key: $($attachment.object_key)"
        }
        if ($attachment.sha256 -notmatch '^[0-9a-f]{64}$') {
            throw "Invalid attachment SHA-256 for $($attachment.id)."
        }
        if ([int64]$attachment.size_bytes -le 0 -or [int64]$attachment.size_bytes -gt 26214400) {
            throw "Invalid attachment size for $($attachment.id)."
        }
        if ($seenKeys.ContainsKey($attachment.object_key) -or $seenIds.ContainsKey([string]$attachment.id)) {
            throw 'Attachment manifest contains duplicate object keys or identifiers.'
        }
        $seenKeys[$attachment.object_key] = $true
        $seenIds[[string]$attachment.id] = $true
        $totalBytes += [int64]$attachment.size_bytes
    }

    $versionOutput = & $pgDump.Source --version
    if ($LASTEXITCODE -ne 0) { throw 'Unable to determine pg_dump version.' }
    $arguments = @('--format=custom', '--no-owner', '--no-privileges', '--snapshot', $session.Snapshot, '--file', $destination, '--dbname', $DatabaseUrl)
    $output = & $pgDump.Source @arguments 2>&1
    if ($LASTEXITCODE -ne 0) {
        $safeOutput = ($output | Out-String).Replace($DatabaseUrl, '[REDACTED]')
        throw "pg_dump failed: $safeOutput"
    }
    if (-not (Test-Path -LiteralPath $destination -PathType Leaf) -or (Get-Item -LiteralPath $destination).Length -eq 0) {
        throw 'pg_dump did not create a non-empty backup.'
    }

    New-Item -ItemType Directory -Path (Join-Path $tempAttachments 'objects') -Force | Out-Null
    foreach ($attachment in $attachments) {
        $objectName = $attachment.object_key.Substring('objects/'.Length)
        $sourcePath = Join-Path $objectsRoot $objectName
        if (-not (Test-Path -LiteralPath $sourcePath -PathType Leaf)) {
            throw "Attachment object is missing: $($attachment.object_key)"
        }
        $sourceInfo = Get-Item -LiteralPath $sourcePath -Force
        if ($sourceInfo.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
            throw "Attachment object must not be a link: $($attachment.object_key)"
        }
        if ($sourceInfo.Length -ne [int64]$attachment.size_bytes) {
            throw "Attachment object size mismatch: $($attachment.object_key)"
        }
        $targetPath = Join-Path $tempAttachments $objectName
        [System.IO.File]::Copy($sourcePath, $targetPath, $false)
        $hash = (Get-FileHash -LiteralPath $targetPath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($hash -ne $attachment.sha256) {
            throw "Attachment object SHA-256 mismatch: $($attachment.object_key)"
        }
    }
    $actualFiles = @(Get-ChildItem -LiteralPath (Join-Path $tempAttachments 'objects') -Force)
    if ($actualFiles.Count -ne $attachments.Count) {
        throw 'Copied attachment object count does not match metadata.'
    }
    Close-PsqlSnapshot $session
    $session = $null

    [System.IO.Directory]::Move($tempAttachments, $attachmentBundle)
    $hash = (Get-FileHash -LiteralPath $destination -Algorithm SHA256).Hash.ToLowerInvariant()
    $attachmentManifestHash = [System.BitConverter]::ToString(
        [System.Security.Cryptography.SHA256]::Create().ComputeHash($utf8WithoutBom.GetBytes((Get-JsonText -Value $attachments)))
    ).Replace('-', '').ToLowerInvariant()
    $manifest = [ordered]@{
        schema_version = 2
        product = 'CablePilot'
        database = 'postgresql'
        artifact = $name
        sha256 = $hash
        size_bytes = (Get-Item -LiteralPath $destination).Length
        created_at_utc = [DateTime]::UtcNow.ToString('o')
        pg_dump = ($versionOutput | Out-String).Trim()
        tenant_id = $tenantId
        organization_id = $organizationId
        attachment_directory = [System.IO.Path]::GetFileName($attachmentBundle)
        attachment_count = $attachments.Count
        attachment_total_bytes = $totalBytes
        attachment_manifest_sha256 = $attachmentManifestHash
        attachments = $attachments
        attachment_consistency = 'A repeatable-read exported snapshot and SHARE lock cover database metadata and immutable objects; no uncommitted or cross-tenant attachment can enter this bundle.'
    }
    $manifestHash = [System.BitConverter]::ToString(
        [System.Security.Cryptography.SHA256]::Create().ComputeHash($utf8WithoutBom.GetBytes((Get-JsonText $manifest)))
    ).Replace('-', '').ToLowerInvariant()
    [System.IO.File]::WriteAllText($manifestPath, (Get-JsonText $manifest) + [Environment]::NewLine, $utf8WithoutBom)
    [System.IO.File]::WriteAllText($sidecarPath, "$hash  $name$([Environment]::NewLine)", $utf8WithoutBom)
    [System.IO.File]::WriteAllText(
        $bundleChecksumPath,
        "$hash  $name$([Environment]::NewLine)$manifestHash  $([System.IO.Path]::GetFileName($manifestPath))$([Environment]::NewLine)",
        $utf8WithoutBom
    )
    $published = $true
    Write-Host "BACKUP=$destination"
    Write-Host "ATTACHMENTS=$attachmentBundle count=$($attachments.Count)"
    Write-Host "SHA256=$hash"
}
catch {
    if ($null -ne $session) {
        try {
            if (-not $session.Process.HasExited) {
                $session.Process.StandardInput.WriteLine('ROLLBACK;')
                $session.Process.StandardInput.WriteLine('\q')
                $session.Process.StandardInput.Close()
                $session.Process.WaitForExit(30000) | Out-Null
            }
            $session.Process.Dispose()
        }
        catch {}
    }
    if (-not $published) {
        foreach ($path in @($bundleChecksumPath, $sidecarPath, $manifestPath, $attachmentBundle, $destination)) {
            if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -Recurse -Force }
        }
    }
    throw
}
finally {
    if (Test-Path -LiteralPath $tempAttachments) {
        $tempInfo = Get-Item -LiteralPath $tempAttachments -Force
        if ($tempInfo.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
            throw 'Refusing to recursively clean a replaced attachment staging link.'
        }
        Remove-Item -LiteralPath $tempAttachments -Recurse -Force
    }
}
