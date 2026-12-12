# Puts the Windows binaries Konak bundles into src-tauri/resources/bin (git-ignored):
#  - caddy.exe and its LICENSE: Caddy v2.11.9 from the official release, SHA-512 checked against the release checksums.
#  - mdns-responder.exe: built from app/mdns-responder.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$bin = Join-Path $root 'src-tauri\resources\bin'
New-Item -ItemType Directory -Force $bin | Out-Null

$v = '2.11.9'
$zipName = "caddy_${v}_windows_amd64.zip"
$base = "https://github.com/caddyserver/caddy/releases/download/v$v"
$tmp = Join-Path $env:TEMP "konak-caddy-$v"
New-Item -ItemType Directory -Force $tmp | Out-Null
Invoke-WebRequest "$base/$zipName" -OutFile "$tmp\$zipName"
Invoke-WebRequest "$base/caddy_${v}_checksums.txt" -OutFile "$tmp\checksums.txt"
$expected = (Select-String -Path "$tmp\checksums.txt" -Pattern ([regex]::Escape($zipName))).Line.Split(' ')[0]
$actual = (Get-FileHash "$tmp\$zipName" -Algorithm SHA512).Hash.ToLower()
if ($expected -ne $actual) { throw "caddy checksum mismatch" }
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
