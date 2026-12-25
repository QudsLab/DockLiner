#!/usr/bin/env pwsh
# DockLiner in-place upgrade for Windows.
#
# Upgrades an existing install WITHOUT uninstalling.
# Kept untouched: .env, the database, projects\, downloads\, logs\.
#
#   powershell -ExecutionPolicy Bypass -File upgrade.ps1
#   powershell -ExecutionPolicy Bypass -File upgrade.ps1 -Check
#   powershell -ExecutionPolicy Bypass -File upgrade.ps1 -Dir D:\DockLiner
#
# Every run first makes a backup in <install>\backups\upgrade_<time>\ (the current files,
# .env and the SQLite database). If anything fails, the previous version is put back and
# the path of a log file is printed (<install>\logs\upgrade_<time>.log).
param(
    [string]$Dir = $(if ($env:DOCKLINER_INSTALL_DIR) { $env:DOCKLINER_INSTALL_DIR } else { "C:\ProgramData\DockLiner" }),
    [string]$Branch = $(if ($env:DOCKLINER_BRANCH) { $env:DOCKLINER_BRANCH } else { "main" }),
    [switch]$Check,
    [switch]$Force,
    [switch]$NoRestart,
    [int]$Keep = 5
)

# "Continue": Windows PowerShell 5.1 turns native stderr into terminating errors under
# "Stop". Exit codes are checked explicitly instead.
$ErrorActionPreference = "Continue"
$REPO = "https://github.com/QudsLab/DockLiner.git"
$SERVICE_NAME = "dockliner"

function Write-Step($m) { Write-Host "`n==> $m" -ForegroundColor White }
function Write-Info($m) { Write-Host "  - $m" -ForegroundColor Cyan }
function Write-Ok($m)   { Write-Host "  OK $m" -ForegroundColor Green }
function Write-Warn2($m){ Write-Host "  !  $m" -ForegroundColor Yellow }
$script:Log = ""; $script:Changing = $false; $script:MadeGit = $false; $script:Mode = "none"; $script:WasRunning = $false
function Remove-NewGit { if ($script:MadeGit) { Remove-Item -LiteralPath "$Dir\.git" -Recurse -Force -ErrorAction SilentlyContinue } }
function Stop-Upgrade($m) {
    Write-Host "  X  $m" -ForegroundColor Red
    if ($script:Changing) { $script:Changing = $false; Undo-Upgrade } elseif ($script:Log) { Write-Info "Nothing was changed." }
    Remove-NewGit
    if ($script:Log) {
        try { Stop-Transcript | Out-Null } catch {}
        Write-Host "`nUpgrade failed. Log file: $($script:Log)" -ForegroundColor Red
    }
    exit 1
}
function Complete-Upgrade {
    if ($script:Log) { try { Stop-Transcript | Out-Null } catch {}; Remove-Item -LiteralPath $script:Log -Force -ErrorAction SilentlyContinue }
    exit 0
}
trap { Stop-Upgrade "$_" }  # whatever goes wrong, the previous version is put back
function Invoke-Git { & git @args; if ($LASTEXITCODE -ne 0) { throw "git $($args -join ' ') failed" } }
function Get-GitOut { $o = & git @args 2>$null; if ($LASTEXITCODE -ne 0) { return "" }; return ($o -join "`n").Trim() }

Write-Step "DockLiner upgrade"
Write-Info "Install dir: $Dir  (branch: $Branch)"
if (-not (Test-Path "$Dir\main.py")) { Stop-Upgrade "No DockLiner install at $Dir. Use setup.ps1 for a fresh install, or pass -Dir." }
if (-not (Get-Command git -ErrorAction SilentlyContinue)) { Stop-Upgrade "git is required." }
$Py = (Get-Command python -ErrorAction SilentlyContinue).Source
if (-not $Py) { Stop-Upgrade "python is required." }
$Dir = (Resolve-Path -LiteralPath $Dir).ProviderPath
Set-Location $Dir
& git config --global --add safe.directory ($Dir -replace '\\','/') 2>$null | Out-Null

