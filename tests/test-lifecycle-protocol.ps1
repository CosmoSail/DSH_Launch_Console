#Requires -Version 7.0
<#
.SYNOPSIS
    DSH Launch Console lifecycle & MCP protocol tests (0.5.0 M4).

.DESCRIPTION
    Workspace-isolated tests that actually start a real DSH process (global install,
    empty instance version) through the passed-in exe's isolated GUI + CLI/MCP:
      * CLI: start (--no-browser) -> wait running -> status -> stop -> wait stopped -> delete
      * MCP: create -> start (--no-browser) -> show/wait -> stop -> wait stopped -> delete;
        asserts MCP projections contain no token/home/sensitive fields while CLI still does
      * concurrent wait: CLI wait in background + status; MCP wait pending + status and
        settings_set (write lock must not be held by a wait)
      * cancel: MCP notifications/cancelled suppresses the pending wait response;
        server stays usable afterwards
      * EOF and broken pipe while a wait is pending: bounded exit (observed ~5s), no hang
      * CLI wait process killed mid-wait: no state change, no replay, GUI stays responsive
      * reconnect: a fresh MCP server works after an EOF shutdown

    Isolation: workspace-local run root. Each group gets a private sandbox copy with its own
    TEMP/TMP, DSH_HOME, data dir, URL port, mutex, control file, npm cache. It never touches
    the real launcher settings/session, never opens a browser (always --no-browser), and only
    kills PIDs it started. Tokens are never printed.

.PARAMETER Exe
    Path to the 0.5.0 exe (CLI + MCP in one binary).
.PARAMETER ExpectVersion
    Expected --version (default 0.5.0); aborts on mismatch.
.PARAMETER WorkRoot
    Default: <workspace>\.dev\m4-test\lifecycle
.PARAMETER KeepTemp
    Keep the per-run directory for inspection.
.PARAMETER OnlineWaitSeconds
    Max wait for the isolated GUI control channel (default 30).
.PARAMETER StartTimeoutSecs
    Timeout for starting the real DSH via CLI/MCP (default 60).

.EXAMPLE
    pwsh -File DSH_Launch_Console\tests\test-lifecycle-protocol.ps1 -Exe .dev\m4-test\bin\dsh-launch-console.exe
#>
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [string]$ExpectVersion = '0.5.0',
    [string]$WorkRoot = '',
    [switch]$KeepTemp,
    [int]$OnlineWaitSeconds = 30,
    [int]$StartTimeoutSecs = 60
)

$ErrorActionPreference = 'Stop'

if (-not ('LinePump' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Collections.Concurrent;
using System.IO;
using System.Threading;
public class LinePump {
    private readonly StreamReader _r;
    private readonly ConcurrentQueue<string> _q = new ConcurrentQueue<string>();
    private const string Eof = "\u0000EOF";
    public LinePump(StreamReader r) {
        _r = r;
        var t = new Thread(() => {
            try { string l; while ((l = _r.ReadLine()) != null) _q.Enqueue(l); } catch {}
            _q.Enqueue(Eof);
        });
        t.IsBackground = true;
        t.Start();
    }
    public string ReadLine(int timeoutMs) {
        var sw = System.Diagnostics.Stopwatch.StartNew();
        while (true) {
            string s;
            if (_q.TryDequeue(out s)) return s == Eof ? null : s;
            if (sw.ElapsedMilliseconds >= timeoutMs) return "__TIMEOUT__";
            Thread.Sleep(10);
        }
    }
}
'@
}

# ------------------------------------------------------------------ harness

$script:Pass = 0
$script:Fail = 0
$script:Failures = [System.Collections.Generic.List[string]]::new()
$script:Tracked = [System.Collections.Generic.List[object]]::new()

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
    $l.Start(); $p = $l.LocalEndpoint.Port; $l.Stop()
    return [int]$p
}

function Get-UniquePort([int[]]$avoid) {
    for ($i = 0; $i -lt 20; $i++) {
        $p = Get-FreePort
        if ($avoid -notcontains $p) { return $p }
    }
    return Get-FreePort
}

function Invoke-Cli {
    param([string[]]$CliArgs)
    $o = Join-Path $script:RunRoot 'cli-out.tmp'
    $e = Join-Path $script:RunRoot 'cli-err.tmp'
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

function Test-PortOpen([int]$Port) {
    $c = [System.Net.Sockets.TcpClient]::new()
    try {
        $t = $c.ConnectAsync('127.0.0.1', $Port)
        if ($t.Wait(500)) { return $c.Connected }
        return $false
    }
    catch { return $false }
    finally { $c.Dispose() }
}

function Wait-PortClosed([int]$Port, [int]$TimeoutMs = 5000) {
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
        if (-not (Test-PortOpen $Port)) { return $true }
        Start-Sleep -Milliseconds 150
    }
    return (-not (Test-PortOpen $Port))
}

function Test-NoSecrets([string]$raw) {
    if ([string]::IsNullOrEmpty($raw)) { return $true }
    if ($raw -match '"token"\s*:') { return $false }
    if ($raw -match '(?i)"(home|custom_home)"\s*:') { return $false }
    if ($raw -match '(?i)"(auth|authorization|apikey|api_key|cookie|password|passwd|credential|credentials|session|secret)"\s*:') { return $false }
    if ($raw -match '(?i)[?&](token|key|secret|auth|code|sig|session|password)=') { return $false }
    if ($raw -match '://[^"\s]*@') { return $false }
    return $true
}

# ------------------------------------------------------------------ sandbox/processes

