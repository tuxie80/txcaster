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
$utf8NoBom = [System.Text.UTF8Encoding]::new($false)

function Write-Utf8NoBom {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Content
    )
    [System.IO.File]::WriteAllText($Path, $Content, $utf8NoBom)
}

function Invoke-Git {
    param([Parameter(Mandatory = $true)][string[]]$Args)
    & git @Args
    if ($LASTEXITCODE -ne 0) {
        throw "git $($Args -join ' ') failed with exit code $LASTEXITCODE"
    }
}

# Pre-flight safety checks when -Release is requested
if ($Release) {
    Push-Location $root
    try {
        $branch = (& git rev-parse --abbrev-ref HEAD).Trim()
        if ($LASTEXITCODE -ne 0) {
            throw "Failed to determine current git branch."
        }
        if ($branch -ne 'main') {
            throw "Release must be run from 'main' branch (currently on '$branch')."
        }
        $dirty = (& git status --porcelain)
        if ($LASTEXITCODE -ne 0) {
            throw "Failed to inspect git working tree status."
        }
        if ($dirty) {
            throw "Working tree is not clean. Commit or stash changes before running -Release."
        }
    } finally {
        Pop-Location
    }
}

# 1. Read previous version from [package] in Cargo.toml so replacements are exact
$cargoPath = Join-Path $root 'Cargo.toml'
$cargo = Get-Content $cargoPath -Raw -Encoding UTF8
$pkgMatch = [regex]::Match($cargo, '(?ms)(^\[package\].*?^version\s*=\s*")(\d+\.\d+\.\d+)(")')
if (-not $pkgMatch.Success) {
    throw "Could not parse [package] version from Cargo.toml"
}
$oldVersion = $pkgMatch.Groups[2].Value
$oldEsc = [regex]::Escape($oldVersion)

$cargo = [regex]::Replace(
    $cargo,
    '(?ms)(^\[package\].*?^version\s*=\s*")' + $oldEsc + '(")',
    ('${1}' + $Version + '${2}'),
    1
)
Write-Utf8NoBom -Path $cargoPath -Content $cargo

# 2. Refresh Cargo.lock to match the updated workspace package version
Push-Location $root
try {
    if (Get-Command cargo -ErrorAction SilentlyContinue) {
        & cargo update --workspace --offline
        if ($LASTEXITCODE -ne 0) {
            & cargo metadata --format-version 1 | Out-Null
            if ($LASTEXITCODE -ne 0) {
                throw "Failed to update Cargo.lock for version $Version"
            }
        }
    }
} finally {
    Pop-Location
}

# 3. README.md (exact previous version only, anchored so v1.4.1 never matches v1.4.10)
$readmePath = Join-Path $root 'README.md'
if (Test-Path $readmePath) {
    $readme = Get-Content $readmePath -Raw -Encoding UTF8
    $readme = $readme -replace "version-$oldEsc-", "version-$Version-"
    $readme = $readme -replace "v$oldEsc(?![0-9])", "v$Version"
    Write-Utf8NoBom -Path $readmePath -Content $readme
}

# 4. web/index.html & web/docs/index.html (exact previous version only)
foreach ($relWeb in @('web\index.html', 'web\docs\index.html')) {
    $webPath = Join-Path $root $relWeb
    if (Test-Path $webPath) {
        $web = Get-Content $webPath -Raw -Encoding UTF8
        $web = $web -replace "v$oldEsc(?![0-9])", "v$Version"
        Write-Utf8NoBom -Path $webPath -Content $web
    }
}

Write-Host "Updated TxCaster version: v$oldVersion -> v$Version." -ForegroundColor Cyan

if ($Release) {
    Push-Location $root
    try {
        $filesToStage = @('Cargo.toml', 'README.md', 'web/index.html', 'web/docs/index.html')
        if (Test-Path (Join-Path $root 'Cargo.lock')) {
            $filesToStage += 'Cargo.lock'
        }
        Invoke-Git (@('add') + $filesToStage)
        Invoke-Git @('commit', '-m', "Release v$Version")
        Invoke-Git @('tag', '-f', "v$Version")
        Invoke-Git @('push', 'origin', 'main')
        Invoke-Git @('push', '-f', 'origin', "v$Version")
        Write-Host "Tagged and pushed v$Version -> GitHub Release workflow triggered." -ForegroundColor Green
    } finally {
        Pop-Location
    }
}
