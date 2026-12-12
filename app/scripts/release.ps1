<#
Developer tool, not part of the app: builds a Konak release by hand on the owner's PC (owner's decision,
2026-12-04) and writes what its GitHub release needs: the NSIS installer, the updater's signature of it,
latest.json (the manifest Konak's updater reads) and the release notes with the installer's SHA-256. It
publishes nothing; it prints the commands at the end.

The build runs without the signing key: no build script or package sees it. Only then is the installer
signed, in one small step (`tauri signer sign`), with the key file (-KeyFile, e.g. on a USB disk that needs
to be connected only for that step) and its password, asked here or taken from
TAURI_SIGNING_PRIVATE_KEY_PASSWORD. Neither is written anywhere.

Checks before the build: the updater settings every installed Konak keeps for good (the release key
$releaseKeyId, the GitHub endpoint, signed versions, no downgrade, nothing else), the same version in
tauri.conf.json, Cargo.toml and package.json, the bundled binaries; and, unless -DryRun, a clean main equal
to origin/main, no tag for the version yet and a CHANGELOG section for it.
Check after signing: the signature verifies against the release key's public half over this installer,
and names this installer and this version.

  powershell -File app/scripts/release.ps1 -KeyFile E:\konak-updater.key
-DryRun skips the git, tag and CHANGELOG checks (a test build; still signed with the release key).
#>
param(
    [Parameter(Mandatory)][string]$KeyFile,
    [switch]$DryRun
)
$ErrorActionPreference = 'Stop'
$app = Split-Path $PSScriptRoot -Parent
$repo = Split-Path $app -Parent
$crate = Join-Path $app 'src-tauri'

# The release key (minisign key id). Every installed Konak trusts its public half for good; the same id is
# pinned in konak_update.rs (RELEASE_KEY_ID), whose test checks tauri.conf.json on every pull request.
$releaseKeyId = '895AE848C949A6C5'

# A minisign public key or signature, base64 of its text form: the second line holds the algorithm (2 bytes)
# and the key id (8 bytes, shown by minisign as a little-endian number).
function Get-KeyId([string]$base64) {
    $text = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($base64.Trim()))
    $line = ($text -split "`n" | Where-Object { $_.Trim() })[1]
    $bytes = [Convert]::FromBase64String($line.Trim())[2..9]
    [Array]::Reverse($bytes)
    -join ($bytes | ForEach-Object { $_.ToString('X2') })
}

# ---- Checks before the build --------------------------------------------------------------------------------

$conf = Get-Content (Join-Path $crate 'tauri.conf.json') -Raw -Encoding UTF8 | ConvertFrom-Json
$version = $conf.version
$cargoVersion = (Select-String -Path (Join-Path $crate 'Cargo.toml') -Pattern '^version = "(.+)"$' | Select-Object -First 1).Matches[0].Groups[1].Value
$npmVersion = (Get-Content (Join-Path $app 'package.json') -Raw | ConvertFrom-Json).version
if ($version -ne $cargoVersion -or $version -ne $npmVersion) {
    throw "Version mismatch: tauri.conf.json $version, Cargo.toml $cargoVersion, package.json $npmVersion"
}
$tag = "v$version"

# Exactly the release's updater settings: a test build's local endpoint, a `dangerous*` switch (vm-updater),
# allowDowngrades or extra installer arguments must never reach a release.
$updater = $conf.plugins.updater
$endpoint = 'https://github.com/ozza/konak/releases/latest/download/latest.json'
$keys = @($updater.PSObject.Properties.Name | Sort-Object)
if (($keys -join ',') -ne 'endpoints,pubkey,requireSignedVersion,windows') {
    throw "plugins.updater must hold exactly endpoints, pubkey, requireSignedVersion and windows; it holds $($keys -join ', ')"
}
if (@($updater.endpoints).Count -ne 1 -or @($updater.endpoints)[0] -ne $endpoint) { throw "plugins.updater.endpoints must be exactly $endpoint" }
if ($updater.requireSignedVersion -ne $true) { throw 'plugins.updater.requireSignedVersion must be true' }
$windowsKeys = @($updater.windows.PSObject.Properties.Name)
if (($windowsKeys -join ',') -ne 'installMode' -or $updater.windows.installMode -ne 'passive') { throw 'plugins.updater.windows must be exactly { "installMode": "passive" }' }
if ($conf.bundle.windows.allowDowngrades -ne $false) { throw 'bundle.windows.allowDowngrades must be false' }
$confKeyId = Get-KeyId $updater.pubkey
if ($confKeyId -ne $releaseKeyId) { throw "tauri.conf.json holds the public key $confKeyId, not the release key $releaseKeyId" }

