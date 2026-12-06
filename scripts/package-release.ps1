<#
.SYNOPSIS
Builds the static-CRT MSVC release and assembles dist/ with a release archive and SHA256SUMS.txt.

.DESCRIPTION
Refuses to package when any private agent/planning path is tracked, builds the
x86_64-pc-windows-msvc release binary, copies the executable plus license and
notice files into dist/, creates a recursive m41l-windows-x64.zip archive, and
writes a SHA-256 checksum for every file in dist. Generated artifacts are never
committed; dist/ is rebuilt from scratch.
#>
[CmdletBinding()]
param(
    [string]$Target = 'x86_64-pc-windows-msvc'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (Test-Path variable:PSNativeCommandUseErrorActionPreference) {
    # Cargo writes routine progress to stderr; native stderr is not a script failure.
    $PSNativeCommandUseErrorActionPreference = $false
}

$repoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $repoRoot
try {
    $tracked = & git ls-files
    if ($LASTEXITCODE -ne 0) {
        throw 'git ls-files failed; run this script inside the m41l Git checkout.'
    }

    $privatePattern = '(^|/)(_bmad|\.agent|\.agents|\.claude)'
    $privateFiles = @($tracked | Where-Object { $_ -match $privatePattern })
    if ($privateFiles.Count -gt 0) {
        throw ("Refusing to package: private agent/planning files are tracked:{0}{1}" -f `
            [Environment]::NewLine, ($privateFiles -join [Environment]::NewLine))
    }

    $previousPreference = $ErrorActionPreference
    try {
        $ErrorActionPreference = 'Continue'
        & cargo build --release --target $Target --bin m41-mail
        $buildExit = $LASTEXITCODE
    }
    finally {
        $ErrorActionPreference = $previousPreference
    }
    if ($buildExit -ne 0) {
        throw 'cargo build failed.'
    }

    $binary = Join-Path $repoRoot "target/$Target/release/m41-mail.exe"
    if (-not (Test-Path -LiteralPath $binary -PathType Leaf)) {
        throw "Missing release binary: $binary"
    }

    $dist = Join-Path $repoRoot 'dist'
    if (Test-Path -LiteralPath $dist) {
        Remove-Item -LiteralPath $dist -Recurse -Force
    }
    New-Item -ItemType Directory -Path (Join-Path $dist 'LICENSES') -Force | Out-Null

    $payload = [ordered]@{
        'm41-mail.exe'           = $binary
        'LICENSE'                = Join-Path $repoRoot 'LICENSE'
        'THIRD_PARTY_NOTICES.md' = Join-Path $repoRoot 'THIRD_PARTY_NOTICES.md'
        'LICENSES/OFL-1.1.txt'   = Join-Path $repoRoot 'LICENSES/OFL-1.1.txt'
    }
    foreach ($entry in $payload.GetEnumerator()) {
        if (-not (Test-Path -LiteralPath $entry.Value -PathType Leaf)) {
            throw "Missing release input: $($entry.Value)"
        }
        $destination = Join-Path $dist ($entry.Key -replace '/', '\')
        Copy-Item -LiteralPath $entry.Value -Destination $destination -Force
    }

    $archivePath = Join-Path $dist 'm41l-windows-x64.zip'
    $archiveInputs = @(
        (Join-Path $dist 'm41-mail.exe'),
        (Join-Path $dist 'LICENSE'),
        (Join-Path $dist 'THIRD_PARTY_NOTICES.md'),
        (Join-Path $dist 'LICENSES')
    )
    Compress-Archive -Path $archiveInputs -DestinationPath $archivePath -CompressionLevel Optimal
    if (-not (Test-Path -LiteralPath $archivePath -PathType Leaf)) {
        throw "Missing release archive: $archivePath"
    }

    $rows = @()
    $files = Get-ChildItem -LiteralPath $dist -Recurse -File |
        Where-Object { $_.Name -ne 'SHA256SUMS.txt' } |
        Sort-Object FullName
    foreach ($file in $files) {
        $relative = $file.FullName.Substring($dist.Length + 1).Replace('\', '/')
        $hash = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash
        if ([string]::IsNullOrWhiteSpace($hash)) {
            throw "Get-FileHash returned no digest for $relative"
        }
        $rows += [pscustomobject]@{
            Path = $relative
            Size = $file.Length
            Hash = $hash
        }
    }
    if ($rows.Count -eq 0) {
        throw 'No release files were assembled.'
    }

    $sumsPath = Join-Path $dist 'SHA256SUMS.txt'
    $sums = $rows | ForEach-Object { '{0}  {1}' -f $_.Hash, $_.Path }
    Set-Content -LiteralPath $sumsPath -Value $sums -Encoding ascii

    $verifyDir = Join-Path ([System.IO.Path]::GetTempPath()) ("m41l-verify-" + [guid]::NewGuid().ToString('N'))
    try {
        Expand-Archive -LiteralPath $archivePath -DestinationPath $verifyDir
        foreach ($required in $payload.Keys) {
            $extracted = Join-Path $verifyDir ($required -replace '/', '\')
            if (-not (Test-Path -LiteralPath $extracted -PathType Leaf)) {
                throw "Release archive is missing $required"
            }
        }
        foreach ($line in Get-Content -LiteralPath $sumsPath) {
            if ($line -notmatch '^([0-9A-Fa-f]{64})  (.+)$') {
                throw "Malformed checksum entry: $line"
            }
            $expected = $Matches[1]
            $relative = $Matches[2]
            $file = Join-Path $dist ($relative -replace '/', '\')
            if (-not (Test-Path -LiteralPath $file -PathType Leaf)) {
                throw "SHA256SUMS.txt lists a missing file: $relative"
            }
            $actual = (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash
            if ($actual -ne $expected) {
                throw "Checksum mismatch for $relative"
            }
        }
    }
    finally {
        if (Test-Path -LiteralPath $verifyDir) {
            Remove-Item -LiteralPath $verifyDir -Recurse -Force
        }
    }

    $rows | Format-Table -AutoSize Path, Size, Hash | Out-Host
    Write-Host ''
    Write-Host "SHA-256 checksums ($sumsPath):"
    Get-Content -LiteralPath $sumsPath | ForEach-Object { Write-Host $_ }
}
finally {
    Pop-Location
}