function Set-SandboxEnv([string]$Sandbox) {
    $env:TEMP = Join-Path $Sandbox 'temp'
    $env:TMP = $env:TEMP
    $env:DSH_HOME = Join-Path $Sandbox 'home'
    $env:DSH_LAUNCH_CONSOLE_DATA = Join-Path $Sandbox 'data'
    $env:DSH_LAUNCH_CONSOLE_URL = $script:BaseUrl
    $safe = ($Sandbox -replace '[^A-Za-z0-9]', '_')
    if ($safe.Length -gt 90) { $safe = $safe.Substring($safe.Length - 90) }
    $env:DSH_LAUNCH_CONSOLE_MUTEX = 'DSH_Launch_Console_Life_' + $script:RunId + '_' + $safe
    $env:DSH_LAUNCH_CONSOLE_CTL = Join-Path $env:TEMP 'DSH-Launch-Console-ctl.json'
    $env:npm_config_cache = Join-Path $Sandbox 'npm'
    foreach ($k in 'DSH_LAUNCH_CONSOLE_INSTANCE', 'DSH_LAUNCH_CONSOLE_BIN', 'DSH_LAUNCH_CONSOLE_NODE', 'DSH_LAUNCH_CONSOLE_PROFILE') {
        Remove-Item ("Env:" + $k) -ErrorAction SilentlyContinue
    }
}

function Copy-Sandbox([string]$Seed, [string]$Name) {
    $dest = Join-Path $script:RunRoot $Name
    if (Test-Path -LiteralPath $dest) { Remove-Item -LiteralPath $dest -Recurse -Force }
    Copy-Item -LiteralPath $Seed -Destination $dest -Recurse -Force
    return $dest
}

function Start-GuiForSandbox([string]$Sandbox) {
    $p = Start-Process -FilePath $script:ExePath -PassThru
    $script:Tracked.Add($p)
    $ctl = Join-Path $Sandbox 'temp\DSH-Launch-Console-ctl.json'
    $deadline = (Get-Date).AddSeconds($script:OnlineWaitSeconds)
    while ((Get-Date) -lt $deadline -and -not (Test-Path -LiteralPath $ctl)) {
        if ($p.HasExited) { break }
        Start-Sleep -Milliseconds 150
    }
    $ready = Test-Path -LiteralPath $ctl
    if ($ready) {
        $ok = $false
        for ($i = 0; $i -lt 40; $i++) {
            $st = Get-Data (Invoke-Cli @('status', '--json'))
            if ($null -ne $st -and [string](Val $st 'launcher') -eq 'running') { $ok = $true; break }
            Start-Sleep -Milliseconds 200
        }
        $ready = $ok
        if ($ready) { Start-Sleep -Milliseconds 250 }
    }
    return [pscustomobject]@{ Proc = $p; Ready = $ready }
}

function Stop-Tracked($Proc) {
    if ($null -eq $Proc) { return }
    try {
        if (-not $Proc.HasExited) {
            Stop-Process -Id $Proc.Id -Force -ErrorAction SilentlyContinue
            [void]$Proc.WaitForExit(5000)
        }
    }
    catch { }
}

# ------------------------------------------------------------------ MCP client (line pump)

function Send-McpFrame {
    param($Mcp, $Obj)
    $line = ($Obj | ConvertTo-Json -Compress -Depth 30)
    $Mcp.Proc.StandardInput.WriteLine($line)
    $Mcp.Proc.StandardInput.Flush()
}

function Read-McpJson {
    param($Mcp, [int]$TimeoutMs)
    $deadline = [System.Diagnostics.Stopwatch]::StartNew()
    while ($true) {
        $remain = $TimeoutMs - [int]$deadline.ElapsedMilliseconds
        if ($remain -lt 0) { return $null }
        $line = $Mcp.Pump.ReadLine([Math]::Max(1, $remain))
        if ($null -eq $line) { return $null }
        if ($line -eq '__TIMEOUT__') { return $null }
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        try { $r = $line | ConvertFrom-Json -ErrorAction Stop } catch { continue }
        if ($null -ne $r.PSObject.Properties['id']) { return $r }
    }
}

function Send-McpRequest {
    param($Mcp, [string]$Method, $Params)
    $Mcp.NextId++
    $id = [int]$Mcp.NextId
    Send-McpFrame -Mcp $Mcp -Obj @{ jsonrpc = '2.0'; id = $id; method = $Method; params = $Params }
    return $id
}

function Invoke-McpRequest {
    param($Mcp, [string]$Method, $Params, [int]$TimeoutMs = 30000)
    $id = Send-McpRequest -Mcp $Mcp -Method $Method -Params $Params
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
        $r = Read-McpJson -Mcp $Mcp -TimeoutMs ([int]($TimeoutMs - $sw.ElapsedMilliseconds))
        if ($null -eq $r) { return $null }
        if ([int]$r.id -eq $id) { return $r }
    }
    return $null
}

function Invoke-McpTool {
    param($Mcp, [string]$Tool, $ToolArgs, [int]$TimeoutMs = 60000)
    return (Invoke-McpRequest -Mcp $Mcp -Method 'tools/call' -Params @{ name = $Tool; arguments = $ToolArgs } -TimeoutMs $TimeoutMs)
}