function Get-EnvValue($key) {
    if (-not (Test-Path .env)) { return "" }
    $m = Get-Content .env | Where-Object { $_ -match "^$key=" } | Select-Object -Last 1
    if ($m) { return ($m -replace "^$key=", "").Trim('"', ' ') }
    return ""
}

$Port = Get-EnvValue "DOCKLINER_PORT"; if (-not $Port) { $Port = "50021" }

function Restore-Env {
    # Only if it differs, and atomically: .env must never be seen empty or half-written.
    if (-not (Test-Path "$Backup\.env")) { return }
    if ((Test-Path .env) -and (Get-FileHash "$Backup\.env").Hash -eq (Get-FileHash .env).Hash) { return }
    Copy-Item "$Backup\.env" .env.restore -Force
    for ($i = 0; $i -lt 20; $i++) {  # the rename can briefly fail while a reader has .env open
        try { Move-Item .env.restore .env -Force -ErrorAction Stop; return } catch { Start-Sleep -Milliseconds 100 }
    }
    Copy-Item .env.restore .env -Force; Remove-Item .env.restore -Force -ErrorAction SilentlyContinue
}

function Stop-DockLinerListener {
    # The process listening on the port is the uvicorn reloader or worker. With
    # auto-reload the reloader keeps the port even while a broken worker crashes.
    $conn = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $conn) { return $false }
    # Collect the owner, its parent (reloader) and its children (workers). The socket's
    # owner may already have exited (venv launchers), leaving only its children alive.
    $ownerId = $conn.OwningProcess
    $targets = @()
    $owner = Get-CimInstance Win32_Process -Filter "ProcessId=$ownerId" -ErrorAction SilentlyContinue
    if ($owner) {
        $targets += $owner
        if ($owner.ParentProcessId) { $targets += Get-CimInstance Win32_Process -Filter "ProcessId=$($owner.ParentProcessId)" -ErrorAction SilentlyContinue }
    }
    $targets += Get-CimInstance Win32_Process -Filter "ParentProcessId=$ownerId" -ErrorAction SilentlyContinue
    foreach ($p in $targets) {
        if ($p -and $p.CommandLine -match "python") { Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue }
    }
    for ($i = 0; $i -lt 15; $i++) {
        if (-not (Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue)) { break }
        Start-Sleep -Seconds 1
    }
    return $true
}
function Restart-DockLiner {
    $svc = Get-Service -Name $SERVICE_NAME -ErrorAction SilentlyContinue
    if ($svc) {
        if (Get-Command nssm -ErrorAction SilentlyContinue) { & nssm restart $SERVICE_NAME | Out-Null }
        else { Restart-Service $SERVICE_NAME -Force }
        return "service"
    }
    if (-not (Stop-DockLinerListener)) { return "none" }
    Start-DockLinerProcess
    return "process"
}
function Stop-DockLiner($mode) {
    # Before restoring the database: nothing may hold it open.
    if ($mode -eq "service") {
        if (Get-Command nssm -ErrorAction SilentlyContinue) { & nssm stop $SERVICE_NAME | Out-Null } else { Stop-Service $SERVICE_NAME -Force -ErrorAction SilentlyContinue }
    } else { Stop-DockLinerListener | Out-Null }
}
function Start-DockLinerProcess {
    # Launch through WMI so the server is fully detached: it inherits none of this
    # console's handles (otherwise an SSH/CI session running this script never closes).
    $cmd = "cmd.exe /c `"`"$Py`" main.py >> logs\dockliner.out 2>&1`""
    $startup = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{ ShowWindow = [uint16]0 }
    Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
        CommandLine = $cmd; CurrentDirectory = $Dir; ProcessStartupInformation = $startup
    } | Out-Null
}

function Wait-Healthy {
    $deadline = (Get-Date).AddSeconds($(if ($env:DOCKLINER_WAIT) { [int]$env:DOCKLINER_WAIT } else { 90 })); $good = 0
    while ((Get-Date) -lt $deadline) {
        $up = $false
        foreach ($page in "api/ping", "login") {
            try { Invoke-WebRequest -UseBasicParsing -TimeoutSec 3 "http://127.0.0.1:$Port/$page" | Out-Null; $up = $true; break } catch {}
        }
        if ($up) { $good++; if ($good -ge 3) { return $true } } else { $good = 0 }  # it has to stay up, not just answer once
        Start-Sleep -Seconds 2
    }
    return $false
}

