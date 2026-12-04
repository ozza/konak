<#
Developer tool, not part of the app: checks every image of every catalog definition against its registry.
 - the pinned digest still exists (HEAD /v2/<repo>/manifests/<digest>), and
 - when the definition authors a version for the image, the image config label
   org.opencontainers.image.version starts with it (an image without that label is reported, not failed).
Exit code 1 on a missing digest or a version mismatch. Makes network calls to public registries
(Docker Hub, GHCR, Codeberg) with anonymous tokens; touches no distro.
The definitions come from the Rust side (the ignored test `print_catalog_images`), so the catalog and this
script cannot drift.
It checks ALL embedded definitions, old ones included: published definitions stay in the catalog (an
install on an old revision still needs its update path, and revisions.lock never drops a line).
#>
$ErrorActionPreference = 'Stop'
$crate = Join-Path $PSScriptRoot '..\src-tauri'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$accept = 'application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.docker.distribution.manifest.v2+json'

Push-Location $crate
try {
    $out = & cargo test --lib print_catalog_images -- --ignored --nocapture
    if ($LASTEXITCODE -ne 0) { throw "cargo test failed ($LASTEXITCODE)" }
} finally { Pop-Location }

# KONAK-IMAGE <id> <rev> <image[:tag]@sha256:...> <authored version or ->
$rows = foreach ($line in $out) {
    if ($line -match '^KONAK-IMAGE (\S+) (\d+) (\S+)@(sha256:[0-9a-f]{64}) (\S+)$') {
        $id = $Matches[1]; $rev = $Matches[2]; $ref = $Matches[3]; $digest = $Matches[4]; $version = $Matches[5]
        $repoRef = if ($ref -match '^(.*):[^/:]+$') { $Matches[1] } else { $ref }
        [pscustomobject]@{ Id = $id; Rev = $rev; Ref = $ref; RepoRef = $repoRef; Digest = $digest; Version = $version }
    }
}
if (-not $rows) { throw 'no images found in the catalog output' }

$tokens = @{}

function Split-Image([string]$repoRef) {
    $parts = $repoRef.Split('/', 2)
    $host_ = $parts[0]; $path = $parts[1]
    $registry = if ($host_ -eq 'docker.io') { 'registry-1.docker.io' } else { $host_ }
    [pscustomobject]@{ Registry = $registry; Repo = $path }
}

function Get-Token([string]$challenge) {
    if ($tokens.ContainsKey($challenge)) { return $tokens[$challenge] }
    if ($challenge -notmatch 'realm="([^"]+)"') { throw "no realm in: $challenge" }
    $uri = $Matches[1]
    $q = @()
    if ($challenge -match 'service="([^"]+)"') { $q += 'service=' + [uri]::EscapeDataString($Matches[1]) }
    if ($challenge -match 'scope="([^"]+)"') { $q += 'scope=' + [uri]::EscapeDataString($Matches[1]) }
    $r = Invoke-RestMethod -UseBasicParsing -Uri ($uri + '?' + ($q -join '&'))
    $t = if ($r.token) { $r.token } else { $r.access_token }
    $tokens[$challenge] = $t
    return $t
}

# Sends a request to a registry, answering one 401 challenge with an anonymous token.
function Invoke-Registry([string]$method, [string]$uri, [string]$acceptHeader, [string]$challenge) {
    $headers = @{}
    if ($acceptHeader) { $headers['Accept'] = $acceptHeader }
    if ($challenge) { $headers['Authorization'] = 'Bearer ' + (Get-Token $challenge) }
    try {
        $resp = Invoke-WebRequest -UseBasicParsing -Method $method -Uri $uri -Headers $headers -MaximumRedirection 0
        return [pscustomobject]@{ Status = [int]$resp.StatusCode; Body = $resp.Content; Challenge = $challenge; Location = $resp.Headers['Location'] }
    } catch {
        $resp = $_.Exception.Response
        if ($null -eq $resp) { throw }
        $status = [int]$resp.StatusCode
        if ($status -eq 401 -and -not $challenge) {
            return Invoke-Registry $method $uri $acceptHeader ($resp.Headers['WWW-Authenticate'])
        }
        if ($status -ge 300 -and $status -lt 400) {
            return [pscustomobject]@{ Status = $status; Body = $null; Challenge = $challenge; Location = $resp.Headers['Location'] }
        }
        return [pscustomobject]@{ Status = $status; Body = $null; Challenge = $challenge }
    }
}

