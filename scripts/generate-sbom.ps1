#requires -Version 5.1
<#
.SYNOPSIS
Generates a deterministic CycloneDX 1.6 JSON SBOM from locked Cargo metadata.

.DESCRIPTION
Uses only cargo metadata; it does not build or test the workspace. By default,
the timestamp is SOURCE_DATE_EPOCH or the current Git commit timestamp, so the
same locked graph and tool versions produce the same serial number and bytes.
Registry packages without a valid SHA-256 checksum cause a hard failure.
#>
[CmdletBinding()]
param(
    [string]$WorkspacePath = '',
    [string]$MetadataPath = '',
    [string]$OutputPath = '',
    [string]$Timestamp = ''
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$script:ToolVersion = '1.0.0'
$scriptPath = $MyInvocation.MyCommand.Path
if ([string]::IsNullOrWhiteSpace($scriptPath)) {
    $scriptPath = Join-Path (Get-Location) 'scripts\generate-sbom.ps1'
}
$scriptRoot = Split-Path -Parent $scriptPath
if ([string]::IsNullOrWhiteSpace($WorkspacePath)) {
    $WorkspacePath = Split-Path -Parent $scriptRoot
}
$WorkspacePath = [System.IO.Path]::GetFullPath($WorkspacePath).TrimEnd(
    [char[]]@('\', '/')
)

function Add-Property {
    param(
        [System.Collections.Generic.List[object]]$Properties,
        [string]$Name,
        [AllowNull()][string]$Value
    )
    if (-not [string]::IsNullOrWhiteSpace($Value)) {
        $Properties.Add([ordered]@{ name = $Name; value = $Value })
    }
}

function Get-SortedProperties([System.Collections.Generic.List[object]]$Properties) {
    return @($Properties | Sort-Object -Property @{ Expression = { $_.name } }, @{ Expression = { $_.value } })
}

function Quote-ProcessArgument([string]$Value) {
    $escaped = [regex]::Replace($Value, '(\\*)"', '$1$1\"')
    $escaped = [regex]::Replace($escaped, '(\\+)$', '$1$1')
    return '"' + $escaped + '"'
}

function Invoke-NativeCommand {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [Parameter(Mandatory = $true)][string]$Arguments,
        [Parameter(Mandatory = $true)][string]$WorkingDirectory
    )

    $startInfo = New-Object System.Diagnostics.ProcessStartInfo
    $startInfo.FileName = $FilePath
    $startInfo.Arguments = $Arguments
    $startInfo.WorkingDirectory = $WorkingDirectory
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $startInfo.StandardOutputEncoding = New-Object System.Text.UTF8Encoding($false)
    $startInfo.StandardErrorEncoding = New-Object System.Text.UTF8Encoding($false)

    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $startInfo
    if (-not $process.Start()) {
        throw "Unable to start $FilePath."
    }
    $stdoutTask = $process.StandardOutput.ReadToEndAsync()
    $stderrTask = $process.StandardError.ReadToEndAsync()
    $process.WaitForExit()
    $stdout = $stdoutTask.GetAwaiter().GetResult()
    $stderr = $stderrTask.GetAwaiter().GetResult()
    if ($process.ExitCode -ne 0) {
        $detail = if ([string]::IsNullOrWhiteSpace($stderr)) { $stdout.Trim() } else { $stderr.Trim() }
        throw "$FilePath exited with code $($process.ExitCode): $detail"
    }
    return $stdout.Trim()
}

function Get-ApplicationPath([string]$Name) {
    $command = Get-Command -Name $Name -CommandType Application -ErrorAction Stop |
        Select-Object -First 1
    return $command.Source
}

function Get-DependencyKinds($Dependency) {
    $kinds = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::Ordinal)
    $property = $Dependency.PSObject.Properties['dep_kinds']
    if ($null -ne $property -and $null -ne $property.Value) {
        foreach ($kind in @($property.Value)) {
            $kindProperty = $kind.PSObject.Properties['kind']
            $name = if ($null -ne $kindProperty -and -not [string]::IsNullOrWhiteSpace($kindProperty.Value)) {
                [string]$kindProperty.Value
            } else {
                'normal'
            }
            $targetProperty = $kind.PSObject.Properties['target']
            $target = if ($null -ne $targetProperty -and -not [string]::IsNullOrWhiteSpace($targetProperty.Value)) {
                [string]$targetProperty.Value
            } else {
                '*'
            }
            [void]$kinds.Add("${name}:${target}")
        }
    }
    if ($kinds.Count -eq 0) {
        [void]$kinds.Add('normal:*')
    }
    return $kinds
}