if (-not (Test-Path $KeyFile)) { throw "Key file not found: $KeyFile" }
$KeyFile = (Resolve-Path $KeyFile).Path
foreach ($bin in 'caddy.exe', 'caddy-LICENSE', 'mdns-responder.exe') {
    if (-not (Test-Path (Join-Path $crate "resources\bin\$bin"))) { throw "Missing resources\bin\${bin}: run scripts/prepare-bins.ps1 first" }
}
# The licence notices of this build's dependencies, written again so they match the lock files.
node (Join-Path $PSScriptRoot 'notices.mjs')
if ($LASTEXITCODE -ne 0) { throw 'notices.mjs failed' }

# The CHANGELOG section of this version (`## [0.1.0] - 2026-12-20` up to the next `## [` or a link reference).
$changelog = Get-Content (Join-Path $repo 'CHANGELOG.md') -Raw -Encoding UTF8
$m = [regex]::Match($changelog, "(?ms)^## \[$([regex]::Escape($version))\][^\n]*\n(.*?)(?=^## \[|^\[[^\]]+\]: |\z)")
$section = if ($m.Success) { $m.Groups[1].Value.Trim() } else { $null }

if (-not $DryRun) {
    Push-Location $repo
    try {
        if (git status --porcelain) { throw 'The working tree is not clean.' }
        if ((git rev-parse --abbrev-ref HEAD) -ne 'main') { throw 'Release builds are made from main.' }
        git fetch origin main --tags --quiet
        if ($LASTEXITCODE -ne 0) { throw 'git fetch failed.' }
        if ((git rev-parse HEAD) -ne (git rev-parse origin/main)) { throw 'main is not origin/main: push or pull first, so the release is built from public source.' }
        if (git tag --list $tag) { throw "Tag $tag exists already." }
    } finally { Pop-Location }
    if (-not $section) { throw "CHANGELOG.md has no section for $version (## [$version] - <date>)." }
}
if (-not $section) { $section = "Konak $version" }

# The panel shows the notes as plain text: no headings' hashes, no bold or code marks, wrapped lines joined.
$plain = New-Object System.Collections.Generic.List[string]
foreach ($line in ($section -split "`r?`n")) {
    $l = ($line -replace '^#+\s*', '' -replace '\*\*', '' -replace '`', '').TrimEnd()
    if ($l -match '^\s+\S' -and $plain.Count -gt 0 -and $plain[$plain.Count - 1] -ne '') {
        $plain[$plain.Count - 1] += ' ' + $l.Trim()
    } else {
        $plain.Add($l)
    }
}
$notes = ($plain -join "`n").Trim()

# ---- Build, without the signing key ---------------------------------------------------------------------------

