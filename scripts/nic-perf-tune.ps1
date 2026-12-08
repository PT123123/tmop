<#
.SYNOPSIS
  Disable NIC power-saving / EEE on this Lenovo 21LE for stable performance testing.

  MUST be run from an elevated PowerShell (right-click -> Windows Terminal (Admin)
  or PowerShell -> Run as administrator). It checks for admin rights itself.

  Everything is reversible: every original registry value is saved to a JSON backup
  before anything is changed, and -Restore puts it all back.

  Examples:
    .\nic-perf-tune.ps1                       # apply power-saving tweaks (safe)
    .\nic-perf-tune.ps1 -Restore              # undo everything
    .\nic-perf-tune.ps1 -DisableBluetooth     # ALSO kill BT radio (WARNING: kills BT keyboard)
    .\nic-perf-tune.ps1 -RestartAdapters      # also disable/enable the NICs to apply now (brief network drop)

.NOTES
  Targets are found by DriverDesc, not by slot number, so the script stays correct
  even if Windows renumbers the registry instances (0001/0002/0012).
#>
[CmdletBinding()]
param(
    [switch]$Restore,
    [switch]$DisableBluetooth,
    [switch]$RestartAdapters
)

$ErrorActionPreference = 'Stop'

# --- 1. Self-elevate: right-click this file -> Run with PowerShell, accept UAC --
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Host 'Requesting administrator rights - accept the UAC prompt...'
    $passed = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$PSCommandPath`"") + $args
    Start-Process -FilePath 'powershell.exe' -ArgumentList $passed -Verb RunAs
    return
}

# --- 2. Paths -----------------------------------------------------------------
$classKey   = 'HKLM:\SYSTEM\CurrentControlSet\Control\Class\{4d36e972-e325-11ce-bfc1-08002be10318}'
$dataDir    = Join-Path $env:LOCALAPPDATA 'TMOP'
$backupPath = Join-Path $dataDir 'nic-perf-backup.json'
$btStatePath= Join-Path $dataDir 'nic-perf-bt.txt'

if (-not (Test-Path $dataDir)) { New-Item -ItemType Directory -Path $dataDir -Force | Out-Null }

# --- 3. What we change --------------------------------------------------------
# PnPCapabilities bits, as shown on the Device Manager "Power Management" tab:
#   0x08 (8)  = untick "Allow the computer to turn off this device to save power"
#   0x10 (16) = untick "Allow this device to wake the computer"
#   0x18 (24) = both unticked (the usual setting for a jitter-free network).
# Change to 8 here if you want to KEEP wake-on-LAN while still blocking power-off.
$PNP_VALUE = 24

# NDIS "Advanced" tab power savers. We only touch values the driver actually exposes.
$powerValues = @('*EEE', 'EEELinkAdvertisement', 'GreenEthernet', 'SuspendLowPower', 'UsbPowerSave')

function Get-TargetNicKeys {
    Get-ChildItem $classKey -ErrorAction SilentlyContinue | Where-Object {
        $_.PSChildName -match '^\d{4}$' -and
        $_.GetValue('DriverDesc') -match 'Intel|ASIX|Killer'
    }
}

# --- 4. Backup / restore ------------------------------------------------------
function Save-Backup($keys) {
    $rows = @()
    foreach ($k in $keys) {
        $names = @('PnPCapabilities') + $powerValues
        foreach ($name in $names) {
            $existed = @($k.GetValueNames()).Contains($name)
            $oldValue = if ($existed) { $k.GetValue($name) } else { $null }
            $rows += [pscustomobject]@{
                Slot       = $k.PSChildName
                DriverDesc = $k.GetValue('DriverDesc')
                Name       = $name
                Existed    = $existed
                Value      = $oldValue
            }
        }
    }
    $rows | ConvertTo-Json -Depth 3 | Set-Content -Path $backupPath -Encoding UTF8
    Write-Host "Backup written: $backupPath ($($rows.Count) values)"
}

function Restore-All {
    if (-not (Test-Path $backupPath)) { throw "No backup found at $backupPath - nothing to restore." }
    $rows = Get-Content $backupPath -Raw -Encoding UTF8 | ConvertFrom-Json
    foreach ($e in $rows) {
        $path = Join-Path $classKey $e.Slot
        if (-not (Test-Path $path)) { continue }
        if ($e.Existed) {
            Set-ItemProperty -Path $path -Name $e.Name -Value $e.Value -Type DWord
        } else {
            Remove-ItemProperty -Path $path -Name $e.Name -ErrorAction SilentlyContinue
        }
    }
    Write-Host "Restored $($rows.Count) registry values from backup."

    if (Test-Path $btStatePath) {
        Get-Content $btStatePath -Encoding UTF8 | Where-Object { $_.Trim() } | ForEach-Object {
            try { Enable-PnpDevice -InstanceId $_ -Confirm:$false -ErrorAction Stop; Write-Host "Bluetooth adapter re-enabled: $_" }
            catch { Write-Warning "Could not re-enable $_ : $($_.Exception.Message)" }
        }
        Remove-Item $btStatePath -Force
    }
    Write-Host 'Done. Reboot for NIC power settings to fully take effect.'
}

# --- 5. Apply / restore -------------------------------------------------------
if ($Restore) { Restore-All; return }

$keys = @(Get-TargetNicKeys)
if ($keys.Count -eq 0) { throw 'No Intel / ASIX / Killer NIC registry instances found. Nothing changed.' }
Save-Backup $keys

foreach ($k in $keys) {
    $desc = $k.GetValue('DriverDesc')
    $path = Join-Path $classKey $k.PSChildName
    Write-Host "`n[$desc]"

    New-ItemProperty -Path $path -Name 'PnPCapabilities' -Value $PNP_VALUE -PropertyType DWord -Force | Out-Null
    Write-Host "  Power Management: PnPCapabilities = $PNP_VALUE (power-off + wake disabled)"

    foreach ($name in $powerValues) {
        if (@($k.GetValueNames()).Contains($name)) {
            $old = $k.GetValue($name)
            Set-ItemProperty -Path $path -Name $name -Value 0 -Type DWord
            Write-Host ("  {0}: {1} -> 0" -f $name, $old)
        }
    }
}

