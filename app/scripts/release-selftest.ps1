<#
Developer tool, not part of the app: checks the two parsers release.ps1 trusts (release-lib.ps1) on known
inputs, so a change to them cannot let a wrong key or wrong notes through unnoticed. Run by CI on every pull
request and by release.ps1 before it builds. Exit code 1 on any failed check.
#>
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'release-lib.ps1')

$failed = 0
function Check([string]$what, $actual, $expected) {
    if ($actual -ceq $expected) { Write-Host "ok   $what" }
    else { Write-Host "FAIL $what`n     expected: [$expected]`n     actual:   [$actual]" -ForegroundColor Red; $script:failed++ }
}

# Get-KeyId: the release key's public half (tauri.conf.json) and the public signature of the 0.1.2 installer.
$conf = Get-Content (Join-Path $PSScriptRoot '..\src-tauri\tauri.conf.json') -Raw -Encoding UTF8 | ConvertFrom-Json
Check 'key id of the public key in tauri.conf.json' (Get-KeyId $conf.plugins.updater.pubkey) '895AE848C949A6C5'
$sig012 = 'dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVURnBrbkpTT2hhaWR6cGdENlU3YW41ejNEUmhjVlRHUzJpV3NyakdSMXlGTk5RdHQwNkVidm5za01pNFZjTlMxN1NqMVR2MjlCQ0lESWlqeDcvU2xKUURUcXo0bVk5M1EwPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk3NzgwMzczCWZpbGU6S29uYWtfMC4xLjJfeDY0LXNldHVwLmV4ZQl2ZXJzaW9uOjAuMS4yCi92SUV5VEs4SlJmZEt6bS9PYWViK3RGU0hrc2N3NjJ3S2hqVDBYVlBpd2l3L3J5eldOTTh5SmFCUlVkZW0vbEp4bG9DNWZlVUFjdE9hd1BYQXgrbEFBPT0K'
Check 'key id of the 0.1.2 installer signature' (Get-KeyId $sig012) '895AE848C949A6C5'

# Get-ChangelogSection: the body of one version's section, up to the next section or a link reference.
$changelog = "# Changelog`n`n## [Unreleased]`n`n### Fixed`n- later`n`n## [0.1.20] - 2027-01-01`n`n- twenty`n`n## [0.1.2] - 2026-12-20`n`n### Fixed`n- two`n- two more`n`n## [0.1.1] - 2026-12-12`n`n- one`n`n[0.1.1]: https://example.invalid/0.1.1`n"
Check 'section of 0.1.2' (Get-ChangelogSection $changelog '0.1.2') "### Fixed`n- two`n- two more"
Check 'section of 0.1.20 (not 0.1.2)' (Get-ChangelogSection $changelog '0.1.20') '- twenty'
Check 'last section ends at a link reference' (Get-ChangelogSection $changelog '0.1.1') '- one'
Check 'section at the end of the file' (Get-ChangelogSection "## [0.2.0] - 2027-02-02`n- last`n" '0.2.0') '- last'
Check 'no section for a missing version' (Get-ChangelogSection $changelog '0.1.3') $null
Check 'CRLF line ends' (Get-ChangelogSection ($changelog -replace "`n", "`r`n") '0.1.1') '- one'

if ($failed) { Write-Host "$failed check(s) failed" -ForegroundColor Red; exit 1 }
Write-Host 'release self-test passed'
# release.ps1 reads $LASTEXITCODE; a script that ends without exit leaves it unset ($null -ne 0 is true).
exit 0
