<#
.SYNOPSIS
Measures the M41L Windows release baseline and prints a Markdown results table.

.DESCRIPTION
Builds the static-CRT MSVC release, records stripped binary size, cold start to
the first window, idle and active working set, then runs the ignored
10,000-message mail-core benchmark. Paste the printed table into
docs/PERFORMANCE.md. Close all other M41L instances first; the GUI metrics
reflect the current Windows profile, so sign in and sync the 10,000-message
mailbox before measuring active scrolling.
#>
[CmdletBinding()]
param(
    [string]$Target = 'x86_64-pc-windows-msvc',
    [int]$StartupTimeoutSeconds = 30,
    [int]$IdleSeconds = 10
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (Test-Path variable:PSNativeCommandUseErrorActionPreference) {
    # Cargo writes routine progress to stderr; native stderr is not a script failure.
    $PSNativeCommandUseErrorActionPreference = $false
}

$repoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $repoRoot
$app = $null
try {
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
    $sizeMb = [math]::Round((Get-Item -LiteralPath $binary).Length / 1MB, 2)

    $stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
    $app = Start-Process -FilePath $binary -PassThru
    while ($stopwatch.Elapsed.TotalSeconds -lt $StartupTimeoutSeconds) {
        Start-Sleep -Milliseconds 50
        $app.Refresh()
        if ($app.HasExited) {
            throw 'm41-mail exited before showing a window.'
        }
        if ($app.MainWindowHandle -ne [IntPtr]::Zero) {
            break
        }
    }
    $stopwatch.Stop()
    if ($app.MainWindowHandle -eq [IntPtr]::Zero) {
        throw "m41-mail did not show a window within $StartupTimeoutSeconds seconds."
    }
    $coldStartMs = [math]::Round($stopwatch.Elapsed.TotalMilliseconds, 0)

    Start-Sleep -Seconds $IdleSeconds
    $app.Refresh()
    $idleMb = [math]::Round($app.WorkingSet64 / 1MB, 2)

    $activeMb = 'n/a'
    try {
        $shell = New-Object -ComObject WScript.Shell
        if (-not $shell.AppActivate($app.Id)) {
            throw 'could not activate the m41-mail window.'
        }
        Add-Type -AssemblyName System.Windows.Forms
        foreach ($step in 1..5) {
            [System.Windows.Forms.SendKeys]::SendWait('{PGDN}')
            Start-Sleep -Milliseconds 250
        }
        Start-Sleep -Seconds 2
        $app.Refresh()
        $activeMb = [math]::Round($app.WorkingSet64 / 1MB, 2)
    }
    catch {
        Write-Warning "Active working-set probe failed; reporting n/a: $($_.Exception.Message)"
    }

    [void]$app.CloseMainWindow()
    if (-not $app.WaitForExit(10000)) {
        $app.Kill()
        [void]$app.WaitForExit(5000)
    }
    $app = $null

    $previousPreference = $ErrorActionPreference
    try {
        $ErrorActionPreference = 'Continue'
        $benchmarkOutput = & cargo test -p mail-core --release --target $Target --test perf_baseline -- --ignored --nocapture 2>&1
        $benchmarkExit = $LASTEXITCODE
    }
    finally {
        $ErrorActionPreference = $previousPreference
    }
    if ($benchmarkExit -ne 0) {
        throw 'perf_baseline test failed.'
    }
    $benchmarkText = ($benchmarkOutput | Out-String)
    Write-Host $benchmarkText

    $ftsMatch = [regex]::Match($benchmarkText, 'fts5_search_ms=([0-9]+\.[0-9]+)')
    $pageMatch = [regex]::Match($benchmarkText, 'virtualized_page_ms=([0-9]+\.[0-9]+)')
    $fts = if ($ftsMatch.Success) { "$($ftsMatch.Groups[1].Value) ms" } else { 'see raw output' }
    $page = if ($pageMatch.Success) { "$($pageMatch.Groups[1].Value) ms" } else { 'see raw output' }
    $activeDisplay = if ($activeMb -is [string]) { $activeMb } else { "$activeMb MB" }

    Write-Host ''
    Write-Host '| Metric | M41L (this run) |'
    Write-Host '|---|---:|'
    Write-Host ("| Stripped m41-mail.exe size | {0} MB |" -f $sizeMb)
    Write-Host ("| Cold start to first window | {0} ms |" -f $coldStartMs)
    Write-Host ("| Idle working set | {0} MB |" -f $idleMb)
    Write-Host ("| Active working set (5 x Page Down) | {0} |" -f $activeDisplay)
    Write-Host ("| FTS5 search, 10,000 messages | {0} |" -f $fts)
    Write-Host ("| Virtualized page, 10,000 messages | {0} |" -f $page)
}
finally {
    if ($null -ne $app -and -not $app.HasExited) {
        try {
            $app.Kill()
        }
        catch {
        }
    }
    Pop-Location
}
