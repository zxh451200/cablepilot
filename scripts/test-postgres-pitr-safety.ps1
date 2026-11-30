[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$scriptRoot = $PSScriptRoot
$assertionCount = 0

function Assert-PitrTest([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw "ASSERTION FAILED: $Message" }
    $script:assertionCount++
}

function Assert-PitrThrows([scriptblock]$Action, [string]$MessagePattern, [string]$Message) {
    $errorMessage = ''
    try { & $Action | Out-Null }
    catch { $errorMessage = $_.Exception.Message }
    Assert-PitrTest (-not [string]::IsNullOrEmpty($errorMessage)) $Message
    Assert-PitrTest ($errorMessage -match $MessagePattern) "$Message (unexpected error: $errorMessage)"
}

function Read-PitrAst([string]$Path) {
    $tokens = $null
    $errors = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseFile($Path, [ref]$tokens, [ref]$errors)
    if ($errors.Count -gt 0) {
        $details = ($errors | ForEach-Object { "line $($_.Extent.StartLineNumber): $($_.Message)" }) -join '; '
        throw "PowerShell AST parse failed for ${Path}: $details"
    }
    Assert-PitrTest $true "AST parsed: $Path"
    return $ast
}

function Get-PitrFunctionDefinition([object]$Ast, [string]$Name) {
    return $Ast.FindAll({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $Name }, $true)
}

function Invoke-PitrChildScript([string]$Path, [hashtable]$Parameters) {
    # Invoke as a PowerShell script (not a native process) so literal quote characters
    # in ArchiveDirectory survive argument binding. All streams are captured offline.
    try {
        $output = @()
        $output = & $Path @Parameters *>&1
        return @{ ExitCode = 0; Output = ($output | Out-String) }
    }
    catch {
        return @{ ExitCode = 1; Output = (($output | Out-String) + [Environment]::NewLine + $_.Exception.Message + [Environment]::NewLine + $_.ScriptStackTrace) }
    }
}

$asts = @{}
foreach ($name in @(
    'postgres-pitr-common.ps1',
    'configure-postgres-pitr.ps1',
    'backup-postgres-base.ps1',
    'restore-postgres-pitr.ps1',
    'test-postgres-pitr.ps1'
)) {
    $asts[$name] = Read-PitrAst (Join-Path $scriptRoot $name)
}

$configureAst = $asts['configure-postgres-pitr.ps1']
$restoreAst = $asts['restore-postgres-pitr.ps1']
$drillAst = $asts['test-postgres-pitr.ps1']
$backupAst = $asts['backup-postgres-base.ps1']

foreach ($pair in @(@($configureAst, 'Apply'), @($restoreAst, 'Apply'))) {
    $parameter = $pair[0].ParamBlock.Parameters | Where-Object { $_.Name.VariablePath.UserPath -eq $pair[1] } | Select-Object -First 1
    Assert-PitrTest ($null -ne $parameter) "$($pair[1]) parameter exists"
    Assert-PitrTest ($parameter.StaticType -eq [System.Management.Automation.SwitchParameter]) "$($pair[1]) is a switch"
    $mandatory = @($parameter.Attributes | Where-Object { $_.TypeName.Name -eq 'Parameter' -and $_.Extent.Text -match 'Mandatory\s*=\s*\$true' })
    Assert-PitrTest ($mandatory.Count -eq 0) "$($pair[1]) is not mandatory"
}
$archiveParameter = $configureAst.ParamBlock.Parameters | Where-Object { $_.Name.VariablePath.UserPath -eq 'ArchiveDirectory' } | Select-Object -First 1
Assert-PitrTest ($null -ne $archiveParameter -and $archiveParameter.Extent.Text -match 'Mandatory\s*=\s*\$true') 'ArchiveDirectory is mandatory'
$customArchiveParameter = $configureAst.ParamBlock.Parameters | Where-Object { $_.Name.VariablePath.UserPath -eq 'ArchiveCommand' } | Select-Object -First 1
Assert-PitrTest ($null -eq $customArchiveParameter) 'No arbitrary unvalidated ArchiveCommand parameter is accepted'
Assert-PitrTest ($configureAst.Extent.Text -match 'if \(\$Apply -and \$SkipServerCheck\)') 'Apply refuses offline/no-SHOW mode'
Assert-PitrTest ($restoreAst.Extent.Text -match 'TargetDataDirectory must be a new, non-root data directory') 'Restore rejects a root target'

foreach ($entry in @(
    @($restoreAst, 'restore-postgres-pitr.ps1'),
    @($drillAst, 'test-postgres-pitr.ps1')
)) {
    $removeCommands = @($entry[0].FindAll({ param($node) $node -is [System.Management.Automation.Language.CommandAst] -and $node.GetCommandName() -eq 'Remove-Item' }, $true))
    if ($entry[1] -eq 'restore-postgres-pitr.ps1') {
        Assert-PitrTest ($removeCommands.Count -eq 0) 'Restore script never deletes a data directory'
    }
    else {
        Assert-PitrTest ($removeCommands.Count -eq 1) 'Drill script has exactly one cleanup deletion site'
        $cleanupFunction = @(Get-PitrFunctionDefinition $entry[0] 'Remove-PitrOwnedDirectory')
        Assert-PitrTest ($cleanupFunction.Count -eq 1) 'Dedicated owned-directory cleanup function exists'
        $cleanupExtent = $cleanupFunction[0].Body.Extent
        Assert-PitrTest ($removeCommands[0].Extent.StartOffset -ge $cleanupExtent.StartOffset -and $removeCommands[0].Extent.EndOffset -le $cleanupExtent.EndOffset) 'Remove-Item is confined to the owned-directory cleanup function'
    }
}
$drillText = $drillAst.Extent.Text
Assert-PitrTest ($drillText -match 'if \(\$clustersStopped\)' -and $drillText -match 'Skipping recursive cleanup') 'Drill skips recursive cleanup when a temporary PostgreSQL process may still be running'
Assert-PitrTest (([regex]::Matches($drillText, '\$clustersStopped = \$false')).Count -eq 2) 'Both temporary-cluster stop failures block drill cleanup'
$backupRemoveCommands = @($backupAst.FindAll({ param($node) $node -is [System.Management.Automation.Language.CommandAst] -and $node.GetCommandName() -eq 'Remove-Item' }, $true))
Assert-PitrTest ($backupRemoveCommands.Count -eq 1 -and $backupAst.Extent.Text -match 'finally\s*\{\s*if \(Test-Path -LiteralPath \$stage\)') 'Base backup cleanup is limited to its unique staging path'

. (Join-Path $scriptRoot 'postgres-pitr-common.ps1')
$cleanupDefinitions = @(Get-PitrFunctionDefinition $drillAst 'Remove-PitrOwnedDirectory')
Assert-PitrTest ($cleanupDefinitions.Count -eq 1) 'Production cleanup function can be extracted from its AST'
Invoke-Expression $cleanupDefinitions[0].Extent.Text

$tempParent = [System.IO.Path]::GetTempPath()
$ownedId = [Guid]::NewGuid().ToString('N')
$safetyRoot = Join-Path $tempParent "cablepilot-pitr-$ownedId"
$createdSafetyRoot = $false
try {
    Assert-PitrTest (-not (Test-Path -LiteralPath $safetyRoot)) 'Safety-test temporary root is unique'
    New-Item -ItemType Directory -Path $safetyRoot | Out-Null
    $createdSafetyRoot = $true
    $utf8WithoutBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText((Join-Path $safetyRoot '.cablepilot-pitr-owned'), $ownedId, $utf8WithoutBom)

    $archiveWithSpaces = Join-Path $safetyRoot 'archive with spaces'
    $quotedArchive = '"' + $archiveWithSpaces + '"'
    Assert-PitrThrows { Resolve-PitrQuotedPath $archiveWithSpaces 'ArchiveDirectory' } 'must be enclosed in literal double quotes' 'Unquoted archive path is rejected'
    $resolvedQuotedArchive = Resolve-PitrQuotedPath $quotedArchive 'ArchiveDirectory'
    Assert-PitrTest ($resolvedQuotedArchive -eq [System.IO.Path]::GetFullPath($archiveWithSpaces)) 'Quoted archive path with spaces resolves correctly'
    $archiveCommand = New-PitrArchiveCommand $quotedArchive 'windows'
    Assert-PitrTest ($archiveCommand.Contains('"%p"') -and $archiveCommand.Contains('"' + ($archiveWithSpaces + '\%f') + '"')) 'Windows archive_command quotes both WAL placeholders and user path'
    Assert-PitrTest ($archiveCommand -notmatch '(?<!")%p(?!")' -and $archiveCommand -notmatch '(?<!")%f(?!")') 'archive_command has no unquoted WAL placeholders'
    $unixCommand = New-PitrArchiveCommand $quotedArchive 'unix'
    Assert-PitrTest ($unixCommand.StartsWith('test ! -f "%f" && cp "%p" "') -and $unixCommand.Contains('/%f"')) 'Unix archive_command quotes both WAL placeholders and user path'
    Assert-PitrThrows { New-PitrArchiveCommand ('"' + (Join-Path $safetyRoot 'bad%name') + '"') 'windows' } 'percent or exclamation' 'Windows cmd expansion characters are rejected'
    Assert-PitrThrows { New-PitrArchiveCommand '"C:\wal%p"' 'windows' } 'percent or exclamation' 'Literal placeholder text in a Windows archive path is rejected'
    Assert-PitrThrows { New-PitrArchiveCommand '"C:\wal%f"' 'windows' } 'percent or exclamation' 'Literal placeholder text cannot be smuggled into archive_command'
    Assert-PitrThrows { New-PitrRestoreCommand 'C:\wal%p' 'windows' } 'percent or exclamation' 'Literal placeholder text in a Windows restore path is rejected'

    $snippetPath = Join-Path $safetyRoot 'pitr.conf'
    $dryRun = Invoke-PitrChildScript (Join-Path $scriptRoot 'configure-postgres-pitr.ps1') @{
        DatabaseUrl = 'postgres://unused@127.0.0.1:1/postgres?connect_timeout=1'
        ArchiveDirectory = $quotedArchive
        ConfigSnippetPath = $snippetPath
        SkipServerCheck = $true
    }
    Assert-PitrTest ($dryRun.ExitCode -eq 0) "Configure default DryRun succeeds offline: $($dryRun.Output)"
    Assert-PitrTest ($dryRun.Output -match 'DRY_RUN=1' -and $dryRun.Output -notmatch 'APPLIED=1') 'Configure default DryRun reports no apply'
    Assert-PitrTest ((Test-Path -LiteralPath $snippetPath -PathType Leaf)) 'DryRun can generate a local config snippet'
    $snippet = Get-Content -LiteralPath $snippetPath -Raw
    Assert-PitrTest ($snippet -match 'wal_level = replica' -and $snippet -match 'archive_mode = on' -and $snippet -match 'max_wal_senders = 10') 'Generated snippet contains required PITR settings'
    $illegalApply = Invoke-PitrChildScript (Join-Path $scriptRoot 'configure-postgres-pitr.ps1') @{
        DatabaseUrl = 'postgres://unused@127.0.0.1:1/postgres?connect_timeout=1'
        ArchiveDirectory = $quotedArchive
        SkipServerCheck = $true
        Apply = $true
    }
    Assert-PitrTest ($illegalApply.ExitCode -ne 0 -and $illegalApply.Output -match 'cannot be combined') 'Apply cannot bypass server/superuser checks'

    $existingTarget = Join-Path $safetyRoot 'existing-target'
    New-Item -ItemType Directory -Path $existingTarget | Out-Null
    $refusedRestore = Invoke-PitrChildScript (Join-Path $scriptRoot 'restore-postgres-pitr.ps1') @{
        BaseBackupPath = (Join-Path $safetyRoot 'missing-base')
        TargetDataDirectory = $existingTarget
        WalArchiveDirectory = $archiveWithSpaces
        RecoveryTargetLsn = '0/10'
    }
    Assert-PitrTest ($refusedRestore.ExitCode -ne 0 -and $refusedRestore.Output -match 'refusing to overwrite') 'Existing restore target is refused before backup/tool access'
    Assert-PitrTest ((Test-Path -LiteralPath $existingTarget -PathType Container)) 'Refused existing target is untouched'

    $unownedDirectory = Join-Path $safetyRoot 'not-owned'
    New-Item -ItemType Directory -Path $unownedDirectory | Out-Null
    Assert-PitrThrows { Remove-PitrOwnedDirectory $unownedDirectory $tempParent $ownedId } 'naming boundary' 'Cleanup refuses an arbitrary directory name'
    Assert-PitrTest ((Test-Path -LiteralPath $unownedDirectory -PathType Container)) 'Arbitrary directory survives refused cleanup'
    $wrongParentOwnedName = Join-Path $safetyRoot "cablepilot-pitr-$ownedId-child"
    Assert-PitrThrows { Remove-PitrOwnedDirectory $wrongParentOwnedName $tempParent $ownedId } 'naming boundary' 'Cleanup rejects a different owned ID'

    $validOwnedId = [Guid]::NewGuid().ToString('N')
    $validOwnedPath = Join-Path $tempParent "cablepilot-pitr-$validOwnedId"
    New-Item -ItemType Directory -Path $validOwnedPath | Out-Null
    Assert-PitrThrows { Remove-PitrOwnedDirectory $validOwnedPath $tempParent $validOwnedId } 'marker is missing' 'Cleanup requires an ownership marker'
    Assert-PitrTest ((Test-Path -LiteralPath $validOwnedPath -PathType Container)) 'Missing-marker directory survives refused cleanup'
    [System.IO.File]::WriteAllText((Join-Path $validOwnedPath '.cablepilot-pitr-owned'), 'wrong-id', $utf8WithoutBom)
    Assert-PitrThrows { Remove-PitrOwnedDirectory $validOwnedPath $tempParent $validOwnedId } 'marker is invalid' 'Wrong marker content is rejected'
    Assert-PitrTest ((Test-Path -LiteralPath $validOwnedPath -PathType Container)) 'Wrong-marker directory survives refused cleanup'
    [System.IO.File]::WriteAllText((Join-Path $validOwnedPath '.cablepilot-pitr-owned'), $validOwnedId, $utf8WithoutBom)
    $wrongParent = Join-Path $safetyRoot 'parent'
    New-Item -ItemType Directory -Path $wrongParent | Out-Null
    $wrongParentPath = Join-Path $wrongParent "cablepilot-pitr-$validOwnedId"
    [System.IO.Directory]::CreateDirectory($wrongParentPath) | Out-Null
    [System.IO.File]::WriteAllText((Join-Path $wrongParentPath '.cablepilot-pitr-owned'), $validOwnedId, $utf8WithoutBom)
    Assert-PitrThrows { Remove-PitrOwnedDirectory $wrongParentPath $tempParent $validOwnedId } 'outside the system temporary parent' 'Cleanup refuses a valid-looking directory under the wrong parent'
    Remove-PitrOwnedDirectory $validOwnedPath $tempParent $validOwnedId
    Assert-PitrTest (-not (Test-Path -LiteralPath $validOwnedPath)) 'Exact owned directory with valid marker is cleaned'

    $walArchive = Join-Path $safetyRoot 'wal'
    New-Item -ItemType Directory -Path $walArchive | Out-Null
    $walBytes = New-Object byte[] 1048576
    [System.IO.File]::WriteAllBytes((Join-Path $walArchive '000000010000000000000000'), $walBytes)
    [System.IO.File]::WriteAllBytes((Join-Path $walArchive '000000010000000000000001'), $walBytes)
    $walCheck = Assert-PitrWalArchive $walArchive '0/0' '0/100000' 1 1048576 ''
    Assert-PitrTest ($walCheck.RequiredSegmentsChecked -eq 2) 'Contiguous required WAL segments are accepted'
    [System.IO.File]::Delete((Join-Path $walArchive '000000010000000000000001'))
    [System.IO.File]::WriteAllBytes((Join-Path $walArchive '000000010000000000000002'), $walBytes)
    Assert-PitrThrows { Assert-PitrWalArchive $walArchive '0/0' '0/200000' 1 1048576 '' } 'Required WAL segment is missing' 'WAL gap is rejected'

    $fixtureWal = Join-Path $safetyRoot 'fixture-wal'
    New-Item -ItemType Directory -Path $fixtureWal | Out-Null
    [System.IO.File]::WriteAllBytes((Join-Path $fixtureWal '000000010000000000000000'), $walBytes)
    [System.IO.File]::WriteAllBytes((Join-Path $fixtureWal '000000010000000000000001'), $walBytes)
    $fixtureBase = Join-Path $safetyRoot 'fixture-base'
    New-Item -ItemType Directory -Path (Join-Path $fixtureBase 'base') | Out-Null
    [System.IO.File]::WriteAllText((Join-Path $fixtureBase 'PG_VERSION'), '18', $utf8WithoutBom)
    [System.IO.File]::WriteAllText((Join-Path (Join-Path $fixtureBase 'base') '1'), 'fixture', $utf8WithoutBom)
    $fixtureFileList = @(
        [ordered]@{ path = 'PG_VERSION'; size_bytes = (Get-Item -LiteralPath (Join-Path $fixtureBase 'PG_VERSION')).Length; sha256 = (Get-PitrSha256 (Join-Path $fixtureBase 'PG_VERSION')) },
        [ordered]@{ path = 'base/1'; size_bytes = (Get-Item -LiteralPath (Join-Path (Join-Path $fixtureBase 'base') '1')).Length; sha256 = (Get-PitrSha256 (Join-Path (Join-Path $fixtureBase 'base') '1')) }
    )
    $fixtureManifest = [ordered]@{
        schema_version = 1
        product = 'CablePilot'
        backup_type = 'postgresql_base'
        database = 'postgresql'
        artifact = 'fixture-base'
        wal_segment_size_bytes = 1048576
        start_timeline = 1
        start_wal_lsn = '0/0'
        end_wal_lsn = '0/100000'
        attachment_coverage = 'excluded'
        file_count = 2
        total_bytes = ([int64]$fixtureFileList[0].size_bytes + [int64]$fixtureFileList[1].size_bytes)
        files = $fixtureFileList
    }
    $fixtureManifestPath = "$fixtureBase.manifest.json"
    $writtenManifestHash = Write-PitrJsonFile $fixtureManifestPath $fixtureManifest
    $fixtureHash = Get-PitrSha256 $fixtureManifestPath
    Assert-PitrTest ($writtenManifestHash -eq $fixtureHash) 'JSON sidecar hash matches the exact manifest bytes including its final newline'
    [System.IO.File]::WriteAllText("$fixtureBase.sha256", "$fixtureHash  fixture-base.manifest.json$([Environment]::NewLine)", $utf8WithoutBom)
    $fixtureTarget = Join-Path $safetyRoot 'fixture-restore'
    $fixturePlan = Join-Path $safetyRoot 'fixture-plan.json'
    $fixtureDryRun = Invoke-PitrChildScript (Join-Path $scriptRoot 'restore-postgres-pitr.ps1') @{
        BaseBackupPath = $fixtureBase
        TargetDataDirectory = $fixtureTarget
        WalArchiveDirectory = $fixtureWal
        RecoveryTargetTime = '2026-01-01T00:00:00Z'
        PlanPath = $fixturePlan
    }
    Assert-PitrTest ($fixtureDryRun.ExitCode -eq 0) "Verified base backup produces a restore DryRun: $($fixtureDryRun.Output)"
    Assert-PitrTest (-not (Test-Path -LiteralPath $fixtureTarget)) 'Restore DryRun does not create its target'
    $fixturePlanJson = Get-Content -LiteralPath $fixturePlan -Raw | ConvertFrom-Json
    Assert-PitrTest ($fixturePlanJson.dry_run -eq $true -and [int]$fixturePlanJson.base_files_verified -eq 2) 'Restore plan records DryRun and verified base files'
    Assert-PitrTest ($fixturePlanJson.restore_command.Contains('"%p"')) 'Restore plan quotes the restore destination placeholder'
    [System.IO.File]::AppendAllText((Join-Path $fixtureBase 'PG_VERSION'), 'tampered', $utf8WithoutBom)
    $tamperedRestore = Invoke-PitrChildScript (Join-Path $scriptRoot 'restore-postgres-pitr.ps1') @{
        BaseBackupPath = $fixtureBase
        TargetDataDirectory = (Join-Path $safetyRoot 'fixture-restore-tampered')
        WalArchiveDirectory = $fixtureWal
        RecoveryTargetXid = '123'
    }
    Assert-PitrTest ($tamperedRestore.ExitCode -ne 0 -and $tamperedRestore.Output -match 'size mismatch|SHA-256 mismatch') 'Tampered base backup file is refused'

    Write-Host "PITR_SAFETY_TESTS_PASSED assertions=$assertionCount"
    Write-Host 'No PostgreSQL connection was made. Real PITR remains prerequisite on test-postgres-pitr.ps1.'
}
finally {
    if ($createdSafetyRoot) {
        Remove-PitrOwnedDirectory $safetyRoot $tempParent $ownedId
    }
}