function Start-DockLiner($mode) {
    if ($mode -eq "service") {
        if (Get-Command nssm -ErrorAction SilentlyContinue) { & nssm start $SERVICE_NAME | Out-Null } else { Start-Service $SERVICE_NAME }
    } else { Start-DockLinerProcess }
}
function Test-Load {
    # The code and everything it imports can be loaded
    $o = & $Py -c "import ast; ast.parse(open('main.py', encoding='utf-8').read()); import app.main" 2>&1 | ForEach-Object { "$_" }
    $good = ($LASTEXITCODE -eq 0)
    if (-not $good) { $script:LoadError = $o }
    return $good
}
function Undo-Upgrade {
    trap { Write-Warn2 "$_"; continue }
    Write-Step "Going back to the previous version"
    if ($script:Mode -ne "none" -and (Test-Path "logs\dockliner.out")) {
        Write-Host "--- server output ---"
        Get-Content "logs\dockliner.out" -Tail 80 | ForEach-Object { Write-Host $_ }
        Write-Host "---------------------"
    }
    $svc = if (Get-Service -Name $SERVICE_NAME -ErrorAction SilentlyContinue) { "service" } else { "process" }
    $restart = $script:WasRunning -and -not $NoRestart
    if ($restart) { Stop-DockLiner $svc }
    & $Py "$Backup\upgrade_tools.py" restore $Dir $Backup 2>&1 | ForEach-Object { Write-Host "  $_" }
    if ($LASTEXITCODE -ne 0) { Write-Warn2 "Some files could not be put back. They are all in $Backup\code.tar.gz" }
    Restore-Env
    $mine = @(& git stash list 2>$null) -match "dockliner-upgrade-$Ts" | Select-Object -First 1
    if ($mine) { & git stash drop -q ($mine -split ":")[0] }  # the edits are back in the files
    if (-not $restart) { Write-Ok "The previous version is back."; return }
    Start-DockLiner $svc
    if (Wait-Healthy) { Write-Ok "The previous version is back and running, with the current data."; return }
    if (Test-Path "$Backup\dockliner.db") {
        Write-Warn2 "It doesn't start with the current database; restoring the one from before the upgrade."
        Stop-DockLiner $svc
        $dbp = (Get-Content "$Backup\db_path" -Raw).Trim()
        Copy-Item -LiteralPath $dbp "$Backup\dockliner.db.failed" -Force
        foreach ($x in "-journal","-wal","-shm") { Remove-Item -LiteralPath "$dbp$x" -Force -ErrorAction SilentlyContinue }
        Copy-Item "$Backup\dockliner.db" $dbp -Force
        Start-DockLiner $svc
        if (Wait-Healthy) { Write-Ok "The previous version and its database are back and running."; return }
    }
    Write-Warn2 "The previous version is back but isn't answering. Backup: $Backup"
}

if (-not $Check) {
    New-Item -ItemType Directory -Force -Path "$Dir\logs" | Out-Null
    $script:Log = "$Dir\logs\upgrade_$(Get-Date -Format 'yyyyMMdd_HHmmss').log"
    try { Start-Transcript -Path $script:Log | Out-Null } catch { $script:Log = "" }
}

# --- 1. Fetch ------------------------------------------------------------------
Write-Step "Checking for a new version"
$FreshGit = $false
if (-not (Test-Path .git)) {
    Write-Warn2 "This install is not a git checkout; converting it (your data stays)."
    $script:MadeGit = $true
    Invoke-Git init -q
    Invoke-Git remote add origin $REPO
}
if (-not (Get-GitOut remote get-url origin)) { Invoke-Git remote add origin $REPO }
& git fetch --quiet --prune origin $Branch
if ($LASTEXITCODE -ne 0) { Stop-Upgrade "Could not reach the remote." }
$Upstream = "origin/$Branch"
$NewSha = Get-GitOut rev-parse $Upstream
$OldSha = Get-GitOut rev-parse -q --verify HEAD
if (-not $OldSha) { $OldSha = "none"; $FreshGit = $true }

