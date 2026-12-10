# Release / Signed artifacts' Windows build: builds nativelink.exe with a
# static CRT, packages and tests it as GitHub did, and leaves the unsigned zip
# as an artifact of nativelink-deploy's release build, which signs it.
. .buildkite/windows-setup.ps1

$tag = $env:NL_TAG
if ($tag -notmatch '^v\d+\.\d+\.\d+$') { throw "Not a release tag: $tag" }
Invoke-Native git @('fetch', '--no-tags', '--quiet', 'origin', "+refs/tags/${tag}:refs/tags/$tag")
if ((git rev-parse "$tag^{commit}") -ne (git rev-parse HEAD)) { throw "$tag doesn't point at HEAD." }
$asset = "nativelink-$($tag.Substring(1))-x86_64-pc-windows-msvc"

# No VCRUNTIME140.dll needed on clean Windows Server Core hosts.
$env:RUSTFLAGS = '-C target-feature=+crt-static'
$env:CARGO_PROFILE_RELEASE_STRIP = 'true'

Write-Output '--- :rust: Building nativelink.exe'
Invoke-Native cargo @('build', '--locked', '--bin', 'nativelink', '--release')

$stage = Join-Path $env:TEMP 'stage-win'
New-Item -ItemType Directory -Force -Path $stage, dist | Out-Null
Copy-Item target/release/nativelink.exe, LICENSE, README.md -Destination $stage
Compress-Archive -Force -Path "$stage/*" -DestinationPath "dist/$asset.zip"

Write-Output "+++ :windows: Testing $asset"
$check = Join-Path $env:TEMP 'check-win'
Expand-Archive -Force -Path "dist/$asset.zip" -DestinationPath $check
$dumpbin = Get-ChildItem -Recurse -Filter dumpbin.exe -ErrorAction SilentlyContinue `
    -Path "${env:ProgramFiles(x86)}\Microsoft Visual Studio", "$env:ProgramFiles\Microsoft Visual Studio" |
    Where-Object { $_.FullName -match 'Hostx64\\x64\\dumpbin\.exe$' } | Select-Object -First 1
if (-not $dumpbin) { throw 'No dumpbin.exe to check the CRT linkage.' }
$imports = & $dumpbin.FullName /dependents "$check/nativelink.exe" | Out-String
if ($LASTEXITCODE -ne 0) { throw "dumpbin exited with $LASTEXITCODE." }
Write-Output $imports
if ($imports -match 'VCRUNTIME140|MSVCP140|ucrtbase|api-ms-win-crt-') {
    throw 'The binary imports the MSVC CRT DLLs.'
}
# With no config it prints its usage and exits 2: that proves it loads.
# Windows PowerShell turns redirected stderr into errors, which Stop would throw.
$ErrorActionPreference = 'Continue'
$out = & "$check/nativelink.exe" 2>&1 | Out-String
$ErrorActionPreference = 'Stop'
Write-Output $out
if ($out -notmatch 'Usage: nativelink') { throw "The packaged binary didn't start." }
$global:LASTEXITCODE = 0
