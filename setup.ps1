#!/usr/bin/env pwsh
# DockLiner one-run setup for Windows / PowerShell.
#
# An install that is already there is upgraded with upgrade.ps1, which backs it up first.
# If anything fails, the system is put back and the path of a log file is printed.

# In a function, not at the top level: with `irm ... | iex` an `exit` would close the window.
function Install-DockLiner {
    $ErrorActionPreference = "Continue"
    $REPO = "https://github.com/QudsLab/DockLiner.git"
    $Branch = if ($env:DOCKLINER_BRANCH) { $env:DOCKLINER_BRANCH } else { "main" }
    $Dir = if ($env:DOCKLINER_INSTALL_DIR) { $env:DOCKLINER_INSTALL_DIR } else { "C:\ProgramData\DockLiner" }
    $SERVICE_NAME = "dockliner"
    $stamp = Get-Date -Format "yyyyMMdd_HHmmss"
    $Log = Join-Path $env:TEMP "dockliner_setup_$stamp.log"
    $Tmp = Join-Path $env:TEMP "dockliner_setup_$stamp"
    $newDir = $false; $newService = $false; $done = $false
    $start = (Get-Location).ProviderPath

    function Write-Step($m) { Write-Host "==> $m" -ForegroundColor Cyan }
    function Invoke-Step($what, [scriptblock]$command) {
        Write-Step $what
        & $command 2>&1 | ForEach-Object { Write-Host "    $_" }
        if ($LASTEXITCODE -ne 0) { throw "$what failed." }
    }

    try { Start-Transcript -Path $Log | Out-Null } catch {}
    try {
        Write-Step "DockLiner one-run setup"
        Write-Host "Install dir: $Dir"
        if (-not (Get-Command git -ErrorAction SilentlyContinue)) { throw "git is required. Install Git for Windows first." }
        if (-not (Get-Command python -ErrorAction SilentlyContinue)) { throw "python is required. Install Python 3.11+ for Windows first." }

        # 1. Clone, or upgrade what is there
        if (Test-Path "$Dir\main.py") {
            Invoke-Step "Getting the latest version" { git clone -q --depth 1 --branch $Branch $REPO "$Tmp\new" }
            Invoke-Step "Upgrading the install at $Dir" { powershell -NoProfile -ExecutionPolicy Bypass -File "$Tmp\new\upgrade.ps1" -Dir $Dir }
        } else {
            if ((Test-Path $Dir) -and (Get-ChildItem -LiteralPath $Dir -Force | Select-Object -First 1)) {
                throw "$Dir exists, isn't empty and isn't a DockLiner install."
            }
            $newDir = -not (Test-Path $Dir)
            Invoke-Step "Cloning $REPO into $Dir" { git clone -q --branch $Branch $REPO $Dir }
        }
        Set-Location $Dir

        # 2. Python dependencies, .env and folders
        Invoke-Step "Installing Python dependencies" { python -m pip install -q --disable-pip-version-check -r requirements.txt }
        if (-not (Test-Path .env)) {
            $text = python -c "from app.env_maker import refine_env; print(refine_env(''))"
            if ($LASTEXITCODE -ne 0) { throw "The default .env could not be created." }
            [IO.File]::WriteAllLines("$Dir\.env", [string[]]$text)  # UTF-8 without a BOM
        }
        foreach ($d in "projects", "downloads", "logs") { New-Item -ItemType Directory -Force -Path "$Dir\$d" | Out-Null }
        $port = ((Get-Content .env | Where-Object { $_ -match '^DOCKLINER_PORT=' } | Select-Object -Last 1) -replace '^DOCKLINER_PORT=', '').Trim('"', ' ')
        if (-not $port) { $port = "50021" }

        # 3. Windows service through nssm (optional), and a test
        if (Get-Service -Name $SERVICE_NAME -ErrorAction SilentlyContinue) {
            Write-Step "Service $SERVICE_NAME exists; leaving it as it is"
        } elseif (Get-Command nssm -ErrorAction SilentlyContinue) {
            $newService = $true
            $py = (Get-Command python).Source
            Invoke-Step "Installing Windows service: $SERVICE_NAME" { nssm install $SERVICE_NAME $py "`"$Dir\main.py`"" }
            nssm set $SERVICE_NAME AppDirectory $Dir | Out-Null
            nssm set $SERVICE_NAME AppEnvironmentExtra "DOCKLINER_SERVICE=$SERVICE_NAME" | Out-Null
            nssm set $SERVICE_NAME AppStdout "$Dir\logs\dockliner.out" | Out-Null
            nssm set $SERVICE_NAME AppStderr "$Dir\logs\dockliner.out" | Out-Null
            Start-Service $SERVICE_NAME -ErrorAction SilentlyContinue
            Write-Step "Testing that DockLiner answers on port $port"
            $good = 0
            for ($i = 0; $i -lt 45 -and $good -lt 3; $i++) {
                try { Invoke-WebRequest -UseBasicParsing -TimeoutSec 3 "http://127.0.0.1:$port/api/ping" | Out-Null; $good++ } catch { $good = 0 }
                Start-Sleep -Seconds 2
            }
            if ($good -lt 3) { throw "DockLiner isn't answering on port $port." }
        } else {
            Invoke-Step "Testing that DockLiner can be loaded" { python -c "import app.main" }
            Write-Host "    nssm not found, so no Windows service was made. Start DockLiner with: python `"$Dir\main.py`"" -ForegroundColor Yellow
        }
        $done = $true
    } catch {
        Write-Host "  X  $_" -ForegroundColor Red
    }

    Set-Location $start
    if (-not $done) {
        if ($newService) {
            if (Test-Path "$Dir\logs\dockliner.out") { Get-Content "$Dir\logs\dockliner.out" -Tail 80 | ForEach-Object { Write-Host "    $_" } }
            nssm stop $SERVICE_NAME 2>&1 | Out-Null
            nssm remove $SERVICE_NAME confirm 2>&1 | Out-Null
        }
        if ($newDir -and (Test-Path $Dir)) {
            Remove-Item -LiteralPath $Dir -Recurse -Force -ErrorAction SilentlyContinue
            Write-Host "The unfinished install was removed."
        }
    }
    Remove-Item -LiteralPath $Tmp -Recurse -Force -ErrorAction SilentlyContinue
    try { Stop-Transcript | Out-Null } catch {}
    if (-not $done) {
        Write-Host "`nSetup failed. Log file: $Log" -ForegroundColor Red
        $global:LASTEXITCODE = 1
        return
    }
    Remove-Item -LiteralPath $Log -Force -ErrorAction SilentlyContinue
    $ip = (Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue | Where-Object { $_.IPAddress -notlike '127.*' } | Select-Object -First 1).IPAddress
    if (-not $ip) { $ip = "127.0.0.1" }
    Write-Host "`nDockLiner setup complete." -ForegroundColor Green
    Write-Host "Install dir : $Dir"
    Write-Host "Config file : $Dir\.env"
    Write-Host "Web UI      : http://${ip}:$port"
    if ($newDir) {
        Write-Host "Default user: root / qwer.1234"
        Write-Host "Change the default password in Settings > Password after first login."
    }
    $global:LASTEXITCODE = 0
}
Install-DockLiner
if ($PSCommandPath) { exit $global:LASTEXITCODE }
