<#
.SYNOPSIS
    Bumps TxCaster semantic version across Cargo.toml, README.md, web/index.html, and web/docs/index.html,
    and optionally creates & pushes a release tag to trigger GitHub Actions.
.EXAMPLE
    .\scripts\bump-version.ps1 -Version 1.0.1
    .\scripts\bump-version.ps1 -Version 1.0.1 -Release
    .\scripts\bump-version.ps1 -Version 1.0.1 -Release -Force
#>
param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^\d+\.\d+\.\d+$')]
    [string]$Version,
    [switch]$Release,
    [switch]$Force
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

# Read previous version from [package] in Cargo.toml first so we can guard before touching anything
$cargoPath = Join-Path $root 'Cargo.toml'
$cargo = Get-Content $cargoPath -Raw -Encoding UTF8
$pkgMatch = [regex]::Match($cargo, '(?ms)(^\[package\].*?^version\s*=\s*")(\d+\.\d+\.\d+)(")')
if (-not $pkgMatch.Success) {
    throw "Could not parse [package] version from Cargo.toml"
}
$oldVersion = $pkgMatch.Groups[2].Value
if ($Version -eq $oldVersion) {
    throw "Cargo.toml is already at version $Version. Specify a different version."
}
$oldEsc = [regex]::Escape($oldVersion)
$newEsc = [regex]::Escape($Version)
$tagName = "v$Version"

# Pre-flight safety checks when -Release is requested
if ($Release) {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw "cargo was not found in PATH. Install Rust/Cargo before running -Release so Cargo.lock cannot be committed stale."
    }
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

        Invoke-Git @('fetch', 'origin', 'main', '--tags')
        $behindRaw = (& git rev-list --count 'HEAD..origin/main').Trim()
        if ($LASTEXITCODE -ne 0) {
            throw "Failed to compare HEAD against origin/main."
        }
        if ([int]$behindRaw -gt 0) {
            throw "Local 'main' is behind 'origin/main' by $behindRaw commit(s). Pull or rebase before running -Release."
        }

        if (-not $Force) {
            $localTag = (& git tag --list $tagName).Trim()
            if ($LASTEXITCODE -ne 0) {
                throw "Failed to inspect local git tags."
            }
            if ($localTag) {
                throw "Local tag '$tagName' already exists. Re-run with -Force to overwrite it."
            }
            $remoteTag = (& git ls-remote --tags origin "refs/tags/$tagName").Trim()
            if ($LASTEXITCODE -ne 0) {
                throw "Failed to query remote git tags on origin."
            }
            if ($remoteTag) {
                throw "Remote tag '$tagName' already exists on origin. Re-run with -Force to overwrite it."
            }
        }
    } finally {
        Pop-Location
    }
}

# 1. Update [package] version in Cargo.toml and verify replacement succeeded
$cargoUpdated = [regex]::Replace(
    $cargo,
    '(?ms)(^\[package\].*?^version\s*=\s*")' + $oldEsc + '(")',
    ('${1}' + $Version + '${2}'),
    1
)
if ($cargoUpdated -eq $cargo) {
    throw "Failed to replace version $oldVersion with $Version in Cargo.toml."
}
Write-Utf8NoBom -Path $cargoPath -Content $cargoUpdated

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
    } elseif ($Release) {
        throw "cargo is required to refresh Cargo.lock during -Release."
    }
} finally {
    Pop-Location
}

# 3. README.md (exact previous version only, anchored so v1.4.1 never matches v1.4.10)
$readmePath = Join-Path $root 'README.md'
if (Test-Path $readmePath) {
    $readmeOrig = Get-Content $readmePath -Raw -Encoding UTF8
    $readme = $readmeOrig -replace "version-$oldEsc-", "version-$Version-"
    $readme = $readme -replace "v$oldEsc(?![0-9])", "v$Version"
    if (($readme -eq $readmeOrig) -and -not ($readmeOrig -match ("(version-$newEsc-|v$newEsc(?![0-9]))"))) {
        throw "Version drift detected in README.md: neither v$oldVersion nor v$Version was found."
    }
    Write-Utf8NoBom -Path $readmePath -Content $readme
}

# 4. web/index.html & web/docs/index.html (exact previous version only)
foreach ($relWeb in @('web\index.html', 'web\docs\index.html')) {
    $webPath = Join-Path $root $relWeb
    if (Test-Path $webPath) {
        $webOrig = Get-Content $webPath -Raw -Encoding UTF8
        $web = $webOrig -replace "v$oldEsc(?![0-9])", "v$Version"
        if (($web -eq $webOrig) -and -not ($webOrig -match ("v$newEsc(?![0-9])"))) {
            throw "Version drift detected in ${relWeb}: neither v$oldVersion nor v$Version was found."
        }
        Write-Utf8NoBom -Path $webPath -Content $web
    }
}

Write-Host "Updated TxCaster version: v$oldVersion -> v$Version." -ForegroundColor Cyan

if ($Release) {
    Push-Location $root
    try {
        $candidateFiles = @('Cargo.toml', 'Cargo.lock', 'README.md', 'web/index.html', 'web/docs/index.html')
        $filesToStage = @($candidateFiles | Where-Object { Test-Path (Join-Path $root $_) })
        Invoke-Git (@('add', '--') + $filesToStage)
        Invoke-Git @('commit', '-m', "Release $tagName")
        if ($Force) {
            Invoke-Git @('tag', '-f', $tagName)
        } else {
            Invoke-Git @('tag', $tagName)
        }
        Invoke-Git @('push', 'origin', 'main')
        if ($Force) {
            Invoke-Git @('push', '-f', 'origin', $tagName)
        } else {
            Invoke-Git @('push', 'origin', $tagName)
        }
        Write-Host "Tagged and pushed $tagName -> GitHub Release workflow triggered." -ForegroundColor Green
    } finally {
        Pop-Location
    }
}