if ($OldSha -eq $NewSha) { Write-Ok "Already up to date ($($NewSha.Substring(0,7)))."; Complete-Upgrade }
if ($OldSha -ne "none") {
    $Behind = [int](Get-GitOut rev-list --count "HEAD..$Upstream")
    $Ahead = [int](Get-GitOut rev-list --count "$Upstream..HEAD")
    Write-Info "Current: $($OldSha.Substring(0,7))   Latest: $($NewSha.Substring(0,7))   ($Behind new commit(s))"
    (Get-GitOut --no-pager log --oneline --no-decorate -n 15 "HEAD..$Upstream") -split "`n" | ForEach-Object { if ($_) { Write-Host "      $_" } }
    if ($Ahead -gt 0 -and -not $Force) { Stop-Upgrade "This install has $Ahead local commit(s) not on $Upstream. Re-run with -Force to replace them (a backup tag is made first)." }
}
if ($Check) { Write-Info "Check only; nothing changed."; Remove-NewGit; exit 0 }

# --- 2. Backup -------------------------------------------------------------------
Write-Step "Backing up the current version, config and database"
$Ts = Get-Date -Format "yyyyMMdd_HHmmss"
$Backup = Join-Path $Dir "backups\upgrade_$Ts"
New-Item -ItemType Directory -Force -Path $Backup | Out-Null
Set-Content -Path "$Backup\previous_commit" -Value $OldSha
if (Test-Path .env) { Copy-Item .env "$Backup\.env" -Force; Write-Ok ".env saved" }

$tools = & git show "${NewSha}:scripts/upgrade_tools.py"
if ($LASTEXITCODE -ne 0) { Stop-Upgrade "The new version has no upgrade_tools.py." }
Set-Content -Path "$Backup\upgrade_tools.py" -Value $tools -Encoding ASCII
$saved = & $Py "$Backup\upgrade_tools.py" save $Dir $Backup $NewSha 2>&1 | ForEach-Object { "$_" }
if ($LASTEXITCODE -ne 0) { Stop-Upgrade "The current files could not be backed up: $saved" }
Write-Ok "$saved files of the current version saved"