function Get-EdgeScope {
    param(
        [string]$ParentScope,
        $Dependency,
        [System.Collections.Generic.HashSet[string]]$Kinds
    )
    if ($ParentScope -eq 'excluded') { return 'excluded' }
    $normalKinds = @($Kinds | Where-Object { $_.StartsWith('normal:', [StringComparison]::Ordinal) })
    if ($normalKinds.Count -eq 0) { return 'excluded' }
    if ($ParentScope -eq 'optional') { return 'optional' }

    $kindsProperty = $Dependency.PSObject.Properties['dep_kinds']
    $hasRequiredNormalKind = $false
    if ($null -ne $kindsProperty -and $null -ne $kindsProperty.Value) {
        foreach ($kind in @($kindsProperty.Value)) {
            $kindProperty = $kind.PSObject.Properties['kind']
            $optionalProperty = $kind.PSObject.Properties['optional']
            $kindName = if ($null -ne $kindProperty -and -not [string]::IsNullOrWhiteSpace($kindProperty.Value)) {
                [string]$kindProperty.Value
            } else {
                'normal'
            }
            $optional = $null -ne $optionalProperty -and [bool]$optionalProperty.Value
            if ($kindName -eq 'normal' -and -not $optional) {
                $hasRequiredNormalKind = $true
                break
            }
        }
    } else {
        $hasRequiredNormalKind = $true
    }
    if ($hasRequiredNormalKind) { return 'required' }
    return 'optional'
}

