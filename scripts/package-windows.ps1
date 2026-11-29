[CmdletBinding()]
param(
    [ValidateSet('Debug', 'Release')]
    [string]$Configuration = 'Release',
    [ValidateSet('stable', 'beta')]
    [string]$Channel = 'beta',
    [string]$OutputDirectory = ''
)

$ErrorActionPreference = 'Stop'
$scriptPath = $MyInvocation.MyCommand.Path
if ([string]::IsNullOrWhiteSpace($scriptPath)) {
    $scriptPath = Join-Path (Get-Location) 'scripts\package-windows.ps1'
}
$scriptRoot = Split-Path -Parent $scriptPath
$workspace = Split-Path -Parent $scriptRoot
if ([string]::IsNullOrWhiteSpace($OutputDirectory)) {
    $OutputDirectory = Join-Path $workspace 'dist'
}
$artifactName = "CablePilot-$Channel-windows-x64-portable.zip"
$artifactPath = Join-Path $OutputDirectory $artifactName
$stagingPath = Join-Path $OutputDirectory ".cablepilot-package-$([Guid]::NewGuid().ToString('N'))"

$previousBuildJobs = $env:CARGO_BUILD_JOBS
$previousMinStack = $env:RUST_MIN_STACK
$previousIncremental = $env:CARGO_INCREMENTAL
$previousDebug = $env:CARGO_PROFILE_DEV_DEBUG
$env:CARGO_BUILD_JOBS = '1'
$env:RUST_MIN_STACK = '67108864'
$env:CARGO_INCREMENTAL = '0'
$env:CARGO_PROFILE_DEV_DEBUG = '0'
try {
    if ($Configuration -eq 'Release') {
        & cargo build --manifest-path (Join-Path $workspace 'Cargo.toml') -p cablepilot-desktop --locked --release
        if ($LASTEXITCODE -ne 0) { throw 'Release build failed.' }
    } else {
        & cargo build --manifest-path (Join-Path $workspace 'Cargo.toml') -p cablepilot-desktop --locked
        if ($LASTEXITCODE -ne 0) { throw 'Debug build failed.' }
    }
} finally {
    $env:CARGO_BUILD_JOBS = $previousBuildJobs
    $env:RUST_MIN_STACK = $previousMinStack
    $env:CARGO_INCREMENTAL = $previousIncremental
    $env:CARGO_PROFILE_DEV_DEBUG = $previousDebug
}

$metadata = & cargo metadata --manifest-path (Join-Path $workspace 'Cargo.toml') --no-deps --format-version 1 | ConvertFrom-Json
if ($LASTEXITCODE -ne 0) { throw 'Cargo metadata failed.' }
$package = $metadata.packages | Where-Object { $_.name -eq 'cablepilot-desktop' } | Select-Object -First 1
if (-not $package) { throw 'Desktop package metadata was not found.' }
$profileDirectory = if ($Configuration -eq 'Release') { 'release' } else { 'debug' }
$executable = Join-Path $workspace "target\$profileDirectory\cablepilot-desktop.exe"
if (-not (Test-Path -LiteralPath $executable -PathType Leaf)) { throw "Executable was not found: $executable" }

New-Item -ItemType Directory -Path $stagingPath -Force | Out-Null
try {
    Copy-Item -LiteralPath $executable -Destination (Join-Path $stagingPath 'CablePilot.exe')
    Copy-Item -LiteralPath (Join-Path $workspace 'README.md') -Destination (Join-Path $stagingPath 'README.md')
    $licenseDirectory = Join-Path $stagingPath 'licenses'
    New-Item -ItemType Directory -Path $licenseDirectory -Force | Out-Null
    foreach ($license in @('NotoSansSC-LICENSE.txt', 'printpdf-LICENSE.txt', 'qrcode-LICENSE-MIT.txt', 'Apache-2.0.txt', 'gpui-kit-NOTICE.txt', 'Lucide-LICENSE.txt')) {
        Copy-Item -LiteralPath (Join-Path $workspace "crates\desktop\assets\$license") -Destination (Join-Path $licenseDirectory $license)
    }
    $executableHash = (Get-FileHash -LiteralPath (Join-Path $stagingPath 'CablePilot.exe') -Algorithm SHA256).Hash.ToLowerInvariant()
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
        signed = $false
        distribution = 'portable-zip'
        third_party_notices = 'licenses/'
        notes = 'Internal test build. Not code-signed and not a Windows installer.'
    }
    $utf8WithoutBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText(
        (Join-Path $stagingPath 'version.json'),
        ($manifest | ConvertTo-Json -Depth 4) + [Environment]::NewLine,
        $utf8WithoutBom
    )
    $checksumTargets = @('CablePilot.exe', 'README.md', 'version.json') + @(
        Get-ChildItem -LiteralPath $licenseDirectory -File | ForEach-Object { "licenses/$($_.Name)" }
    )
    $checksums = $checksumTargets | ForEach-Object {
        $hash = (Get-FileHash -LiteralPath (Join-Path $stagingPath $_) -Algorithm SHA256).Hash.ToLowerInvariant()
        "$hash  $_"
    }
    [System.IO.File]::WriteAllLines(
        (Join-Path $stagingPath 'SHA256SUMS.txt'),
        $checksums,
        $utf8WithoutBom
    )

    New-Item -ItemType Directory -Path $OutputDirectory -Force | Out-Null
    $temporaryArtifact = "$artifactPath.tmp-$([Guid]::NewGuid().ToString('N')).zip"
    try {
        Add-Type -AssemblyName System.IO.Compression
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $archive = [System.IO.Compression.ZipFile]::Open(
            $temporaryArtifact,
            [System.IO.Compression.ZipArchiveMode]::Create
        )
        try {
            $packageFiles = Get-ChildItem -LiteralPath $stagingPath -Recurse -File | Sort-Object FullName
            foreach ($file in $packageFiles) {
                $entryName = $file.FullName.Substring($stagingPath.Length).TrimStart('\', '/').Replace('\', '/')
                [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                    $archive,
                    $file.FullName,
                    $entryName,
                    [System.IO.Compression.CompressionLevel]::Optimal
                ) | Out-Null
            }
        } finally {
            $archive.Dispose()
        }
        Move-Item -LiteralPath $temporaryArtifact -Destination $artifactPath -Force
    } finally {
        if (Test-Path -LiteralPath $temporaryArtifact) { Remove-Item -LiteralPath $temporaryArtifact -Force }
    }
} finally {
    if (Test-Path -LiteralPath $stagingPath) { Remove-Item -LiteralPath $stagingPath -Recurse -Force }
}

& powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'verify-package.ps1') -PackagePath $artifactPath
if ($LASTEXITCODE -ne 0) { throw 'Package verification failed.' }
Write-Host "PACKAGE=$artifactPath"
