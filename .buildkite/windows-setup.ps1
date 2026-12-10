# Dot-sourced by the Windows steps. The Elastic CI Stack agent runs each job on
# a fresh instance with Git and Chocolatey but no compiler, so this installs the
# MSVC build tools and the Rust toolchain named in Cargo.toml.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

function Invoke-Native {
    param([string]$Command, [string[]]$Arguments)
    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Command exited with $LASTEXITCODE." }
}

$toolchain = (Select-String -Path Cargo.toml -Pattern '^rust-version = "([^"]+)"').Matches[0].Groups[1].Value
if (-not $toolchain) { throw 'No rust-version in Cargo.toml.' }

Write-Output '--- :windows: MSVC build tools'
Invoke-Native choco @('install', '-y', '--no-progress', 'visualstudio2022-workload-vctools')

Write-Output "--- :rust: Toolchain $toolchain"
$rustup = Join-Path $env:TEMP 'rustup-init.exe'
Invoke-WebRequest -UseBasicParsing -Uri 'https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-msvc/rustup-init.exe' -OutFile $rustup
Invoke-Native $rustup @('-y', '--no-modify-path', '--profile', 'minimal', '--default-toolchain', $toolchain)
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
# aws-lc-sys assembles with NASM, which isn't installed; use its prebuilt objects.
$env:AWS_LC_SYS_PREBUILT_NASM = '1'
