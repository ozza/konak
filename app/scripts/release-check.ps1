<#
Developer tool, not part of the app: checks every image of every catalog definition against its registry.
 - the pinned digest still exists (HEAD /v2/<repo>/manifests/<digest>), and
 - when the definition authors a version for the image, the image's version is that one or a more precise one
   of it ("12.4" matches 12.4.1, not 12.40): the config label org.opencontainers.image.version, else the version
   variable an official image sets (PG_VERSION, VALKEY_VERSION, ...); for an image with neither, the tag in
   the reference must match (reported as not verified against the image), and
 - every VOLUME the image config declares is a bind target of a declared storage variable of that service
   (equal to one, or inside one). An uncovered VOLUME would become an anonymous volume and be lost.
   The image's User is printed for information.
Exit code 1 on a missing digest, a version mismatch or an anonymous volume. Makes network calls to public registries
(Docker Hub, GHCR, Codeberg) with anonymous tokens; touches no distro.
The definitions come from the Rust side (the ignored test `print_catalog_images`), so the catalog and this
script cannot drift.
It checks ALL embedded definitions, old ones included: published definitions stay in the catalog (an
install on an old revision still needs its update path, and revisions.lock never drops a line).
#>
param(
    # Check the test catalog under src/testdata/catalog instead of the real one (it holds a definition
    # with an uncovered VOLUME and placeholder digests, so the run is expected to fail).
    [switch]$TestCatalog
)
$ErrorActionPreference = 'Stop'
$crate = Join-Path $PSScriptRoot '..\src-tauri'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$accept = 'application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.docker.distribution.manifest.v2+json'

Push-Location $crate
try {
    if ($TestCatalog) { $env:KONAK_TEST_CATALOG = '1' } else { Remove-Item Env:KONAK_TEST_CATALOG -ErrorAction SilentlyContinue }
    $out = & cargo test --lib print_catalog_images -- --ignored --nocapture
    if ($LASTEXITCODE -ne 0) { throw "cargo test failed ($LASTEXITCODE)" }
} finally { Pop-Location }

