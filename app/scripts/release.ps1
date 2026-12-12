<#
Developer tool, not part of the app: builds a Konak release by hand on the owner's PC (owner's decision,
2026-12-04) and writes what its GitHub release needs: the NSIS installer, the updater's signature of it, and
latest.json (the manifest Konak's updater reads). It publishes nothing; it prints the `gh release create`
command at the end.

The updater's private key stays where the owner keeps it (-KeyFile, e.g. on a USB disk). Its password is
asked here (or taken from TAURI_SIGNING_PRIVATE_KEY_PASSWORD when already set) and lives only in this
process's environment while the build runs. Neither is written anywhere.

Checks before the build: a clean tree on main, the same version in tauri.conf.json, Cargo.toml and
package.json, no tag for it yet, a CHANGELOG section for it, the bundled binaries present.
Check after the build: the signature was made by the key whose public half is in tauri.conf.json (same key
id). A release signed with another key would install fine, but its users could never take an update.

  powershell -File app/scripts/release.ps1 -KeyFile E:\konak-updater.key
-DryRun skips the git, tag and CHANGELOG checks (for a test build with a throwaway key).
#>
param(
    [Parameter(Mandatory)][string]$KeyFile,
    [switch]$DryRun
)
$ErrorActionPreference = 'Stop'
$app = Split-Path $PSScriptRoot -Parent
$repo = Split-Path $app -Parent
$crate = Join-Path $app 'src-tauri'

# ---- Checks before the build --------------------------------------------------------------------------------

$conf = Get-Content (Join-Path $crate 'tauri.conf.json') -Raw -Encoding UTF8 | ConvertFrom-Json
$version = $conf.version
$cargoVersion = (Select-String -Path (Join-Path $crate 'Cargo.toml') -Pattern '^version = "(.+)"$' | Select-Object -First 1).Matches[0].Groups[1].Value
$npmVersion = (Get-Content (Join-Path $app 'package.json') -Raw | ConvertFrom-Json).version
if ($version -ne $cargoVersion -or $version -ne $npmVersion) {
    throw "Version mismatch: tauri.conf.json $version, Cargo.toml $cargoVersion, package.json $npmVersion"
}
$tag = "v$version"

# The updater must read the real release over HTTPS: a test build's local endpoint or a `dangerous*` switch
# (vm-updater) must never reach a release.
$updater = $conf.plugins.updater
$endpoint = 'https://github.com/ozza/konak/releases/latest/download/latest.json'
if (@($updater.endpoints).Count -ne 1 -or @($updater.endpoints)[0] -ne $endpoint) {
    throw "plugins.updater.endpoints must be exactly $endpoint"
}
$dangerous = @($updater.PSObject.Properties.Name | Where-Object { $_ -like 'dangerous*' }) + @($updater.windows.PSObject.Properties.Name | Where-Object { $_ -like 'dangerous*' })
if ($dangerous) { throw "plugins.updater has $($dangerous -join ', '): remove before a release build" }

if (-not (Test-Path $KeyFile)) { throw "Key file not found: $KeyFile" }
foreach ($bin in 'caddy.exe', 'mdns-responder.exe') {
    if (-not (Test-Path (Join-Path $crate "resources\bin\$bin"))) { throw "Missing resources\bin\${bin}: run scripts/prepare-bins.ps1 first" }
}

# The CHANGELOG section of this version (`## [0.1.0] - 2026-12-20` up to the next `## [`): the release notes.
$changelog = Get-Content (Join-Path $repo 'CHANGELOG.md') -Raw -Encoding UTF8
$m = [regex]::Match($changelog, "(?ms)^## \[$([regex]::Escape($version))\][^\n]*\n(.*?)(?=^## \[|\z)")
$notes = if ($m.Success) { $m.Groups[1].Value.Trim() } else { $null }

if (-not $DryRun) {
    Push-Location $repo
    try {
        if (git status --porcelain) { throw 'The working tree is not clean.' }
        if ((git rev-parse --abbrev-ref HEAD) -ne 'main') { throw 'Release builds are made from main.' }
        git fetch --tags --quiet
        if (git tag --list $tag) { throw "Tag $tag exists already." }
    } finally { Pop-Location }
    if (-not $notes) { throw "CHANGELOG.md has no section for $version (## [$version] - <date>)." }
}
if (-not $notes) { $notes = "Konak $version" }

# ---- Build ----------------------------------------------------------------------------------------------------

$hadPassword = [bool]$env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD
if (-not $hadPassword) {
    $secure = Read-Host -AsSecureString "Password of the updater key"
    $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = [Net.NetworkCredential]::new('', $secure).Password
}
$env:TAURI_SIGNING_PRIVATE_KEY = (Resolve-Path $KeyFile).Path
Push-Location $app
# Windows PowerShell turns a native tool's stderr lines into errors when the output is redirected; the exit code decides.
$ErrorActionPreference = 'Continue'
try {
    npm run tauri build
    if ($LASTEXITCODE -ne 0) { throw "tauri build failed ($LASTEXITCODE)" }
} finally {
    Pop-Location
    Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY -ErrorAction SilentlyContinue
    if (-not $hadPassword) { Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD -ErrorAction SilentlyContinue }
    $ErrorActionPreference = 'Stop'
}

# ---- Check the signature's key and write latest.json --------------------------------------------------------

$nsis = Join-Path $crate 'target\release\bundle\nsis'
$installerName = "Konak_${version}_x64-setup.exe"
$installer = Join-Path $nsis $installerName
$sigFile = "$installer.sig"
if (-not (Test-Path $installer) -or -not (Test-Path $sigFile)) { throw "Build output missing: $installer(.sig)" }

# A minisign public key or signature, base64 of its text form: the second line holds algorithm (2 bytes) and
# key id (8 bytes), then the key or the signature.
function Get-KeyId([string]$base64) {
    $text = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($base64.Trim()))
    $line = ($text -split "`n" | Where-Object { $_.Trim() })[1]
    [BitConverter]::ToString([Convert]::FromBase64String($line.Trim()), 2, 8)
}
$signature = (Get-Content $sigFile -Raw).Trim()
$signedBy = Get-KeyId $signature
$expected = Get-KeyId $conf.plugins.updater.pubkey
if ($signedBy -ne $expected) {
    throw "The installer was signed with key $signedBy, but tauri.conf.json holds the public key $expected. Do not publish it."
}

$manifest = [ordered]@{
    version   = $version
    notes     = $notes
    pub_date  = (Get-Date).ToUniversalTime().ToString("yyyy-MM-dd'T'HH:mm:ss'Z'")
    platforms = [ordered]@{
        'windows-x86_64' = [ordered]@{
            signature = $signature
            url       = "https://github.com/ozza/konak/releases/download/$tag/$installerName"
        }
    }
}
$latest = Join-Path $nsis 'latest.json'
[IO.File]::WriteAllText($latest, ($manifest | ConvertTo-Json -Depth 5), [Text.UTF8Encoding]::new($false))

$hash = (Get-FileHash $installer -Algorithm SHA256).Hash.ToLower()
Write-Host ""
Write-Host "Konak $version built; signature key $signedBy matches tauri.conf.json."
Write-Host "  $installer"
Write-Host "  SHA-256 $hash"
Write-Host "  $latest"
Write-Host ""
Write-Host "Publish (after a last check; this makes the release public):"
Write-Host "  git tag $tag; git push origin $tag"
Write-Host "  gh release create $tag `"$installer`" `"$latest`" --title `"Konak $version`" --notes-file <notes.md>"
