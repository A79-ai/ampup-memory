# Startup script for the throwaway Windows VM of windows-vm.sh: Git Bash (the client's steps run in it), OpenSSH
# server (installed from its MSI, since the image's guest agent installs nothing without a service account), and an
# admin `tester` whose key is __SSH_PUBKEY__. Runs at every boot; each part is skipped once done.
$ErrorActionPreference = 'Continue'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
if (-not (Test-Path 'C:\Program Files\Git\bin\bash.exe')) {
  $rel = Invoke-RestMethod -UseBasicParsing https://api.github.com/repos/git-for-windows/git/releases/latest
  $asset = $rel.assets | Where-Object { $_.name -match '^Git-.*-64-bit\.exe$' } | Select-Object -First 1
  $exe = "$env:TEMP\$($asset.name)"
  Invoke-WebRequest -UseBasicParsing $asset.browser_download_url -OutFile $exe
  Start-Process $exe -ArgumentList '/VERYSILENT','/NORESTART','/NOCANCEL','/SP-','/SUPPRESSMSGBOXES' -Wait
}
if (-not (Get-Service sshd -ErrorAction SilentlyContinue)) {
  $r = Invoke-RestMethod -UseBasicParsing https://api.github.com/repos/PowerShell/Win32-OpenSSH/releases/latest
  $a = $r.assets | Where-Object { $_.name -match 'Win64.*\.msi$' } | Select-Object -First 1
  $msi = "$env:TEMP\$($a.name)"
  Invoke-WebRequest -UseBasicParsing $a.browser_download_url -OutFile $msi
  Start-Process msiexec.exe -ArgumentList '/i', $msi, '/qn' -Wait
}
New-ItemProperty -Path 'HKLM:\SOFTWARE\OpenSSH' -Name DefaultShell -Value 'C:\Windows\System32\cmd.exe' -PropertyType String -Force | Out-Null
if (-not (Get-LocalUser tester -ErrorAction SilentlyContinue)) {
  $pw = [guid]::NewGuid().ToString() + 'Aa1!'
  New-LocalUser tester -Password (ConvertTo-SecureString $pw -AsPlainText -Force) -PasswordNeverExpires | Out-Null
  Add-LocalGroupMember Administrators tester
}
$k = 'C:\ProgramData\ssh\administrators_authorized_keys'
Set-Content -Path $k -Value '__SSH_PUBKEY__' -Encoding ascii
icacls $k /inheritance:r /grant 'Administrators:F' /grant 'SYSTEM:F' | Out-Null
New-Item -ItemType Directory -Force C:\ampup | Out-Null
Set-Service sshd -StartupType Automatic
Restart-Service sshd
netsh advfirewall firewall add rule name=sshd dir=in action=allow protocol=TCP localport=22 | Out-Null
