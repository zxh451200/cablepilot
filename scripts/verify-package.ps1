[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$PackagePath
)

$ErrorActionPreference = 'Stop'
$resolvedPackage = (Resolve-Path -LiteralPath $PackagePath).Path
$extension = [System.IO.Path]::GetExtension($resolvedPackage)
if ($extension -ne '.zip') { throw 'Only ZIP packages are supported.' }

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
        $entry = $archive.Entries | Where-Object { $_.FullName -eq $name } | Select-Object -First 1
        if (-not $entry) { throw "Package is missing $name." }
        if ($entry.Length -le 0) {
            throw "Package entry is empty: $name."
        }
    }
    $unsafeEntry = $archive.Entries | Where-Object {
        [System.IO.Path]::IsPathRooted($_.FullName) -or $_.FullName.Contains('..')
    } | Select-Object -First 1
    if ($unsafeEntry) { throw "Package contains an unsafe path: $($unsafeEntry.FullName)" }

    [System.IO.Compression.ZipFile]::ExtractToDirectory($resolvedPackage, $temporaryDirectory)
    $manifest = Get-Content -LiteralPath (Join-Path $temporaryDirectory 'version.json') -Raw | ConvertFrom-Json
    if ($manifest.schema_version -ne 1) { throw 'Unsupported manifest schema.' }
    if ($manifest.signed -ne $false) { throw 'This verifier expects an explicitly unsigned internal package.' }
    if ($manifest.distribution -ne 'portable-zip') { throw 'Unsupported distribution format.' }
    if ($manifest.third_party_notices -ne 'licenses/') { throw 'Third-party notices are missing from the manifest.' }
    if ([System.IO.Path]::GetFileName($resolvedPackage) -ne $manifest.artifact) {
        throw 'Package filename does not match version.json.'
    }
    if (-not (Test-Path -LiteralPath (Join-Path $temporaryDirectory $manifest.executable) -PathType Leaf)) {
        throw 'Manifest executable is missing.'
    }
    $executableHash = (Get-FileHash -LiteralPath (Join-Path $temporaryDirectory $manifest.executable) -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($executableHash -ne $manifest.sha256) { throw 'Executable SHA-256 does not match version.json.' }

    $checksumLines = Get-Content -LiteralPath (Join-Path $temporaryDirectory 'SHA256SUMS.txt')
    $verified = 0
    $verifiedNames = @{}
    $packageFiles = @($archive.Entries | Where-Object { $_.FullName -ne 'SHA256SUMS.txt' -and -not $_.FullName.EndsWith('/') })
    foreach ($line in $checksumLines) {
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        $parts = $line -split '\s+', 2
        if ($parts.Count -ne 2) { throw "Invalid checksum line: $line" }
        $expectedHash = $parts[0].ToLowerInvariant()
        $name = $parts[1].Trim().Replace('\', '/')
        if ([System.IO.Path]::IsPathRooted($name) -or $name.Split('/') -contains '..') { throw "Unsafe checksum path: $name" }
        if ($verifiedNames.ContainsKey($name)) { throw "Duplicate checksum target: $name" }
        $verifiedNames[$name] = $true
        $filePath = Join-Path $temporaryDirectory $name
        if (-not (Test-Path -LiteralPath $filePath -PathType Leaf)) { throw "Checksum target is missing: $name" }
        $actualHash = (Get-FileHash -LiteralPath $filePath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actualHash -ne $expectedHash) { throw "SHA-256 mismatch: $name" }
        $verified++
    }
    if ($verified -ne $packageFiles.Count) { throw "Expected $($packageFiles.Count) checksummed package files, verified $verified." }
    foreach ($entry in $packageFiles) {
        if (-not $verifiedNames.ContainsKey($entry.FullName.Replace('\', '/'))) { throw "Package file has no checksum: $($entry.FullName)" }
    }
    Write-Host "VERIFIED artifact=$($manifest.artifact) version=$($manifest.version) channel=$($manifest.channel) files=$verified signed=false"
} finally {
    if ($archive) { $archive.Dispose() }
    if (Test-Path -LiteralPath $temporaryDirectory) { Remove-Item -LiteralPath $temporaryDirectory -Recurse -Force }
}