# --- 6. Optional: kill the Bluetooth radio ------------------------------------
if ($DisableBluetooth) {
    Write-Warning 'Disabling the Intel Bluetooth adapter will ALSO disconnect your BT5.0 Keyboard1. Use a USB keyboard or the touchscreen afterwards.'
    $btDevices = Get-PnpDevice -ErrorAction SilentlyContinue | Where-Object {
        $_.InstanceId -like 'USB\VID_8087&PID_0033*' -and $_.Status -eq 'OK'
    }
    foreach ($d in $btDevices) {
        $d.InstanceId | Set-Content -Path $btStatePath -Encoding UTF8 -Append
        Disable-PnpDevice -InstanceId $d.InstanceId -Confirm:$false
        Write-Host "Bluetooth adapter DISABLED: $($d.FriendlyName)"
    }
    if (-not $btDevices) { Write-Warning 'Intel Bluetooth adapter not found or already disabled.' }
}

# --- 7. Optional: restart NICs so settings apply now --------------------------
if ($RestartAdapters) {
    $names = @($keys | ForEach-Object { $_.GetValue('DriverDesc') })
    foreach ($n in $names) {
        $adapters = Get-NetAdapter -ErrorAction SilentlyContinue | Where-Object { $_.InterfaceDescription -like "*$n*" }
        foreach ($a in $adapters) {
            try { Restart-NetAdapter -Name $a.Name -Confirm:$false -ErrorAction Stop; Write-Host "Restarted adapter: $($a.Name)" }
            catch { Write-Warning "Could not restart $($a.Name): $($_.Exception.Message)" }
        }
    }
    Write-Warning 'Network adapters were restarted - expect a brief network drop.'
}

Write-Host "`nAll done. Reboot (or use -RestartAdapters) for the NIC power settings to take effect."
Write-Host 'Undo anytime with: .\nic-perf-tune.ps1 -Restore'
