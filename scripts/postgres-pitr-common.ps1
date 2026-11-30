[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'

function Get-PitrFullPath([string]$Path, [string]$ParameterName = 'Path') {
    if ([string]::IsNullOrWhiteSpace($Path) -or $Path.Contains([char]0) -or $Path.Contains("`r") -or $Path.Contains("`n")) {
        throw "$ParameterName must be a non-empty single-line path."
    }
    try {
        return [System.IO.Path]::GetFullPath($Path)
    }
    catch {
        throw "$ParameterName is not a valid filesystem path: $($_.Exception.Message)"
    }
}

function Resolve-PitrQuotedPath([string]$QuotedPath, [string]$ParameterName = 'Path') {
    if ($QuotedPath.Length -lt 3 -or -not $QuotedPath.StartsWith('"') -or -not $QuotedPath.EndsWith('"')) {
        throw "$ParameterName must be enclosed in literal double quotes, including paths without spaces."
    }
    $inner = $QuotedPath.Substring(1, $QuotedPath.Length - 2)
    if ($inner.Contains('"') -or [string]::IsNullOrWhiteSpace($inner)) {
        throw "$ParameterName must contain exactly one pair of surrounding double quotes and no embedded quotes."
    }
    return Get-PitrFullPath $inner $ParameterName
}

function Protect-PitrUserPath([string]$Path, [ValidateSet('windows', 'unix')][string]$Platform) {
    if ($Platform -eq 'windows' -and ($Path.Contains('%') -or $Path.Contains('!'))) {
        throw 'Windows user paths must not contain percent or exclamation marks because cmd.exe expands them.'
    }
    return Protect-PitrShellPath $Path $Platform
}

function Protect-PitrShellPath([string]$Path, [ValidateSet('windows', 'unix')][string]$Platform) {
    if ($Path.Contains([char]0) -or $Path.Contains("`r") -or $Path.Contains("`n") -or $Path.Contains('"')) {
        throw 'Shell paths must not contain quotes, NUL, CR or LF.'
    }
    if ($Platform -eq 'windows') {
        # %p/%f are PostgreSQL placeholders, not user-path expansion. User paths are
        # validated before placeholders are appended by New-Pitr*Command.
        $withoutPlaceholders = $Path.Replace('%p', '').Replace('%f', '')
        if ($withoutPlaceholders.Contains('%') -or $withoutPlaceholders.Contains('!')) {
            throw 'Windows shell paths must not contain percent or exclamation marks because cmd.exe expands them.'
        }
        return '"' + $Path + '"'
    }
    $escaped = $Path.Replace('\', '\\').Replace('"', '\"').Replace('$', '\$').Replace('`', '\`')
    return '"' + $escaped + '"'
}

function ConvertTo-PitrConfigString([string]$Value) {
    return "'" + $Value.Replace("'", "''") + "'"
}

function New-PitrArchiveCommand([string]$QuotedArchiveDirectory, [ValidateSet('windows', 'unix')][string]$Platform) {
    $archive = Resolve-PitrQuotedPath $QuotedArchiveDirectory 'ArchiveDirectory'
    $quotedArchive = Protect-PitrUserPath $archive $Platform
    if ($Platform -eq 'windows') {
        $archiveFile = $archive.TrimEnd('\') + '\%f'
        return 'if not exist "%f" copy /Y "%p" ' + (Protect-PitrShellPath $archiveFile $Platform)
    }
    $archiveFile = $archive.TrimEnd('/') + '/%f'
    return 'test ! -f "%f" && cp "%p" ' + (Protect-PitrShellPath $archiveFile $Platform)
}

function New-PitrRestoreCommand([string]$WalArchiveDirectory, [ValidateSet('windows', 'unix')][string]$Platform) {
    $archive = Get-PitrFullPath $WalArchiveDirectory 'WalArchiveDirectory'
    $quotedArchive = Protect-PitrUserPath $archive $Platform
    if ($Platform -eq 'windows') {
        $archiveFile = $archive.TrimEnd('\') + '\%f'
        return 'copy /Y ' + (Protect-PitrShellPath $archiveFile $Platform) + ' "%p"'
    }
    $archiveFile = $archive.TrimEnd('/') + '/%f'
    return 'cp ' + (Protect-PitrShellPath $archiveFile $Platform) + ' "%p"'
}

function Get-PitrSha256([string]$Path) {
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Get-PitrJsonText([object]$Value) {
    return (ConvertTo-Json -InputObject $Value -Depth 12 -Compress)
}

function Write-PitrJsonFile([string]$Path, [object]$Value) {
    if (Test-Path -LiteralPath $Path) { throw "Refusing to overwrite existing JSON file: $Path" }
    $utf8WithoutBom = New-Object System.Text.UTF8Encoding($false)
    $jsonBytes = $utf8WithoutBom.GetBytes((Get-PitrJsonText $Value) + [Environment]::NewLine)
    [System.IO.File]::WriteAllBytes($Path, $jsonBytes)
    return [System.BitConverter]::ToString(
        [System.Security.Cryptography.SHA256]::Create().ComputeHash($jsonBytes)
    ).Replace('-', '').ToLowerInvariant()
}

function Assert-PitrRegularFile([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { throw "Required file is missing: $Path" }
    $item = Get-Item -LiteralPath $Path -Force
    if ($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
        throw "Refusing a link/reparse-point file: $Path"
    }
    return $item
}

function Get-PitrRelativePath([string]$Path) {
    $normalized = $Path.Replace('\', '/')
    if ([System.IO.Path]::IsPathRooted($normalized) -or $normalized.StartsWith('/') -or $normalized -match '(^|/)\.\.(/|$)') {
        throw "Unsafe relative path: $Path"
    }
    $parts = @($normalized.Split('/', [System.StringSplitOptions]::RemoveEmptyEntries))
    if ($parts.Count -eq 0) { throw 'Empty relative path.' }
    foreach ($part in $parts) {
        if ($part -eq '.' -or $part -eq '..' -or $part.Contains([char]0) -or $part.Contains(':')) { throw "Unsafe relative path: $Path" }
    }
    return ($parts -join '/')
}

function Test-PitrPathInside([string]$Child, [string]$Parent) {
    $childFull = [System.IO.Path]::GetFullPath($Child).TrimEnd([char[]]@([System.IO.Path]::DirectorySeparatorChar, [System.IO.Path]::AltDirectorySeparatorChar))
    $parentFull = [System.IO.Path]::GetFullPath($Parent).TrimEnd([char[]]@([System.IO.Path]::DirectorySeparatorChar, [System.IO.Path]::AltDirectorySeparatorChar))
    $comparison = [System.StringComparison]::OrdinalIgnoreCase
    if ($childFull.Equals($parentFull, $comparison)) { return $true }
    return $childFull.StartsWith($parentFull + [System.IO.Path]::DirectorySeparatorChar, $comparison)
}

function Get-PitrLsnParts([string]$Lsn, [string]$ParameterName = 'LSN') {
    if ($Lsn -notmatch '^[0-9A-Fa-f]{1,8}/[0-9A-Fa-f]{1,8}$') {
        throw "$ParameterName must use PostgreSQL LSN format FF/FFFFFFFF."
    }
    $parts = $Lsn.Split('/')
    return @{
        High = [uint32]::Parse($parts[0], [System.Globalization.NumberStyles]::HexNumber)
        Low = [uint32]::Parse($parts[1], [System.Globalization.NumberStyles]::HexNumber)
        Key = ('{0:X8}{1:X8}' -f [uint32]::Parse($parts[0], [System.Globalization.NumberStyles]::HexNumber), [uint32]::Parse($parts[1], [System.Globalization.NumberStyles]::HexNumber))
    }
}

function Test-PitrLsnAtLeast([string]$Left, [string]$Right) {
    $leftParts = Get-PitrLsnParts $Left 'Left LSN'
    $rightParts = Get-PitrLsnParts $Right 'Right LSN'
    return [string]::CompareOrdinal($leftParts.Key, $rightParts.Key) -ge 0
}

function Get-PitrWalSegmentName([string]$Lsn, [long]$WalSegmentSizeBytes, [int]$Timeline) {
    $parts = Get-PitrLsnParts $Lsn 'WAL LSN'
    if ($WalSegmentSizeBytes -le 0 -or ($WalSegmentSizeBytes % 1048576) -ne 0) {
        throw 'WalSegmentSizeBytes must be a positive whole number of MiB.'
    }
    if ($Timeline -le 0 -or $Timeline -gt [uint32]::MaxValue) { throw 'WAL timeline is out of range.' }
    $segment = [uint64][math]::Floor([double]$parts.Low / [double]$WalSegmentSizeBytes)
    if ($segment -gt [uint32]::MaxValue) { throw 'WAL segment number is out of range.' }
    return ('{0:X8}{1:X8}{2:X8}' -f [uint32]$Timeline, $parts.High, [uint32]$segment)
}

function Get-PitrSegmentKey([string]$SegmentName) {
    if ($SegmentName -notmatch '^[0-9A-Fa-f]{24}$') { throw "Invalid WAL segment name: $SegmentName" }
    return $SegmentName.ToUpperInvariant()
}

function Assert-PitrWalArchive(
    [string]$WalArchiveDirectory,
    [string]$StartLsn,
    [string]$EndLsn,
    [int]$StartTimeline,
    [long]$WalSegmentSizeBytes,
    [string]$TargetLsn
) {
    $archive = Get-PitrFullPath $WalArchiveDirectory 'WalArchiveDirectory'
    if (-not (Test-Path -LiteralPath $archive -PathType Container)) { throw "WAL archive directory is missing: $archive" }
    $root = Get-Item -LiteralPath $archive -Force
    if ($root.Attributes -band [System.IO.FileAttributes]::ReparsePoint) { throw 'WAL archive directory must not be a link/reparse point.' }

    $segments = @{}
    $histories = @{}
    foreach ($entry in @(Get-ChildItem -LiteralPath $archive -Force)) {
        if ($entry.Attributes -band [System.IO.FileAttributes]::ReparsePoint) { throw "WAL archive entry must not be a link: $($entry.Name)" }
        if ($entry.PSIsContainer) { throw "Unexpected directory in WAL archive: $($entry.Name)" }
        if ($entry.Name -match '^[0-9A-Fa-f]{24}$') {
            $key = Get-PitrSegmentKey $entry.Name
            if ($segments.ContainsKey($key)) { throw "Duplicate WAL segment (case-insensitive): $key" }
            $segments[$key] = $entry
        }
        elseif ($entry.Name -match '^[0-9A-Fa-f]{8}\.history$') {
            $key = $entry.Name.Substring(0, 8).ToUpperInvariant()
            if ($histories.ContainsKey($key)) { throw "Duplicate WAL timeline history: $key" }
            $histories[$key] = $entry
        }
        else {
            throw "Unexpected WAL archive entry: $($entry.Name)"
        }
    }
    if ($segments.Count -eq 0) { throw 'WAL archive contains no 24-character PostgreSQL WAL segments.' }

    $startName = Get-PitrWalSegmentName $StartLsn $WalSegmentSizeBytes $StartTimeline
    $endName = Get-PitrWalSegmentName $EndLsn $WalSegmentSizeBytes $StartTimeline
    if (-not (Test-PitrLsnAtLeast $EndLsn $StartLsn)) { throw 'Backup end WAL LSN precedes its start WAL LSN.' }
    $requiredNames = @($startName, $endName)
    if (-not [string]::IsNullOrWhiteSpace($TargetLsn)) {
        if (-not (Test-PitrLsnAtLeast $TargetLsn $StartLsn)) { throw 'Recovery target LSN precedes the base backup start WAL LSN.' }
        $requiredNames += (Get-PitrWalSegmentName $TargetLsn $WalSegmentSizeBytes $StartTimeline)
    }
    $lastName = $startName
    foreach ($name in $requiredNames) {
        if ([string]::CompareOrdinal((Get-PitrSegmentKey $name), (Get-PitrSegmentKey $lastName)) -gt 0) { $lastName = $name }
    }

    $startTimelineText = ('{0:X8}' -f $StartTimeline)
    $startKey = $startTimelineText + $startName.Substring(8)
    $lastKey = $startTimelineText + $lastName.Substring(8)
    if ([string]::CompareOrdinal($lastKey, $startKey) -lt 0) { throw 'Invalid WAL range in backup manifest.' }
    $current = [System.Numerics.BigInteger]::Parse($startKey, [System.Globalization.NumberStyles]::HexNumber)
    $last = [System.Numerics.BigInteger]::Parse($lastKey, [System.Globalization.NumberStyles]::HexNumber)
    $checked = 0
    while ([System.Numerics.BigInteger]::Compare($current, $last) -le 0) {
        $name = $current.ToString('X24')
        if (-not $segments.ContainsKey($name)) { throw "Required WAL segment is missing: $name" }
        $file = Assert-PitrRegularFile $segments[$name].FullName
        if ($file.Length -ne $WalSegmentSizeBytes) {
            throw "WAL segment has an unexpected size (expected $WalSegmentSizeBytes bytes): $name"
        }
        $checked++
        $current = [System.Numerics.BigInteger]::Add($current, [System.Numerics.BigInteger]::One)
    }

    foreach ($key in $segments.Keys) {
        $timeline = $key.Substring(0, 8)
        if ([int][System.Convert]::ToInt32($timeline, 16) -gt $StartTimeline -and -not $histories.ContainsKey($timeline)) {
            throw "WAL timeline history is missing for timeline $timeline."
        }
    }
    return @{
        ArchiveDirectory = $archive
        RequiredSegmentsChecked = $checked
        SegmentCount = $segments.Count
        TimelineCount = @($segments.Keys | ForEach-Object { $_.Substring(0, 8) } | Sort-Object -Unique).Count
        StartSegment = $startName
        EndSegment = $endName
    }
}