$nsis = Join-Path $crate 'target\release\bundle\nsis'
# No installer, signature or manifest of an earlier build may be taken for this one's.
if (Test-Path $nsis) {
    Get-ChildItem $nsis -File | Where-Object { $_.Name -match '\.(exe|sig)$' -or $_.Name -in 'latest.json', 'release-notes.md' } | Remove-Item
}
$noUpdaterArtifacts = Join-Path ([IO.Path]::GetTempPath()) 'konak-release-build.json'
[IO.File]::WriteAllText($noUpdaterArtifacts, '{ "bundle": { "createUpdaterArtifacts": false } }', [Text.UTF8Encoding]::new($false))
$savedPassword = $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD
foreach ($v in 'TAURI_SIGNING_PRIVATE_KEY', 'TAURI_SIGNING_PRIVATE_KEY_PATH', 'TAURI_SIGNING_PRIVATE_KEY_PASSWORD') {
    Remove-Item "Env:$v" -ErrorAction SilentlyContinue
}
Push-Location $app
# Windows PowerShell turns a native tool's stderr lines into errors when the output is redirected; the exit code decides.
$ErrorActionPreference = 'Continue'
try {
    npm run tauri build -- --config $noUpdaterArtifacts
    if ($LASTEXITCODE -ne 0) { throw "tauri build failed ($LASTEXITCODE)" }
} finally {
    Pop-Location
    $ErrorActionPreference = 'Stop'
    Remove-Item $noUpdaterArtifacts -ErrorAction SilentlyContinue
}

$installerName = "Konak_${version}_x64-setup.exe"
$installer = Join-Path $nsis $installerName
$sigFile = "$installer.sig"
if (-not (Test-Path $installer)) { throw "Build output missing: $installer" }

# ---- Sign, in its own small step ------------------------------------------------------------------------------

$password = $savedPassword
if (-not $password) {
    $secure = Read-Host -AsSecureString "Password of the updater key"
    $password = [Net.NetworkCredential]::new('', $secure).Password
}
if (-not $password) { throw 'The release key must have a password.' }
$env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = $password
Push-Location $app
$ErrorActionPreference = 'Continue'
try {
    npm run tauri -- signer sign --private-key-path $KeyFile --app-version $version $installer
    if ($LASTEXITCODE -ne 0) { throw "signing failed ($LASTEXITCODE)" }
} finally {
    Pop-Location
    $ErrorActionPreference = 'Stop'
    Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD -ErrorAction SilentlyContinue
    if ($savedPassword) { $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = $savedPassword }
    $password = $null
}
if (-not (Test-Path $sigFile)) { throw "Signature missing: $sigFile" }

# ---- Verify the signature as Konak will, and write latest.json ------------------------------------------------

$signature = (Get-Content $sigFile -Raw).Trim()
$signedBy = Get-KeyId $signature
if ($signedBy -ne $releaseKeyId) { throw "The installer was signed with key $signedBy, not the release key $releaseKeyId. Do not publish it." }
Push-Location $crate
$ErrorActionPreference = 'Continue'
try {
    $comment = cargo run --quiet --example verify_update -- $updater.pubkey $installer $sigFile
    if ($LASTEXITCODE -ne 0) { throw "The signature does not verify against the release key. Do not publish it." }
} finally {
    Pop-Location
    $ErrorActionPreference = 'Stop'
}
$fields = @("$comment".Trim() -split "`t")
if ($fields -notcontains "file:$installerName" -or $fields -notcontains "version:$version") {
    throw "The signature names '$comment', not file:$installerName and version:$version. Do not publish it."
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
$utf8 = [Text.UTF8Encoding]::new($false)
$latest = Join-Path $nsis 'latest.json'
[IO.File]::WriteAllText($latest, ($manifest | ConvertTo-Json -Depth 5), $utf8)

$hash = (Get-FileHash $installer -Algorithm SHA256).Hash.ToLower()
$notesFile = Join-Path $nsis 'release-notes.md'
[IO.File]::WriteAllText($notesFile, "$section`n`n**SHA-256** of ``$installerName``: ``$hash```n", $utf8)

Write-Host ""
Write-Host "Konak $version built and signed with the release key $signedBy; the signature verifies ($comment)."
Write-Host "  $installer"
Write-Host "  SHA-256 $hash"
Write-Host "  $latest"
Write-Host "  $notesFile"
Write-Host ""
Write-Host "Publish (after a last check; this makes the release public):"
Write-Host "  git tag $tag; git push origin $tag"
Write-Host "  gh release create $tag `"$installer`" `"$latest`" --title `"Konak $version`" --notes-file `"$notesFile`""
