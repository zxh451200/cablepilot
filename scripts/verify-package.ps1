[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$PackagePath,
    [ValidateSet('installer', 'portable')]
    [string]$Distribution = '',
    [string]$UpdateManifestPath = '',
    [ValidateSet('stable', 'beta')]
    [string]$ExpectedChannel = '',
    [string]$CurrentVersion = '',
    [string]$ExpectedPublisher = '',
    [string]$ExpectedCertificateSha256 = ''
)

$ErrorActionPreference = 'Stop'
$resolvedPackage = (Resolve-Path -LiteralPath $PackagePath).Path
$extension = [System.IO.Path]::GetExtension($resolvedPackage).ToLowerInvariant()
if ([string]::IsNullOrWhiteSpace($Distribution)) {
    if ($extension -eq '.zip') { $Distribution = 'portable' }
    elseif ($extension -eq '.exe') { $Distribution = 'installer' }
    else { throw 'Package must be a ZIP portable package or an EXE installer.' }
}
if (($Distribution -eq 'portable' -and $extension -ne '.zip') -or
    ($Distribution -eq 'installer' -and $extension -ne '.exe')) {
    throw 'Package extension does not match the selected distribution.'
}

function Test-SafeRelativePath([string]$Value) {
    if ([string]::IsNullOrWhiteSpace($Value) -or $Value.Contains('\') -or
        $Value.Contains(':') -or $Value.StartsWith('/') -or
        [System.IO.Path]::IsPathRooted($Value)) { return $false }
    foreach ($part in $Value.Split('/')) {
        if ([string]::IsNullOrEmpty($part) -or $part -eq '.' -or $part -eq '..' -or
            $part.EndsWith('.') -or $part.EndsWith(' ') -or
            $part -match '[<>"|?*\x00-\x1F]') { return $false }
        $stem = ($part.Split('.') | Select-Object -First 1).ToUpperInvariant()
        if ($stem -in @('CON', 'PRN', 'AUX', 'NUL', 'COM1', 'COM2', 'COM3', 'COM4', 'COM5', 'COM6', 'COM7', 'COM8', 'COM9', 'LPT1', 'LPT2', 'LPT3', 'LPT4', 'LPT5', 'LPT6', 'LPT7', 'LPT8', 'LPT9')) {
            return $false
        }
    }
    return $true
}

function Get-SemVersion([string]$Value) {
    $match = [regex]::Match(
        $Value,
        '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$'
    )
    if (-not $match.Success) { throw "Invalid semantic version: $Value" }
    $prerelease = $match.Groups[4].Value
    if (-not [string]::IsNullOrEmpty($prerelease)) {
        foreach ($identifier in $prerelease.Split('.')) {
            if ($identifier -match '^[0-9]+$' -and $identifier.Length -gt 1 -and $identifier.StartsWith('0')) {
                throw "Numeric prerelease identifiers must not contain leading zeroes: $Value"
            }
        }
    }
    return [pscustomobject]@{
        Major = [bigint]::Parse($match.Groups[1].Value)
        Minor = [bigint]::Parse($match.Groups[2].Value)
        Patch = [bigint]::Parse($match.Groups[3].Value)
        Prerelease = if ([string]::IsNullOrEmpty($prerelease)) { $null } else { $prerelease.Split('.') }
    }
}

function Compare-SemVersion([string]$Left, [string]$Right) {
    $a = Get-SemVersion $Left
    $b = Get-SemVersion $Right
    foreach ($part in @('Major', 'Minor', 'Patch')) {
        if ($a.$part -lt $b.$part) { return -1 }
        if ($a.$part -gt $b.$part) { return 1 }
    }
    if ($null -eq $a.Prerelease -and $null -eq $b.Prerelease) { return 0 }
    if ($null -eq $a.Prerelease) { return 1 }
    if ($null -eq $b.Prerelease) { return -1 }
    $count = [Math]::Min($a.Prerelease.Count, $b.Prerelease.Count)
    for ($index = 0; $index -lt $count; $index++) {
        $left = $a.Prerelease[$index]
        $right = $b.Prerelease[$index]
        $leftNumeric = $left -match '^[0-9]+$'
        $rightNumeric = $right -match '^[0-9]+$'
        if ($leftNumeric -and $rightNumeric) {
            $leftNumber = [bigint]::Parse($left)
            $rightNumber = [bigint]::Parse($right)
            if ($leftNumber -lt $rightNumber) { return -1 }
            if ($leftNumber -gt $rightNumber) { return 1 }
        } elseif ($leftNumeric) { return -1 }
        elseif ($rightNumeric) { return 1 }
        else {
            $comparison = [StringComparer]::Ordinal.Compare($left, $right)
            if ($comparison -ne 0) { return $comparison }
        }
    }
    if ($a.Prerelease.Count -lt $b.Prerelease.Count) { return -1 }
    if ($a.Prerelease.Count -gt $b.Prerelease.Count) { return 1 }
    return 0
}

function Assert-Sha256([string]$Value, [string]$Name) {
    if ($Value -notmatch '^[0-9A-Fa-f]{64}$') { throw "$Name must be a 64-character SHA-256 hex digest." }
}

function Get-ManifestCanonicalPayload($Manifest) {
    function Add-Field($Payload, [byte]$Kind, $Value) {
        $bytes = if ($null -eq $Value) { [byte[]]@() } else { [Text.Encoding]::UTF8.GetBytes([string]$Value) }
        $length = [BitConverter]::GetBytes([uint32]$bytes.Length)
        [Array]::Reverse($length)
        $Payload.Add($Kind)
        foreach ($byte in $length) { $Payload.Add([byte]$byte) }
        foreach ($byte in $bytes) { $Payload.Add([byte]$byte) }
    }
    $payload = New-Object System.Collections.Generic.List[byte]
    $domain = [Text.Encoding]::UTF8.GetBytes("CablePilot/update-manifest/v1`0")
    foreach ($byte in $domain) { $payload.Add([byte]$byte) }
    $count = [BitConverter]::GetBytes([uint32]14)
    [Array]::Reverse($count)
    foreach ($byte in $count) { $payload.Add([byte]$byte) }
    Add-Field $payload 2 $Manifest.schema_version
    Add-Field $payload 1 $Manifest.product
    Add-Field $payload 1 $Manifest.version
    Add-Field $payload 1 $Manifest.channel
    Add-Field $payload 1 $Manifest.target
    Add-Field $payload 1 $Manifest.distribution
    Add-Field $payload 1 $Manifest.artifact
    Add-Field $payload 2 $Manifest.size_bytes
    Add-Field $payload 1 $Manifest.sha256
    if ($null -eq $Manifest.executable) {
        Add-Field $payload 0 $null
        Add-Field $payload 0 $null
        Add-Field $payload 0 $null
    } else {
        Add-Field $payload 1 $Manifest.executable.path
        Add-Field $payload 2 $Manifest.executable.size_bytes
        Add-Field $payload 1 $Manifest.executable.sha256
    }
    Add-Field $payload 1 $Manifest.signature.publisher
    Add-Field $payload 1 $Manifest.signature.certificate_sha256
    return ,($payload.ToArray())
}

function Assert-ManifestSignature($Manifest, $Signer) {
    if ([int]$Manifest.manifest_signature.version -ne 1 -or
        $Manifest.manifest_signature.algorithm -ne 'rsa-sha256' -or
        [string]$Manifest.manifest_signature.signature -notmatch '^[A-Za-z0-9+/]+={0,2}$' -or
        ([string]$Manifest.manifest_signature.signature).Length % 4 -ne 0) {
        throw 'Detached manifest signature envelope is invalid.'
    }
    $signature = $null
    try { $signature = [Convert]::FromBase64String([string]$Manifest.manifest_signature.signature) }
    catch { throw 'Detached manifest signature is not standard padded base64.' }
    $rsa = [System.Security.Cryptography.RSA]::Create()
    try {
        $rsa.ImportParameters($Signer.public_parameters)
        $payload = Get-ManifestCanonicalPayload $Manifest
        if (-not $rsa.VerifyData($payload, $signature, [System.Security.Cryptography.HashAlgorithmName]::SHA256,
            [System.Security.Cryptography.RSASignaturePadding]::Pkcs1)) {
            throw 'Detached manifest signature verification failed.'
        }
    } finally { $rsa.Dispose() }
}

function Assert-Authenticode {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)]$Expectation,
        [string]$Publisher = '',
        [string]$CertificateSha256 = ''
    )
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    if ($signature.Status -ne [System.Management.Automation.SignatureStatus]::Valid) {
        throw "Authenticode signature is not valid: $($signature.Status)."
    }
    $certificate = $signature.SignerCertificate
    if ($null -eq $certificate) { throw 'Authenticode signer certificate is missing.' }
    $actualPublisher = [string]$certificate.Subject
    $actualFingerprint = [string]$certificate.GetCertHashString(
        [System.Security.Cryptography.HashAlgorithmName]::SHA256
    )
    if (-not $actualPublisher.Trim().Equals([string]$Expectation.publisher, [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Authenticode publisher does not match the update manifest.'
    }
    if (-not $actualFingerprint.Equals([string]$Expectation.certificate_sha256, [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Authenticode certificate SHA-256 does not match the update manifest.'
    }
    if ([string]::IsNullOrWhiteSpace($Publisher) -or [string]::IsNullOrWhiteSpace($CertificateSha256)) {
        throw 'Signed package verification requires caller-pinned publisher and certificate SHA-256 values.'
    }
    if (-not [string]::IsNullOrWhiteSpace($Publisher) -and
        -not $actualPublisher.Trim().Equals($Publisher.Trim(), [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Authenticode publisher does not match the caller-pinned publisher.'
    }
    if (-not [string]::IsNullOrWhiteSpace($CertificateSha256) -and
        -not $actualFingerprint.Equals($CertificateSha256, [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Authenticode certificate SHA-256 does not match the caller-pinned fingerprint.'
    }
    $rsa = [System.Security.Cryptography.X509Certificates.RSACertificateExtensions]::GetRSAPublicKey($certificate)
    if ($null -eq $rsa) { throw 'The Authenticode signer certificate must contain an RSA public key.' }
    try { $publicParameters = $rsa.ExportParameters($false) }
    finally { $rsa.Dispose() }
    if ($publicParameters.Modulus.Length -lt 256) { throw 'The Authenticode RSA signing key must be at least 2048 bits.' }
    return [pscustomobject]@{ public_parameters = $publicParameters }
}

function Assert-UpdateManifest([string]$Path) {
    $manifest = Get-Content -LiteralPath $Path -Raw | ConvertFrom-Json
    $allowed = @(
        'schema_version', 'product', 'version', 'channel', 'target', 'distribution',
        'artifact', 'size_bytes', 'sha256', 'executable', 'signature', 'manifest_signature'
    )
    $properties = @($manifest.PSObject.Properties.Name)
    foreach ($required in $allowed) {
        if ($properties -notcontains $required) { throw "Update manifest is missing $required." }
    }
    $unexpected = $properties | Where-Object { $_ -notin $allowed }
    if ($unexpected) { throw "Update manifest contains unsupported field: $($unexpected -join ', ')" }
    if ($manifest.schema_version -ne 1) { throw 'Unsupported update manifest schema.' }
    if ($manifest.product -ne 'CablePilot') { throw 'Unexpected update product.' }
    if ($manifest.target -ne 'x86_64-pc-windows-msvc') { throw "Unsupported update target: $($manifest.target)" }
    if ($manifest.channel -notin @('stable', 'beta')) { throw "Invalid update channel: $($manifest.channel)" }
    if ($manifest.distribution -notin @('installer', 'portable-zip')) { throw "Invalid update distribution: $($manifest.distribution)" }
    $null = Get-SemVersion ([string]$manifest.version)
    if (-not (Test-SafeRelativePath ([string]$manifest.artifact)) -or
        ([string]$manifest.artifact).Contains('/')) { throw 'Update artifact must be a safe file name.' }
    if ([long]$manifest.size_bytes -le 0 -or [long]$manifest.size_bytes -gt 2147483648) {
        throw 'Update artifact size is outside the supported range.'
    }
    Assert-Sha256 ([string]$manifest.sha256) 'artifact sha256'
    if ([string]::IsNullOrWhiteSpace([string]$manifest.signature.publisher) -or
        [string]$manifest.signature.publisher -match '[\x00-\x1F]') {
        throw 'Authenticode publisher is missing or invalid.'
    }
    Assert-Sha256 ([string]$manifest.signature.certificate_sha256) 'signature.certificate_sha256'
    if ($null -eq $manifest.manifest_signature -or
        [int]$manifest.manifest_signature.version -ne 1 -or
        $manifest.manifest_signature.algorithm -ne 'rsa-sha256' -or
        [string]$manifest.manifest_signature.signature -notmatch '^[A-Za-z0-9+/]+={0,2}$' -or
        ([string]$manifest.manifest_signature.signature).Length % 4 -ne 0) {
        throw 'Detached manifest signature envelope is missing or invalid.'
    }
    if ($manifest.distribution -eq 'installer') {
        if ([string]$manifest.artifact -notlike '*.exe') { throw 'Installer artifact must be an .exe file.' }
        if ($null -ne $manifest.executable) { throw 'Installer manifest must not contain an inner executable.' }
    } else {
        if ([string]$manifest.artifact -notlike '*.zip') { throw 'Portable artifact must be a .zip file.' }
        if ($null -eq $manifest.executable) { throw 'Portable manifest is missing its executable.' }
        if ([string]$manifest.executable.path -ne 'CablePilot.exe') { throw 'Portable executable path must be CablePilot.exe.' }
        if (-not (Test-SafeRelativePath ([string]$manifest.executable.path))) { throw 'Unsafe portable executable path.' }
        if ([long]$manifest.executable.size_bytes -le 0 -or [long]$manifest.executable.size_bytes -gt 536870912) {
            throw 'Portable executable size is outside the supported range.'
        }
        Assert-Sha256 ([string]$manifest.executable.sha256) 'executable.sha256'
    }
    if (-not [string]::IsNullOrWhiteSpace($ExpectedChannel) -and $manifest.channel -ne $ExpectedChannel) {
        throw "Update channel mismatch: expected=$ExpectedChannel actual=$($manifest.channel)."
    }
    if (-not [string]::IsNullOrWhiteSpace($CurrentVersion)) {
        $comparison = Compare-SemVersion ([string]$manifest.version) $CurrentVersion
        if ($comparison -lt 0) { throw "Downgrade rejected: current=$CurrentVersion offered=$($manifest.version)." }
    }
    return $manifest
}

function Assert-ArtifactIntegrity([string]$Path, $Manifest) {
    $item = Get-Item -LiteralPath $Path
    if ($item.Length -ne [long]$Manifest.size_bytes) {
        throw "Artifact size mismatch: expected=$($Manifest.size_bytes) actual=$($item.Length)."
    }
    $actualHash = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualHash -ne ([string]$Manifest.sha256).ToLowerInvariant()) {
        throw 'Artifact SHA-256 does not match the update manifest.'
    }
}

$updateManifest = $null
if (-not [string]::IsNullOrWhiteSpace($UpdateManifestPath)) {
    $updateManifest = Assert-UpdateManifest $UpdateManifestPath
}

if ($Distribution -eq 'installer') {
    if ($null -eq $updateManifest) {
        $defaultManifest = "$resolvedPackage.update.json"
        if (-not (Test-Path -LiteralPath $defaultManifest -PathType Leaf)) {
            throw 'Installer verification requires its update.json signer/hash manifest.'
        }
        $updateManifest = Assert-UpdateManifest $defaultManifest
    }
    if ($updateManifest.distribution -ne 'installer') { throw 'Update manifest is not for an installer.' }
    if ([System.IO.Path]::GetFileName($resolvedPackage) -ne $updateManifest.artifact) {
        throw 'Installer filename does not match update.json.'
    }
    Assert-ArtifactIntegrity $resolvedPackage $updateManifest
    $signer = Assert-Authenticode -Path $resolvedPackage -Expectation $updateManifest.signature -Publisher $ExpectedPublisher -CertificateSha256 $ExpectedCertificateSha256
    Assert-ManifestSignature $updateManifest $signer
    Write-Host "VERIFIED artifact=$($updateManifest.artifact) version=$($updateManifest.version) channel=$($updateManifest.channel) signed=true distribution=installer"
    exit 0
}

Add-Type -AssemblyName System.IO.Compression.FileSystem
$archive = [System.IO.Compression.ZipFile]::OpenRead($resolvedPackage)
$temporaryDirectory = Join-Path ([System.IO.Path]::GetTempPath()) "cablepilot-verify-$([Guid]::NewGuid().ToString('N'))"
try {
    $requiredEntries = @(
        'CablePilot.exe', 'README.md', 'version.json', 'SHA256SUMS.txt',
        'licenses/NotoSansSC-LICENSE.txt', 'licenses/printpdf-LICENSE.txt',
        'licenses/qrcode-LICENSE-MIT.txt', 'licenses/Apache-2.0.txt',
        'licenses/gpui-kit-NOTICE.txt', 'licenses/Lucide-LICENSE.txt'
    )
    foreach ($name in $requiredEntries) {
        $entries = @($archive.Entries | Where-Object { $_.FullName -eq $name })
        if ($entries.Count -ne 1) { throw "Package must contain exactly one $name entry." }
        if ($entries[0].Length -le 0) { throw "Package entry is empty: $name." }
    }
    $seen = @{}
    $totalUncompressed = [int64]0
    foreach ($entry in $archive.Entries) {
        $name = $entry.FullName.TrimEnd('/')
        if (-not (Test-SafeRelativePath $name)) { throw "Package contains an unsafe path: $($entry.FullName)" }
        $entryLimit = if ($name -eq 'CablePilot.exe') { 536870912 } else { 67108864 }
        if ($entry.Length -gt $entryLimit) { throw "Package entry exceeds the extraction size limit: $name" }
        $totalUncompressed += [int64]$entry.Length
        if ($totalUncompressed -gt 1073741824) { throw 'Package uncompressed size exceeds the 1 GiB extraction limit.' }
        $key = $name.ToLowerInvariant()
        if ($seen.ContainsKey($key)) { throw "Package contains a duplicate path: $($entry.FullName)" }
        $seen[$key] = $true
    }

    [System.IO.Compression.ZipFile]::ExtractToDirectory($resolvedPackage, $temporaryDirectory)
    $versionManifest = Get-Content -LiteralPath (Join-Path $temporaryDirectory 'version.json') -Raw | ConvertFrom-Json
    if ($versionManifest.schema_version -ne 1) { throw 'Unsupported package manifest schema.' }
    if ($versionManifest.distribution -ne 'portable-zip') { throw 'Unsupported portable distribution format.' }
    if ($versionManifest.third_party_notices -ne 'licenses/') { throw 'Third-party notices are missing from the manifest.' }
    if ($versionManifest.signed -isnot [bool]) { throw 'Package manifest must explicitly declare signed true or false.' }
    if ([System.IO.Path]::GetFileName($resolvedPackage) -ne $versionManifest.artifact) {
        throw 'Package filename does not match version.json.'
    }
    if ($versionManifest.executable -ne 'CablePilot.exe' -or
        -not (Test-SafeRelativePath ([string]$versionManifest.executable))) {
        throw 'Manifest executable path is unsafe or unsupported.'
    }
    $null = Get-SemVersion ([string]$versionManifest.version)
    if ($versionManifest.channel -notin @('stable', 'beta')) { throw 'Invalid portable package channel.' }
    if (-not [string]::IsNullOrWhiteSpace($ExpectedChannel) -and $versionManifest.channel -ne $ExpectedChannel) {
        throw "Package channel mismatch: expected=$ExpectedChannel actual=$($versionManifest.channel)."
    }
    if (-not [string]::IsNullOrWhiteSpace($CurrentVersion) -and
        (Compare-SemVersion ([string]$versionManifest.version) $CurrentVersion) -lt 0) {
        throw "Downgrade rejected: current=$CurrentVersion offered=$($versionManifest.version)."
    }
    $executablePath = Join-Path $temporaryDirectory 'CablePilot.exe'
    $executableHash = (Get-FileHash -LiteralPath $executablePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($executableHash -ne ([string]$versionManifest.sha256).ToLowerInvariant()) {
        throw 'Executable SHA-256 does not match version.json.'
    }

    if ($versionManifest.signed) {
        if ($null -eq $updateManifest) {
            $defaultManifest = "$resolvedPackage.update.json"
            if (-not (Test-Path -LiteralPath $defaultManifest -PathType Leaf)) {
                throw 'Signed portable package requires its update.json signer/hash manifest.'
            }
            $updateManifest = Assert-UpdateManifest $defaultManifest
        }
        if ($updateManifest.distribution -ne 'portable-zip') { throw 'Update manifest is not for a portable ZIP.' }
        if ($updateManifest.artifact -ne $versionManifest.artifact -or
            $updateManifest.version -ne $versionManifest.version -or
            $updateManifest.channel -ne $versionManifest.channel) {
            throw 'Portable version.json and update.json release identity do not match.'
        }
        Assert-ArtifactIntegrity $resolvedPackage $updateManifest
        $executableInfo = Get-Item -LiteralPath $executablePath
        if ($executableInfo.Length -ne [long]$updateManifest.executable.size_bytes) {
            throw 'Portable executable size does not match update.json.'
        }
        if ($updateManifest.executable.sha256 -ne $executableHash) {
            throw 'Portable executable SHA-256 does not match update.json.'
        }
        $signer = Assert-Authenticode -Path $executablePath -Expectation $updateManifest.signature -Publisher $ExpectedPublisher -CertificateSha256 $ExpectedCertificateSha256
        Assert-ManifestSignature $updateManifest $signer
    } elseif ($null -ne $updateManifest) {
        throw 'An unsigned internal portable package cannot have a signed update manifest.'
    }

    $checksumLines = Get-Content -LiteralPath (Join-Path $temporaryDirectory 'SHA256SUMS.txt')
    $verified = 0
    $verifiedNames = @{}
    $packageFiles = @($archive.Entries | Where-Object { $_.FullName -ne 'SHA256SUMS.txt' -and -not $_.FullName.EndsWith('/') })
    foreach ($line in $checksumLines) {
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        $parts = $line -split '\s+', 2
        if ($parts.Count -ne 2) { throw "Invalid checksum line: $line" }
        $expectedHash = $parts[0].ToLowerInvariant()
        if ($expectedHash -notmatch '^[0-9a-f]{64}$') { throw 'Invalid checksum digest.' }
        $name = $parts[1].Trim().Replace('\', '/')
        if (-not (Test-SafeRelativePath $name)) { throw "Unsafe checksum path: $name" }
        $key = $name.ToLowerInvariant()
        if ($verifiedNames.ContainsKey($key)) { throw "Duplicate checksum target: $name" }
        $verifiedNames[$key] = $true
        $filePath = Join-Path $temporaryDirectory $name
        if (-not (Test-Path -LiteralPath $filePath -PathType Leaf)) { throw "Checksum target is missing: $name" }
        $actualHash = (Get-FileHash -LiteralPath $filePath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actualHash -ne $expectedHash) { throw "SHA-256 mismatch: $name" }
        $verified++
    }
    if ($verified -ne $packageFiles.Count) { throw "Expected $($packageFiles.Count) checksummed package files, verified $verified." }
    foreach ($entry in $packageFiles) {
        if (-not $verifiedNames.ContainsKey($entry.FullName.Replace('\', '/').ToLowerInvariant())) {
            throw "Package file has no checksum: $($entry.FullName)"
        }
    }
    Write-Host "VERIFIED artifact=$($versionManifest.artifact) version=$($versionManifest.version) channel=$($versionManifest.channel) files=$verified signed=$($versionManifest.signed.ToString().ToLowerInvariant())"
} finally {
    if ($archive) { $archive.Dispose() }
    if (Test-Path -LiteralPath $temporaryDirectory) { Remove-Item -LiteralPath $temporaryDirectory -Recurse -Force }
}
