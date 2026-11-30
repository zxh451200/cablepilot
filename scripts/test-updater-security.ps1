[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$workspace = Split-Path -Parent $PSScriptRoot
$verifyScript = Join-Path $PSScriptRoot 'verify-package.ps1'
$powerShell = (Get-Command -Name powershell -CommandType Application -ErrorAction Stop).Source
$temporaryRoot = Join-Path ([System.IO.Path]::GetTempPath()) "cablepilot-updater-selftest-$([Guid]::NewGuid().ToString('N'))"
New-Item -ItemType Directory -Path $temporaryRoot | Out-Null
$utf8 = New-Object System.Text.UTF8Encoding($false)
$passed = 0

function Get-Hash([string]$Path) {
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Write-Json([string]$Path, $Value) {
    [System.IO.File]::WriteAllText($Path, ($Value | ConvertTo-Json -Depth 6), $utf8)
}

function New-PortableFixture {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [string]$ManifestSha256 = '',
        [switch]$Traversal
    )
    $content = Join-Path $temporaryRoot ([Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path (Join-Path $content 'licenses') | Out-Null
    [System.IO.File]::WriteAllText((Join-Path $content 'CablePilot.exe'), 'unsigned internal test executable', $utf8)
    [System.IO.File]::WriteAllText((Join-Path $content 'README.md'), 'CablePilot test package', $utf8)
    foreach ($license in @('NotoSansSC-LICENSE.txt', 'printpdf-LICENSE.txt', 'qrcode-LICENSE-MIT.txt', 'Apache-2.0.txt', 'gpui-kit-NOTICE.txt', 'Lucide-LICENSE.txt')) {
        [System.IO.File]::WriteAllText((Join-Path $content "licenses\$license"), 'test license', $utf8)
    }
    $hash = Get-Hash (Join-Path $content 'CablePilot.exe')
    if ([string]::IsNullOrWhiteSpace($ManifestSha256)) { $ManifestSha256 = $hash }
    $version = [ordered]@{
        schema_version = 1
        product = 'CablePilot'
        version = '2.4.1'
        channel = 'beta'
        target = 'x86_64-pc-windows-msvc'
        artifact = [System.IO.Path]::GetFileName($Path)
        executable = 'CablePilot.exe'
        sha256 = $ManifestSha256
        signed = $false
        distribution = 'portable-zip'
        third_party_notices = 'licenses/'
    }
    Write-Json (Join-Path $content 'version.json') $version
    $files = @(Get-ChildItem -LiteralPath $content -Recurse -File | Sort-Object FullName)
    $lines = foreach ($file in $files) {
        $name = $file.FullName.Substring($content.Length).TrimStart('\').Replace('\', '/')
        "$(Get-Hash $file.FullName)  $name"
    }
    [System.IO.File]::WriteAllLines((Join-Path $content 'SHA256SUMS.txt'), $lines, $utf8)

    Add-Type -AssemblyName System.IO.Compression
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $archive = [System.IO.Compression.ZipFile]::Open($Path, [System.IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($file in @(Get-ChildItem -LiteralPath $content -Recurse -File | Sort-Object FullName)) {
            $name = $file.FullName.Substring($content.Length).TrimStart('\').Replace('\', '/')
            [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                $archive, $file.FullName, $name, [System.IO.Compression.CompressionLevel]::Optimal
            ) | Out-Null
        }
        if ($Traversal) {
            $entry = $archive.CreateEntry('../escape.exe')
            $writer = New-Object System.IO.StreamWriter($entry.Open(), $utf8)
            try { $writer.Write('must not be extracted') } finally { $writer.Dispose() }
        }
    } finally { $archive.Dispose() }
    Remove-Item -LiteralPath $content -Recurse -Force
}

function New-InstallerFixture {
    param([Parameter(Mandatory = $true)][string]$Path)
    [System.IO.File]::WriteAllText($Path, 'unsigned fake installer', $utf8)
    $item = Get-Item -LiteralPath $Path
    $manifest = [ordered]@{
        schema_version = 1
        product = 'CablePilot'
        version = '2.4.1'
        channel = 'beta'
        target = 'x86_64-pc-windows-msvc'
        distribution = 'installer'
        artifact = [System.IO.Path]::GetFileName($Path)
        size_bytes = $item.Length
        sha256 = Get-Hash $Path
        executable = $null
        signature = [ordered]@{
            publisher = 'CN=CablePilot Test'
            certificate_sha256 = ('00' * 32)
        }
        manifest_signature = [ordered]@{
            version = 1
            algorithm = 'rsa-sha256'
            signature = [Convert]::ToBase64String([byte[]]::new(128))
        }
    }
    Write-Json "$Path.update.json" $manifest
}

function Invoke-Verifier {
    param(
        [Parameter(Mandatory = $true)][string]$Package,
        [hashtable]$Arguments = @{}
    )
    $parameters = @('-PackagePath', $Package)
    foreach ($key in $Arguments.Keys) { $parameters += @("-$key", [string]$Arguments[$key]) }
    $previousPreference = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $output = & $powerShell -NoProfile -ExecutionPolicy Bypass -File $verifyScript @parameters 2>&1 | Out-String
        return [pscustomobject]@{ ExitCode = $LASTEXITCODE; Output = $output }
    }
    finally {
        $ErrorActionPreference = $previousPreference
    }
}

function Assert-Rejected {
    param(
        [Parameter(Mandatory = $true)]$Result,
        [Parameter(Mandatory = $true)][string]$Pattern,
        [Parameter(Mandatory = $true)][string]$Name
    )
    if ($Result.ExitCode -eq 0) { throw "$Name was unexpectedly accepted. $($Result.Output)" }
    if ($Result.Output -notmatch $Pattern) {
        throw "$Name failed for the wrong reason. Expected /$Pattern/, got: $($Result.Output)"
    }
    $script:passed++
    Write-Host "PASS $Name"
}

$canonicalFunctions = @{}
foreach ($name in @('package-windows.ps1', 'verify-package.ps1')) {
    $tokens = $null
    $errors = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot $name), [ref]$tokens, [ref]$errors)
    if ($errors.Count -gt 0) { throw "PowerShell parse failed for $name" }
    $definition = $ast.FindAll({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Get-ManifestCanonicalPayload' }, $true)
    if ($definition.Count -ne 1) { throw "$name must define exactly one canonical manifest payload function" }
    Invoke-Expression $definition[0].Extent.Text
    $canonicalFunctions[$name] = 'Get-ManifestCanonicalPayload'
}

try {
    $vector = [pscustomobject]@{
        schema_version = 1
        product = 'CablePilot'
        version = '2.4.1'
        channel = 'stable'
        target = 'x86_64-pc-windows-msvc'
        distribution = 'installer'
        artifact = 'CablePilot-test.exe'
        size_bytes = 3
        sha256 = ''
        executable = $null
        signature = [pscustomobject]@{
            publisher = 'CN=CablePilot Test, O=Example'
            certificate_sha256 = '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'
        }
    }
    $newBytes = [Text.Encoding]::UTF8.GetBytes('new')
    $newHash = [System.Security.Cryptography.SHA256]::Create()
    try { $vector.sha256 = ([BitConverter]::ToString($newHash.ComputeHash($newBytes))).Replace('-', '').ToLowerInvariant() }
    finally { $newHash.Dispose() }
    foreach ($name in $canonicalFunctions.Keys) {
        $payloadStream = New-Object IO.MemoryStream (,$(Get-ManifestCanonicalPayload $vector))
        try { $digest = Get-FileHash -InputStream $payloadStream -Algorithm SHA256 }
        finally { $payloadStream.Dispose() }
        if ($digest.Hash.ToLowerInvariant() -ne 'b1334fa7184eaecfe9016001f2397b45bc72480d989bd83519114e675e39f359') {
            throw "$name canonical manifest payload differs from the Rust vector"
        }
        $passed++
        Write-Host "PASS canonical manifest vector ($name)"
    }

    $baseline = Join-Path $temporaryRoot 'baseline.zip'
    New-PortableFixture -Path $baseline
    $accepted = Invoke-Verifier -Package $baseline
    if ($accepted.ExitCode -ne 0) { throw "Unsigned internal portable control failed: $($accepted.Output)" }
    $passed++
    Write-Host 'PASS unsigned portable internal-test control'

    $badHash = Join-Path $temporaryRoot 'bad-hash.zip'
    New-PortableFixture -Path $badHash -ManifestSha256 ('00' * 32)
    Assert-Rejected (Invoke-Verifier -Package $badHash) 'SHA-256' 'hash mismatch rejection'

    Assert-Rejected (Invoke-Verifier -Package $baseline -Arguments @{ ExpectedChannel = 'stable' }) 'channel mismatch' 'wrong channel rejection'
    Assert-Rejected (Invoke-Verifier -Package $baseline -Arguments @{ CurrentVersion = '9.0.0' }) 'Downgrade rejected' 'downgrade rejection'

    $traversal = Join-Path $temporaryRoot 'traversal.zip'
    New-PortableFixture -Path $traversal -Traversal
    Assert-Rejected (Invoke-Verifier -Package $traversal) 'unsafe path' 'path traversal rejection'

    $unsignedInstaller = Join-Path $temporaryRoot 'unsigned-installer.exe'
    New-InstallerFixture -Path $unsignedInstaller
    Assert-Rejected (Invoke-Verifier -Package $unsignedInstaller) 'Authenticode' 'unsigned installer rejection'

    $missingSignature = Join-Path $temporaryRoot 'missing-signature.exe'
    New-InstallerFixture -Path $missingSignature
    $missingManifest = Get-Content -LiteralPath "$missingSignature.update.json" -Raw | ConvertFrom-Json
    $missingManifest.PSObject.Properties.Remove('manifest_signature')
    Write-Json "$missingSignature.update.json" $missingManifest
    Assert-Rejected (Invoke-Verifier -Package $missingSignature) 'missing manifest_signature' 'missing detached signature rejection'

    Write-Host "SELFTEST PASSED tests=$passed (no cargo build or real certificate required)"
} finally {
    if (Test-Path -LiteralPath $temporaryRoot) { Remove-Item -LiteralPath $temporaryRoot -Recurse -Force }
}
