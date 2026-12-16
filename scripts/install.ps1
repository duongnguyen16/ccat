# Build and install ccat while ccat sessions keep running, then restart only the tray (which hosts the gateway).
# Windows won't overwrite a running exe but lets it be renamed, so the running copy is moved aside first;
# sessions go on with their old engine, anything started from now on runs the new one.
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot)
$bin = Join-Path $env:USERPROFILE '.cargo\bin'
$exe = Join-Path $bin 'ccat.exe'

# Copies from earlier installs that no session runs any more (a running one can't be deleted and stays).
Get-ChildItem $bin -Filter 'ccat.old-*.exe' | Remove-Item -ErrorAction SilentlyContinue

$aside = Join-Path $bin "ccat.old-$(Get-Date -Format yyyyMMddHHmmss).exe"
if (Test-Path $exe) { Move-Item $exe $aside }
cargo install --path . --locked --force
if ($LASTEXITCODE -ne 0) {
    if ((Test-Path $aside) -and -not (Test-Path $exe)) { Move-Item $aside $exe }
    throw "cargo install failed ($LASTEXITCODE)"
}

# Only the tray restarts: sessions are untouched.
Get-CimInstance Win32_Process -Filter "Name LIKE 'ccat%'" | Where-Object { $_.CommandLine -match '--ccat-tray' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force }
Start-Process -FilePath $exe -ArgumentList '--ccat-tray' -WindowStyle Hidden
Write-Host 'ccat installed; tray restarted, sessions untouched.'
