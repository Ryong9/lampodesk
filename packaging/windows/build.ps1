#Requires -Version 5.1
[CmdletBinding()]
param(
    [string] $IsccPath,
    [string] $Toolchain,
    [string] $OutputDir
)
$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..')).Path
if (!$OutputDir) { $OutputDir = Join-Path $repo 'target\installers' }
if (!$IsccPath) {
    $compiler = Get-Command ISCC.exe -ErrorAction SilentlyContinue
    if ($compiler) { $IsccPath = $compiler.Source }
    foreach ($folder in @("$env:LOCALAPPDATA\Programs", "${env:ProgramFiles(x86)}", "$env:ProgramFiles")) {
        $candidate = Join-Path $folder 'Inno Setup 6\ISCC.exe'
        if (!$IsccPath -and (Test-Path -LiteralPath $candidate -PathType Leaf)) { $IsccPath = $candidate }
    }
}
if (!$IsccPath) { throw 'Install Inno Setup 6 with Korean language support or specify -IsccPath.' }
$IsccPath = (Resolve-Path -LiteralPath $IsccPath).Path
$OutputDir = (New-Item -ItemType Directory -Force -Path $OutputDir).FullName
$target = Join-Path $repo 'target\windows-installer-build'
$platform = 'x86_64-pc-windows-msvc'
$bin = Join-Path $target "$platform\release"
$cargoArgs = @('build','--release','--locked','--target',$platform,'--target-dir',$target,
    '-p','lampodesk-app','-p','lampodesk-agent','-p','lampodesk-viewer')
if ($Toolchain) { $cargoArgs = @("+$Toolchain") + $cargoArgs }

Push-Location -LiteralPath $repo
try {
    & cargo @cargoArgs
    if ($LASTEXITCODE) { throw 'Cargo build failed' }
    # All three binaries expose lampodesk_buildinfo::VERSION, including the date after a tag.
    foreach ($name in 'lampodesk-agent','lampodesk','lampodesk-viewer') {
        $program = Get-Item -LiteralPath (Join-Path $bin "$name.exe")
        $line = (& $program.FullName --version | Out-String).Trim()
        if ($LASTEXITCODE -or $line -notmatch "^$name (\d+\.\d+\.\d+(?:\+\d{8})?)$") {
            throw "Cannot read the build version from $name"
        }
        if ($name -eq 'lampodesk-agent') { $version = $Matches[1] }
        if ($Matches[1] -ne $version -or $program.VersionInfo.ProductVersion -ne $version) {
            throw "Inconsistent version in $name"
        }
    }
    $icon = Get-ChildItem -Path "$bin\build\lampodesk-app-*\out\lampodesk.ico" -File |
        Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1
    if (!$icon) { throw 'The controller build did not produce a Windows icon' }
    $numeric = ($version -split '\+')[0] + '.0'
    $base = "lampodesk-$version-windows-x64-setup"
    $compilerArgs = @('/Q', "/DBinDir=$bin", "/DAppVersion=$version", "/DNumericVersion=$numeric",
        "/DAppIcon=$($icon.FullName)", "/O$OutputDir", "/F$base", (Join-Path $PSScriptRoot 'lampodesk.iss'))
    & $IsccPath @compilerArgs
    if ($LASTEXITCODE) { throw 'Inno Setup compilation failed' }
    $package = Get-Item -LiteralPath (Join-Path $OutputDir "$base.exe")
    # Inno pads the version strings in the setup loader's fixed-size resource.
    if ($package.VersionInfo.ProductVersion.Trim() -ne $version) { throw 'Unexpected installer version' }
    $package.FullName
} finally {
    Pop-Location
}
