[CmdletBinding()]
param(
    [ValidateSet('x86_64-pc-windows-msvc', 'aarch64-pc-windows-msvc')]
    [string]$Target = 'x86_64-pc-windows-msvc'
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if ($env:OS -ne 'Windows_NT') {
    throw 'Run this script on Windows with Rust and Visual Studio C++ Build Tools installed.'
}

$Repository = Split-Path -Parent $PSScriptRoot
Push-Location $Repository
try {
    # Link the MSVC runtime statically so the portable app needs no separate
    # Visual C++ redistributable. Keep and restore caller-supplied Rust flags.
    $PreviousRustFlags = $env:RUSTFLAGS
    try {
        $env:RUSTFLAGS = "$PreviousRustFlags -C target-feature=+crt-static".Trim()
        & cargo build --locked --release --bin exeditor --target $Target
        if ($LASTEXITCODE -ne 0) { throw 'Cargo release build failed.' }
    } finally {
        $env:RUSTFLAGS = $PreviousRustFlags
    }

    # Use Cargo metadata so CARGO_TARGET_DIR, including an absolute path, is respected.
    $MetadataText = & cargo metadata --locked --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { throw 'Could not read Cargo metadata.' }
    $Metadata = ($MetadataText -join "`n") | ConvertFrom-Json
    $Package = $Metadata.packages | Where-Object { $_.name -eq 'exeditor' } | Select-Object -First 1
    $Executable = Join-Path $Metadata.target_directory "$Target/release/exeditor.exe"
    $Destination = Join-Path $Repository 'dist/windows'
    New-Item -ItemType Directory -Path $Destination -Force | Out-Null
    Copy-Item -LiteralPath $Executable -Destination (Join-Path $Destination 'exeditor.exe') -Force
    Copy-Item -LiteralPath (Join-Path $Repository 'README.md') -Destination $Destination -Force
    Copy-Item -LiteralPath (Join-Path $Repository 'LICENSE') -Destination $Destination -Force

    $Archive = Join-Path $Repository "dist/ExEditor-$($Package.version)-$Target.zip"
    Compress-Archive -Path (Join-Path $Destination '*') -DestinationPath $Archive -Force
    Write-Host "Application: $(Join-Path $Destination 'exeditor.exe')"
    Write-Host "Archive: $Archive"
} finally {
    Pop-Location
}
