#Requires -Version 7.0
<#
.SYNOPSIS
    DSH Launch Console CLI black-box regression (M1 / 0.5.0 baseline, 0.4.3 exe).

.DESCRIPTION
    Runs the CLI against a PASSED-IN exe (never builds, never touches src/ or target/).
    Fully isolated: workspace-local run dir used as TEMP/TMP, DSH_HOME, data dir,
    settings file (implicit: %TEMP%), control file, mutex name and URL port.
    Never opens a browser, never starts a DSH instance, never talks to the real session.
    Tokens (if any) are redacted before printing; the script never prints raw credentials.

    Coverage:
      * version / help / parse errors
      * offline: status, list (+tree), show, create, update, delete, settings get/set
      * 0.5.0 finalized semantics:
          1) create/update record uninstalled non-empty versions; start checks only when
             actually starting; "" and omitted differ
          2) list items never carry token; stopped show/create/update/start/stop/wait carry none
          3) depth from 0: no-parent A->B->C ok, D rejected; global->A->B ok, C rejected
      * online (isolated GUI process): status/list/show, open(not running)->4, wait stopped,
        wait running timeout->6, stop, start(uninstalled version)->4, global update rules,
        settings set/get online, delete rules, ephemeral cleanup on GUI start
      * negative cases: bad names, reserved names, quota 8/9, duplicate port, bad TTL,
        unknown keys/enum values, missing args, unknown flags, not-found, offline -> 5

.PARAMETER Exe
    Absolute or relative path to the DSH_Launch_Console exe to test (e.g. the 0.4.3 portable one).

.PARAMETER ExpectVersion
    Expected program version (default 0.4.3). The run aborts before any test if --version differs.

.PARAMETER WorkRoot
    Root directory for isolated test data. Default: <workspace>\.dev\m1-test

.PARAMETER KeepTemp
    Keep the per-run directory for inspection instead of deleting it.

.PARAMETER SkipOnline
    Only run the offline phase.

.PARAMETER OnlineWaitSeconds
    How long to wait for the isolated GUI control channel to come up (default 30).

.EXAMPLE
    pwsh -File DSH_Launch_Console\tests\test-cli-regression.ps1 -Exe DSH_Launch_Console\DSH_Launch_Console.exe
#>
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [string]$ExpectVersion = '0.4.3',
    [string]$WorkRoot = '',
    [switch]$KeepTemp,
    [switch]$SkipOnline,
    [int]$OnlineWaitSeconds = 30
)

$ErrorActionPreference = 'Stop'

# ------------------------------------------------------------------ harness

$script:Pass = 0
$script:Fail = 0
$script:Failures = [System.Collections.Generic.List[string]]::new()

function Redact([string]$s) {
    if ([string]::IsNullOrEmpty($s)) { return '' }
    return ($s -replace '("token"\s*:\s*")[^"]*(")', '$1<redacted>$2')
}

function Check([string]$name, [bool]$ok, [string]$detail = '') {
    if ($ok) {
        $script:Pass++
        Write-Host ("  PASS  " + $name)
    }
    else {
        $script:Fail++
        $msg = if ($detail) { "$name :: $detail" } else { $name }
        $script:Failures.Add((Redact $msg))
        Write-Host ("  FAIL  " + (Redact $msg))
    }
}

function Quote-Arg([string]$a) {
    if ($null -eq $a -or $a -eq '') { return '""' }
    if ($a -match '[\s"]') { return '"' + ($a -replace '"', '\"') + '"' }
    return $a
}

function Get-FreePort {
    $l = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
    $l.Start()
    $p = $l.LocalEndpoint.Port
    $l.Stop()
    return [int]$p
}

function Get-OtherPort([int]$avoid) {
    for ($i = 0; $i -lt 10; $i++) {
        $p = Get-FreePort
        if ($p -ne $avoid) { return $p }
    }
    return Get-FreePort
}

