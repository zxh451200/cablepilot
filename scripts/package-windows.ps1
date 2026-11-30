[CmdletBinding()]
param(
    [ValidateSet('Debug', 'Release')]
    [string]$Configuration = 'Release',
    [ValidateSet('stable', 'beta')]
    [string]$Channel = 'beta',
    [ValidateSet('installer', 'portable')]
    [string]$Distribution = 'portable',
    [switch]$Sign,
    [string]$OutputDirectory = '',
    [string]$CertificatePath = '',
    [SecureString]$CertificatePassword,
    [string]$ExpectedPublisher = '',
    [string]$ExpectedCertificateSha256 = '',
    [string]$TimestampUrl = '',
    [string]$SigntoolPath = '',
    [string]$IsccPath = ''
)

$ErrorActionPreference = 'Stop'
$scriptPath = $MyInvocation.MyCommand.Path
if ([string]::IsNullOrWhiteSpace($scriptPath)) {
    $scriptPath = Join-Path (Get-Location) 'scripts\package-windows.ps1'
}
$scriptRoot = Split-Path -Parent $scriptPath
$workspace = Split-Path -Parent $scriptRoot

function Get-ConfiguredValue([string]$Value, [string]$EnvironmentName) {
    if (-not [string]::IsNullOrWhiteSpace($Value)) { return $Value }
    return [Environment]::GetEnvironmentVariable($EnvironmentName)
}

function Get-ApplicationPath([string]$Name) {
    $command = Get-Command -Name $Name -CommandType Application -ErrorAction Stop
    return $command.Source
}

function Get-PlainSecureString([SecureString]$Value) {
    $pointer = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($Value)
    try { return [Runtime.InteropServices.Marshal]::PtrToStringBSTR($pointer) }
    finally { [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($pointer) }
}

function ConvertTo-ProcessArgument([string]$Value) {
    # Windows CommandLineToArgvW escaping. Secret values are never logged.
    $escaped = [regex]::Replace($Value, '(\\*)"', '$1$1\"')
    $escaped = [regex]::Replace($escaped, '(\\+)$', '$1$1')
    return '"' + $escaped + '"'
}

function Invoke-SignFile {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Certificate,
        [SecureString]$Password,
        [string]$Timestamp,
        [string]$Tool
    )
    $arguments = @(
        'sign', '/fd', 'SHA256', '/f', (ConvertTo-ProcessArgument $Certificate)
    )
    if ($null -ne $Password -and $Password.Length -gt 0) {
        $plainPassword = Get-PlainSecureString $Password
        try { $arguments += @('/p', (ConvertTo-ProcessArgument $plainPassword)) }
        finally { $plainPassword = $null }
    }
    if (-not [string]::IsNullOrWhiteSpace($Timestamp)) {
        $arguments += @('/tr', (ConvertTo-ProcessArgument $Timestamp), '/td', 'SHA256')
    }
    $arguments += (ConvertTo-ProcessArgument $Path)
    try {
        $process = Start-Process -FilePath $Tool -ArgumentList $arguments -Wait -NoNewWindow -PassThru
        $process.WaitForExit()
    } catch {
        # Do not surface a process command line: it can contain the password.
        throw 'Unable to start signtool. Check the certificate, secure password, tool path and timestamp configuration.'
    }
    if ($process.ExitCode -ne 0) {
        throw "signtool failed with exit code $($process.ExitCode). No signing secret was logged."
    }
}

