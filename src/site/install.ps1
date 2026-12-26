# Copyright 2026 Crosstalk (https://getcrosstalk.app)
# Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.
# Installs or updates the crosstalk program for this user. No administrator rights needed.
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
$from = "{{site}}/download"

# Projects remember the program's path, so an earlier copy is updated where it is.
$exe = Join-Path $HOME "crosstalk\crosstalk.exe"
if (-not (Test-Path $exe)) { $exe = Join-Path $env:LOCALAPPDATA "Crosstalk\crosstalk.exe" }
$dir = Split-Path $exe
New-Item -ItemType Directory -Force $dir | Out-Null

$new = Join-Path $dir "crosstalk.new"
$sums = Join-Path $dir "SHA256SUMS"
# The time makes sure no cache on the way answers with an older copy.
Invoke-WebRequest -UseBasicParsing "$from/crosstalk.exe?$((Get-Date).Ticks)" -OutFile $new
Invoke-WebRequest -UseBasicParsing "$from/SHA256SUMS" -OutFile $sums
$line = Get-Content $sums | Where-Object { $_ -match " crosstalk\.exe$" }
Remove-Item $sums
if (-not $line -or ($line -split " ")[0] -ne (Get-FileHash $new -Algorithm SHA256).Hash) {
  Remove-Item $new
  throw "checksum does not match; nothing was installed"
}

if (Test-Path $exe) {
  # Windows will not replace a running program, but it will rename one.
  & $exe stop | Out-Null
  Remove-Item (Join-Path $dir "crosstalk.old*") -ErrorAction SilentlyContinue
  Move-Item $exe (Join-Path $dir "crosstalk.old-$((Get-Date).Ticks)")
}
Move-Item $new $exe

& $exe --version
Write-Output $exe
