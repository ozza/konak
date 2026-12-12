# Puts the Windows binaries Konak bundles into src-tauri/resources/bin (git-ignored):
#  - caddy.exe and its LICENSE: Caddy v2.11.9 from the official release. Its SHA-512 is pinned here (a new
#    Caddy version means a new hash, taken from the release's checksums file) and must also match that file.
#  - mdns-responder.exe: built from app/mdns-responder.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$bin = Join-Path $root 'src-tauri\resources\bin'
New-Item -ItemType Directory -Force $bin | Out-Null

$v = '2.11.9'
$pinned = '98753d5d42650383d00619ac70917a217141f9e92314185bf6c1b8b439cfcfdf8393da0ebb4675c8cb3b23d29a19aabe99dc5aca64fa1bfc3a1ba22509b06871'
$zipName = "caddy_${v}_windows_amd64.zip"
$base = "https://github.com/caddyserver/caddy/releases/download/v$v"
$tmp = Join-Path $env:TEMP "konak-caddy-$v"
New-Item -ItemType Directory -Force $tmp | Out-Null
Invoke-WebRequest "$base/$zipName" -OutFile "$tmp\$zipName"
Invoke-WebRequest "$base/caddy_${v}_checksums.txt" -OutFile "$tmp\checksums.txt"
$expected = (Select-String -Path "$tmp\checksums.txt" -Pattern ([regex]::Escape($zipName))).Line.Split(' ')[0]
$actual = (Get-FileHash "$tmp\$zipName" -Algorithm SHA512).Hash.ToLower()
if ($expected -ne $actual) { throw "caddy checksum mismatch" }
# The checksums file comes from the same host as the zip: the pinned hash is what holds.
if ($actual -ne $pinned) { throw "caddy zip does not match the hash pinned in prepare-bins.ps1" }
Expand-Archive "$tmp\$zipName" -DestinationPath $tmp -Force
Copy-Item "$tmp\caddy.exe" $bin -Force
# Its licence goes into THIRD-PARTY-NOTICES.txt (scripts/notices.mjs).
Copy-Item "$tmp\LICENSE" (Join-Path $bin 'caddy-LICENSE') -Force

$crate = Join-Path $root 'mdns-responder'
# cargo reports progress on stderr, which Windows PowerShell 5.1 turns into errors under 'Stop'.
$ErrorActionPreference = 'Continue'
# The C runtime is linked in: a clean Windows has no VCRUNTIME140.dll (konak.exe gets the same from
# tauri-build). Only for this build, so other cargo runs in this shell are not affected.
$env:RUSTFLAGS = '-C target-feature=+crt-static'
cargo build --release --quiet --manifest-path "$crate\Cargo.toml"
$built = $LASTEXITCODE
Remove-Item Env:RUSTFLAGS
if ($built -ne 0) { throw "mdns-responder build failed" }
$ErrorActionPreference = 'Stop'
$exe = "$crate\target\release\mdns-responder.exe"
if ([IO.File]::ReadAllText($exe, [Text.Encoding]::ASCII) -match '(?i)vcruntime140\.dll') { throw "mdns-responder.exe still needs VCRUNTIME140.dll" }
Copy-Item $exe $bin -Force
# The licence notices of what the installer ships (needs `npm install` and the files above).
node (Join-Path $PSScriptRoot 'notices.mjs')
if ($LASTEXITCODE -ne 0) { throw "notices.mjs failed" }
Get-ChildItem $bin | Select-Object Name, Length
