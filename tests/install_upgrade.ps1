# The Windows counterpart of install_upgrade.sh. Works in a temporary folder on port 50999.
param([string]$Work = (Join-Path $env:TEMP "dockliner_test_$PID"))
$ErrorActionPreference = "Continue"
$Src = Split-Path $PSScriptRoot -Parent
if (Get-Service dockliner -ErrorAction SilentlyContinue) { throw "a real DockLiner service is installed here" }
if (Get-Command nssm -ErrorAction SilentlyContinue) { throw "nssm would install a real service" }
if (Get-NetTCPConnection -LocalPort 50999 -State Listen -ErrorAction SilentlyContinue) { throw "port 50999 is in use" }
New-Item -ItemType Directory -Force $Work | Out-Null
$W = (Get-Item $Work).FullName; $I = "$W\inst"; $o = "$W\work"
Get-ChildItem env:DOCKLINER_* | ForEach-Object { Remove-Item "env:$($_.Name)" }
$env:DOCKLINER_INSTALL_DIR = $I; $env:DOCKLINER_WAIT = "14"; $env:GIT_CONFIG_GLOBAL = "$W\gitconfig"
$script:bad = 0; $script:n = 0
function Ok($name, $good) { $script:n++; if ($good) { "ok: $name" } else { $script:bad++; "FAIL: $name"; $script:out | Select-Object -Last 45 } }
function Save-Text($path, $text) { [IO.File]::WriteAllText($path, $text) }
function Publish($m) { git -C $o add -A; git -C $o commit -qm $m; git -C $o push -q origin main 2>$null }
function Invoke-Script($name) { $script:out = powershell -NoProfile -ExecutionPolicy Bypass -File "$Src\$name" 2>&1 | ForEach-Object { "$_" }; $script:code = $LASTEXITCODE }
function Test-Log($text) {
    $m = [regex]::Match(($script:out -join "`n"), 'Log file: (.+?\.log)')
    $m.Success -and (Test-Path $m.Groups[1].Value) -and ((Get-Content $m.Groups[1].Value -Raw) -match $text)
}
function Get-Snapshot {
    (Get-ChildItem $I -Recurse -File -Force | Where-Object { $_.FullName -notmatch '\\(\.git|logs|backups|bin|__pycache__)\\|\.db|\.dockliner_secret' } |
        ForEach-Object { "$($_.FullName) $((Get-FileHash $_.FullName).Hash)" }) -join "`n"
}
function Test-Up { try { Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 http://127.0.0.1:50999/api/ping | Out-Null; $true } catch { $false } }
function Stop-Server {
    Get-CimInstance Win32_Process | Where-Object { $_.Name -like "python*" -and $_.CommandLine -like "*main.py*" } | ForEach-Object {
        $p = $_; $kids = Get-CimInstance Win32_Process -Filter "ParentProcessId=$($p.ProcessId)"
        $port = Get-NetTCPConnection -LocalPort 50999 -State Listen -ErrorAction SilentlyContinue
        if ($port.OwningProcess -contains $p.ProcessId -or @($kids.ProcessId | Where-Object { $port.OwningProcess -contains $_ }).Count) {
            @($p.ProcessId) + @($kids.ProcessId) | ForEach-Object { Stop-Process -Id $_ -Force -ErrorAction SilentlyContinue }
        }
    }
}
try {
    git config --global user.name t; git config --global user.email t@t; git config --global core.autocrlf false; git config --global --add safe.directory '*'
    New-Item -ItemType Directory $o | Out-Null
    foreach ($d in "app", "scripts") { Copy-Item "$Src\$d" $o -Recurse }
    foreach ($f in "main.py", "requirements.txt", ".gitignore", ".gitattributes", ".env", "upgrade.ps1", "setup.ps1") { Copy-Item "$Src\$f" $o }
    Save-Text "$o\.env" ((Get-Content "$o\.env" -Raw -Encoding UTF8) -replace '(?m)^DOCKLINER_PORT=\d+', 'DOCKLINER_PORT=50999')
    $exe = if ($env:BIN) { $env:BIN } else { "$Src\target\release\dockliner.exe" }
    $m = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "arm64" } else { "x86_64" }
    Save-Text "$o\bin.json" (@{ version = "1.0.0"; files = @{ "windows-$m" = @{ url = ([Uri]$exe).AbsoluteUri; sha256 = (Get-FileHash $exe).Hash.ToLower() } } } | ConvertTo-Json -Depth 5)
    git -C $o init -q -b main; git -C $o add -A; git -C $o commit -qm one; git clone -q --bare $o "$W\origin.git"; git -C $o remote add origin "$W\origin.git"
    git config --global "url.$("$W\origin.git" -replace '\\','/').insteadOf" https://github.com/QudsLab/DockLiner.git
    $app = "$o\main.py"; $good = [IO.File]::ReadAllText($app)
    function Break-App { Save-Text $app ("raise RuntimeError('broken release')`n" + $good); Save-Text "$o\app\only_new.py" "x"; Publish broken }
    function Repair-App { Save-Text $app $good; Remove-Item "$o\app\only_new.py"; Publish fixed }

    Break-App; Invoke-Script setup.ps1
    Ok "a failed first install leaves a log and nothing else" ($code -ne 0 -and (Test-Log "broken release") -and -not (Test-Path $I))
    Repair-App; Invoke-Script setup.ps1
    Ok "install" ($code -eq 0 -and (Test-Path "$I\main.py"))

    [IO.File]::AppendAllText("$I\app\main.py", "# my own edit`n"); [IO.File]::AppendAllText("$I\.env", "# mine`n")
    New-Item -ItemType Directory -Force "$I\projects\x" | Out-Null; Save-Text "$I\projects\x\f" "data"
    $before = Get-Snapshot; $old = git -C $I rev-parse HEAD
    function Test-Back { (Get-Snapshot) -eq $before -and (git -C $I rev-parse HEAD) -eq $old -and -not (git -C $I stash list) }
    Break-App; Invoke-Script upgrade.ps1
    Ok "not running: a release that can't be loaded is taken back" ($code -ne 0 -and (Test-Log "broken release") -and (Test-Back))

    $startup = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{ ShowWindow = [uint16]0 }
    Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{ CommandLine = "cmd.exe /c `"`"$((Get-Command python).Source)`" main.py >> logs\dockliner.out 2>&1`""; CurrentDirectory = $I; ProcessStartupInformation = $startup } | Out-Null
    for ($k = 0; $k -lt 40 -and -not (Test-Up); $k++) { Start-Sleep -Milliseconds 500 }
    Invoke-Script setup.ps1
    Ok "running: setup over an install takes a broken release back" ($code -ne 0 -and (Test-Log "broken release") -and (Test-Back) -and (Test-Up))
    Repair-App
    $names = Get-Content "$o\bin.json" -Raw
    Save-Text "$o\bin.json" ($names -replace '("sha256":\s*")[0-9a-f]{8}', '${1}00000000'); Publish wrong; Invoke-Script upgrade.ps1
    Ok "a program that is not the one named is taken back" ($code -ne 0 -and (Test-Log "is not the file this version names") -and (Test-Back) -and (Test-Up))
    Save-Text "$o\bin.json" $names; Publish "program fixed"
    Get-ChildItem "$I\logs\upgrade_*.log" | Remove-Item
    Invoke-Script upgrade.ps1
    Ok "good release installed" ($code -eq 0 -and (git -C $I rev-parse HEAD) -eq (git -C $o rev-parse HEAD) -and (Test-Up) -and
        (Get-Content "$I\app\main.py" -Raw) -match "my own edit" -and -not (Get-ChildItem "$I\logs\upgrade_*.log"))
} finally {
    Stop-Server
    Set-Location $Src; Start-Sleep 1
    Remove-Item -LiteralPath $W -Recurse -Force -ErrorAction SilentlyContinue
}
"$($n - $bad)/6 passed"
exit [int]($bad -gt 0 -or $n -ne 6)
