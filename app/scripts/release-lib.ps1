# Developer tool, not part of the app: the parsers release.ps1 trusts, dot-sourced by it and checked by
# release-selftest.ps1 on known inputs.

# A minisign public key or signature, base64 of its text form: the second line holds the algorithm (2 bytes)
# and the key id (8 bytes, shown by minisign as a little-endian number).
function Get-KeyId([string]$base64) {
    $text = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($base64.Trim()))
    $line = ($text -split "`n" | Where-Object { $_.Trim() })[1]
    $bytes = [Convert]::FromBase64String($line.Trim())[2..9]
    [Array]::Reverse($bytes)
    -join ($bytes | ForEach-Object { $_.ToString('X2') })
}

# The CHANGELOG section of a version (`## [0.1.0] - 2026-12-20` up to the next `## [` or a link reference),
# trimmed; $null when there is none.
function Get-ChangelogSection([string]$changelog, [string]$version) {
    $m = [regex]::Match($changelog, "(?ms)^## \[$([regex]::Escape($version))\][^\n]*\n(.*?)(?=^## \[|^\[[^\]]+\]: |\z)")
    if ($m.Success) { $m.Groups[1].Value.Trim() } else { $null }
}