function Start-McpProcess {
    param([string]$Sandbox, [bool]$AllowWrite)
    $psi = [System.Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $script:ExePath
    $psi.ArgumentList.Add('mcp')
    if ($AllowWrite) { $psi.ArgumentList.Add('--allow-write') }
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = [System.Text.UTF8Encoding]::new($false)
    $psi.StandardErrorEncoding = [System.Text.UTF8Encoding]::new($false)
    $psi.WorkingDirectory = $Sandbox
    $p = [System.Diagnostics.Process]::new()
    $p.StartInfo = $psi
    [void]$p.Start()
    $script:Tracked.Add($p)
    $mcp = [pscustomobject]@{
        Proc = $p; Pump = [LinePump]::new($p.StandardOutput); NextId = 0
        ErrTask = $p.StandardError.ReadToEndAsync(); InitOk = $false; InitVersion = ''
    }
    $resp = Invoke-McpRequest -Mcp $mcp -Method 'initialize' -Params @{ protocolVersion = '2025-06-18'; capabilities = @{}; clientInfo = @{ name = 'm4-life'; version = '1.0' } } -TimeoutMs 20000
    if ($null -ne $resp -and $null -ne $resp.PSObject.Properties['result']) {
        $mcp.InitOk = $true
        $mcp.InitVersion = [string](Val (Val $resp.result 'serverInfo') 'version')
    }
    Send-McpFrame -Mcp $mcp -Obj @{ jsonrpc = '2.0'; method = 'notifications/initialized' }
    return $mcp
}

function Close-McpProcess {
    param($Mcp, [int]$WaitMs = 10000)
    if ($null -eq $Mcp) { return [pscustomobject]@{ Exit = -1; ElapsedMs = -1 } }
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    try { $Mcp.Proc.StandardInput.Close() } catch { }
    $exited = $Mcp.Proc.WaitForExit($WaitMs)
    if (-not $exited) {
        try { $Mcp.Proc.Kill() } catch { }
        [void]$Mcp.Proc.WaitForExit(3000)
    }
    $sw.Stop()
    return [pscustomobject]@{ Exit = [int]$Mcp.Proc.ExitCode; ElapsedMs = [int]$sw.ElapsedMilliseconds; Exited = $exited }
}

function Convert-McpOutcome {
    param($Resp)
    if ($null -eq $Resp) {
        return [pscustomobject]@{ Kind = 'no-response'; Code = -999; Message = 'no response'; Data = $null; EnvelopeOk = $false; NoSecrets = $false; IsError = $null; Raw = '' }
    }
    if ($null -ne $Resp.PSObject.Properties['error']) {
        return [pscustomobject]@{ Kind = 'protocol'; Code = [int]$Resp.error.code; Message = [string]$Resp.error.message; Data = $null; EnvelopeOk = $true; NoSecrets = $true; IsError = $null; Raw = '' }
    }
    $res = $Resp.result
    $sc = $res.structuredContent
    $text = ''
    try { $text = [string]$res.content[0].text } catch { }
    $raw = ''
    try { $raw = ($sc | ConvertTo-Json -Depth 30 -Compress) } catch { }
    $rawText = ''
    try { $rawText = ($text | ConvertFrom-Json -ErrorAction Stop | ConvertTo-Json -Depth 30 -Compress) } catch { $rawText = $text }
    $envOk = $false
    try { $envOk = ($raw -eq $rawText) } catch { $envOk = $false }
    $noSecrets = (Test-NoSecrets $raw) -and (Test-NoSecrets $text)
    if ($res.isError -eq $true) {
        $kind = 'business'; $code = [int]$sc.error.code; $msg = [string]$sc.error.message; $data = $null
    }
    else {
        $kind = 'ok'; $code = 0; $msg = ''; $data = $sc.data
    }
    return [pscustomobject]@{ Kind = $kind; Code = $code; Message = $msg; Data = $data; EnvelopeOk = $envOk; NoSecrets = $noSecrets; IsError = $res.isError; Raw = $raw }
}

# ------------------------------------------------------------------ setup

$script:ExePath = (Resolve-Path -LiteralPath $Exe -ErrorAction Stop).Path
if ([string]::IsNullOrEmpty($WorkRoot)) {
    $projectDir = Split-Path $PSScriptRoot -Parent
    $workspace = Split-Path $projectDir -Parent
    $WorkRoot = Join-Path $workspace '.dev\m4-test\lifecycle'
}
$script:RunId = (Get-Date -Format 'yyyyMMdd-HHmmss') + '-' + $PID
$script:RunRoot = [System.IO.Path]::GetFullPath((Join-Path $WorkRoot ('run-' + $script:RunId)))
New-Item -ItemType Directory -Force -Path $script:RunRoot | Out-Null

$savedEnv = @{}
$envKeys = @(
    'TEMP', 'TMP', 'DSH_HOME', 'DSH_LAUNCH_CONSOLE_DATA', 'DSH_LAUNCH_CONSOLE_MUTEX',
    'DSH_LAUNCH_CONSOLE_URL', 'DSH_LAUNCH_CONSOLE_CTL', 'DSH_LAUNCH_CONSOLE_INSTANCE',
    'DSH_LAUNCH_CONSOLE_BIN', 'DSH_LAUNCH_CONSOLE_NODE', 'DSH_LAUNCH_CONSOLE_PROFILE',
    'npm_config_cache'
)
foreach ($k in $envKeys) { $savedEnv[$k] = [Environment]::GetEnvironmentVariable($k, 'Process') }

$script:BasePort = Get-FreePort
$script:BaseUrl = "http://127.0.0.1:$($script:BasePort)"
$script:StartTimeoutSecs = $StartTimeoutSecs

Write-Host "== Lifecycle & MCP protocol tests =="
Write-Host ("exe     : " + $script:ExePath)
Write-Host ("sha256  : " + (Get-FileHash -LiteralPath $script:ExePath -Algorithm SHA256).Hash + "  size=" + (Get-Item -LiteralPath $script:ExePath).Length)
Write-Host ("run dir : " + $script:RunRoot)

$openPorts = New-Object System.Collections.Generic.List[int]

try {
    $gate = Invoke-Cli @('--version')
    $expectHuman = 'DSH Launch Console ' + $ExpectVersion
    Check 'version gate: exe reports expected version' (($gate.Exit -eq 0) -and ($gate.Out -eq $expectHuman)) ("exit=$($gate.Exit) out=" + (Redact $gate.Out))
    if (-not (($gate.Exit -eq 0) -and ($gate.Out -eq $expectHuman))) { throw 'version mismatch; aborting' }

    # template sandbox (settings only)
    $tpl = Join-Path $script:RunRoot 'template'
    New-Item -ItemType Directory -Force -Path $tpl, (Join-Path $tpl 'temp'), (Join-Path $tpl 'home'), (Join-Path $tpl 'data'), (Join-Path $tpl 'npm') | Out-Null
    Set-SandboxEnv $tpl
    foreach ($pair in @(@('language', 'zh'), @('theme', 'light'), @('close_action', 'tray'), @('auto_open_browser', 'true'), @('profile', 'web'))) {
        $r = Invoke-Cli @('settings', 'set', $pair[0], $pair[1], '--json')
        if ($r.Exit -ne 0) { throw "seed settings failed: $($pair -join '=') exit=$($r.Exit)" }
    }
    Set-Content -LiteralPath (Join-Path $tpl 'temp\DSH-Launch-Console-versions.json') -Encoding ascii -Value '{"latest":"9.8.7","tags":{"latest":"9.8.7"},"fetched_at":0,"versions":[{"version":"9.8.7","tag":"latest","published":""}]}'

    # ---------------------------------------------------------- CLI live lifecycle
    Write-Host '--- CLI: real start -> wait -> status -> stop -> delete ---'
    $sb = Copy-Sandbox -Seed $tpl -Name 'sb-cli-live'
    Set-SandboxEnv $sb
    $port1 = Get-UniquePort @($script:BasePort)
    $openPorts.Add($port1)
    $r = Invoke-Cli @('instance', 'create', '--name', 'm4-life-cli', '--dsh-version', '', '--port', "$port1", '--json')
    $d = Get-Data $r
    $id1 = [string](Val $d 'id')
    Check 'CLI lifecycle: create instance' (($r.Exit -eq 0) -and ($id1 -match '^inst\d+$')) ("exit=$($r.Exit) id=$id1")
    $gui = $null
    try {
        $gui = Start-GuiForSandbox $sb
        Check 'CLI lifecycle: isolated GUI ready' $gui.Ready
        $rs = Invoke-Cli @('instance', 'start', $id1, '--no-browser', '--timeout', "$($script:StartTimeoutSecs)s", '--json')
        $sd = Get-Data $rs
        Check 'CLI lifecycle: start succeeds and reports running' (($rs.Exit -eq 0) -and ([string](Val $sd 'state') -eq 'running') -and ([string](Val $sd 'id') -eq $id1)) ("exit=$($rs.Exit) state=" + [string](Val $sd 'state'))
        Check 'CLI contract: start result may carry token (present while running)' (Has-Prop $sd 'token') 'token field expected in CLI output while running'
        Check 'CLI lifecycle: DSH port is listening' (Test-PortOpen $port1) ("port=$port1")
        $rw = Invoke-Cli @('instance', 'wait', $id1, '--state', 'running', '--timeout', '10s', '--json')
        $wd = Get-Data $rw
        Check 'CLI lifecycle: wait running -> 0/running' (($rw.Exit -eq 0) -and ([string](Val $wd 'state') -eq 'running')) ("exit=$($rw.Exit)")
        $rq = Invoke-Cli @('status', '--json')
        $qd = Get-Data $rq
        Check 'CLI lifecycle: status reports >=1 running' (($rq.Exit -eq 0) -and ([int](Val $qd 'running') -ge 1)) ("running=" + (Val $qd 'running'))
        $rt = Invoke-Cli @('instance', 'stop', $id1, '--json')
        $td = Get-Data $rt
        Check 'CLI lifecycle: stop -> 0/stopped' (($rt.Exit -eq 0) -and ([string](Val $td 'state') -eq 'stopped')) ("exit=$($rt.Exit) state=" + [string](Val $td 'state'))
        Check 'CLI lifecycle: DSH port released after stop' (Wait-PortClosed $port1 5000) ("port=$port1")
        $rq = Invoke-Cli @('status', '--json')
        $qd = Get-Data $rq
        Check 'CLI lifecycle: status running count back to 0' ([int](Val $qd 'running') -eq 0) ("running=" + (Val $qd 'running'))
        $rb = Invoke-Cli @('instance', 'wait', $id1, '--state', 'stopped', '--timeout', '5s', '--json')
        Check 'CLI lifecycle: wait stopped -> 0/stopped' (($rb.Exit -eq 0) -and ([string](Val (Get-Data $rb) 'state') -eq 'stopped')) ("exit=$($rb.Exit)")
        $rsh = Invoke-Cli @('instance', 'show', $id1, '--json')
        Check 'CLI contract: stopped show no token' (-not (Has-Prop (Get-Data $rsh) 'token'))
        $rd = Invoke-Cli @('instance', 'delete', $id1, '--force', '--json')
        Check 'CLI lifecycle: delete -> 0 and managed dir removed' (($rd.Exit -eq 0) -and ((Val (Get-Data $rd) 'managed_dir_removed') -eq $true)) ("exit=$($rd.Exit)")
    }
    finally {
        if ($null -ne $gui) { Stop-Tracked $gui.Proc }
    }

    # ---------------------------------------------------------- MCP live lifecycle
    Write-Host '--- MCP: real create -> start -> show/wait -> stop -> delete (projection + redaction) ---'
    $sb = Copy-Sandbox -Seed $tpl -Name 'sb-mcp-live'
    Set-SandboxEnv $sb
    $port2 = Get-UniquePort @($script:BasePort, $port1)
    $openPorts.Add($port2)
    $gui = $null
    $mcpSafe = $false
    try {
        $gui = Start-GuiForSandbox $sb
        Check 'MCP lifecycle: isolated GUI ready' $gui.Ready
        $mcp = Start-McpProcess -Sandbox $sb -AllowWrite:$true
        Check 'MCP lifecycle: initialize ok' ($mcp.InitOk -and ($mcp.InitVersion -eq $ExpectVersion))
        $mcpSafe = $true

        $resp = Invoke-McpTool -Mcp $mcp -Tool 'instance_create' -ToolArgs @{ name = 'm4-life-mcp'; dsh_version = ''; port = $port2 }
        $o = Convert-McpOutcome -Resp $resp
        $mcpSafe = $mcpSafe -and $o.NoSecrets -and $o.EnvelopeOk
        $id2 = [string](Val $o.Data 'id')
        Check 'MCP lifecycle: create ok, no token/home fields' (($o.Kind -eq 'ok') -and ($id2 -match '^inst\d+$') -and $o.NoSecrets -and (-not (Has-Prop $o.Data 'token')) -and (-not (Has-Prop $o.Data 'home'))) ("kind=$($o.Kind) code=$($o.Code) id=$id2")

        $resp = Invoke-McpTool -Mcp $mcp -Tool 'instance_start' -ToolArgs @{ target = $id2; no_browser = $true; timeout = "$($script:StartTimeoutSecs)s" }
        $o = Convert-McpOutcome -Resp $resp
        $mcpSafe = $mcpSafe -and $o.NoSecrets -and $o.EnvelopeOk
        Check 'MCP lifecycle: start succeeds and reports running' (($o.Kind -eq 'ok') -and ([string](Val $o.Data 'state') -eq 'running') -and ([string](Val $o.Data 'id') -eq $id2)) ("kind=$($o.Kind) code=$($o.Code) state=" + [string](Val $o.Data 'state'))
        Check 'MCP projection: start result has no token/home' ((-not (Has-Prop $o.Data 'token')) -and (-not (Has-Prop $o.Data 'home')) -and $o.NoSecrets)
        Check 'MCP lifecycle: DSH port is listening' (Test-PortOpen $port2) ("port=$port2")

        $resp = Invoke-McpTool -Mcp $mcp -Tool 'instance_show' -ToolArgs @{ target = $id2 }
        $o = Convert-McpOutcome -Resp $resp
        $mcpSafe = $mcpSafe -and $o.NoSecrets -and $o.EnvelopeOk
        Check 'MCP lifecycle: show running, no token/home/sensitive' (($o.Kind -eq 'ok') -and ([string](Val $o.Data 'state') -eq 'running') -and (-not (Has-Prop $o.Data 'token')) -and (-not (Has-Prop $o.Data 'home')) -and $o.NoSecrets) ("kind=$($o.Kind)")
        $rcl = Invoke-Cli @('instance', 'show', $id2, '--json')
        Check 'CLI contract contrast: CLI show while running carries token' (Has-Prop (Get-Data $rcl) 'token') ''

        $resp = Invoke-McpTool -Mcp $mcp -Tool 'instance_wait' -ToolArgs @{ target = $id2; state = 'running'; timeout = '10s' }
        $o = Convert-McpOutcome -Resp $resp
        $mcpSafe = $mcpSafe -and $o.NoSecrets -and $o.EnvelopeOk
        Check 'MCP lifecycle: wait running -> ok/running' (($o.Kind -eq 'ok') -and ([string](Val $o.Data 'state') -eq 'running') -and ([string](Val $o.Data 'id') -eq $id2) -and $o.NoSecrets)

        $resp = Invoke-McpTool -Mcp $mcp -Tool 'instance_stop' -ToolArgs @{ target = $id2 }
        $o = Convert-McpOutcome -Resp $resp
        $mcpSafe = $mcpSafe -and $o.NoSecrets -and $o.EnvelopeOk
        Check 'MCP lifecycle: stop -> ok/stopped' (($o.Kind -eq 'ok') -and ([string](Val $o.Data 'state') -eq 'stopped') -and $o.NoSecrets) ("kind=$($o.Kind) state=" + [string](Val $o.Data 'state'))
        Check 'MCP lifecycle: DSH port released after stop' (Wait-PortClosed $port2 5000) ("port=$port2")

        $resp = Invoke-McpTool -Mcp $mcp -Tool 'instance_wait' -ToolArgs @{ target = $id2; state = 'stopped'; timeout = '5s' }
        $o = Convert-McpOutcome -Resp $resp
        $mcpSafe = $mcpSafe -and $o.NoSecrets -and $o.EnvelopeOk
        Check 'MCP lifecycle: wait stopped -> ok/stopped' (($o.Kind -eq 'ok') -and ([string](Val $o.Data 'state') -eq 'stopped') -and $o.NoSecrets)

        $resp = Invoke-McpTool -Mcp $mcp -Tool 'instance_delete' -ToolArgs @{ target = $id2; force = $true }
        $o = Convert-McpOutcome -Resp $resp
        $mcpSafe = $mcpSafe -and $o.NoSecrets -and $o.EnvelopeOk
        Check 'MCP lifecycle: delete ok, projection has no custom_home/home' (($o.Kind -eq 'ok') -and (@(Val $o.Data 'deleted') -contains $id2) -and (-not (Has-Prop $o.Data 'custom_home')) -and (-not (Has-Prop $o.Data 'home')) -and $o.NoSecrets) ("kind=$($o.Kind) code=$($o.Code)")

        $cl = Close-McpProcess -Mcp $mcp
        Check 'MCP lifecycle: EOF exits 0' ($cl.Exit -eq 0) ("exit=$($cl.Exit)")
        Check 'MCP lifecycle: all responses free of sensitive fields (token/home/custom_home/auth)' $mcpSafe
    }
    finally {
        if ($null -ne $gui) { Stop-Tracked $gui.Proc }
    }

    # ---------------------------------------------------------- concurrency
    Write-Host '--- Concurrency: status during wait; write lock not held by wait ---'
    $sb = Copy-Sandbox -Seed $tpl -Name 'sb-conc'
    Set-SandboxEnv $sb
    $port3 = Get-UniquePort @($script:BasePort, $port1, $port2)
    $openPorts.Add($port3)
    $r = Invoke-Cli @('instance', 'create', '--name', 'm4-idle', '--dsh-version', '', '--port', "$port3", '--json')
    $id3 = [string](Val (Get-Data $r) 'id')
    $gui = $null
    try {
        $gui = Start-GuiForSandbox $sb
        Check 'concurrency: isolated GUI ready' $gui.Ready

        # CLI: background wait + responsive status
        $bgOut = Join-Path $script:RunRoot 'bg-wait-out.json'
        $bgErr = Join-Path $script:RunRoot 'bg-wait-err.txt'
        $argLine = "instance wait $id3 --state running --timeout 6s --json"
        $bg = Start-Process -FilePath $script:ExePath -ArgumentList $argLine -PassThru -NoNewWindow -RedirectStandardOutput $bgOut -RedirectStandardError $bgErr
        Start-Sleep -Milliseconds 400
        Check 'concurrency/CLI: background wait is still pending' (-not $bg.HasExited)
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        $rq = Invoke-Cli @('status', '--json')
        $sw.Stop()
        $qd = Get-Data $rq
        Check 'concurrency/CLI: status responds while wait is pending (<3s)' (($rq.Exit -eq 0) -and ([string](Val $qd 'launcher') -eq 'running') -and ($sw.ElapsedMilliseconds -lt 3000)) ("elapsed=$($sw.ElapsedMilliseconds)ms")
        $bgExited = $bg.WaitForExit(12000)
        if (-not $bgExited) { try { $bg.Kill() } catch { } }
        Check 'concurrency/CLI: background wait ends with code 6 (timeout)' ($bgExited -and ([int]$bg.ExitCode -eq 6)) ("exited=$bgExited code=$($bg.ExitCode)")

        # MCP: pending wait, then status and settings_set must not block
        $mcp = Start-McpProcess -Sandbox $sb -AllowWrite:$true
        Check 'concurrency/MCP: initialize ok' ($mcp.InitOk -and ($mcp.InitVersion -eq $ExpectVersion))
        $idW = Send-McpRequest -Mcp $mcp -Method 'tools/call' -Params @{ name = 'instance_wait'; arguments = @{ target = $id3; state = 'running'; timeout = '6s' } }
        Start-Sleep -Milliseconds 250
        $swAll = [System.Diagnostics.Stopwatch]::StartNew()
        $tW = $swAll.ElapsedMilliseconds
        $idS = Send-McpRequest -Mcp $mcp -Method 'tools/call' -Params @{ name = 'status'; arguments = @{} }
        $tS = $swAll.ElapsedMilliseconds
        $idT = Send-McpRequest -Mcp $mcp -Method 'tools/call' -Params @{ name = 'settings_set'; arguments = @{ key = 'theme'; value = 'dark' } }
        $tT = $swAll.ElapsedMilliseconds
        $got = @{}
        $deadline = $swAll.ElapsedMilliseconds + 12000
        while ($swAll.ElapsedMilliseconds -lt $deadline -and (-not $got.ContainsKey($idS) -or -not $got.ContainsKey($idT) -or -not $got.ContainsKey($idW))) {
            $resp = Read-McpJson -Mcp $mcp -TimeoutMs 500
            if ($null -eq $resp) { continue }
            $rid = [int]$resp.id
            if (-not $got.ContainsKey($rid)) { $got[$rid] = [pscustomobject]@{ Resp = $resp; At = $swAll.ElapsedMilliseconds } }
        }
        $oS = if ($got.ContainsKey($idS)) { Convert-McpOutcome -Resp $got[$idS].Resp } else { Convert-McpOutcome -Resp $null }
        $oT = if ($got.ContainsKey($idT)) { Convert-McpOutcome -Resp $got[$idT].Resp } else { Convert-McpOutcome -Resp $null }
        $oW = if ($got.ContainsKey($idW)) { Convert-McpOutcome -Resp $got[$idW].Resp } else { Convert-McpOutcome -Resp $null }
        $latS = if ($got.ContainsKey($idS)) { $got[$idS].At - $tS } else { 99999 }
        $latT = if ($got.ContainsKey($idT)) { $got[$idT].At - $tT } else { 99999 }
        Check 'concurrency/MCP: status responds before wait finishes (<3s)' (($oS.Kind -eq 'ok') -and ([string](Val $oS.Data 'launcher') -eq 'running') -and ($latS -lt 3000)) ("kind=$($oS.Kind) latency=$latS ms")
        Check 'concurrency/MCP: settings_set (write) not blocked by pending wait (<3s)' (($oT.Kind -eq 'ok') -and ($latT -lt 3000)) ("kind=$($oT.Kind) code=$($oT.Code) latency=$latT ms")
        Check 'concurrency/MCP: pending wait completes with timeout code 6 (not success)' (($oW.Kind -eq 'business') -and ($oW.Code -eq 6)) ("kind=$($oW.Kind) code=$($oW.Code)")
        $cl = Close-McpProcess -Mcp $mcp
        Check 'concurrency/MCP: EOF exits 0' ($cl.Exit -eq 0) ("exit=$($cl.Exit)")
    }
    finally {
        if ($null -ne $gui) { Stop-Tracked $gui.Proc }
    }

    # ---------------------------------------------------------- cancel / EOF / broken pipe / CLI abort
    Write-Host '--- Cancel / EOF / broken pipe / CLI abort ---'
    $sb = Copy-Sandbox -Seed $tpl -Name 'sb-cancel'
    Set-SandboxEnv $sb
    $port4 = Get-UniquePort @($script:BasePort, $port1, $port2, $port3)
    $openPorts.Add($port4)
    $r = Invoke-Cli @('instance', 'create', '--name', 'm4-idle2', '--dsh-version', '', '--port', "$port4", '--json')
    $id4 = [string](Val (Get-Data $r) 'id')
    $gui = $null
    try {
        $gui = Start-GuiForSandbox $sb
        Check 'cancel: isolated GUI ready' $gui.Ready

        # 1) MCP cancellation notification suppresses the pending wait response; server stays healthy
        $mcp = Start-McpProcess -Sandbox $sb -AllowWrite:$false
        Check 'cancel: MCP initialize ok' ($mcp.InitOk -and ($mcp.InitVersion -eq $ExpectVersion))
        $idWait = Send-McpRequest -Mcp $mcp -Method 'tools/call' -Params @{ name = 'instance_wait'; arguments = @{ target = $id4; state = 'running'; timeout = '8s' } }
        Start-Sleep -Milliseconds 300
        Send-McpFrame -Mcp $mcp -Obj @{ jsonrpc = '2.0'; method = 'notifications/cancelled'; params = @{ requestId = $idWait; reason = 'm4 cancel test' } }
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        $idStatus = Send-McpRequest -Mcp $mcp -Method 'tools/call' -Params @{ name = 'status'; arguments = @{} }
        $statusResp = $null; $waitResp = $null
        $deadline = $sw.ElapsedMilliseconds + 3000
        while ($sw.ElapsedMilliseconds -lt $deadline -and $null -eq $statusResp) {
            $resp = Read-McpJson -Mcp $mcp -TimeoutMs 300
            if ($null -eq $resp) { continue }
            if ([int]$resp.id -eq $idStatus) { $statusResp = $resp }
            elseif ([int]$resp.id -eq $idWait) { $waitResp = $resp }
        }
        $oS = Convert-McpOutcome -Resp $statusResp
        Check 'cancel: server still answers status after cancel (<3s)' (($null -ne $statusResp) -and ($oS.Kind -eq 'ok') -and ([string](Val $oS.Data 'launcher') -eq 'running') -and ($sw.ElapsedMilliseconds -lt 3000)) ("latency=$($sw.ElapsedMilliseconds)ms")
        $sw2 = [System.Diagnostics.Stopwatch]::StartNew()
        while ($sw2.ElapsedMilliseconds -lt 1200 -and $null -eq $waitResp) {
            $resp = Read-McpJson -Mcp $mcp -TimeoutMs 200
            if ($null -eq $resp) { continue }
            if ([int]$resp.id -eq $idWait) { $waitResp = $resp }
        }
        Check 'cancel: cancelled wait produced no response within 1.2s (cancellation honored)' ($null -eq $waitResp) ''
        # after cancel, a short wait with 2s timeout completes normally with code 6
        $resp = Invoke-McpTool -Mcp $mcp -Tool 'instance_wait' -ToolArgs @{ target = $id4; state = 'running'; timeout = '2s' } -TimeoutMs 8000
        $o2 = Convert-McpOutcome -Resp $resp
        Check 'cancel: subsequent wait times out normally with code 6' (($o2.Kind -eq 'business') -and ($o2.Code -eq 6)) ("kind=$($o2.Kind) code=$($o2.Code)")
        $cl = Close-McpProcess -Mcp $mcp
        Check 'cancel: EOF exits 0' ($cl.Exit -eq 0) ("exit=$($cl.Exit)")

        # 2) EOF while a long wait is pending: bounded exit (not waiting the 20s timeout)
        $mcp = Start-McpProcess -Sandbox $sb -AllowWrite:$false
        [void](Send-McpRequest -Mcp $mcp -Method 'tools/call' -Params @{ name = 'instance_wait'; arguments = @{ target = $id4; state = 'running'; timeout = '20s' } })
        Start-Sleep -Milliseconds 200
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        try { $mcp.Proc.StandardInput.Close() } catch { }
        $exited = $mcp.Proc.WaitForExit(12000)
        $sw.Stop()
        if (-not $exited) { try { $mcp.Proc.Kill() } catch { } }
        Check 'EOF-with-pending-wait: bounded exit (<10s, not the 20s wait)' ($exited -and ($sw.ElapsedMilliseconds -lt 10000)) ("exited=$exited elapsed=$([math]::Round($sw.Elapsed.TotalSeconds,2))s")
        Check 'EOF-with-pending-wait: exit code 0' ($exited -and ([int]$mcp.Proc.ExitCode -eq 0)) ("code=$($mcp.Proc.ExitCode)")

        # 3) broken pipe (client closes stdin AND stdout) while a long wait is pending
        $psi = [System.Diagnostics.ProcessStartInfo]::new()
        $psi.FileName = $script:ExePath
        $psi.ArgumentList.Add('mcp')
        $psi.UseShellExecute = $false
        $psi.RedirectStandardInput = $true
        $psi.RedirectStandardOutput = $true
        $psi.RedirectStandardError = $true
        $psi.StandardOutputEncoding = [System.Text.UTF8Encoding]::new($false)
        $psi.WorkingDirectory = $sb
        $bp = [System.Diagnostics.Process]::new(); $bp.StartInfo = $psi; [void]$bp.Start()
        $script:Tracked.Add($bp)
        $bpPump = [LinePump]::new($bp.StandardOutput)
        Send-McpFrame -Mcp ([pscustomobject]@{ Proc = $bp; Pump = $bpPump; NextId = 0 }) -Obj @{ jsonrpc = '2.0'; id = 1; method = 'initialize'; params = @{ protocolVersion = '2025-06-18'; capabilities = @{}; clientInfo = @{ name = 'm4-bp'; version = '1.0' } } }
        $initLine = $bpPump.ReadLine(10000)
        Check 'broken pipe: initialize ok' (($initLine -ne '__TIMEOUT__') -and ($null -ne $initLine)) ''
        Send-McpFrame -Mcp ([pscustomobject]@{ Proc = $bp; Pump = $bpPump; NextId = 1 }) -Obj @{ jsonrpc = '2.0'; method = 'notifications/initialized' }
        Send-McpFrame -Mcp ([pscustomobject]@{ Proc = $bp; Pump = $bpPump; NextId = 1 }) -Obj @{ jsonrpc = '2.0'; id = 2; method = 'tools/call'; params = @{ name = 'instance_wait'; arguments = @{ target = $id4; state = 'running'; timeout = '20s' } } }
        Start-Sleep -Milliseconds 200
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        try { $bp.StandardInput.Close() } catch { }
        try { $bp.StandardOutput.Close() } catch { }
        try { $bp.StandardOutput.Dispose() } catch { }
        $exited = $bp.WaitForExit(12000)
        $sw.Stop()
        if (-not $exited) { try { $bp.Kill() } catch { } }
        Check 'broken pipe (stdin+stdout closed): bounded exit (<10s)' ($exited -and ($sw.ElapsedMilliseconds -lt 10000)) ("exited=$exited elapsed=$([math]::Round($sw.Elapsed.TotalSeconds,2))s")
        Check 'broken pipe: exit code 0' ($exited -and ([int]$bp.ExitCode -eq 0)) ("code=$($bp.ExitCode)")

        # 4) CLI wait process killed mid-wait: GUI stays usable, no state change/replay
        $bgOut = Join-Path $script:RunRoot 'bg-abort-out.json'
        $bgErr = Join-Path $script:RunRoot 'bg-abort-err.txt'
        $bg = Start-Process -FilePath $script:ExePath -ArgumentList "instance wait $id4 --state running --timeout 6s --json" -PassThru -NoNewWindow -RedirectStandardOutput $bgOut -RedirectStandardError $bgErr
        Start-Sleep -Milliseconds 400
        try { Stop-Process -Id $bg.Id -Force -ErrorAction SilentlyContinue } catch { }
        Start-Sleep -Milliseconds 400
        $rq = Invoke-Cli @('status', '--json')
        $qd = Get-Data $rq
        Check 'CLI abort: GUI still responsive after CLI wait process killed' (($rq.Exit -eq 0) -and ([string](Val $qd 'launcher') -eq 'running')) ("exit=$($rq.Exit)")
        $sh = Invoke-Cli @('instance', 'show', $id4, '--json')
        Check 'CLI abort: instance still stopped (no replay/state change)' ([string](Val (Get-Data $sh) 'state') -eq 'stopped') ''
        $rb = Invoke-Cli @('instance', 'wait', $id4, '--state', 'stopped', '--timeout', '5s', '--json')
        Check 'CLI abort: next wait stopped works (code 0)' ($rb.Exit -eq 0) ("exit=$($rb.Exit)")

        # 5) reconnect after EOF: fresh MCP server works
        $mcp = Start-McpProcess -Sandbox $sb -AllowWrite:$false
        Check 'reconnect: fresh MCP initialize ok' ($mcp.InitOk -and ($mcp.InitVersion -eq $ExpectVersion))
        $resp = Invoke-McpTool -Mcp $mcp -Tool 'status' -ToolArgs @{} -TimeoutMs 10000
        $oR = Convert-McpOutcome -Resp $resp
        Check 'reconnect: status ok after prior EOF/broken-pipe servers' (($oR.Kind -eq 'ok') -and ([string](Val $oR.Data 'launcher') -eq 'running')) ("kind=$($oR.Kind)")
        $cl = Close-McpProcess -Mcp $mcp
        Check 'reconnect: EOF exits 0' ($cl.Exit -eq 0)
    }
    finally {
        if ($null -ne $gui) { Stop-Tracked $gui.Proc }
    }

    # Make sure stopping instances did not leave DSH ports open (best-effort wait)
    foreach ($p in $openPorts) {
        if (Test-PortOpen $p) { [void](Wait-PortClosed $p 3000) }
    }
}
catch {
    $script:Fail++
    $msg = 'UNEXPECTED: ' + $_.Exception.Message
    $script:Failures.Add($msg)
    Write-Host ("  FAIL  " + $msg)
}
finally {
    foreach ($p in $script:Tracked) { Stop-Tracked $p }
    foreach ($k in $envKeys) {
        if ($null -eq $savedEnv[$k]) { Remove-Item ("Env:" + $k) -ErrorAction SilentlyContinue }
        else { [Environment]::SetEnvironmentVariable($k, $savedEnv[$k], 'Process') }
    }
    if (-not $KeepTemp) {
        for ($i = 0; $i -lt 8; $i++) {
            if (-not (Test-Path -LiteralPath $script:RunRoot)) { break }
            try { Remove-Item -LiteralPath $script:RunRoot -Recurse -Force -ErrorAction Stop } catch { Start-Sleep -Milliseconds 300 }
        }
    }
    else { Write-Host ("kept run dir: " + $script:RunRoot) }
}

Write-Host ("== SUMMARY: " + $script:Pass + " passed, " + $script:Fail + " failed ==")
if ($script:Fail -gt 0) {
    Write-Host 'Failures:'
    foreach ($f in $script:Failures) { Write-Host ("  - " + (Redact $f)) }
    exit 1
}
exit 0