function Get-RelativeSourcePath([string]$ManifestPath) {
    $manifest = [System.IO.Path]::GetFullPath($ManifestPath)
    $prefix = $WorkspacePath + [System.IO.Path]::DirectorySeparatorChar
    if ($manifest.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {
        return $manifest.Substring($prefix.Length).Replace('\', '/')
    }
    return $manifest.Replace('\', '/')
}

function Get-LicenseValue($LicenseExpression) {
    $properties = New-Object 'System.Collections.Generic.List[object]'
    $expression = if ($null -eq $LicenseExpression) { '' } else { [string]$LicenseExpression }
    $expression = $expression.Trim()
    Add-Property $properties 'cargo:license_expression' $expression

    if ([string]::IsNullOrWhiteSpace($expression)) {
        throw "Package license metadata is missing; refusing to emit an unknown-license SBOM."
    }
    if ($expression -eq 'UNLICENSED') {
        return @(
            [ordered]@{ license = [ordered]@{ name = 'UNLICENSED' } }
        )
    }

    # Older Cargo manifests use MIT/Apache-2.0 for a dual license. CycloneDX
    # license expressions use SPDX syntax, so normalize that legacy spelling.
    $spdxExpression = [regex]::Replace($expression, '\s*/\s*', ' OR ')
    if ($spdxExpression -match '^[A-Za-z0-9.+()\-]+(?:\s+(?:AND|OR|WITH)\s+[A-Za-z0-9.+()\-]+)*$') {
        return @(
            [ordered]@{ expression = $spdxExpression }
        )
    }

    # Proprietary or non-SPDX text is preserved as a named license rather than
    # being misrepresented as a valid SPDX expression.
    return @(
        [ordered]@{ license = [ordered]@{ name = $expression } }
    )
}

function Get-ResolvedTimestamp([string]$RequestedTimestamp) {
    $value = $RequestedTimestamp
    $epochSource = ''
    if ([string]::IsNullOrWhiteSpace($value)) {
        $epoch = [Environment]::GetEnvironmentVariable('SOURCE_DATE_EPOCH')
        if (-not [string]::IsNullOrWhiteSpace($epoch)) {
            $value = $epoch
            $epochSource = 'SOURCE_DATE_EPOCH'
        }
    }
    if ([string]::IsNullOrWhiteSpace($value)) {
        $gitPath = Get-Command -Name git -CommandType Application -ErrorAction SilentlyContinue |
            Select-Object -First 1
        if ($null -ne $gitPath) {
            $value = Invoke-NativeCommand -FilePath $gitPath.Source `
                -Arguments 'log -1 --format=%ct' -WorkingDirectory $WorkspacePath
            $epochSource = 'git-commit'
        }
    }
    if ([string]::IsNullOrWhiteSpace($value)) {
        throw 'No deterministic timestamp available. Set SOURCE_DATE_EPOCH or pass -Timestamp.'
    }

    [long]$epoch = 0
    $parsed = [DateTimeOffset]::MinValue
    if ($value -match '^[0-9]+$' -and [long]::TryParse(
        $value,
        [Globalization.NumberStyles]::None,
        [Globalization.CultureInfo]::InvariantCulture,
        [ref]$epoch
    )) {
        $parsed = [DateTimeOffset]::FromUnixTimeSeconds($epoch)
    } elseif (-not [DateTimeOffset]::TryParse(
        $value,
        [Globalization.CultureInfo]::InvariantCulture,
        [Globalization.DateTimeStyles]::RoundtripKind,
        [ref]$parsed
    )) {
        throw "Invalid timestamp '$value'. Use Unix seconds or an ISO-8601 timestamp."
    }
    $utc = $parsed.ToUniversalTime()
    return [ordered]@{
        Iso = $utc.ToString("yyyy-MM-dd'T'HH:mm:ss'Z'", [Globalization.CultureInfo]::InvariantCulture)
        Epoch = $utc.ToUnixTimeSeconds()
        Source = if ([string]::IsNullOrWhiteSpace($epochSource)) { 'parameter' } else { $epochSource }
    }
}

function Get-DeterministicSerial($Document) {
    $canonical = ConvertTo-Json -InputObject $Document -Depth 100 -Compress
    $sha256 = [System.Security.Cryptography.SHA256]::Create()
    try {
        $hash = $sha256.ComputeHash([Text.Encoding]::UTF8.GetBytes($canonical))
    } finally {
        $sha256.Dispose()
    }
    $bytes = New-Object byte[] 16
    [Array]::Copy($hash, $bytes, 16)
    # RFC 4122 variant and version 5 bits. The namespace is the fixed
    # CablePilot SBOM domain, and the name is the canonical document JSON.
    $bytes[6] = [byte](([int]$bytes[6] -band 0x0f) -bor 0x50)
    $bytes[8] = [byte](([int]$bytes[8] -band 0x3f) -bor 0x80)
    $uuid = [System.Guid]::new([byte[]]$bytes)
    return "urn:uuid:$($uuid.ToString('D'))"
}

$manifestPath = Join-Path $WorkspacePath 'Cargo.toml'
$lockPath = Join-Path $WorkspacePath 'Cargo.lock'
if (-not [IO.File]::Exists($manifestPath)) { throw "Cargo.toml not found: $manifestPath" }
if (-not [IO.File]::Exists($lockPath)) { throw "Cargo.lock not found: $lockPath" }

if ([string]::IsNullOrWhiteSpace($MetadataPath)) {
    $cargoPath = Get-ApplicationPath 'cargo'
    $metadataCommand = 'cargo metadata --locked --format-version 1'
    $metadataJson = Invoke-NativeCommand -FilePath $cargoPath `
        -Arguments "metadata --locked --format-version 1 --manifest-path $(Quote-ProcessArgument $manifestPath)" `
        -WorkingDirectory $WorkspacePath
    $metadataSource = 'cargo-metadata'
} else {
    $resolvedMetadataPath = [IO.Path]::GetFullPath($MetadataPath)
    if (-not [IO.File]::Exists($resolvedMetadataPath)) {
        throw "Metadata file not found: $resolvedMetadataPath"
    }
    $metadataJson = [IO.File]::ReadAllText($resolvedMetadataPath, [Text.Encoding]::UTF8)
    $metadataCommand = 'cargo metadata --locked --format-version 1 (provided metadata)'
    $metadataSource = 'provided-metadata'
}

$lockChecksums = @{}
$lockPackage = $null
foreach ($line in [IO.File]::ReadAllLines($lockPath, [Text.Encoding]::UTF8)) {
    if ($line -match '^\[\[package\]\]\s*$') {
        $lockPackage = @{}
        continue
    }
    if ($null -eq $lockPackage) { continue }
    if ($line -match '^(name|version|source|checksum) = "([^"]+)"\s*$') {
        $lockPackage[$matches[1]] = $matches[2]
        if ($matches[1] -eq 'checksum') {
            $key = "$($lockPackage['source'])|$($lockPackage['name'])|$($lockPackage['version'])"
            $lockChecksums[$key] = $matches[2]
        }
        continue
    }
    if ($line -match '^\[.*\]\s*$') { $lockPackage = $null }
}

try {
    $metadata = $metadataJson | ConvertFrom-Json -ErrorAction Stop
} catch {
    throw "Cargo metadata is not valid JSON: $($_.Exception.Message)"
}
if ($null -eq $metadata.resolve -or $null -eq $metadata.resolve.nodes -or
    $null -eq $metadata.workspace_members -or $null -eq $metadata.packages) {
    throw 'Cargo metadata is missing packages, workspace_members, or resolve.nodes.'
}

$packages = @{}
foreach ($package in @($metadata.packages)) {
    if ([string]::IsNullOrWhiteSpace($package.id)) { throw 'Cargo metadata contains a package without an id.' }
    if ($packages.ContainsKey($package.id)) { throw "Duplicate package id in metadata: $($package.id)" }
    $packages[$package.id] = $package
}
$nodes = @{}
foreach ($node in @($metadata.resolve.nodes)) {
    if ([string]::IsNullOrWhiteSpace($node.id)) { throw 'Cargo metadata contains a resolve node without an id.' }
    if (-not $packages.ContainsKey($node.id)) { throw "Resolve node references an unknown package: $($node.id)" }
    $nodes[$node.id] = $node
}

$workspaceIds = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::Ordinal)
foreach ($id in @($metadata.workspace_members)) {
    if (-not $packages.ContainsKey($id)) { throw "Workspace member is absent from metadata: $id" }
    [void]$workspaceIds.Add([string]$id)
}
if ($workspaceIds.Count -eq 0) { throw 'Cargo metadata contains no workspace members.' }

$directIds = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::Ordinal)
$scopes = @{}
$queue = New-Object 'System.Collections.Generic.Queue[string]'
foreach ($id in $workspaceIds) {
    $scopes[$id] = 'required'
    $queue.Enqueue($id)
}

while ($queue.Count -gt 0) {
    $parentId = $queue.Dequeue()
    if (-not $nodes.ContainsKey($parentId)) {
        throw "Workspace dependency graph is missing resolve node: $parentId"
    }
    $node = $nodes[$parentId]
    $depsProperty = $node.PSObject.Properties['deps']
    $dependenciesProperty = $node.PSObject.Properties['dependencies']
    if ($null -ne $depsProperty -and $null -ne $depsProperty.Value) {
        $dependencies = @($depsProperty.Value)
    } elseif ($null -ne $dependenciesProperty -and $null -ne $dependenciesProperty.Value) {
        $dependencies = @($dependenciesProperty.Value | ForEach-Object {
            [pscustomobject]@{ pkg = [string]$_; dep_kinds = @() }
        })
    } else {
        $dependencies = @()
    }

    foreach ($dependency in $dependencies) {
        $dependencyId = [string]$dependency.pkg
        if (-not $packages.ContainsKey($dependencyId)) {
            throw "Dependency edge references an unknown package: $dependencyId"
        }
        if ($workspaceIds.Contains($parentId)) {
            [void]$directIds.Add($dependencyId)
        }
        $kinds = Get-DependencyKinds $dependency
        $targetScope = Get-EdgeScope -ParentScope $scopes[$parentId] -Dependency $dependency -Kinds $kinds
        $rank = @{ excluded = 0; optional = 1; required = 2 }
        if (-not $scopes.ContainsKey($dependencyId) -or
            $rank[$targetScope] -gt $rank[$scopes[$dependencyId]]) {
            $scopes[$dependencyId] = $targetScope
            $queue.Enqueue($dependencyId)
        }
    }
}

$components = New-Object 'System.Collections.Generic.List[object]'
$references = @{}
foreach ($id in @($packages.Keys)) {
    $package = $packages[$id]
    $name = [string]$package.name
    $version = [string]$package.version
    if ([string]::IsNullOrWhiteSpace($name) -or [string]::IsNullOrWhiteSpace($version)) {
        throw "Package $id is missing an exact name or version."
    }

    $sourceProperty = $package.PSObject.Properties['source']
    $source = if ($null -eq $sourceProperty -or $null -eq $sourceProperty.Value) {
        ''
    } else {
        [string]$sourceProperty.Value
    }
    $checksumProperty = $package.PSObject.Properties['checksum']
    $checksum = if ($null -eq $checksumProperty -or [string]::IsNullOrWhiteSpace($checksumProperty.Value)) {
        ''
    } else {
        [string]$checksumProperty.Value
    }

    $properties = New-Object 'System.Collections.Generic.List[object]'
    $hashes = @()
    $externalReferences = New-Object 'System.Collections.Generic.List[object]'
    $qualifiers = [ordered]@{}
    if ([string]::IsNullOrWhiteSpace($source)) {
        $relativePath = Get-RelativeSourcePath ([string]$package.manifest_path)
        $qualifiers['local_path'] = [Uri]::EscapeDataString($relativePath)
        Add-Property $properties 'cargo:source' "path:$relativePath"
        Add-Property $properties 'cargo:manifest_path' $relativePath
    } else {
        if ($source -notmatch '^registry\+https?://') {
            throw "Unsupported dependency source for ${name}@${version}: $source. Only registry sources are allowed."
        }
        $lockKey = "$source|$name|$version"
        $lockChecksum = if ($lockChecksums.ContainsKey($lockKey)) { $lockChecksums[$lockKey] } else { '' }
        if (-not [string]::IsNullOrWhiteSpace($checksum) -and
            -not [string]::IsNullOrWhiteSpace($lockChecksum) -and
            -not [string]::Equals($checksum, $lockChecksum, [StringComparison]::OrdinalIgnoreCase)) {
            throw "Registry package ${name}@${version} has conflicting Cargo metadata and lockfile checksums."
        }
        if ([string]::IsNullOrWhiteSpace($checksum)) { $checksum = $lockChecksum }
        if ($checksum -notmatch '^[0-9A-Fa-f]{64}$') {
            throw "Registry package ${name}@${version} has no valid SHA-256 checksum; refusing to generate the SBOM."
        }
        $checksum = $checksum.ToLowerInvariant()
        $repositoryUrl = $source.Substring('registry+'.Length)
        $qualifiers['repository_url'] = [Uri]::EscapeDataString($repositoryUrl)
        $qualifiers['package_checksum'] = $checksum
        $hashes = @([ordered]@{ alg = 'SHA-256'; content = $checksum })
        $externalReferences.Add([ordered]@{ type = 'distribution'; url = $source })
        Add-Property $properties 'cargo:source' $source
        Add-Property $properties 'cargo:checksum_algorithm' 'SHA-256'
    }

    $purl = "pkg:cargo/$([Uri]::EscapeDataString($name))@$([Uri]::EscapeDataString($version))"
    $qualifierParts = New-Object 'System.Collections.Generic.List[string]'
    foreach ($key in @($qualifiers.Keys | Sort-Object -CaseSensitive)) {
        $qualifierParts.Add("$key=$($qualifiers[$key])")
    }
    if ($qualifierParts.Count -gt 0) {
        $purl += '?' + ([string]::Join('&', $qualifierParts.ToArray()))
    }
    if ($references.ContainsKey($purl)) {
        throw "Duplicate CycloneDX bom-ref: $purl"
    }
    $references[$id] = $purl

    $relationship = if ($workspaceIds.Contains($id)) {
        'workspace'
    } elseif ($directIds.Contains($id)) {
        'direct'
    } else {
        'transitive'
    }
    Add-Property $properties 'cargo:relationship' $relationship
    if ($workspaceIds.Contains($id)) {
        Add-Property $properties 'cargo:workspace_package' 'true'
    } elseif (-not $scopes.ContainsKey($id)) {
        throw "Package is not reachable from the workspace resolve graph: $id"
    }

    $component = [ordered]@{
        type = if ($workspaceIds.Contains($id)) { 'application' } else { 'library' }
        'bom-ref' = $purl
        name = $name
        version = $version
        purl = $purl
        licenses = @(Get-LicenseValue $package.license)
        properties = @(Get-SortedProperties $properties)
    }
    if (-not $workspaceIds.Contains($id)) {
        $component['scope'] = $scopes[$id]
    }
    if ($hashes.Count -gt 0) { $component['hashes'] = $hashes }

    $repositoryProperty = $package.PSObject.Properties['repository']
    if ($null -ne $repositoryProperty -and -not [string]::IsNullOrWhiteSpace($repositoryProperty.Value)) {
        $repository = [string]$repositoryProperty.Value
        if ($repository -match '^https?://') {
            $externalReferences.Add([ordered]@{ type = 'vcs'; url = $repository })
        }
    }
    $homepageProperty = $package.PSObject.Properties['homepage']
    if ($null -ne $homepageProperty -and -not [string]::IsNullOrWhiteSpace($homepageProperty.Value)) {
        $homepage = [string]$homepageProperty.Value
        if ($homepage -match '^https?://') {
            $externalReferences.Add([ordered]@{ type = 'website'; url = $homepage })
        }
    }
    if ($externalReferences.Count -gt 0) {
        $component['externalReferences'] = @($externalReferences.ToArray())
    }
    $components.Add($component)
}

$dependencies = New-Object 'System.Collections.Generic.List[object]'
foreach ($id in @($nodes.Keys)) {
    $node = $nodes[$id]
    $targets = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::Ordinal)
    $depsProperty = $node.PSObject.Properties['deps']
    $dependenciesProperty = $node.PSObject.Properties['dependencies']
    if ($null -ne $depsProperty -and $null -ne $depsProperty.Value) {
        foreach ($dependency in @($depsProperty.Value)) {
            $targetId = [string]$dependency.pkg
            if (-not $references.ContainsKey($targetId)) {
                throw "Dependency graph contains an unknown bom-ref target: $targetId"
            }
            [void]$targets.Add($references[$targetId])
        }
    } elseif ($null -ne $dependenciesProperty -and $null -ne $dependenciesProperty.Value) {
        foreach ($target in @($dependenciesProperty.Value)) {
            if (-not $references.ContainsKey([string]$target)) {
                throw "Dependency graph contains an unknown bom-ref target: $target"
            }
            [void]$targets.Add($references[[string]$target])
        }
    }
    $dependencies.Add([ordered]@{
        ref = $references[$id]
        dependsOn = @($targets | Sort-Object -CaseSensitive)
    })
}

$dependencies.Add([ordered]@{
    ref = 'workspace:cablepilot'
    dependsOn = @($workspaceIds | ForEach-Object { $references[$_] } | Sort-Object -CaseSensitive)
})

$workspaceVersions = @(
    $workspaceIds | ForEach-Object { [string]$packages[$_].version } | Sort-Object -Unique
)
$rootProperties = New-Object 'System.Collections.Generic.List[object]'
Add-Property $rootProperties 'cargo:workspace_package' 'true'
Add-Property $rootProperties 'cargo:workspace_member_count' ([string]$workspaceIds.Count)
$root = [ordered]@{
    type = 'application'
    'bom-ref' = 'workspace:cablepilot'
    name = 'CablePilot workspace'
    properties = @(Get-SortedProperties $rootProperties)
}
if ($workspaceVersions.Count -eq 1) { $root['version'] = $workspaceVersions[0] }

$cargoPath = Get-ApplicationPath 'cargo'
$rustcPath = Get-ApplicationPath 'rustc'
$cargoVersionText = Invoke-NativeCommand -FilePath $cargoPath -Arguments '--version' -WorkingDirectory $WorkspacePath
$rustcVersionText = Invoke-NativeCommand -FilePath $rustcPath -Arguments '--version' -WorkingDirectory $WorkspacePath
$cargoVersionMatch = [regex]::Match($cargoVersionText, '^cargo\s+(\S+)')
$rustcVersionMatch = [regex]::Match($rustcVersionText, '^rustc\s+(\S+)')
if (-not $cargoVersionMatch.Success -or -not $rustcVersionMatch.Success) {
    throw 'Unable to determine Cargo and rustc versions.'
}

$resolvedTimestamp = Get-ResolvedTimestamp $Timestamp
$lockSha256 = [Security.Cryptography.SHA256]::Create()
try {
    $lockDigest = $lockSha256.ComputeHash([IO.File]::ReadAllBytes($lockPath))
} finally {
    $lockSha256.Dispose()
}
$lockChecksum = [BitConverter]::ToString($lockDigest).Replace('-', '').ToLowerInvariant()

$metadataProperties = New-Object 'System.Collections.Generic.List[object]'
Add-Property $metadataProperties 'cargo:metadata_source' $metadataSource
Add-Property $metadataProperties 'cargo:metadata_command' $metadataCommand
Add-Property $metadataProperties 'cargo:lockfile_sha256' $lockChecksum
Add-Property $metadataProperties 'sbom:timestamp_source' $resolvedTimestamp.Source
Add-Property $metadataProperties 'sbom:source_date_epoch' [string]$resolvedTimestamp.Epoch
Add-Property $metadataProperties 'sbom:powershell_version' $PSVersionTable.PSVersion.ToString()

$document = [ordered]@{
    '$schema' = 'http://cyclonedx.org/schema/bom-1.6.schema.json'
    bomFormat = 'CycloneDX'
    specVersion = '1.6'
    version = 1
    metadata = [ordered]@{
        timestamp = $resolvedTimestamp.Iso
        tools = [ordered]@{
            components = @(
                [ordered]@{
                    type = 'application'
                    'bom-ref' = 'tool:cablepilot:generate-sbom.ps1'
                    name = 'generate-sbom.ps1'
                    version = $script:ToolVersion
                    properties = @(
                        [ordered]@{ name = 'cargo:powershell_version'; value = $PSVersionTable.PSVersion.ToString() }
                    )
                },
                [ordered]@{
                    type = 'application'
                    'bom-ref' = "tool:cargo:$($cargoVersionMatch.Groups[1].Value)"
                    name = 'cargo'
                    version = $cargoVersionMatch.Groups[1].Value
                },
                [ordered]@{
                    type = 'application'
                    'bom-ref' = "tool:rustc:$($rustcVersionMatch.Groups[1].Value)"
                    name = 'rustc'
                    version = $rustcVersionMatch.Groups[1].Value
                }
            )
        }
        component = $root
        properties = @(Get-SortedProperties $metadataProperties)
    }
    components = @($components.ToArray() | Sort-Object -Property @{ Expression = { $_.'bom-ref' } })
    dependencies = @($dependencies.ToArray() | Sort-Object -Property @{ Expression = { $_.ref } })
}
$document['serialNumber'] = Get-DeterministicSerial $document

if ([string]::IsNullOrWhiteSpace($OutputPath)) {
    $OutputPath = Join-Path $WorkspacePath 'artifacts\sbom.cdx.json'
} elseif (-not [IO.Path]::IsPathRooted($OutputPath)) {
    $OutputPath = Join-Path $WorkspacePath $OutputPath
}
$destination = [IO.Path]::GetFullPath($OutputPath)
$directory = [IO.Path]::GetDirectoryName($destination)
if (-not [IO.Directory]::Exists($directory)) {
    [void][IO.Directory]::CreateDirectory($directory)
}
$temporaryPath = $destination + '.tmp.' + [Guid]::NewGuid().ToString('N')
try {
    $json = ConvertTo-Json -InputObject $document -Depth 100
    [IO.File]::WriteAllText($temporaryPath, $json + [Environment]::NewLine, (New-Object Text.UTF8Encoding($false)))
    if ([IO.File]::Exists($destination)) {
        [IO.File]::Replace($temporaryPath, $destination, $null)
    } else {
        [IO.File]::Move($temporaryPath, $destination)
    }
} finally {
    if ([IO.File]::Exists($temporaryPath)) { [IO.File]::Delete($temporaryPath) }
}

Write-Output "Generated CycloneDX $($document.specVersion) SBOM: $destination"
Write-Output "Packages: $($packages.Count); direct: $($directIds.Count); serial: $($document.serialNumber)"
