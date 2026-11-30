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

# 1. Read previous version from Cargo.toml so replacements are exact and never clobber unrelated versions
$cargoPath = Join-Path $root 'Cargo.toml'
$cargo = Get-Content $cargoPath -Raw -Encoding UTF8
if ($cargo -notmatch '(?m)^version = "(\d+\.\d+\.\d+)"') {
    throw "Could not parse current version from Cargo.toml"
}
$oldVersion = $Matches[1]
$oldEsc = [regex]::Escape($oldVersion)

$cargo = $cargo -replace "(?m)^version = `"$oldEsc`"", "version = `"$Version`""
Set-Content $cargoPath $cargo -NoNewline -Encoding UTF8

# 2. README.md (exact previous version only)
$readmePath = Join-Path $root 'README.md'
if (Test-Path $readmePath) {
    $readme = Get-Content $readmePath -Raw -Encoding UTF8
    $readme = $readme -replace "version-$oldEsc-", "version-$Version-"
    $readme = $readme -replace "v$oldEsc", "v$Version"
    Set-Content $readmePath $readme -NoNewline -Encoding UTF8
}

# 3. web/index.html & web/docs/index.html (exact previous version only)
foreach ($relWeb in @('web\index.html', 'web\docs\index.html')) {
    $webPath = Join-Path $root $relWeb
    if (Test-Path $webPath) {
        $web = Get-Content $webPath -Raw -Encoding UTF8
        $web = $web -replace "v$oldEsc", "v$Version"
        Set-Content $webPath $web -NoNewline -Encoding UTF8
    }
}

Write-Host "Updated TxCaster version: v$oldVersion -> v$Version." -ForegroundColor Cyan

if ($Release) {
    Push-Location $root
    try {
        git add Cargo.toml README.md web/index.html web/docs/index.html
        git commit -m "Release v$Version"
        git tag -f "v$Version"
        git push origin main
        git push -f origin "v$Version"
        Write-Host "Tagged and pushed v$Version -> GitHub Release workflow triggered." -ForegroundColor Green
    } finally {
        Pop-Location
    }
}
