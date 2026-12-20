#Requires -RunAsAdministrator
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ipaddress]$ListenAddress,
    [Parameter(Mandatory)][string[]]$RemoteAddress,
    [string]$Executable = "$env:LOCALAPPDATA\Programs\Vilicus Web\vilicus-web.exe",
    [ValidateRange(1,65535)][int]$Port = 7780
)

$ErrorActionPreference = 'Stop'
$program = (Resolve-Path -LiteralPath $Executable).Path
$ruleName = "Vilicus-Web-$ListenAddress-$Port"
$settings = @{
    Direction = 'Inbound'
    Action = 'Allow'
    Enabled = 'True'
    Profile = 'Any'
    Program = $program
    Protocol = 'TCP'
    LocalAddress = $ListenAddress.ToString()
    LocalPort = $Port
    RemoteAddress = $RemoteAddress
}
if (Get-NetFirewallRule -Name $ruleName -ErrorAction SilentlyContinue) {
    Set-NetFirewallRule -Name $ruleName @settings | Out-Null
} else {
    New-NetFirewallRule -Name $ruleName -DisplayName 'Vilicus phone access' @settings | Out-Null
}

# A dismissed Windows firewall prompt can create a program-wide block which
# takes precedence over the scoped allow rule above.
Get-NetFirewallApplicationFilter -Program $program |
    Get-NetFirewallRule -ErrorAction SilentlyContinue |
    Where-Object { $_.Name -like 'TCP Query User*' -and $_.Direction -eq 'Inbound' -and $_.Action -eq 'Block' -and $_.PolicyStoreSourceType -eq 'Local' } |
    Disable-NetFirewallRule | Out-Null
Write-Output "Allowed TCP $ListenAddress port $Port from $($RemoteAddress -join ', ')."