# KONAK-IMAGE <id> <rev> <service> <image[:tag]@sha256:...> <authored version or -> <bind targets, comma-separated, or ->
$rows = foreach ($line in $out) {
    if ($line -match '^KONAK-IMAGE (\S+) (\d+) (\S+) (\S+)@(sha256:[0-9a-f]{64}) (\S+) (\S+)$') {
        $id = $Matches[1]; $rev = $Matches[2]; $service = $Matches[3]; $ref = $Matches[4]; $digest = $Matches[5]; $version = $Matches[6]
        $targets = if ($Matches[7] -eq '-') { @() } else { $Matches[7].Split(',') }
        $repoRef = if ($ref -match '^(.*):[^/:]+$') { $Matches[1] } else { $ref }
        [pscustomobject]@{ Id = $id; Rev = $rev; Service = $service; Targets = $targets; Ref = $ref; RepoRef = $repoRef; Digest = $digest; Version = $version }
    }
}
$unparsed = @($out | Where-Object { $_ -like 'KONAK-IMAGE *' -and $_ -notmatch '^KONAK-IMAGE (\S+) (\d+) (\S+) (\S+)@(sha256:[0-9a-f]{64}) (\S+) (\S+)$' })
if ($unparsed) { throw "KONAK-IMAGE lines the script cannot parse (format drift):`n$($unparsed -join "`n")" }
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

# A header of an error response. PowerShell 7 answers with HttpResponseHeaders, which has no indexer.
function Get-ErrorHeader($headers, [string]$name) {
    $v = $headers[$name]
    if (-not $v) { try { $v = @($headers.GetValues($name))[0] } catch { $v = $null } }
    return $v
}

# Sends a request to a registry, answering one 401 challenge with an anonymous token.
function Invoke-Registry([string]$method, [string]$uri, [string]$acceptHeader, [string]$challenge) {
    $headers = @{}
    if ($acceptHeader) { $headers['Accept'] = $acceptHeader }
    if ($challenge) { $headers['Authorization'] = 'Bearer ' + (Get-Token $challenge) }
    try {
        $resp = Invoke-WebRequest -UseBasicParsing -Method $method -Uri $uri -Headers $headers -MaximumRedirection 0
        # The raw bytes too: a body is checked against its digest byte for byte.
        $bytes = if ($resp.RawContentStream) { $resp.RawContentStream.ToArray() } else { $null }
        return [pscustomobject]@{ Status = [int]$resp.StatusCode; Body = $resp.Content; Bytes = $bytes; Challenge = $challenge; Location = @($resp.Headers['Location'])[0] }
    } catch {
        $resp = $_.Exception.Response
        if ($null -eq $resp) { throw }
        $status = [int]$resp.StatusCode
        if ($status -eq 401 -and -not $challenge) {
            $asked = Get-ErrorHeader $resp.Headers 'WWW-Authenticate'
            if (-not $asked) { throw "401 without a WWW-Authenticate header: $uri" }
            return Invoke-Registry $method $uri $acceptHeader $asked
        }
        if ($status -ge 300 -and $status -lt 400) {
            return [pscustomobject]@{ Status = $status; Body = $null; Challenge = $challenge; Location = Get-ErrorHeader $resp.Headers 'Location' }
        }
        return [pscustomobject]@{ Status = $status; Body = $null; Challenge = $challenge }
    }
}

# Throws unless the SHA-256 of $bytes is $digest (`sha256:<hex>`): a registry or CDN that sends other
# bytes than the digest names is never trusted.
function Test-Digest([byte[]]$bytes, [string]$digest, [string]$what) {
    if ($digest -notmatch '^sha256:[0-9a-f]{64}$') { throw "$what : not a sha256 digest: $digest" }
    if ($null -eq $bytes) { throw "$what : no body to check against $digest" }
    $sha = [Security.Cryptography.SHA256]::Create()
    try { $hex = -join ($sha.ComputeHash($bytes) | ForEach-Object { $_.ToString('x2') }) } finally { $sha.Dispose() }
    if ("sha256:$hex" -ne $digest) { throw "$what : body hashes to sha256:$hex, not $digest" }
}

# Self-test of the digest check: the SHA-256 of "abc", and a mismatch.
$abc = [Text.Encoding]::ASCII.GetBytes('abc')
Test-Digest $abc 'sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad' 'self-test'
$caught = $false
try { Test-Digest $abc ('sha256:' + ('0' * 64)) 'self-test' } catch { $caught = $true }
if (-not $caught) { throw 'Test-Digest self-test failed: a wrong digest passed' }

function Get-ManifestJson($img, [string]$reference) {
    $uri = "https://$($img.Registry)/v2/$($img.Repo)/manifests/$reference"
    $r = Invoke-Registry 'GET' $uri $accept $null
    if ($r.Status -ne 200) { throw "manifest $reference returned $($r.Status)" }
    # Fetched by digest (every caller here does): the body must be what the digest names.
    if ($reference -like 'sha256:*') { Test-Digest $r.Bytes $reference "manifest $reference" }
    $text = if ($r.Body -is [byte[]]) { [Text.Encoding]::UTF8.GetString($r.Body) } else { $r.Body }
    return @{ Json = ($text | ConvertFrom-Json); Challenge = $r.Challenge }
}

# The image config (the `config` object of the config blob) of the linux/amd64 image at a digest.
function Get-ImageConfig($img, [string]$digest) {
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
        $cdn = Invoke-WebRequest -UseBasicParsing -Uri $r.Location
        $r = [pscustomobject]@{ Status = 200; Body = $cdn.Content; Bytes = $cdn.RawContentStream.ToArray() }
    }
    if ($r.Status -ne 200) { throw "config blob returned $($r.Status)" }
    Test-Digest $r.Bytes $doc.config.digest "config blob of $digest"
    $body = if ($r.Body -is [byte[]]) { [Text.Encoding]::UTF8.GetString($r.Body) } else { $r.Body }
    return ($body | ConvertFrom-Json).config
}

# The image config label org.opencontainers.image.version; $null when the image has none.
function Get-VersionLabel($config) {
    if ($null -eq $config.Labels) { return $null }
    return $config.Labels.'org.opencontainers.image.version'
}

# The image's version and where it came from: the label org.opencontainers.image.version, else the version
# variable official images set in their environment instead (postgres PG_VERSION, valkey VALKEY_VERSION,
# redis REDIS_VERSION, nextcloud NEXTCLOUD_VERSION: <last part of the repo name>_VERSION, PG_ for postgres).
function Get-ImageVersion($config, [string]$repo) {
    $label = Get-VersionLabel $config
    if ($label) { return @($label, 'label') }
    $base = ($repo -split '/')[-1].ToUpper() -replace '[^A-Z0-9]', '_'
    $names = @("${base}_VERSION") + $(if ($base -eq 'POSTGRES') { @('PG_VERSION') } else { @() })
    foreach ($e in @($config.Env)) {
        foreach ($n in $names) {
            if ($e -like "$n=*") { return @($e.Substring($n.Length + 1), $n) }
        }
    }
    return @($null, $null)
}

# Whether an image's version is the authored one or a more precise one of it: "12.4" matches 12.4, 12.4.1 and
# 12.4-alpine, not 12.40.
function Test-VersionMatch([string]$actual, [string]$authored) {
    $a = $actual.TrimStart('v'); $w = $authored.TrimStart('v')
    return ($a -eq $w) -or ($a.Length -gt $w.Length -and $a.StartsWith($w) -and '.-+'.Contains([string]$a[$w.Length]))
}

# The VOLUME paths of an image config, normalised (no trailing slash).
function Get-ImageVolumes($config) {
    if ($null -eq $config.Volumes) { return @() }
    return @($config.Volumes.PSObject.Properties.Name | ForEach-Object { if ($_.Length -gt 1) { $_.TrimEnd('/') } else { $_ } })
}

# A VOLUME path is covered when a bind target equals it or is a parent of it.
function Test-VolumeCovered([string]$volume, [string[]]$targets) {
    foreach ($t in $targets) {
        $t = if ($t.Length -gt 1) { $t.TrimEnd('/') } else { $t }
        if ($volume -eq $t -or $t -eq '/' -or $volume.StartsWith($t + '/')) { return $true }
    }
    return $false
}

# Self-test of the coverage rule, so a change to it cannot pass silently.
foreach ($case in @(
    @('/data', @('/data'), $true), @('/data', @('/database'), $false), @('/database', @('/data'), $false),
    @('/data/x', @('/data'), $true), @('/data', @('/data/'), $true), @('/data', @('/'), $true), @('/data', @(), $false)
)) {
    if ((Test-VolumeCovered $case[0] $case[1]) -ne $case[2]) { throw "Test-VolumeCovered self-test failed for $($case[0]) vs $($case[1] -join ',')" }
}

foreach ($case in @(
    @('12.4', '12.4', $true), @('12.4.1', '12.4', $true), @('v12.4-alpine', '12.4', $true), @('12.40', '12.4', $false),
    @('14.19', '14', $true), @('140', '14', $false), @('9.1.2', '9.1.2', $true), @('9.1', '9.1.2', $false)
)) {
    if ((Test-VersionMatch $case[0] $case[1]) -ne $case[2]) { throw "Test-VersionMatch self-test failed for $($case[0]) vs $($case[1])" }
}

$failed = 0
$anonymous = @()
$seen = @{}
foreach ($row in $rows) {
    $key = "$($row.Id)|$($row.Rev)|$($row.Service)|$($row.Ref)|$($row.Digest)"
    if ($seen.ContainsKey($key)) { continue }
    $seen[$key] = $true
    $name = "$($row.Id) r$($row.Rev) $($row.Service) $($row.Ref)"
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
        $config = Get-ImageConfig $img $row.Digest
        $problems = @()
        $note = 'digest exists'
        if ($row.Version -eq '-') {
            $note += ' (no authored version)'
        } else {
            $found, $source = Get-ImageVersion $config $img.Repo
            $tagOf = if ($row.Ref -match ':([^/:]+)$') { $Matches[1] } else { $null }
            if (-not $found) {
                # Nothing in the image says its version: the definition must at least agree with itself.
                if ($tagOf -and (Test-VersionMatch $tagOf $row.Version)) {
                    $note += ", no version in the image; tag $tagOf matches $($row.Version)"
                } else {
                    $problems += "no version in the image, and the tag $tagOf is not $($row.Version)"
                }
            } elseif (Test-VersionMatch $found $row.Version) {
                $note += ", version $found ($source) matches $($row.Version)"
            } else {
                $problems += "version $found ($source) is not $($row.Version)"
            }
        }
        $volumes = Get-ImageVolumes $config
        foreach ($v in $volumes) {
            if (-not (Test-VolumeCovered $v $row.Targets)) { $problems += "anonymous volume $v (service $($row.Service) binds no declared storage there)" }
        }
        $user = if ($config.User) { $config.User } else { 'image default' }
        $note += "; user $user; volumes " + $(if ($volumes) { $volumes -join ',' } else { 'none' })
        if ($problems) {
            Write-Host "FAIL  $name : $($problems -join '; ') [$note]"
            if ($problems -match '^anonymous volume') { $anonymous += $name }
            $failed++
        } else {
            Write-Host "OK    $name : $note"
        }
    } catch {
        Write-Host "FAIL  $name : $($_.Exception.Message)"
        $failed++
    }
}
if ($TestCatalog) {
    Write-Host 'Test catalog: the demo rows are expected to fail (placeholder digests, example.test).'
    Write-Host "Anonymous-volume failures: $(if ($anonymous) { $anonymous -join '; ' } else { 'NONE (the check is broken)' })"
    if (-not $anonymous) { $failed++ }
}
if ($failed -gt 0) { Write-Host "$failed image(s) failed"; exit 1 }
Write-Host 'all images ok'