# Ask DockLiner itself which database it uses (DB_MODE/DB_TYPE resolution is not trivial).
$DbUrl = (& $Py -c "from app.core.db import DATABASE_URL; print(DATABASE_URL)" 2>$null | Select-Object -Last 1)
$DbFile = ""
if ($DbUrl -and $DbUrl.StartsWith("sqlite:///")) { $DbFile = $DbUrl.Substring(10) }
elseif (-not $DbUrl) { $DbFile = Get-EnvValue "DOCKLINER_SQLITE_DB_PATH"; if (-not $DbFile) { $DbFile = ".\dockliner.db" } }
else {
    & $Py -m app.cli backup-db "$Backup\dockliner.db" 2>$null | Out-Null
    if ($LASTEXITCODE -eq 0) { Write-Ok "Database saved as a file ($($DbUrl.Split(':')[0]))" }
    else { Write-Warn2 "Database is $($DbUrl.Split(':')[0]) and could not be copied; back it up with your database tools." }
}
$SqliteCopy = "import sqlite3,sys; s=sqlite3.connect(sys.argv[1]); d=sqlite3.connect(sys.argv[2]); s.backup(d); d.close(); s.close()"
if ($DbFile -and (Test-Path $DbFile)) {
    # sqlite's online backup API gives a consistent copy while DockLiner is running.
    & $Py -c $SqliteCopy $DbFile "$Backup\dockliner.db"
    if ($LASTEXITCODE -ne 0) { Stop-Upgrade "Database backup failed." }
    Set-Content -Path "$Backup\db_path" -Value (Resolve-Path $DbFile).Path
    Write-Ok "Database saved: $DbFile"
}
# Also keep any other SQLite files in the install root (e.g. the test/live counterpart).
New-Item -ItemType Directory -Force -Path "$Backup\all_db" | Out-Null
Get-ChildItem -Path $Dir -Filter *.db -File | ForEach-Object {
    & $Py -c $SqliteCopy $_.FullName "$Backup\all_db\$($_.Name)" 2>$null
    if ($LASTEXITCODE -ne 0) { Copy-Item $_.FullName "$Backup\all_db\" -Force }
}
if ($OldSha -ne "none") { & git tag -f "pre-upgrade-$Ts" $OldSha | Out-Null; Write-Ok "Previous version tagged pre-upgrade-$Ts" }

# --- 3. Apply --------------------------------------------------------------------
Write-Step "Applying the update"
$LoadedBefore = Test-Load
$service = Get-Service -Name $SERVICE_NAME -ErrorAction SilentlyContinue
$script:WasRunning = if ($service) { $service.Status -eq "Running" } else { [bool](Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue) }
$script:Changing = $true
# .env holds your users/password hashes, port and DB settings. It is never stashed
# or swapped out: the running server auto-reloads while code changes and would
# otherwise come up, even briefly, with the repository's default .env.
$NotEnv = @("--", ".", ":(exclude).env")
function Invoke-FastForwardKeepEnv($target) {
    # Fast-forward like `git merge --ff-only`, but never write .env.
    & git merge-base --is-ancestor HEAD $target; if ($LASTEXITCODE -ne 0) { return $false }
    & git diff --quiet HEAD $target -- .env
    if ($LASTEXITCODE -eq 0) { & git merge -q --ff-only $target | Out-Null; return ($LASTEXITCODE -eq 0) }
    # The update changes the repository's .env: update every other file, then move HEAD.
    $raw = (& git diff --name-status -z --no-renames HEAD $target) -join ""
    $parts = $raw.Split([char]0)
    for ($i = 0; $i + 1 -lt $parts.Length; $i += 2) {
        $status = $parts[$i]; $path = $parts[$i + 1]
        if (-not $path -or $path -eq ".env") { continue }
        if ($status -eq "D") { & git rm -q -- $path | Out-Null } else { & git checkout $target -- $path | Out-Null }
        if ($LASTEXITCODE -ne 0) { return $false }
    }
    & git reset -q --soft $target; if ($LASTEXITCODE -ne 0) { return $false }
    & git reset -q $target -- .env | Out-Null
    return $true
}
function Reset-KeepEnv($target) {
    # Like `git reset --hard $target`, but never writes .env.
    $keep = @{}
    foreach ($p in ((& git ls-tree -r --name-only -z $target) -join "").Split([char]0)) { if ($p) { $keep[$p] = $true } }
    $old = ((& git ls-files -z 2>$null) -join "").Split([char]0) | Where-Object { $_ }
    & git reset -q $target | Out-Null; if ($LASTEXITCODE -ne 0) { return $false }
    & git checkout -q -- . ":(exclude).env"; if ($LASTEXITCODE -ne 0) { return $false }
    foreach ($p in $old) {  # files the old version tracked but $target doesn't
        if ($p -eq ".env" -or $keep.ContainsKey($p)) { continue }
        Remove-Item -LiteralPath (Join-Path $Dir $p) -Force -ErrorAction SilentlyContinue
        $parent = Split-Path (Join-Path $Dir $p) -Parent
        while ($parent -and $parent -ne $Dir -and (Test-Path $parent) -and -not (Get-ChildItem -LiteralPath $parent -Force)) {
            Remove-Item -LiteralPath $parent -Force -ErrorAction SilentlyContinue; $parent = Split-Path $parent -Parent
        }
    }
    if (-not (Test-Path .env)) { & git checkout -q -- .env 2>$null }  # nothing to protect: use the default
    return $true
}
try {
    if ($FreshGit) {
        if (-not (Reset-KeepEnv $Upstream)) { Stop-Upgrade "Could not check out $Upstream." }
        Invoke-Git checkout -q -B $Branch
        Restore-Env
    } else {
        $Stashed = $false
        if (Get-GitOut status --porcelain --untracked-files=no @NotEnv) {
            Invoke-Git stash push -q -m "dockliner-upgrade-$Ts" @NotEnv; $Stashed = $true; Write-Info "Local code edits stashed (.env left in place)"
        }
        if ($Force) {
            # -Force: drop local commits (saved under the pre-upgrade tag), keep .env as it is
            if (-not (Reset-KeepEnv $Upstream)) { Stop-Upgrade "Could not switch to $Upstream." }
            & git checkout -q -B $Branch
            if ($LASTEXITCODE -ne 0) { Stop-Upgrade "Could not switch to $Upstream." }
        } else {
            & git checkout -q $Branch 2>$null
            if ($LASTEXITCODE -ne 0) { Invoke-Git checkout -q -B $Branch $OldSha }
            if (-not (Invoke-FastForwardKeepEnv $Upstream)) { Stop-Upgrade "Fast-forward failed." }
        }
        if ($Stashed) {
            & git stash pop -q 2>$null
            if ($LASTEXITCODE -eq 0) { Write-Ok "Local edits restored" }
            else { Reset-KeepEnv HEAD | Out-Null; Restore-Env; Write-Warn2 "Some local edits conflicted with the update; they are kept in 'git stash list'." }
        }
    }
    & git branch -q --set-upstream-to=$Upstream $Branch 2>$null
} catch {
    Restore-Env
    Stop-Upgrade "Update failed: $_"
}
Restore-Env
Write-Ok "Code is now at $(Get-GitOut rev-parse --short HEAD)"

Write-Step "Installing Python dependencies"
$ReqChanged = $true
if ($OldSha -ne "none") { & git diff --quiet $OldSha HEAD -- requirements.txt; $ReqChanged = ($LASTEXITCODE -ne 0) }
if ($ReqChanged) {
    & $Py -m pip install -q --disable-pip-version-check -r requirements.txt 2>&1 | ForEach-Object { Write-Host "  $_" }
    if ($LASTEXITCODE -ne 0) { Stop-Upgrade "Dependency install failed." }
    Write-Ok "Dependencies installed"
} else { Write-Ok "requirements.txt unchanged; skipping" }
foreach ($d in "projects","downloads","logs") { New-Item -ItemType Directory -Force -Path (Join-Path $Dir $d) | Out-Null }

# --- 4. Restart and verify ---------------------------------------------------------
Write-Step "Testing the new version"
if (-not $NoRestart) { $script:Mode = Restart-DockLiner }
if ($script:Mode -ne "none") {
    if (-not (Wait-Healthy)) { Stop-Upgrade "The new version isn't answering on port $Port." }
    Write-Ok "DockLiner is up on port $Port ($($script:Mode))"
} else {
    if ($LoadedBefore) {
        if (-not (Test-Load)) { $script:LoadError | ForEach-Object { Write-Host "  $_" }; Stop-Upgrade "The new version can't be loaded." }
        Write-Ok "The new version loads"
    }
    if (-not $NoRestart) { Write-Warn2 "DockLiner isn't running; start it with: python `"$Dir\main.py`"" }
}
$script:Changing = $false

# --- 5. Tidy up ----------------------------------------------------------------------
Get-ChildItem (Join-Path $Dir "backups") -Directory -Filter "upgrade_*" -ErrorAction SilentlyContinue |
    Sort-Object Name -Descending | Select-Object -Skip $Keep | Remove-Item -Recurse -Force
(& git tag -l "pre-upgrade-*") | Sort-Object -Descending | Select-Object -Skip $Keep | ForEach-Object { & git tag -d $_ | Out-Null }

Write-Step "Done"
Write-Ok "DockLiner upgraded: $(if ($OldSha -ne 'none') { $OldSha.Substring(0,7) } else { 'unknown' }) -> $(Get-GitOut rev-parse --short HEAD)"
Write-Info "Backup: $Backup"
Write-Info "Future updates can be done from the web UI (Settings > Check & update) or by re-running this script."
Complete-Upgrade
