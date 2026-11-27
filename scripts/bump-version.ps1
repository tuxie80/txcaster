<#
.SYNOPSIS
    Bumps TxCaster semantic version across Cargo.toml, README.md, and web/index.html,
    and optionally creates & force-pushes a release tag to trigger GitHub Actions.
.EXAMPLE
    .\scripts\bump-version.ps1 -Version 1.0.1
    .\scripts\bump-version.ps1 -Version 1.0.1 -Release
#>
param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^\d+\.\d+\.\d+$')]
    [string]$Version,
    [switch]$Release
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot

# 1. Cargo.toml
$cargoPath = Join-Path $root 'Cargo.toml'
$cargo = Get-Content $cargoPath -Raw -Encoding UTF8
$cargo = $cargo -replace '(?m)^version = "[^"]+"', "version = `"$Version`""
Set-Content $cargoPath $cargo -NoNewline -Encoding UTF8

# 2. README.md
$readmePath = Join-Path $root 'README.md'
if (Test-Path $readmePath) {
    $readme = Get-Content $readmePath -Raw -Encoding UTF8
    $readme = $readme -replace 'version-\d+\.\d+\.\d+-', "version-$Version-"
    $readme = $readme -replace 'v\d+\.\d+\.\d+', "v$Version"
    Set-Content $readmePath $readme -NoNewline -Encoding UTF8
}

# 3. web/index.html
$webPath = Join-Path $root 'web\index.html'
if (Test-Path $webPath) {
    $web = Get-Content $webPath -Raw -Encoding UTF8
    $web = $web -replace 'v\d+\.\d+\.\d+', "v$Version"
    Set-Content $webPath $web -NoNewline -Encoding UTF8
}

Write-Host "Updated TxCaster version to v$Version." -ForegroundColor Cyan

if ($Release) {
    Push-Location $root
    try {
        git add Cargo.toml README.md web/index.html
        git commit -m "Release v$Version"
        git tag -f "v$Version"
        git push origin main
        git push -f origin "v$Version"
        Write-Host "Tagged and pushed v$Version -> GitHub Release workflow triggered." -ForegroundColor Green
    } finally {
        Pop-Location
    }
}