function Get-AuthenticodeExpectation {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [string]$Publisher,
        [string]$CertificateSha256
    )
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    if ($signature.Status -ne [System.Management.Automation.SignatureStatus]::Valid) {
        throw "Authenticode verification failed for $([System.IO.Path]::GetFileName($Path)): $($signature.Status)."
    }
    $certificate = $signature.SignerCertificate
    if ($null -eq $certificate) { throw 'Authenticode signer certificate is missing.' }
    $actualPublisher = [string]$certificate.Subject
    $actualFingerprint = [string]$certificate.GetCertHashString(
        [System.Security.Cryptography.HashAlgorithmName]::SHA256
    )
    if (-not [string]::IsNullOrWhiteSpace($Publisher) -and
        -not $actualPublisher.Trim().Equals($Publisher.Trim(), [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Authenticode publisher does not match the configured expected publisher.'
    }
    if (-not [string]::IsNullOrWhiteSpace($CertificateSha256) -and
        -not $actualFingerprint.Equals($CertificateSha256, [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Authenticode certificate SHA-256 does not match the configured expected fingerprint.'
    }
    return [ordered]@{
        publisher = $actualPublisher
        certificate_sha256 = $actualFingerprint.ToLowerInvariant()
    }
}

function Assert-AuthenticodeExpectation {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)]$Expectation
    )
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    if ($signature.Status -ne [System.Management.Automation.SignatureStatus]::Valid -or
        $null -eq $signature.SignerCertificate) {
        throw "Authenticode verification failed for $([System.IO.Path]::GetFileName($Path)): $($signature.Status)."
    }
    $publisher = [string]$signature.SignerCertificate.Subject
    $fingerprint = [string]$signature.SignerCertificate.GetCertHashString(
        [System.Security.Cryptography.HashAlgorithmName]::SHA256
    )
    if (-not $publisher.Trim().Equals([string]$Expectation.publisher, [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Authenticode publisher does not match the manifest.'
    }
    if (-not $fingerprint.Equals([string]$Expectation.certificate_sha256, [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Authenticode certificate SHA-256 does not match the manifest.'
    }
}

function Write-Utf8Json([string]$Path, $Value) {
    $utf8WithoutBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText(
        $Path,
        ($Value | ConvertTo-Json -Depth 6) + [Environment]::NewLine,
        $utf8WithoutBom
    )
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

function Add-ManifestSignature($Manifest, [string]$Certificate, [SecureString]$Password, $Expectation) {
    $certificate = $null
    $rsa = $null
    try {
        try {
            if ($null -eq $Password -or $Password.Length -eq 0) {
                $certificate = [System.Security.Cryptography.X509Certificates.X509Certificate2]::new($Certificate)
            } else {
                $plainPassword = Get-PlainSecureString $Password
                try { $certificate = [System.Security.Cryptography.X509Certificates.X509Certificate2]::new($Certificate, $plainPassword) }
                finally { $plainPassword = $null }
            }
        } catch { throw 'Unable to load the signing certificate for detached manifest signing. No certificate secret was logged.' }
        $fingerprint = $certificate.GetCertHashString([System.Security.Cryptography.HashAlgorithmName]::SHA256)
        if (-not $fingerprint.Equals([string]$Expectation.certificate_sha256, [StringComparison]::OrdinalIgnoreCase) -or
            -not ([string]$certificate.Subject).Trim().Equals([string]$Expectation.publisher, [StringComparison]::OrdinalIgnoreCase)) {
            throw 'Detached manifest signing certificate does not match the Authenticode signer.'
        }
        $rsa = [System.Security.Cryptography.X509Certificates.RSACertificateExtensions]::GetRSAPrivateKey($certificate)
        if ($null -eq $rsa) { throw 'Detached manifest signing requires the RSA private key for the Authenticode certificate.' }
        $publicParameters = $rsa.ExportParameters($false)
        if ($publicParameters.Modulus.Length -lt 256) { throw 'Release signing requires an RSA certificate of at least 2048 bits.' }
        $signature = $rsa.SignData(
            (Get-ManifestCanonicalPayload $Manifest),
            [System.Security.Cryptography.HashAlgorithmName]::SHA256,
            [System.Security.Cryptography.RSASignaturePadding]::Pkcs1
        )
        return [ordered]@{
            version = 1
            algorithm = 'rsa-sha256'
            signature = [Convert]::ToBase64String($signature)
        }
    } finally {
        if ($null -ne $rsa) { $rsa.Dispose() }
        if ($null -ne $certificate) { $certificate.Dispose() }
    }
}

if ($Distribution -eq 'installer' -and -not $Sign) {
    throw 'Installer distribution requires -Sign and a real code-signing certificate. Unsigned installers are never published.'
}

$CertificatePath = Get-ConfiguredValue $CertificatePath 'CABLEPILOT_SIGNING_CERTIFICATE_PATH'
$ExpectedPublisher = Get-ConfiguredValue $ExpectedPublisher 'CABLEPILOT_EXPECTED_PUBLISHER'
$ExpectedCertificateSha256 = Get-ConfiguredValue $ExpectedCertificateSha256 'CABLEPILOT_EXPECTED_CERTIFICATE_SHA256'
$TimestampUrl = Get-ConfiguredValue $TimestampUrl 'CABLEPILOT_SIGNING_TIMESTAMP_URL'
$SigntoolPath = Get-ConfiguredValue $SigntoolPath 'CABLEPILOT_SIGNTOOL_PATH'
$IsccPath = Get-ConfiguredValue $IsccPath 'CABLEPILOT_ISCC_PATH'

if ($Sign) {
    if ([string]::IsNullOrWhiteSpace($CertificatePath)) {
        throw '-Sign requires -CertificatePath or CABLEPILOT_SIGNING_CERTIFICATE_PATH.'
    }
    if (-not (Test-Path -LiteralPath $CertificatePath -PathType Leaf)) {
        throw 'The configured signing certificate file does not exist.'
    }
    if ($null -eq $CertificatePassword) {
        $environmentPassword = [Environment]::GetEnvironmentVariable('CABLEPILOT_SIGNING_CERTIFICATE_PASSWORD')
        if (-not [string]::IsNullOrEmpty($environmentPassword)) {
            $CertificatePassword = ConvertTo-SecureString -String $environmentPassword -AsPlainText -Force
            $environmentPassword = $null
        }
    }
    if ([string]::IsNullOrWhiteSpace($SigntoolPath)) { $SigntoolPath = 'signtool' }
    $SigntoolPath = Get-ApplicationPath $SigntoolPath
}

if ([string]::IsNullOrWhiteSpace($OutputDirectory)) {
    $OutputDirectory = Join-Path $workspace 'dist'
}
$OutputDirectory = [System.IO.Path]::GetFullPath($OutputDirectory)
$artifactName = if ($Distribution -eq 'installer') {
    "CablePilot-$Channel-windows-x64-installer.exe"
} else {
    "CablePilot-$Channel-windows-x64-portable.zip"
}
$artifactPath = Join-Path $OutputDirectory $artifactName
$updateManifestPath = "$artifactPath.update.json"
$stagingPath = Join-Path $OutputDirectory ".cablepilot-package-$([Guid]::NewGuid().ToString('N'))"
$installerBuildPath = Join-Path $OutputDirectory ".cablepilot-installer-$([Guid]::NewGuid().ToString('N'))"

$previousBuildJobs = $env:CARGO_BUILD_JOBS
$previousMinStack = $env:RUST_MIN_STACK
$previousIncremental = $env:CARGO_INCREMENTAL
$previousDebug = $env:CARGO_PROFILE_DEV_DEBUG
$previousTargetDir = $env:CARGO_TARGET_DIR
$env:CARGO_BUILD_JOBS = '1'
$env:RUST_MIN_STACK = '16777216'
$env:CARGO_INCREMENTAL = '0'
$env:CARGO_PROFILE_DEV_DEBUG = '0'
if ([string]::IsNullOrWhiteSpace($env:CARGO_TARGET_DIR)) {
    $env:CARGO_TARGET_DIR = Join-Path $workspace 'target'
}
elseif (-not [System.IO.Path]::IsPathRooted($env:CARGO_TARGET_DIR)) {
    $env:CARGO_TARGET_DIR = [System.IO.Path]::GetFullPath(
        (Join-Path (Get-Location) $env:CARGO_TARGET_DIR)
    )
}
$targetDirectory = [System.IO.Path]::GetFullPath($env:CARGO_TARGET_DIR)
try {
    $packages = @('-p', 'cablepilot-desktop')
    if ($Distribution -eq 'installer') { $packages += @('-p', 'cablepilot-updater') }
    $buildArguments = @(
        'build', '--manifest-path', (Join-Path $workspace 'Cargo.toml'), '--locked'
    ) + $packages
    if ($Configuration -eq 'Release') { $buildArguments += '--release' }
    & cargo @buildArguments
    if ($LASTEXITCODE -ne 0) { throw "$Configuration build failed." }
} finally {
    $env:CARGO_BUILD_JOBS = $previousBuildJobs
    $env:RUST_MIN_STACK = $previousMinStack
    $env:CARGO_INCREMENTAL = $previousIncremental
    $env:CARGO_PROFILE_DEV_DEBUG = $previousDebug
    $env:CARGO_TARGET_DIR = $previousTargetDir
}

$metadata = & cargo metadata --manifest-path (Join-Path $workspace 'Cargo.toml') --no-deps --format-version 1 | ConvertFrom-Json
if ($LASTEXITCODE -ne 0) { throw 'Cargo metadata failed.' }
$package = $metadata.packages | Where-Object { $_.name -eq 'cablepilot-desktop' } | Select-Object -First 1
if (-not $package) { throw 'Desktop package metadata was not found.' }
$profileDirectory = if ($Configuration -eq 'Release') { 'release' } else { 'debug' }
$executable = Join-Path $targetDirectory "$profileDirectory\cablepilot-desktop.exe"
if (-not (Test-Path -LiteralPath $executable -PathType Leaf)) { throw "Executable was not found: $executable" }

New-Item -ItemType Directory -Path $OutputDirectory -Force | Out-Null
New-Item -ItemType Directory -Path $stagingPath -Force | Out-Null
$signatureExpectation = $null
try {
    Copy-Item -LiteralPath $executable -Destination (Join-Path $stagingPath 'CablePilot.exe')
    Copy-Item -LiteralPath (Join-Path $workspace 'README.md') -Destination (Join-Path $stagingPath 'README.md')
    $licenseDirectory = Join-Path $stagingPath 'licenses'
    New-Item -ItemType Directory -Path $licenseDirectory -Force | Out-Null
    foreach ($license in @('NotoSansSC-LICENSE.txt', 'printpdf-LICENSE.txt', 'qrcode-LICENSE-MIT.txt', 'Apache-2.0.txt', 'gpui-kit-NOTICE.txt', 'Lucide-LICENSE.txt')) {
        Copy-Item -LiteralPath (Join-Path $workspace "crates\desktop\assets\$license") -Destination (Join-Path $licenseDirectory $license)
    }
    if ($Distribution -eq 'installer') {
        $updaterExecutable = Join-Path $targetDirectory "$profileDirectory\cablepilot-updater.exe"
        if (-not (Test-Path -LiteralPath $updaterExecutable -PathType Leaf)) {
            throw "Updater executable was not found: $updaterExecutable"
        }
        Copy-Item -LiteralPath $updaterExecutable -Destination (Join-Path $stagingPath 'cablepilot-updater.exe')
    }

    $stagedExecutable = Join-Path $stagingPath 'CablePilot.exe'
    if ($Sign) {
        # The package is signed before version.json/update.json are generated.
        Invoke-SignFile -Path $stagedExecutable -Certificate $CertificatePath -Password $CertificatePassword -Timestamp $TimestampUrl -Tool $SigntoolPath
        $signatureExpectation = Get-AuthenticodeExpectation -Path $stagedExecutable -Publisher $ExpectedPublisher -CertificateSha256 $ExpectedCertificateSha256
        if ($Distribution -eq 'installer') {
            $stagedUpdater = Join-Path $stagingPath 'cablepilot-updater.exe'
            Invoke-SignFile -Path $stagedUpdater -Certificate $CertificatePath -Password $CertificatePassword -Timestamp $TimestampUrl -Tool $SigntoolPath
            Assert-AuthenticodeExpectation -Path $stagedUpdater -Expectation $signatureExpectation
        }
    }

    $executableHash = (Get-FileHash -LiteralPath $stagedExecutable -Algorithm SHA256).Hash.ToLowerInvariant()
    $manifest = [ordered]@{
        schema_version = 1
        product = 'CablePilot'
        display_name = '缆擎 CablePilot'
        version = $package.version
        channel = $Channel
        target = 'x86_64-pc-windows-msvc'
        configuration = $Configuration.ToLowerInvariant()
        artifact = $artifactName
        executable = 'CablePilot.exe'
        sha256 = $executableHash
        built_at_utc = [DateTime]::UtcNow.ToString('o')
        signed = [bool]$Sign
        distribution = if ($Distribution -eq 'installer') { 'installer-exe' } else { 'portable-zip' }
        third_party_notices = 'licenses/'
        notes = if ($Sign) { 'Authenticode-signed Windows release.' } else { 'Internal test build. Not code-signed and not a Windows installer.' }
    }
    if ($Sign) { $manifest['signature'] = $signatureExpectation }
    Write-Utf8Json (Join-Path $stagingPath 'version.json') $manifest

    $checksumTargets = @('CablePilot.exe', 'README.md', 'version.json')
    if ($Distribution -eq 'installer') { $checksumTargets += 'cablepilot-updater.exe' }
    $checksumTargets += @(Get-ChildItem -LiteralPath $licenseDirectory -File | ForEach-Object { "licenses/$($_.Name)" })
    $checksums = $checksumTargets | ForEach-Object {
        $hash = (Get-FileHash -LiteralPath (Join-Path $stagingPath $_) -Algorithm SHA256).Hash.ToLowerInvariant()
        "$hash  $_"
    }
    $utf8WithoutBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllLines((Join-Path $stagingPath 'SHA256SUMS.txt'), $checksums, $utf8WithoutBom)

    if ($Distribution -eq 'installer') {
        if ([string]::IsNullOrWhiteSpace($IsccPath)) { $IsccPath = 'ISCC.exe' }
        $iscc = Get-ApplicationPath $IsccPath
        New-Item -ItemType Directory -Path $installerBuildPath -Force | Out-Null
        $installerScript = Join-Path $workspace 'installer\CablePilot.iss'
        $installerBaseName = [System.IO.Path]::GetFileNameWithoutExtension($artifactName)
        & $iscc $installerScript "/DAppVersion=$($package.version)" "/DAppChannel=$Channel" "/DSourceDir=$stagingPath" "/DOutputDir=$installerBuildPath" "/DOutputBaseFilename=$installerBaseName"
        if ($LASTEXITCODE -ne 0) { throw "Inno Setup compilation failed with exit code $LASTEXITCODE." }
        $builtInstaller = Join-Path $installerBuildPath $artifactName
        if (-not (Test-Path -LiteralPath $builtInstaller -PathType Leaf)) { throw 'Inno Setup did not produce the installer.' }
        Invoke-SignFile -Path $builtInstaller -Certificate $CertificatePath -Password $CertificatePassword -Timestamp $TimestampUrl -Tool $SigntoolPath
        Assert-AuthenticodeExpectation -Path $builtInstaller -Expectation $signatureExpectation
        Move-Item -LiteralPath $builtInstaller -Destination $artifactPath -Force
        Assert-AuthenticodeExpectation -Path $artifactPath -Expectation $signatureExpectation
    } else {
        $temporaryArtifact = "$artifactPath.tmp-$([Guid]::NewGuid().ToString('N')).zip"
        try {
            Add-Type -AssemblyName System.IO.Compression
            Add-Type -AssemblyName System.IO.Compression.FileSystem
            $archive = [System.IO.Compression.ZipFile]::Open($temporaryArtifact, [System.IO.Compression.ZipArchiveMode]::Create)
            try {
                $packageFiles = Get-ChildItem -LiteralPath $stagingPath -Recurse -File | Sort-Object FullName
                foreach ($file in $packageFiles) {
                    $entryName = $file.FullName.Substring($stagingPath.Length).TrimStart('\', '/').Replace('\', '/')
                    [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                        $archive, $file.FullName, $entryName, [System.IO.Compression.CompressionLevel]::Optimal
                    ) | Out-Null
                }
            } finally { $archive.Dispose() }
            Move-Item -LiteralPath $temporaryArtifact -Destination $artifactPath -Force
        } finally {
            if (Test-Path -LiteralPath $temporaryArtifact) { Remove-Item -LiteralPath $temporaryArtifact -Force }
        }
        if ($Sign) { Assert-AuthenticodeExpectation -Path $stagedExecutable -Expectation $signatureExpectation }
    }

    if ($Sign) {
        $artifactInfo = Get-Item -LiteralPath $artifactPath
        $executableInfo = Get-Item -LiteralPath $stagedExecutable
        $updateManifest = [ordered]@{
            schema_version = 1
            product = 'CablePilot'
            version = $package.version
            channel = $Channel
            target = 'x86_64-pc-windows-msvc'
            distribution = if ($Distribution -eq 'installer') { 'installer' } else { 'portable-zip' }
            artifact = $artifactName
            size_bytes = $artifactInfo.Length
            sha256 = (Get-FileHash -LiteralPath $artifactPath -Algorithm SHA256).Hash.ToLowerInvariant()
            executable = if ($Distribution -eq 'portable') {
                [ordered]@{
                    path = 'CablePilot.exe'
                    size_bytes = $executableInfo.Length
                    sha256 = $executableHash
                }
            } else { $null }
            signature = $signatureExpectation
        }
        $updateManifest['manifest_signature'] = Add-ManifestSignature $updateManifest $CertificatePath $CertificatePassword $signatureExpectation
        Write-Utf8Json $updateManifestPath $updateManifest
    } elseif (Test-Path -LiteralPath $updateManifestPath) {
        Remove-Item -LiteralPath $updateManifestPath -Force
    }
} finally {
    if (Test-Path -LiteralPath $stagingPath) { Remove-Item -LiteralPath $stagingPath -Recurse -Force }
    if (Test-Path -LiteralPath $installerBuildPath) { Remove-Item -LiteralPath $installerBuildPath -Recurse -Force }
    $CertificatePassword = $null
}

$verifyArguments = @{
    PackagePath = $artifactPath
    Distribution = $Distribution
    ExpectedChannel = $Channel
    CurrentVersion = [string]$package.version
}
if ($Sign) {
    $verifyArguments['UpdateManifestPath'] = $updateManifestPath
    $verifyArguments['ExpectedPublisher'] = $signatureExpectation.publisher
    $verifyArguments['ExpectedCertificateSha256'] = $signatureExpectation.certificate_sha256
}
& powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'verify-package.ps1') @verifyArguments
if ($LASTEXITCODE -ne 0) { throw 'Package verification failed.' }
Write-Host "PACKAGE=$artifactPath"
if ($Sign) { Write-Host "UPDATE_MANIFEST=$updateManifestPath" }
else { Write-Host 'SIGNED=false (internal portable test only)' }
