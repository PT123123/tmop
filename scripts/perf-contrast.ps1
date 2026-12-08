<#
.SYNOPSIS
  Automated before/after performance run with temporary Bluetooth isolation.

  Self-elevates: right-click this file -> Run with PowerShell, accept the UAC prompt.
  Sequence:
    1. Record the current Bluetooth adapter state.
    2. Disable the Intel Bluetooth adapter (see the KEYBOARD WARNING below).
    3. Launch TMOP on the Benchmarks page with --bench=all (the page must be open,
       otherwise results are never polled into benchmarks.json - see src/ui/mod.rs).
    4. Wait until benchmarks.json grows by 7 results (or -Timeout seconds).
    5. Close the TMOP instance this script started and restore Bluetooth to its
       original state, even on error (finally block).

  KEYBOARD WARNING: BT5.0 Keyboard1 is a Bluetooth keyboard. While BT is disabled
  the keyboard will not work. Use a USB keyboard / touchscreen, or pass
  -NoDisableBt to skip the Bluetooth step entirely.

  Examples:
    .\perf-contrast.ps1                          # disable BT, run benchmarks, restore BT
    .\perf-contrast.ps1 -NoDisableBt             # benchmarks only, touch nothing else
    .\perf-contrast.ps1 -Label bt-off -Csv results.csv
    .\perf-contrast.ps1 -Exe 'C:\path\TMOP.exe'  # point at a specific build
#>
[CmdletBinding()]
param(
    [switch]$NoDisableBt,
    [string]$Exe = (Join-Path $PSScriptRoot '..\target\release\TMOP.exe'),
    [string]$Label,
    [string]$Csv,
    [int]$Timeout = 180,
    [int]$PollSeconds = 2
)

$ErrorActionPreference = 'Stop'

# --- 1. Self-elevate ----------------------------------------------------------
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Host 'Requesting administrator rights - accept the UAC prompt...'
    $passed = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$PSCommandPath`"") + $args
    Start-Process -FilePath 'powershell.exe' -ArgumentList $passed -Verb RunAs
    return
}

# --- 2. Resolve paths ---------------------------------------------------------
$Exe = (Resolve-Path $Exe).Path
$benchFile = Join-Path $env:LOCALAPPDATA 'TMOP\benchmarks.json'
$btInstance = 'USB\VID_8087&PID_0033\5&CE53D84&0&10'

function Get-BenchCount {
    if (-not (Test-Path $benchFile)) { return 0 }
    try {
        # Note: in Windows PowerShell 5.1, ConvertFrom-Json emits a top-level array as a
        # SINGLE pipeline object. Assign to a variable first, then wrap - piping it
        # straight into @() yields a one-element array containing the whole result set.
        $parsed = Get-Content $benchFile -Raw -Encoding UTF8 | ConvertFrom-Json
        return @($parsed).Count
    } catch { return 0 }
}

$btWasEnabled = $false
$tmopProc = $null
try {
    # --- 3. Disable Bluetooth (reverted in finally) ---------------------------
    if (-not $NoDisableBt) {
        Write-Warning 'Disabling Bluetooth now - your BT keyboard will stop working until this script finishes.'
        $bt = Get-PnpDevice -InstanceId $btInstance -ErrorAction SilentlyContinue
        if ($bt) {
            $btWasEnabled = ($bt.Status -eq 'OK')
            if ($btWasEnabled) {
                Disable-PnpDevice -InstanceId $btInstance -Confirm:$false
                Write-Host "Bluetooth adapter disabled: $($bt.FriendlyName)"
            } else {
                Write-Host "Bluetooth adapter already not OK (status $($bt.Status)); will not re-enable."
            }
        } else {
            Write-Warning "Bluetooth adapter $btInstance not found; continuing without it."
        }
    }

    # --- 4. Snapshot benchmark file, then launch TMOP on Benchmarks page ------
    $before = Get-BenchCount
    Write-Host "benchmarks.json before: $before results"
    $tmopArgs = @('--page=benchmarks', '--bench=all', '--window-size=1320x860')
    $tmopProc = Start-Process -FilePath $Exe -ArgumentList $tmopArgs -PassThru
    Write-Host "Started TMOP pid $($tmopProc.Id) with $($tmopArgs -join ' ')"

    # --- 5. Wait for 7 new results -------------------------------------------
    $deadline = (Get-Date).AddSeconds($Timeout)
    $after = $before
    while ((Get-Date) -lt $deadline) {
        Start-Sleep -Seconds $PollSeconds
        if ($tmopProc.HasExited) { Write-Warning 'TMOP exited before benchmarks finished.'; break }
        $after = Get-BenchCount
        if (($after - $before) -ge 7) { break }
    }
    $gained = $after - $before
    Write-Host "benchmarks.json after: $after results ($gained new)"

    # --- 6. Parse the new results into a compact object -----------------------
    $rows = @()
    if (Test-Path $benchFile) {
        # Assign first: ConvertFrom-Json's top-level array must not be wrapped from the pipeline.
        $parsed = Get-Content $benchFile -Raw -Encoding UTF8 | ConvertFrom-Json
        $all = @($parsed)
        $rows = @($all | Select-Object -Skip $before | ForEach-Object {
            [pscustomobject]@{
                label  = $Label
                test   = $_.test
                value  = $_.value
                when   = $_.when
                detail = $_.detail
            }
        })
    }
    if ($rows.Count) { $rows | Format-Table -AutoSize | Out-Host }
    if ($Csv -and $rows.Count) {
        $rows | Export-Csv -Path $Csv -Append -NoTypeInformation
        Write-Host "Appended $($rows.Count) rows to $Csv"
    }
    if ($gained -lt 7) { Write-Warning "Expected 7 new results (Test::ALL in src/pro/bench.rs), got $gained. Check the Benchmarks page / timeout." }
}
finally {
    # --- 7. Always stop our own TMOP and restore Bluetooth -------------------
    if ($tmopProc -and -not $tmopProc.HasExited) {
        $tmopProc.Kill()
        $tmopProc.WaitForExit(5000) | Out-Null
        Write-Host "Stopped TMOP pid $($tmopProc.Id) (the instance this script started)."
    }
    if ($btWasEnabled) {
        try {
            Enable-PnpDevice -InstanceId $btInstance -Confirm:$false -ErrorAction Stop
            Write-Host 'Bluetooth adapter restored to enabled.'
        } catch {
            Write-Warning "Could not restore Bluetooth: $($_.Exception.Message). Enable it manually in Device Manager."
        }
    }
}