function Invoke-Cli {
    param([string[]]$CliArgs)
    $o = Join-Path $script:RunDir 'cli-out.tmp'
    $e = Join-Path $script:RunDir 'cli-err.tmp'
    Remove-Item -LiteralPath $o, $e -Force -ErrorAction SilentlyContinue
    $argLine = ($CliArgs | ForEach-Object { Quote-Arg $_ }) -join ' '
    $p = Start-Process -FilePath $script:ExePath -ArgumentList $argLine -Wait -PassThru `
        -NoNewWindow -RedirectStandardOutput $o -RedirectStandardError $e
    $out = ''
    if (Test-Path -LiteralPath $o) { $out = [System.IO.File]::ReadAllText($o) }
    $err = ''
    if (Test-Path -LiteralPath $e) { $err = [System.IO.File]::ReadAllText($e) }
    Remove-Item -LiteralPath $o, $e -Force -ErrorAction SilentlyContinue
    return [pscustomobject]@{ Exit = [int]$p.ExitCode; Out = $out.Trim(); Err = $err.Trim() }
}

function As-Json($r) {
    if ($null -eq $r -or [string]::IsNullOrEmpty($r.Out)) { return $null }
    try { return ($r.Out | ConvertFrom-Json -ErrorAction Stop) } catch { return $null }
}

function Get-Data($r) {
    $j = As-Json $r
    if ($null -ne $j -and $j.ok -eq $true) { return $j.data }
    return $null
}

function Check-Exit([string]$name, $r, [int]$want) {
    Check $name ($r.Exit -eq $want) ("exit=$($r.Exit) want=$want out=" + (Redact $r.Out))
}

function Check-Ok([string]$name, $r) {
    $j = As-Json $r
    $ok = ($r.Exit -eq 0) -and ($null -ne $j) -and ($j.ok -eq $true)
    Check $name $ok ("exit=$($r.Exit) out=" + (Redact $r.Out))
    return $j
}

function Check-Err([string]$name, $r, [int]$code) {
    $j = As-Json $r
    $ok = ($r.Exit -eq $code) -and ($null -ne $j) -and ($j.ok -eq $false) -and
          ($null -ne $j.error) -and ($j.error.code -eq $code)
    Check $name $ok ("exit=$($r.Exit) out=" + (Redact $r.Out))
}

function Has-Prop($o, [string]$name) {
    if ($null -eq $o) { return $false }
    return ($null -ne $o.PSObject.Properties[$name])
}

function Val($o, [string]$name) {
    if ($null -eq $o) { return $null }
    $p = $o.PSObject.Properties[$name]
    if ($null -eq $p) { return $null }
    return $p.Value
}

function Find-ById($items, [string]$id) {
    foreach ($it in @($items)) {
        if ($null -eq $it) { continue }
        if ([string]$it.id -eq $id) { return $it }
        $ch = Val $it 'children'
        if ($null -ne $ch) {
            $f = Find-ById $ch $id
            if ($null -ne $f) { return $f }
        }
    }
    return $null
}

function Get-ListItems($r) {
    $d = Get-Data $r
    if ($null -eq $d) { return @() }
    return @($d.instances)
}

function Get-InstancesCount($r) {
    $d = Get-Data $r
    if ($null -eq $d) { return -1 }
    $items = @($d.instances)
    return $items.Count
}

# ------------------------------------------------------------------ paths & env

$script:ExePath = (Resolve-Path -LiteralPath $Exe -ErrorAction Stop).Path
$exeItem = Get-Item -LiteralPath $script:ExePath
if ([string]::IsNullOrEmpty($WorkRoot)) {
    $projectDir = Split-Path $PSScriptRoot -Parent
    $workspace = Split-Path $projectDir -Parent
    $WorkRoot = Join-Path $workspace '.dev\m1-test'
}
$runId = (Get-Date -Format 'yyyyMMdd-HHmmss') + '-' + $PID
$script:RunDir = Join-Path $WorkRoot ('run-' + $runId)
$isoTemp = Join-Path $script:RunDir 'temp'
$isoHome = Join-Path $script:RunDir 'home'
$dataDir = Join-Path $script:RunDir 'data'
$isoNpm = Join-Path $script:RunDir 'npm'
New-Item -ItemType Directory -Force -Path $script:RunDir, $isoTemp, $isoHome, $dataDir, $isoNpm | Out-Null

# isolate child processes: TEMP/TMP, DSH_HOME, app data, mutex, URL port, control file, npm cache
$savedEnv = @{}
$envKeys = @(
    'TEMP', 'TMP', 'DSH_HOME', 'DSH_LAUNCH_CONSOLE_DATA', 'DSH_LAUNCH_CONSOLE_MUTEX',
    'DSH_LAUNCH_CONSOLE_URL', 'DSH_LAUNCH_CONSOLE_CTL', 'DSH_LAUNCH_CONSOLE_INSTANCE',
    'DSH_LAUNCH_CONSOLE_BIN', 'DSH_LAUNCH_CONSOLE_NODE', 'DSH_LAUNCH_CONSOLE_PROFILE',
    'npm_config_cache'
)
foreach ($k in $envKeys) { $savedEnv[$k] = [Environment]::GetEnvironmentVariable($k, 'Process') }

$basePort = Get-FreePort
$baseUrl = "http://127.0.0.1:$basePort"
$mutexName = 'DSH_Launch_Console_M1_' + [guid]::NewGuid().ToString('N').Substring(0, 10)
$ctlPath = Join-Path $isoTemp 'DSH-Launch-Console-ctl.json'

$env:TEMP = $isoTemp
$env:TMP = $isoTemp
$env:DSH_HOME = $isoHome
$env:DSH_LAUNCH_CONSOLE_DATA = $dataDir
$env:DSH_LAUNCH_CONSOLE_MUTEX = $mutexName
$env:DSH_LAUNCH_CONSOLE_URL = $baseUrl
$env:DSH_LAUNCH_CONSOLE_CTL = $ctlPath
$env:npm_config_cache = $isoNpm
foreach ($k in 'DSH_LAUNCH_CONSOLE_INSTANCE', 'DSH_LAUNCH_CONSOLE_BIN', 'DSH_LAUNCH_CONSOLE_NODE', 'DSH_LAUNCH_CONSOLE_PROFILE') {
    Remove-Item ("Env:" + $k) -ErrorAction SilentlyContinue
}

# seed versions cache so "omitted --dsh-version" (recommended_version) is deterministic
$seedVersion = '9.8.7'
$versionsCache = Join-Path $isoTemp 'DSH-Launch-Console-versions.json'
$seedDoc = [ordered]@{
    latest     = $seedVersion
    tags       = [ordered]@{ latest = $seedVersion }
    fetched_at = [int][double]::Parse((Get-Date -UFormat %s))
    versions   = @([ordered]@{ version = $seedVersion; tag = 'latest'; published = '' })
}
$seedDoc | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $versionsCache -Encoding utf8NoBOM

$gui = $null
$onlineReady = $false

Write-Host ("== DSH Launch Console CLI regression ==")
Write-Host ("exe      : " + $script:ExePath)
Write-Host ("version? : expect " + $ExpectVersion + "  size=" + $exeItem.Length + "  sha256=" + (Get-FileHash -LiteralPath $script:ExePath -Algorithm SHA256).Hash)
Write-Host ("run dir  : " + $script:RunDir)
Write-Host ("port     : " + $basePort + "   mutex: " + $mutexName)

try {
    # ------------------------------------------------------------- version gate
    $expectHuman = 'DSH Launch Console ' + $ExpectVersion
    $gate = Invoke-Cli @('--version')
    if (-not (($gate.Exit -eq 0) -and ($gate.Out -eq $expectHuman))) {
        Check 'version gate: exe reports expected version' $false ("exit=$($gate.Exit) out=" + (Redact $gate.Out) + " expected=" + $expectHuman)
        throw [System.InvalidOperationException]::new('exe version mismatch; aborting before running tests')
    }
    Check 'version gate: exe reports expected version' $true

    # ------------------------------------------------------------- Phase 0
    Write-Host "--- Phase 0: version / help / parse errors ---"

    $r = Invoke-Cli @('--version')
    Check 'version: human line' (($r.Exit -eq 0) -and ($r.Out -eq $expectHuman)) ("exit=$($r.Exit) out=" + (Redact $r.Out))

    $r = Invoke-Cli @('--version', '--json')
    $j = Check-Ok 'version: --json envelope' $r
    Check 'version: --json matches expected' ([string](Val (Val $j 'data') 'version') -eq $ExpectVersion) ("out=" + (Redact $r.Out))

    $r = Invoke-Cli @('-V', '--json')
    $j = Check-Ok 'version: -V alias' $r
    Check 'version: -V value' ([string](Val (Val $j 'data') 'version') -eq $ExpectVersion)

    $r = Invoke-Cli @('help')
    Check 'help: human text' (($r.Exit -eq 0) -and $r.Out.Contains('instance create') -and $r.Out.Contains('settings set') -and $r.Out.Contains('--tree')) ("exit=$($r.Exit)")

    $r = Invoke-Cli @('help', '--json')
    $j = Check-Ok 'help: --json envelope' $r
    $helpText = [string](Val (Val $j 'data') 'help')
    Check 'help: --json data.help' ($helpText.Contains('instance create')) ''

    $r = Invoke-Cli @('--help')
    Check 'help: --help flag' (($r.Exit -eq 0) -and $r.Out.Contains('instance list'))
    $r = Invoke-Cli @('-h')
    Check 'help: -h flag' (($r.Exit -eq 0) -and $r.Out.Contains('status'))

    $r = Invoke-Cli @('bogus', '--json'); Check-Err 'parse: unknown command -> 2' $r 2
    $r = Invoke-Cli @('instance', '--json'); Check-Err 'parse: bare instance -> 2' $r 2
    $r = Invoke-Cli @('settings', '--json'); Check-Err 'parse: bare settings -> 2' $r 2
    $r = Invoke-Cli @('instance', 'bogus', '--json'); Check-Err 'parse: unknown instance subcommand -> 2' $r 2
    $r = Invoke-Cli @('instance', 'show', '--json'); Check-Err 'parse: show missing target -> 2' $r 2
    $r = Invoke-Cli @('instance', 'show', 'global', 'extra', '--json'); Check-Err 'parse: show extra arg -> 2' $r 2

    # ------------------------------------------------------------- Phase 1
    Write-Host "--- Phase 1: offline ---"

    $r = Invoke-Cli @('status', '--json')
    $j = Check-Ok 'status(offline): envelope' $r
    $d = Val $j 'data'
    Check 'status(offline): launcher stopped' ([string](Val $d 'launcher') -eq 'stopped') ("out=" + (Redact $r.Out))
    Check 'status(offline): version' ([string](Val $d 'version') -eq $ExpectVersion)
    Check 'status(offline): only global, 0 running' (([int](Val $d 'instances') -eq 1) -and ([int](Val $d 'running') -eq 0))
    Check 'status(offline): url from env' ([string](Val $d 'url') -eq $baseUrl)
    Check 'status(offline): profile web' ([string](Val $d 'profile') -eq 'web')
    Check 'status(offline): language zh|en' (@('zh', 'en') -contains [string](Val $d 'language'))
    Check 'status(offline): theme light' ([string](Val $d 'theme') -eq 'light')
    Check 'status(offline): documented fields present' ((Has-Prop $d 'launcher') -and (Has-Prop $d 'version') -and (Has-Prop $d 'instances') -and (Has-Prop $d 'running') -and (Has-Prop $d 'url') -and (Has-Prop $d 'profile') -and (Has-Prop $d 'language') -and (Has-Prop $d 'theme'))
    $r = Invoke-Cli @('status', 'extra', '--json'); Check-Err 'status: extra arg -> 2' $r 2

    $r = Invoke-Cli @('settings', 'get', '--json')
    $j = Check-Ok 'settings get(offline): envelope' $r
    $d = Val $j 'data'
    Check 'settings get(offline): url' ([string](Val $d 'url') -eq $baseUrl)
    Check 'settings get(offline): profile' ([string](Val $d 'profile') -eq 'web')
    Check 'settings get(offline): close_action' ([string](Val $d 'close_action') -eq 'tray')
    Check 'settings get(offline): auto_open_browser' ((Val $d 'auto_open_browser') -eq $true)
    Check 'settings get(offline): theme' ([string](Val $d 'theme') -eq 'light')
    Check 'settings get(offline): language zh|en' (@('zh', 'en') -contains [string](Val $d 'language'))
    $r = Invoke-Cli @('settings', 'get', 'extra', '--json'); Check-Err 'settings get: extra arg -> 2' $r 2
    $r = Invoke-Cli @('settings', 'set', 'theme', '--json'); Check-Err 'settings set: missing value -> 2' $r 2

    $r = Invoke-Cli @('instance', 'list', '--json')
    $items = Get-ListItems $r
    Check 'list(offline): one item (global)' (($r.Exit -eq 0) -and ($items.Count -eq 1)) ("exit=$($r.Exit) count=$($items.Count)")
    $g = if ($items.Count -ge 1) { $items[0] } else { $null }
    Check 'list(offline): item id global' ([string](Val $g 'id') -eq 'global')
    Check 'list(offline): item has documented fields' ((Has-Prop $g 'id') -and (Has-Prop $g 'name') -and (Has-Prop $g 'port') -and (Has-Prop $g 'profile') -and (Has-Prop $g 'version') -and (Has-Prop $g 'own_home') -and (Has-Prop $g 'home') -and (Has-Prop $g 'parent_id') -and (Has-Prop $g 'parent_name') -and (Has-Prop $g 'ephemeral') -and (Has-Prop $g 'created_at') -and (Has-Prop $g 'ttl_secs') -and (Has-Prop $g 'running') -and (Has-Prop $g 'state') -and (Has-Prop $g 'url'))
    Check 'list(offline): no token field (semantics 2)' (-not (Has-Prop $g 'token'))
    Check 'list(offline): global stopped, empty version' (([string](Val $g 'state') -eq 'stopped') -and ((Val $g 'running') -eq $false) -and ([string](Val $g 'version') -eq ''))
    Check 'list(offline): global port = env port' ([int](Val $g 'port') -eq $basePort)
    $r = Invoke-Cli @('instance', 'list', 'extra', '--json'); Check-Err 'list: extra arg -> 2' $r 2
    $r = Invoke-Cli @('instance', 'list', '--tree', '--bogus', '--json'); Check-Err 'list: unknown flag -> 2' $r 2

    $r = Invoke-Cli @('instance', 'list', '--tree', '--json')
    $d = Get-Data $r
    $roots = if ($null -ne $d) { @($d.instances) } else { @() }
    Check 'tree(offline): single root = global' (($r.Exit -eq 0) -and ($roots.Count -eq 1) -and ([string](Val $roots[0] 'id') -eq 'global')) ("exit=$($r.Exit) roots=$($roots.Count)")
    Check 'tree(offline): no children key on leaf' (-not (Has-Prop $roots[0] 'children'))

    $r = Invoke-Cli @('instance', 'show', 'global', '--json')
    $j = Check-Ok 'show(offline): global ok' $r
    $d = Val $j 'data'
    Check 'show(offline): id/state/version' (([string](Val $d 'id') -eq 'global') -and ([string](Val $d 'state') -eq 'stopped') -and ([string](Val $d 'version') -eq ''))
    Check 'show(offline): no token while stopped' (-not (Has-Prop $d 'token'))
    $r = Invoke-Cli @('instance', 'show', 'nope-xyz', '--json'); Check-Err 'show: nonexistent -> 3' $r 3

    # ---- create: uninstalled version recorded, "" vs omitted (semantics 1)
    $r = Invoke-Cli @('instance', 'create', '--name', 'M1 Alpha', '--dsh-version', '9.9.9-uninstalled', '--json')
    $j = Check-Ok 'create: uninstalled version accepted' $r
    $d = Val $j 'data'
    $idA = [string](Val $d 'id')
    Check 'create: id instN' ($idA -match '^inst\d+$') ("id=$idA")
    Check 'create: name kept' ([string](Val $d 'name') -eq 'M1 Alpha')
    Check 'create: version recorded (not installed yet)' ([string](Val $d 'version') -eq '9.9.9-uninstalled')
    Check 'create: stopped, own_home true, no token' (([string](Val $d 'state') -eq 'stopped') -and ((Val $d 'own_home') -eq $true) -and (-not (Has-Prop $d 'token')))
    Check 'create: ephemeral false ttl 0' (((Val $d 'ephemeral') -eq $false) -and ([int](Val $d 'ttl_secs') -eq 0))

    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-emptyver', '--dsh-version', '', '--json')
    $j = Check-Ok 'create: explicit empty version' $r
    $d = Val $j 'data'
    $idE = [string](Val $d 'id')
    Check 'create: empty string recorded as empty' ([string](Val $d 'version') -eq '') ("out=" + (Redact $r.Out))

    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-defaultver', '--json')
    $j = Check-Ok 'create: omitted version (recommended)' $r
    $d = Val $j 'data'
    $idD = [string](Val $d 'id')
    Check 'create: omitted -> recommended_version (seeded)' ([string](Val $d 'version') -eq $seedVersion) ("out=" + (Redact $r.Out))

    Check 'create: "" and omitted differ (semantics 1)' (($idE -ne $idD) -and ([string](Val (Get-Data (Invoke-Cli @('instance', 'show', $idE, '--json'))) 'version') -eq '') -and ([string](Val (Get-Data (Invoke-Cli @('instance', 'show', $idD, '--json'))) 'version') -eq $seedVersion))

    $r = Invoke-Cli @('instance', 'show', 'm1 alpha', '--json')
    $j = Check-Ok 'show: by name case-insensitive' $r
    Check 'show: name lookup resolves same id' ([string](Val (Val $j 'data') 'id') -eq $idA)

    # ---- update: version alias, uninstalled accepted, "" clears, omitted keeps
    $r = Invoke-Cli @('instance', 'update', $idA, '--version', '9.7.7', '--json')
    $j = Check-Ok 'update: --version alias' $r
    Check 'update: --version sets instance version' ([string](Val (Val $j 'data') 'version') -eq '9.7.7')
    $r = Invoke-Cli @('instance', 'update', $idA, '--dsh-version', '9.9.9-uninstalled', '--json')
    $j = Check-Ok 'update: uninstalled version accepted' $r
    Check 'update: recorded back' ([string](Val (Val $j 'data') 'version') -eq '9.9.9-uninstalled')

    $r = Invoke-Cli @('instance', 'update', $idD, '--dsh-version', '', '--json')
    $j = Check-Ok 'update: explicit "" clears version' $r
    Check 'update: version now empty' ([string](Val (Val $j 'data') 'version') -eq '')
    $r = Invoke-Cli @('instance', 'update', $idD, '--profile', 'peek', '--json')
    $j = Check-Ok 'update: omitted version keeps value' $r
    Check 'update: profile changed, version still empty' (([string](Val (Val $j 'data') 'profile') -eq 'peek') -and ([string](Val (Val $j 'data') 'version') -eq ''))

    $r = Invoke-Cli @('instance', 'update', $idE, '--dsh-version', '8.8.8-nope', '--json')
    $j = Check-Ok 'update: set non-empty on empty instance' $r
    $r = Invoke-Cli @('instance', 'update', $idE, '--dsh-version', '', '--json')
    $j = Check-Ok 'update: clear back to empty' $r
    Check 'update: cleared again' ([string](Val (Val $j 'data') 'version') -eq '')

    $r = Invoke-Cli @('instance', 'update', $idA, '--json'); Check-Err 'update: no fields -> 2' $r 2
    $r = Invoke-Cli @('instance', 'update', 'nope-xyz', '--name', 'q', '--json'); Check-Err 'update: nonexistent -> 3' $r 3
    $r = Invoke-Cli @('instance', 'update', $idA, '--profile', '', '--json'); Check-Err 'update: empty profile -> 4' $r 4

    # ---- depth (semantics 3)
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-a', '--json')
    $j = Check-Ok 'depth: create no-parent A' $r
    $idA2 = [string](Val (Val $j 'data') 'id')
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-b', '--parent', $idA2, '--json')
    $j = Check-Ok 'depth: create B under A' $r
    $idB2 = [string](Val (Val $j 'data') 'id')
    Check 'depth: B.parent_id = A' ([string](Val (Val $j 'data') 'parent_id') -eq $idA2)
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-c', '--parent', $idB2, '--json')
    $j = Check-Ok 'depth: create C under B' $r
    $idC2 = [string](Val (Val $j 'data') 'id')
    Check 'depth: C.parent_id = B' ([string](Val (Val $j 'data') 'parent_id') -eq $idB2)
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-d', '--parent', $idC2, '--json')
    Check-Err 'depth: D under C rejected -> 4' $r 4

    # negative cases while 6 user instances exist
    $portB = [int](Val (Get-Data (Invoke-Cli @('instance', 'show', $idB2, '--json'))) 'port')
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-dupport', '--port', "$portB", '--json'); Check-Err 'create: duplicate port -> 4' $r 4
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-lowport', '--port', '80', '--json'); Check-Err 'create: port < 1024 -> 4' $r 4
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-badport', '--port', 'abc', '--json'); Check-Err 'create: non-numeric port -> 2' $r 2
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-bigport', '--port', '70000', '--json'); Check-Err 'create: port > 65535 -> 2' $r 2
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-b', '--json'); Check-Err 'create: duplicate name (case-insensitive) -> 4' $r 4
    $r = Invoke-Cli @('instance', 'create', '--name', 'global', '--json'); Check-Err 'create: reserved name global -> 4' $r 4
    $r = Invoke-Cli @('instance', 'create', '--name', 'inst9', '--json'); Check-Err 'create: reserved name instN -> 4' $r 4
    $r = Invoke-Cli @('instance', 'create', '--name', '', '--json'); Check-Err 'create: empty name -> 4' $r 4
    $longName = 'm1-' + ('x' * 40)
    $r = Invoke-Cli @('instance', 'create', '--name', $longName, '--json'); Check-Err 'create: name > 40 chars -> 4' $r 4
    $r = Invoke-Cli @('instance', 'create', '--name', "m1`tbad", '--json'); Check-Err 'create: control char in name -> 4' $r 4
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-ttlms', '--ephemeral', '--ttl', '500ms', '--json'); Check-Err 'create: ttl ms rejected -> 2' $r 2
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-x', '--bogus', '--json'); Check-Err 'create: unknown flag -> 2' $r 2
    $r = Invoke-Cli @('instance', 'create', '--dsh-version', '', '--json'); Check-Err 'create: missing --name -> 2' $r 2
    $r = Invoke-Cli @('instance', 'create', '--name', '--json'); Check-Err 'create: --name missing value -> 2' $r 2

    # ---- global child chain (semantics 3)
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-g1', '--parent', 'global', '--json')
    $j = Check-Ok 'depth: create G1 under global' $r
    $idG1 = [string](Val (Val $j 'data') 'id')
    Check 'depth: G1.parent_id = global' ([string](Val (Val $j 'data') 'parent_id') -eq 'global')
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-g2', '--parent', $idG1, '--json')
    $j = Check-Ok 'depth: create G2 under G1' $r
    $idG2 = [string](Val (Val $j 'data') 'id')
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-g3', '--parent', $idG2, '--json')
    Check-Err 'depth: G3 under G2 rejected -> 4' $r 4

    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-overflow', '--json'); Check-Err 'quota: 9th instance -> 4 (8 max)' $r 4
    $r = Invoke-Cli @('instance', 'list', '--json')
    Check 'quota: still 9 total items (global + 8)' ((Get-InstancesCount $r) -eq 9) ("count=$(Get-InstancesCount $r)")

    # ---- tree shape
    $r = Invoke-Cli @('instance', 'list', '--tree', '--json')
    $d = Get-Data $r
    $roots = if ($null -ne $d) { @($d.instances) } else { @() }
    Check 'tree: global is first root' (($r.Exit -eq 0) -and ($roots.Count -ge 1) -and ([string](Val $roots[0] 'id') -eq 'global'))
    $nodeA = Find-ById $roots $idA2
    $chA = @(Val $nodeA 'children')
    Check 'tree: A has exactly child B' (($null -ne $nodeA) -and ($chA.Count -eq 1) -and ([string](Val $chA[0] 'id') -eq $idB2)) ("children=$($chA.Count)")
    $chB = if ($chA.Count -ge 1) { @(Val $chA[0] 'children') } else { @() }
    Check 'tree: B has exactly child C' (($chB.Count -eq 1) -and ([string](Val $chB[0] 'id') -eq $idC2))
    $gRoot = Find-ById $roots 'global'
    $gCh = @(Val $gRoot 'children')
    $g1Node = $gCh | Where-Object { [string]$_.id -eq $idG1 } | Select-Object -First 1
    Check 'tree: global has child G1' ($null -ne $g1Node)
    $g2Node = if ($null -ne $g1Node) { @(Val $g1Node 'children') | Where-Object { [string]$_.id -eq $idG2 } | Select-Object -First 1 } else { $null }
    Check 'tree: G1 has child G2' ($null -ne $g2Node)

    # ---- delete rules
    Check 'delete: managed dir exists before delete' (Test-Path -LiteralPath (Join-Path $dataDir ("instances\" + $idA2)))
    $r = Invoke-Cli @('instance', 'delete', $idA2, '--json'); Check-Err 'delete: parent without --recursive -> 4' $r 4
    $r = Invoke-Cli @('instance', 'delete', $idA2, '--recursive', '--json')
    $j = Check-Ok 'delete: recursive parent ok' $r
    $d = Val $j 'data'
    $deleted = @(Val $d 'deleted')
    Check 'delete: deleted A,B,C' ($deleted.Count -eq 3 -and ($deleted -contains $idA2) -and ($deleted -contains $idB2) -and ($deleted -contains $idC2))
    Check 'delete: managed_dir_removed true' ((Val $d 'managed_dir_removed') -eq $true)
    Check 'delete: managed dirs gone' ((-not (Test-Path -LiteralPath (Join-Path $dataDir ("instances\" + $idA2)))) -and (-not (Test-Path -LiteralPath (Join-Path $dataDir ("instances\" + $idB2)))) -and (-not (Test-Path -LiteralPath (Join-Path $dataDir ("instances\" + $idC2)))))
    $r = Invoke-Cli @('instance', 'list', '--json')
    Check 'delete: list count 6 after chain delete' ((Get-InstancesCount $r) -eq 6) ("count=$(Get-InstancesCount $r)")

    $r = Invoke-Cli @('instance', 'delete', $idG1, '--json'); Check-Err 'delete: G1 without --recursive -> 4' $r 4
    $r = Invoke-Cli @('instance', 'delete', $idG1, '--recursive', '--json')
    $j = Check-Ok 'delete: recursive G1 ok' $r
    $deleted = @(Val (Val $j 'data') 'deleted')
    Check 'delete: deleted G1,G2' ($deleted.Count -eq 2 -and ($deleted -contains $idG1) -and ($deleted -contains $idG2))
    $r = Invoke-Cli @('instance', 'list', '--json')
    Check 'delete: list count 4 after G delete' ((Get-InstancesCount $r) -eq 4) ("count=$(Get-InstancesCount $r)")

    $r = Invoke-Cli @('instance', 'delete', 'global', '--json'); Check-Err 'delete: global protected -> 4' $r 4
    $r = Invoke-Cli @('instance', 'delete', 'nope-xyz', '--json'); Check-Err 'delete: nonexistent -> 3' $r 3

    # keep-data
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-keep', '--dsh-version', '', '--json')
    $j = Check-Ok 'keep-data: create instance' $r
    $idK = [string](Val (Val $j 'data') 'id')
    $dirK = Join-Path $dataDir ("instances\" + $idK)
    Check 'keep-data: managed dir created' (Test-Path -LiteralPath $dirK)
    $r = Invoke-Cli @('instance', 'delete', $idK, '--keep-data', '--json')
    $j = Check-Ok 'keep-data: delete with --keep-data ok' $r
    $d = Val $j 'data'
    Check 'keep-data: kept flag true, removed false' (((Val $d 'managed_dir_kept') -eq $true) -and ((Val $d 'managed_dir_removed') -eq $false))
    Check 'keep-data: dir still exists' (Test-Path -LiteralPath $dirK)
    $r = Invoke-Cli @('instance', 'list', '--json')
    Check 'keep-data: config removed' (-not ((Get-ListItems $r) | Where-Object { [string]$_.id -eq $idK }))
    Remove-Item -LiteralPath $dirK -Recurse -Force -ErrorAction SilentlyContinue

    # delete by name (case-insensitive)
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-byname', '--dsh-version', '', '--json')
    $j = Check-Ok 'delete-by-name: create' $r
    $idBN = [string](Val (Val $j 'data') 'id')
    $r = Invoke-Cli @('instance', 'delete', 'M1-BYNAME', '--json')
    $j = Check-Ok 'delete by name (case-insensitive)' $r
    Check 'delete-by-name: id removed' (@(Val (Val $j 'data') 'deleted') -contains $idBN)

    # ephemeral / ttl
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-eph-default', '--ephemeral', '--json')
    $j = Check-Ok 'ephemeral: default create' $r
    $idEph1 = [string](Val (Val $j 'data') 'id')
    Check 'ephemeral: default ttl 1800s' (((Val (Val $j 'data') 'ephemeral') -eq $true) -and ([int](Val (Val $j 'data') 'ttl_secs') -eq 1800))
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-eph-30m', '--ephemeral', '--ttl', '30m', '--json')
    $j = Check-Ok 'ephemeral: --ttl 30m create' $r
    $idEph2 = [string](Val (Val $j 'data') 'id')
    Check 'ephemeral: ttl 30m -> 1800s' ([int](Val (Val $j 'data') 'ttl_secs') -eq 1800)
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-ttl-only', '--ttl', '5m', '--json')
    $j = Check-Ok 'ttl without ephemeral: accepted' $r
    $idTtl = [string](Val (Val $j 'data') 'id')
    Check 'ttl only applies to ephemeral' (((Val (Val $j 'data') 'ephemeral') -eq $false) -and ([int](Val (Val $j 'data') 'ttl_secs') -eq 0))
    foreach ($id in @($idEph1, $idEph2, $idTtl)) {
        $r = Invoke-Cli @('instance', 'delete', $id, '--json')
        Check ("ephemeral: delete " + $id) ($r.Exit -eq 0)
    }

    # own_home parsing & profile fallback
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-own-false', '--own-home', 'false', '--dsh-version', '', '--json')
    $j = Check-Ok 'create: --own-home false' $r
    $idOF = [string](Val (Val $j 'data') 'id')
    Check 'create: own_home false recorded' ((Val (Val $j 'data') 'own_home') -eq $false)
    $r = Invoke-Cli @('instance', 'delete', $idOF, '--json'); Check-Exit 'create: cleanup own-home instance' $r 0

    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-own-bare', '--own-home', '--dsh-version', '', '--json')
    $j = Check-Ok 'create: bare --own-home accepted' $r
    $idOB = [string](Val (Val $j 'data') 'id')
    Check 'create: bare --own-home -> true' ((Val (Val $j 'data') 'own_home') -eq $true)
    $r = Invoke-Cli @('instance', 'delete', $idOB, '--json'); Check-Exit 'create: cleanup own-bare instance' $r 0

    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-emptyprof', '--profile', '', '--dsh-version', '', '--json')
    $j = Check-Ok 'create: empty profile falls back' $r
    $idEP = [string](Val (Val $j 'data') 'id')
    Check 'create: profile fallback = settings profile (web)' ([string](Val (Val $j 'data') 'profile') -eq 'web')
    $r = Invoke-Cli @('instance', 'delete', $idEP, '--json'); Check-Exit 'create: cleanup emptyprof instance' $r 0

    # ---- settings get/set offline
    $r = Invoke-Cli @('settings', 'set', 'theme', 'blue', '--json'); Check-Err 'settings: invalid theme -> 4' $r 4
    $r = Invoke-Cli @('settings', 'set', 'foo', 'bar', '--json'); Check-Err 'settings: unknown key -> 2' $r 2
    $r = Invoke-Cli @('settings', 'set', 'language', 'fr', '--json'); Check-Err 'settings: invalid language -> 4' $r 4
    $r = Invoke-Cli @('settings', 'set', 'close_action', 'nope', '--json'); Check-Err 'settings: invalid close_action -> 4' $r 4
    $r = Invoke-Cli @('settings', 'set', 'auto_open_browser', 'yes', '--json'); Check-Err 'settings: invalid auto_open_browser -> 4' $r 4
    $r = Invoke-Cli @('settings', 'set', 'profile', '', '--json'); Check-Err 'settings: empty profile -> 4' $r 4
    $r = Invoke-Cli @('settings', 'set', 'url', 'ftp://example.invalid', '--json'); Check-Err 'settings: non-http url -> 4' $r 4
    $r = Invoke-Cli @('settings', 'set', 'url', 'http://127.0.0.1:80', '--json'); Check-Err 'settings: url port < 1024 -> 4' $r 4

    $r = Invoke-Cli @('settings', 'set', 'theme', 'dark', '--json'); $j = Check-Ok 'settings: set theme dark' $r
    Check 'settings: set returns key/value' (([string](Val (Val $j 'data') 'key') -eq 'theme') -and ([string](Val (Val $j 'data') 'value') -eq 'dark'))
    Check 'settings: theme persisted' ([string](Val (Get-Data (Invoke-Cli @('settings', 'get', '--json'))) 'theme') -eq 'dark')
    $r = Invoke-Cli @('settings', 'set', 'theme', 'light', '--json'); Check-Exit 'settings: restore theme light' $r 0

    $r = Invoke-Cli @('settings', 'set', 'language', 'en', '--json'); Check-Exit 'settings: set language en' $r 0
    Check 'settings: language en persisted' ([string](Val (Get-Data (Invoke-Cli @('settings', 'get', '--json'))) 'language') -eq 'en')
    $r = Invoke-Cli @('settings', 'set', 'language', 'zh', '--json'); Check-Exit 'settings: restore language zh' $r 0

    $r = Invoke-Cli @('settings', 'set', 'close_action', 'exit', '--json'); Check-Exit 'settings: set close_action exit' $r 0
    Check 'settings: close_action persisted' ([string](Val (Get-Data (Invoke-Cli @('settings', 'get', '--json'))) 'close_action') -eq 'exit')
    $r = Invoke-Cli @('settings', 'set', 'close_action', 'tray', '--json'); Check-Exit 'settings: restore close_action tray' $r 0

    $r = Invoke-Cli @('settings', 'set', 'auto_open_browser', 'false', '--json'); Check-Exit 'settings: set auto_open_browser false' $r 0
    Check 'settings: auto_open_browser persisted' ((Val (Get-Data (Invoke-Cli @('settings', 'get', '--json'))) 'auto_open_browser') -eq $false)
    $r = Invoke-Cli @('settings', 'set', 'auto_open_browser', 'true', '--json'); Check-Exit 'settings: restore auto_open_browser true' $r 0

    $r = Invoke-Cli @('settings', 'set', 'profile', 'm1prof', '--json'); Check-Exit 'settings: set profile m1prof' $r 0
    Check 'settings: profile persisted' ([string](Val (Get-Data (Invoke-Cli @('settings', 'get', '--json'))) 'profile') -eq 'm1prof')
    Check 'settings: profile mirrors global instance' ([string](Val (Get-Data (Invoke-Cli @('instance', 'show', 'global', '--json'))) 'profile') -eq 'm1prof')
    $r = Invoke-Cli @('settings', 'set', 'profile', 'web', '--json'); Check-Exit 'settings: restore profile web' $r 0

    # global update restrictions (offline; profile mirror works without env URL interference)
    $r = Invoke-Cli @('instance', 'update', 'global', '--name', 'm1-renamed', '--json'); Check-Err 'global: rename rejected -> 4' $r 4
    $r = Invoke-Cli @('instance', 'update', 'global', '--dsh-version', '9.9.9', '--json'); Check-Err 'global: version rejected -> 4' $r 4
    $r = Invoke-Cli @('instance', 'update', 'global', '--home', 'C:\m1-home', '--json'); Check-Err 'global: home rejected -> 4' $r 4
    $r = Invoke-Cli @('instance', 'update', 'global', '--own-home', 'false', '--json'); Check-Err 'global: own_home rejected -> 4' $r 4

    # offline lifecycle commands -> 5
    $r = Invoke-Cli @('instance', 'start', $idA, '--no-browser', '--json'); Check-Err 'offline: start -> 5' $r 5
    $r = Invoke-Cli @('instance', 'stop', $idA, '--json'); Check-Err 'offline: stop -> 5' $r 5
    $r = Invoke-Cli @('instance', 'open', $idA, '--json'); Check-Err 'offline: open -> 5' $r 5
    $r = Invoke-Cli @('instance', 'wait', $idA, '--state', 'running', '--timeout', '2s', '--json'); Check-Err 'offline: wait -> 5' $r 5
    $r = Invoke-Cli @('instance', 'start', 'nope-xyz', '--json'); Check-Err 'offline: start nonexistent -> 5 (runs before lookup)' $r 5

    # stale ephemeral left for GUI startup cleanup
    $r = Invoke-Cli @('instance', 'create', '--name', 'm1-stale-eph', '--ephemeral', '--json')
    $j = Check-Ok 'online-prep: create stale ephemeral' $r
    $idStale = [string](Val (Val $j 'data') 'id')
    Check 'online-prep: stale ephemeral listed offline' ([bool]((Get-ListItems (Invoke-Cli @('instance', 'list', '--json'))) | Where-Object { [string]$_.id -eq $idStale }))

    # ------------------------------------------------------------- Phase 2
    Write-Host "--- Phase 2: online (isolated GUI process) ---"
    if ($SkipOnline) {
        Write-Host '  SKIP  online phase (--SkipOnline)'
    }
    else {
        $gui = Start-Process -FilePath $script:ExePath -PassThru
        $deadline = (Get-Date).AddSeconds($OnlineWaitSeconds)
        while ((Get-Date) -lt $deadline -and -not (Test-Path -LiteralPath $ctlPath)) {
            if ($gui.HasExited) { break }
            Start-Sleep -Milliseconds 200
        }
        $onlineReady = Test-Path -LiteralPath $ctlPath
        Check 'online: GUI control channel created' $onlineReady ("ctl exists=$onlineReady guiExited=$($gui.HasExited)")
        if ($onlineReady) {
            Start-Sleep -Milliseconds 300

            $statusD = $null
            for ($i = 0; $i -lt 40; $i++) {
                $statusD = Get-Data (Invoke-Cli @('status', '--json'))
                if ($null -ne $statusD -and [string](Val $statusD 'launcher') -eq 'running') { break }
                Start-Sleep -Milliseconds 250
            }
            Check 'online: status launcher running' (($null -ne $statusD) -and ([string](Val $statusD 'launcher') -eq 'running')) ''
            Check 'online: startup cleaned stale ephemeral (4 total)' (($null -ne $statusD) -and ([int](Val $statusD 'instances') -eq 4)) ("instances=" + (Val $statusD 'instances'))

            $items = Get-ListItems (Invoke-Cli @('instance', 'list', '--json'))
            Check 'online: list has 4 items' ($items.Count -eq 4) ("count=$($items.Count)")
            Check 'online: stale ephemeral gone' (-not ([bool]($items | Where-Object { [string]$_.id -eq $idStale })))
            Check 'online: list items carry no token' (-not (@($items | Where-Object { Has-Prop $_ 'token' }).Count -gt 0))

            $j = Check-Ok 'online: list --tree ok' (Invoke-Cli @('instance', 'list', '--tree', '--json'))
            $roots = @((Val (Val $j 'data') 'instances'))
            Check 'online: tree first root global' (($roots.Count -gt 0) -and ([string](Val $roots[0] 'id') -eq 'global'))

            $r = Invoke-Cli @('instance', 'show', $idA, '--json')
            $j = Check-Ok 'online: show instance ok' $r
            $d = Val $j 'data'
            Check 'online: show stopped instance, no token, uninstalled version kept' ((([string](Val $d 'id') -eq $idA) -and ([string](Val $d 'state') -eq 'stopped') -and (-not (Has-Prop $d 'token')) -and ([string](Val $d 'version') -eq '9.9.9-uninstalled')))
            $r = Invoke-Cli @('instance', 'show', 'nope-xyz', '--json'); Check-Err 'online: show nonexistent -> 3' $r 3

            $r = Invoke-Cli @('instance', 'open', $idA, '--json'); Check-Err 'online: open not-running -> 4' $r 4
            $r = Invoke-Cli @('instance', 'open', 'nope-xyz', '--json'); Check-Err 'online: open nonexistent -> 3' $r 3

            $r = Invoke-Cli @('instance', 'wait', $idA, '--state', 'stopped', '--timeout', '5s', '--json')
            $j = Check-Ok 'online: wait stopped -> 0' $r
            $d = Val $j 'data'
            Check 'online: wait result stopped, no token' ((([string](Val $d 'id') -eq $idA) -and ([string](Val $d 'state') -eq 'stopped') -and (-not (Has-Prop $d 'token'))))
            $r = Invoke-Cli @('instance', 'wait', $idA, '--state', 'running', '--timeout', '2s', '--json'); Check-Err 'online: wait running timeout -> 6' $r 6
            $r = Invoke-Cli @('instance', 'wait', 'nope-xyz', '--state', 'stopped', '--timeout', '2s', '--json'); Check-Err 'online: wait nonexistent -> 3' $r 3
            $r = Invoke-Cli @('instance', 'wait', $idA, '--state', 'bogus', '--json'); Check-Err 'online: wait invalid state -> 2' $r 2

            $r = Invoke-Cli @('instance', 'stop', $idA, '--json')
            $j = Check-Ok 'online: stop stopped instance -> 0' $r
            Check 'online: stop result stopped, no token' ((([string](Val (Val $j 'data') 'id') -eq $idA) -and ([string](Val (Val $j 'data') 'state') -eq 'stopped') -and (-not (Has-Prop (Val $j 'data') 'token'))))
            $r = Invoke-Cli @('instance', 'stop', $idA, '--no-wait', '--json'); Check-Exit 'online: stop --no-wait -> 0' $r 0
            $r = Invoke-Cli @('instance', 'stop', 'nope-xyz', '--json'); Check-Err 'online: stop nonexistent -> 3' $r 3

            $r = Invoke-Cli @('instance', 'start', $idA, '--no-browser', '--json'); Check-Err 'online: start with uninstalled version -> 4 (semantics 1)' $r 4
            $r = Invoke-Cli @('instance', 'start', 'nope-xyz', '--json'); Check-Err 'online: start nonexistent -> 3' $r 3

            # online create/update keep same semantics
            $r = Invoke-Cli @('instance', 'create', '--name', 'm1-online', '--dsh-version', '5.5.5-not-installed', '--json')
            $j = Check-Ok 'online: create with uninstalled version' $r
            $idOn = [string](Val (Val $j 'data') 'id')
            Check 'online: create records version, no token' ((([string](Val (Val $j 'data') 'version') -eq '5.5.5-not-installed') -and (-not (Has-Prop (Val $j 'data') 'token'))))
            $r = Invoke-Cli @('instance', 'update', $idOn, '--dsh-version', '5.5.6-not-installed', '--json')
            $j = Check-Ok 'online: update uninstalled version' $r
            Check 'online: update recorded' ([string](Val (Val $j 'data') 'version') -eq '5.5.6-not-installed')

            # online parent/child + delete rules
            $r = Invoke-Cli @('instance', 'create', '--name', 'm1-op', '--dsh-version', '', '--json')
            $j = Check-Ok 'online: create parent' $r
            $idOP = [string](Val (Val $j 'data') 'id')
            $r = Invoke-Cli @('instance', 'create', '--name', 'm1-oc', '--parent', $idOP, '--dsh-version', '', '--json')
            $j = Check-Ok 'online: create child' $r
            $idOC = [string](Val (Val $j 'data') 'id')
            $r = Invoke-Cli @('instance', 'delete', $idOP, '--json'); Check-Err 'online: delete parent without recursive -> 4' $r 4
            $r = Invoke-Cli @('instance', 'delete', $idOP, '--recursive', '--json')
            $j = Check-Ok 'online: delete parent recursive ok' $r
            $deleted = @(Val (Val $j 'data') 'deleted')
            Check 'online: deleted parent+child' (($deleted -contains $idOP) -and ($deleted -contains $idOC))

            # global update (online)
            $r = Invoke-Cli @('instance', 'update', 'global', '--name', 'm1-renamed', '--json'); Check-Err 'online: global rename rejected -> 4' $r 4
            $r = Invoke-Cli @('instance', 'update', 'global', '--dsh-version', '9.9.9', '--json'); Check-Err 'online: global version rejected -> 4' $r 4
            $r = Invoke-Cli @('instance', 'update', 'global', '--home', 'C:\m1-home', '--json'); Check-Err 'online: global home rejected -> 4' $r 4
            $r = Invoke-Cli @('instance', 'update', 'global', '--own-home', 'false', '--json'); Check-Err 'online: global own_home rejected -> 4' $r 4

            $p2 = Get-OtherPort $basePort
            $r = Invoke-Cli @('instance', 'update', 'global', '--port', "$p2", '--json')
            $j = Check-Ok 'online: global port update allowed' $r
            Check 'online: global port changed' ([int](Val (Val $j 'data') 'port') -eq $p2)
            $g = Get-Data (Invoke-Cli @('settings', 'get', '--json'))
            Check 'online: global port mirrors settings.url' ([string](Val $g 'url') -eq "http://127.0.0.1:$p2") ("url=" + (Val $g 'url'))
            $r = Invoke-Cli @('instance', 'update', 'global', '--port', "$basePort", '--json'); Check-Ok 'online: restore global port' $r | Out-Null
            $g = Get-Data (Invoke-Cli @('settings', 'get', '--json'))
            Check 'online: settings.url restored' ([string](Val $g 'url') -eq $baseUrl)

            $r = Invoke-Cli @('instance', 'update', 'global', '--profile', 'm1global', '--json'); $j = Check-Ok 'online: global profile update allowed' $r
            Check 'online: global profile changed' ([string](Val (Val $j 'data') 'profile') -eq 'm1global')
            $g = Get-Data (Invoke-Cli @('settings', 'get', '--json'))
            Check 'online: global profile mirrors settings.profile' ([string](Val $g 'profile') -eq 'm1global')
            $r = Invoke-Cli @('instance', 'update', 'global', '--profile', 'web', '--json'); Check-Ok 'online: restore global profile' $r | Out-Null

            # settings set/get online
            $r = Invoke-Cli @('settings', 'set', 'theme', 'blue', '--json'); Check-Err 'online: invalid theme -> 4' $r 4
            $p3 = Get-OtherPort $basePort
            while ($p3 -eq $p2) { $p3 = Get-OtherPort $basePort }
            $r = Invoke-Cli @('settings', 'set', 'url', "http://127.0.0.1:$p3", '--json'); Check-Ok 'online: settings set url' $r | Out-Null
            $g = Get-Data (Invoke-Cli @('settings', 'get', '--json'))
            Check 'online: settings url applied' ([string](Val $g 'url') -eq "http://127.0.0.1:$p3")
            Check 'online: settings url mirrors global port' ([int](Val (Get-Data (Invoke-Cli @('instance', 'show', 'global', '--json'))) 'port') -eq $p3)
            $r = Invoke-Cli @('settings', 'set', 'url', $baseUrl, '--json'); Check-Ok 'online: restore settings url' $r | Out-Null

            $r = Invoke-Cli @('settings', 'set', 'profile', 'm1online', '--json'); Check-Ok 'online: settings set profile' $r | Out-Null
            Check 'online: settings profile applied' ([string](Val (Get-Data (Invoke-Cli @('settings', 'get', '--json'))) 'profile') -eq 'm1online')
            Check 'online: settings profile mirrors global' ([string](Val (Get-Data (Invoke-Cli @('instance', 'show', 'global', '--json'))) 'profile') -eq 'm1online')
            $r = Invoke-Cli @('settings', 'set', 'profile', 'web', '--json'); Check-Ok 'online: restore settings profile' $r | Out-Null

            $r = Invoke-Cli @('settings', 'set', 'theme', 'dark', '--json'); Check-Ok 'online: settings theme dark' $r | Out-Null
            Check 'online: theme applied' ([string](Val (Get-Data (Invoke-Cli @('settings', 'get', '--json'))) 'theme') -eq 'dark')
            $r = Invoke-Cli @('settings', 'set', 'theme', 'light', '--json'); Check-Ok 'online: restore theme light' $r | Out-Null

            $r = Invoke-Cli @('settings', 'set', 'language', 'en', '--json'); Check-Ok 'online: settings language en' $r | Out-Null
            Check 'online: language applied' ([string](Val (Get-Data (Invoke-Cli @('settings', 'get', '--json'))) 'language') -eq 'en')
            $r = Invoke-Cli @('settings', 'set', 'language', 'zh', '--json'); Check-Ok 'online: restore language zh' $r | Out-Null

            $r = Invoke-Cli @('settings', 'set', 'close_action', 'exit', '--json'); Check-Ok 'online: settings close_action exit' $r | Out-Null
            Check 'online: close_action applied' ([string](Val (Get-Data (Invoke-Cli @('settings', 'get', '--json'))) 'close_action') -eq 'exit')
            $r = Invoke-Cli @('settings', 'set', 'close_action', 'tray', '--json'); Check-Ok 'online: restore close_action tray' $r | Out-Null

            $r = Invoke-Cli @('settings', 'set', 'auto_open_browser', 'false', '--json'); Check-Ok 'online: settings auto_open_browser false' $r | Out-Null
            Check 'online: auto_open_browser applied' ((Val (Get-Data (Invoke-Cli @('settings', 'get', '--json'))) 'auto_open_browser') -eq $false)
            $r = Invoke-Cli @('settings', 'set', 'auto_open_browser', 'true', '--json'); Check-Ok 'online: restore auto_open_browser true' $r | Out-Null

            $statusD = Get-Data (Invoke-Cli @('status', '--json'))
            Check 'online: final status 5 instances, 0 running' (($null -ne $statusD) -and ([int](Val $statusD 'instances') -eq 5) -and ([int](Val $statusD 'running') -eq 0)) ("instances=" + (Val $statusD 'instances') + " running=" + (Val $statusD 'running'))
            $items = Get-ListItems (Invoke-Cli @('instance', 'list', '--json'))
            Check 'online: final list 5 items, no token fields' (($items.Count -eq 5) -and (-not (@($items | Where-Object { Has-Prop $_ 'token' }).Count -gt 0))) ("count=$($items.Count)")
            $j = Check-Ok 'online: show kept uninstalled version after all' (Invoke-Cli @('instance', 'show', $idOn, '--json'))
            Check 'online: show version 5.5.6-not-installed' ([string](Val (Val $j 'data') 'version') -eq '5.5.6-not-installed')

            # stop our isolated GUI before checking offline fallback
            if ($null -ne $gui -and -not $gui.HasExited) {
                Stop-Process -Id $gui.Id -Force -ErrorAction SilentlyContinue
                try { [void]$gui.WaitForExit(5000) } catch { }
            }
            $gui = $null
            Start-Sleep -Milliseconds 400
            $r = Invoke-Cli @('status', '--json')
            $d = Get-Data $r
            Check 'after GUI exit: status offline again' (($r.Exit -eq 0) -and ([string](Val $d 'launcher') -eq 'stopped')) ("out=" + (Redact $r.Out))
        }
    }
}
catch {
    $script:Fail++
    $msg = 'UNEXPECTED: ' + $_.Exception.Message
    $script:Failures.Add($msg)
    Write-Host ("  FAIL  " + $msg)
}
finally {
    if ($null -ne $gui -and -not $gui.HasExited) {
        try { Stop-Process -Id $gui.Id -Force -ErrorAction SilentlyContinue } catch { }
        try { [void]$gui.WaitForExit(5000) } catch { }
    }
    foreach ($k in $envKeys) {
        if ($null -eq $savedEnv[$k]) { Remove-Item ("Env:" + $k) -ErrorAction SilentlyContinue }
        else { [Environment]::SetEnvironmentVariable($k, $savedEnv[$k], 'Process') }
    }
    if (-not $KeepTemp) {
        for ($i = 0; $i -lt 8; $i++) {
            if (-not (Test-Path -LiteralPath $script:RunDir)) { break }
            try { Remove-Item -LiteralPath $script:RunDir -Recurse -Force -ErrorAction Stop } catch { Start-Sleep -Milliseconds 250 }
        }
    }
    else {
        Write-Host ("kept run dir: " + $script:RunDir)
    }
}

Write-Host ("== SUMMARY: " + $script:Pass + " passed, " + $script:Fail + " failed ==")
if ($script:Fail -gt 0) {
    Write-Host "Failures:"
    foreach ($f in $script:Failures) { Write-Host ("  - " + (Redact $f)) }
    exit 1
}
exit 0
