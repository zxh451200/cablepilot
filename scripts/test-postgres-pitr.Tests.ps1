$ErrorActionPreference = 'Stop'

Describe 'CablePilot PostgreSQL PITR offline safety' {
    It 'parses the PITR scripts and passes executable safety assertions' {
        $suitePath = Join-Path $PSScriptRoot 'test-postgres-pitr-safety.ps1'
        $output = & $suitePath *>&1
        $text = ($output | Out-String).Trim()

        $text | Should Match 'PITR_SAFETY_TESTS_PASSED assertions='
        $text | Should Match 'No PostgreSQL connection was made'
    }
}
