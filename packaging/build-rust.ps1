[CmdletBinding()]
param(
    [string]$ToolPath,
    [string]$OutputDirectory
)

$ErrorActionPreference = 'Stop'
$repository = Split-Path -Parent $PSScriptRoot
$target = 'x86_64-pc-windows-msvc'
$targetDirectory = Join-Path $repository 'target'
$output = if ($OutputDirectory) {
    $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
} else {
    Join-Path $repository 'artifacts\inno-rust'
}
$definition = Join-Path $PSScriptRoot 'inno\AgentBridge-Rust.iss'

if (!$ToolPath) {
    $compiler = Get-Command ISCC.exe -ErrorAction SilentlyContinue
    $ToolPath = $compiler.Source
    if (!$ToolPath) {
        $ToolPath = @('ProgramFiles', 'ProgramFilesX86', 'LocalApplicationData') |
            ForEach-Object {
                $base = [Environment]::GetFolderPath($_)
                if ($base) {
                    if ($_ -eq 'LocalApplicationData') { $base = Join-Path $base 'Programs' }
                    Join-Path $base 'Inno Setup 6\ISCC.exe'
                }
            } |
            Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } |
            Select-Object -First 1
    }
}
if (!$ToolPath -or !(Test-Path -LiteralPath $ToolPath -PathType Leaf)) {
    throw 'ISCC.exe was not found. Install Inno Setup 6 or pass -ToolPath.'
}
$ToolPath = (Resolve-Path -LiteralPath $ToolPath).Path

$previousFlags = $env:CARGO_ENCODED_RUSTFLAGS
$previousExe = $env:AGENTBRIDGE_RUST_EXE
$previousOutput = $env:AGENTBRIDGE_RUST_OUTPUT
$previousVersion = $env:AGENTBRIDGE_RUST_VERSION
Push-Location -LiteralPath $repository
try {
    $metadata = & cargo metadata --locked --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { throw "Could not read Cargo metadata. Exit code $LASTEXITCODE." }
    $package = ($metadata | ConvertFrom-Json).packages | Where-Object name -eq 'agentbridge-rust'
    $env:CARGO_ENCODED_RUSTFLAGS = @('-C', 'target-feature=+crt-static') -join [char]31
    & cargo build --locked --release --target $target --target-dir $targetDirectory --bin agentbridge
    if ($LASTEXITCODE -ne 0) { throw "Rust build failed with exit code $LASTEXITCODE." }

    New-Item -ItemType Directory -Path $output -Force | Out-Null
    $env:AGENTBRIDGE_RUST_EXE = Join-Path $targetDirectory "$target\release\agentbridge.exe"
    $env:AGENTBRIDGE_RUST_OUTPUT = $output
    $env:AGENTBRIDGE_RUST_VERSION = $package.version
    & $ToolPath $definition
    if ($LASTEXITCODE -ne 0) { throw "Inno Setup failed with exit code $LASTEXITCODE." }
}
finally {
    Pop-Location
    $env:CARGO_ENCODED_RUSTFLAGS = $previousFlags
    $env:AGENTBRIDGE_RUST_EXE = $previousExe
    $env:AGENTBRIDGE_RUST_OUTPUT = $previousOutput
    $env:AGENTBRIDGE_RUST_VERSION = $previousVersion
}

Get-Item -LiteralPath (Join-Path $output 'AgentBridge-Rust-Setup-win-x64.exe')
