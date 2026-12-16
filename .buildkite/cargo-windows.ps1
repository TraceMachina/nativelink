# CI / Cargo's Windows job: build, nextest, doctests and the schema export, as
# .buildkite/cargo.sh does on Linux.
. .buildkite/windows-setup.ps1
$env:RUSTFLAGS = '-Dwarnings'

$nextest = Join-Path $env:TEMP 'nextest.zip'
Invoke-WebRequest -UseBasicParsing -Uri 'https://get.nexte.st/latest/windows' -OutFile $nextest
Expand-Archive -Force -Path $nextest -DestinationPath "$env:USERPROFILE\.cargo\bin"

Write-Output '--- :rust: Build'
Invoke-Native cargo @('build', '--all', '--profile=smol')

Write-Output '--- :azure: Azurite'
Invoke-Native choco @('install', '-y', '--no-progress', 'nodejs-lts')
$env:Path = "$env:ProgramFiles\nodejs;$env:APPDATA\npm;$env:Path"
Invoke-Native npm @('install', '--global', 'pnpm@11.22.0')
Push-Location nativelink-store/tests/azurite_runner
Invoke-Native pnpm @('install', '--frozen-lockfile')
Invoke-Native pnpm @('run', 'test')
Pop-Location

Write-Output '+++ :rust: Test'
Invoke-Native cargo @('nextest', 'run', '--workspace', '--cargo-profile=smol', '--no-fail-fast')

Write-Output '+++ :rust: Doctests'
Invoke-Native cargo @('test', '--workspace', '--exclude', 'nativelink-proto', '--doc', '--profile=smol')

Write-Output '+++ :rust: Schema export'
Invoke-Native cargo @('run', '--bin', 'build-schema', '--features', 'dev-schema', '--package', 'nativelink-config')