function Get-ManifestJson($img, [string]$reference) {
    $uri = "https://$($img.Registry)/v2/$($img.Repo)/manifests/$reference"
    $r = Invoke-Registry 'GET' $uri $accept $null
    if ($r.Status -ne 200) { throw "manifest $reference returned $($r.Status)" }
    $text = if ($r.Body -is [byte[]]) { [Text.Encoding]::UTF8.GetString($r.Body) } else { $r.Body }
    return @{ Json = ($text | ConvertFrom-Json); Challenge = $r.Challenge }
}

# The image config label org.opencontainers.image.version; $null when the image has none.
function Get-VersionLabel($img, [string]$digest) {
    $m = Get-ManifestJson $img $digest
    $doc = $m.Json
    if ($doc.manifests) {
        $pick = $doc.manifests | Where-Object { $_.platform.os -eq 'linux' -and $_.platform.architecture -eq 'amd64' } | Select-Object -First 1
        if (-not $pick) { throw 'no linux/amd64 manifest in the index' }
        $doc = (Get-ManifestJson $img $pick.digest).Json
    }
    $blob = "https://$($img.Registry)/v2/$($img.Repo)/blobs/$($doc.config.digest)"
    $r = Invoke-Registry 'GET' $blob $null $m.Challenge
    if ($r.Status -ge 300 -and $r.Status -lt 400) {
        # Registries redirect blobs to a CDN, which must not get the registry token.
        $r = [pscustomobject]@{ Status = 200; Body = (Invoke-WebRequest -UseBasicParsing -Uri $r.Location).Content }
    }
    if ($r.Status -ne 200) { throw "config blob returned $($r.Status)" }
    $body = if ($r.Body -is [byte[]]) { [Text.Encoding]::UTF8.GetString($r.Body) } else { $r.Body }
    $cfg = $body | ConvertFrom-Json
    $labels = $cfg.config.Labels
    if ($null -eq $labels) { return $null }
    return $labels.'org.opencontainers.image.version'
}

$failed = 0
$seen = @{}
foreach ($row in $rows) {
    $key = "$($row.Id)|$($row.Rev)|$($row.Ref)|$($row.Digest)"
    if ($seen.ContainsKey($key)) { continue }
    $seen[$key] = $true
    $name = "$($row.Id) r$($row.Rev) $($row.Ref)"
    try {
        $img = Split-Image $row.RepoRef
        $uri = "https://$($img.Registry)/v2/$($img.Repo)/manifests/$($row.Digest)"
        $head = Invoke-Registry 'HEAD' $uri $accept $null
        if ($head.Status -ge 500) {
            Start-Sleep -Seconds 3
            $head = Invoke-Registry 'HEAD' $uri $accept $null
        }
        if ($head.Status -ge 500) {
            Write-Host "FAIL  $name : registry error (HTTP $($head.Status))"
            $failed++
            continue
        }
        if ($head.Status -ne 200) {
            Write-Host "FAIL  $name : digest missing (HTTP $($head.Status))"
            $failed++
            continue
        }
        if ($row.Version -eq '-') {
            Write-Host "OK    $name : digest exists (no authored version)"
            continue
        }
        $label = Get-VersionLabel $img $row.Digest
        if (-not $label) {
            Write-Host "OK    $name : digest exists, no version label (authored $($row.Version))"
        } elseif ($label.TrimStart('v').StartsWith($row.Version.TrimStart('v'))) {
            Write-Host "OK    $name : digest exists, version $label matches $($row.Version)"
        } else {
            Write-Host "FAIL  $name : version label $label does not start with $($row.Version)"
            $failed++
        }
    } catch {
        Write-Host "FAIL  $name : $($_.Exception.Message)"
        $failed++
    }
}
if ($failed -gt 0) { Write-Host "$failed image(s) failed"; exit 1 }
Write-Host 'all images ok'
