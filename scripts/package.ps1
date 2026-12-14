# SPDX-License-Identifier: GPL-3.0-or-later
# Builds the plugin and the release zip: dist\VODKA-Wheel-FFB-<version>.zip
#   powershell -ExecutionPolicy Bypass -File scripts\package.ps1
param([switch]$NoBuild)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$version = ([regex]::Match((Get-Content "$repo\Cargo.toml" -Raw), '(?m)^version\s*=\s*"([^"]+)"')).Groups[1].Value
if (-not $version) { throw 'no version in Cargo.toml' }
if (-not $NoBuild) {
    Push-Location $repo
    try { cargo build --release; if ($LASTEXITCODE) { throw 'cargo build failed' } } finally { Pop-Location }
}
$name = "VODKA-Wheel-FFB-$version"
$stage = "$repo\dist\$name"
if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
New-Item -ItemType Directory -Force "$stage\plugins", "$stage\stuur", "$stage\source\src" | Out-Null
Copy-Item "$repo\target\release\stuur_ffb.dll" "$stage\plugins\stuur-ffb.asi"
Copy-Item "$repo\stuur\stuur-instellen.ps1", "$repo\stuur\Setup wheel.cmd", "$repo\stuur\ffb.ini" "$stage\stuur\"
Copy-Item "$repo\Cargo.toml", "$repo\Cargo.lock", "$repo\build.rs", "$repo\version.rc" "$stage\source\"
Copy-Item "$repo\src\lib.rs" "$stage\source\src\"
Copy-Item "$repo\README.md", "$repo\LICENSE" "$stage\"
$files = Get-ChildItem $stage -Recurse -File | Where-Object Name -ne 'SHA256SUMS.txt'
$sums = $files | ForEach-Object { "{0}  {1}" -f (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLower(), $_.FullName.Substring($stage.Length + 1).Replace('\', '/') }
[IO.File]::WriteAllText("$stage\SHA256SUMS.txt", ($sums -join "`r`n") + "`r`n", (New-Object System.Text.UTF8Encoding($false)))
$zip = "$repo\dist\$name.zip"
if (Test-Path $zip) { Remove-Item $zip -Force }
Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
$fs = [IO.File]::Open($zip, 'CreateNew')
$za = New-Object IO.Compression.ZipArchive($fs, [IO.Compression.ZipArchiveMode]::Create)
Get-ChildItem $stage -Recurse -File | ForEach-Object {
    [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($za, $_.FullName, "$name/" + $_.FullName.Substring($stage.Length + 1).Replace('\', '/'), [IO.Compression.CompressionLevel]::Optimal)
}
$za.Dispose(); $fs.Dispose()
"zip: $zip ($((Get-Item $zip).Length) bytes)"
"SHA256: $((Get-FileHash $zip -Algorithm SHA256).Hash.ToLower())"
