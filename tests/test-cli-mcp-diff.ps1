#Requires -Version 7.0
<#
.SYNOPSIS
    DSH Launch Console CLI vs MCP differential regression (0.5.0 M4 prep).

.DESCRIPTION
    Drives a PASSED-IN exe that supports `mcp` (0.5.0). Black-box only: never builds,
    never edits src/, never touches the real DSH session or browser.

    Isolation: workspace-local run root (<workspace>\.dev\m4-test\mcp-diff\run-*), independent
    TEMP/TMP, DSH_HOME, app data dir, mutex, URL port, control file, npm cache per sandbox.
    Every "sandbox" is a private copy of a CLI-seeded template, so CLI and MCP sides of a
    differential cell start from identical state. Online cells start an isolated GUI process
    of the passed-in exe inside that sandbox and only ever kill that PID.

    24-cell grid: 12 MCP tools x {offline (GUI off), online (GUI on)}. Each cell runs the
    equivalent CLI command in one sandbox and the MCP tool in another, then compares:
      * business code parity (CLI exit code vs MCP error.code / ok)
      * data parity (success) or error-message parity (business error), after normalizing
        sandbox paths / created_at / sensitive fields
      * side effects parity (effective list+settings, persisted settings.json, instance dirs)
      * MCP contract (content text == structuredContent, no sensitive keys, clean exit)

    Negative groups: default read-only authorization (write tools denied, reads allowed),
    protocol/param-shape errors, business errors (3/4/5/6, update-no-fields, ttl ms ...),
    depth boundaries (A->B->C, global->A->B), quota 8/9, caller identity (valid descendant,
    self/ancestor/unrelated/stale), redaction of auth-bearing URLs, MCP not holding the GUI
    mutex, `mcp --bogus`, and handshake/tools-list/EOF with zero state change.

    Tokens (if any) are redacted before printing. Only fictional test markers are used.

.PARAMETER Exe
    Path to the 0.5.0 exe (CLI + MCP in one binary).

.PARAMETER ExpectVersion
    Expected program version (default 0.5.0); aborts before tests on mismatch.

.PARAMETER WorkRoot
    Root for isolated runs. Default: <workspace>\.dev\m4-test\mcp-diff

.PARAMETER KeepTemp
    Keep the per-run directory for inspection.

.PARAMETER SkipOnline
    Skip online (GUI on) halves of the 24-cell grid and online-only negatives.

.PARAMETER OnlineWaitSeconds
    Max wait for the isolated GUI control channel (default 30).

.EXAMPLE
    pwsh -File DSH_Launch_Console\tests\test-cli-mcp-diff.ps1 -Exe .dev\m4-test\bin\dsh-launch-console.exe
#>
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [string]$ExpectVersion = '0.5.0',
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
    $l.Start()
    $p = $l.LocalEndpoint.Port
    $l.Stop()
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

function Get-InstancesCount($r) {
    $d = Get-Data $r
    if ($null -eq $d) { return -1 }
    return @($d.instances).Count
}

function Find-InstanceByName($r, [string]$name) {
    $d = Get-Data $r
    if ($null -eq $d) { return $null }
    foreach ($it in @($d.instances)) { if ([string](Val $it 'name') -eq $name) { return $it } }
    return $null
}

# ---- M3 contract projection (mirrors src/mcp.rs project_result / INSTANCE_FIELDS)
# Only the fields the MCP contract intentionally excludes are dropped from CLI data
# before comparison; nothing else is normalized away.

$script:InstanceFields = @(
    'id', 'name', 'port', 'profile', 'version', 'own_home', 'parent_id', 'parent_name',
    'ephemeral', 'created_at', 'ttl_secs', 'running', 'state', 'url'
)

function Pick-Fields($obj, [string[]]$keys) {
    $out = [ordered]@{}
    if ($null -eq $obj) { return [pscustomobject]$out }
    foreach ($k in $keys) {
        if ($null -ne $obj.PSObject.Properties[$k]) { $out[$k] = $obj.$k }
    }
    return [pscustomobject]$out
}

function Project-Instance($v) {
    $out = Pick-Fields $v $script:InstanceFields
    $ch = Val $v 'children'
    if ($null -ne $ch) {
        $arr = @()
        foreach ($c in @($ch)) { $arr += ,(Project-Instance $c) }
        $out | Add-Member -NotePropertyName children -NotePropertyValue $arr -Force
    }
    return $out
}

function Project-CliData([string]$Tool, $data) {
    if ($null -eq $data) { return $null }
    if ($Tool -eq 'status') {
        return (Pick-Fields $data @('launcher', 'version', 'instances', 'running', 'url', 'profile', 'language', 'theme'))
    }
    if ($Tool -eq 'instance_list') {
        $items = @()
        foreach ($it in @(Val $data 'instances')) { $items += ,(Project-Instance $it) }
        return [pscustomobject]@{ instances = $items }
    }
    if ($Tool -in @('instance_show', 'instance_create', 'instance_update', 'instance_start', 'instance_stop')) {
        return (Project-Instance $data)
    }
    if ($Tool -eq 'instance_delete') {
        return (Pick-Fields $data @('deleted', 'managed_dir_removed', 'managed_dir_kept', 'custom_home_kept'))
    }
    if ($Tool -eq 'instance_open') { return (Pick-Fields $data @('id', 'url')) }
    if ($Tool -eq 'instance_wait') { return (Pick-Fields $data @('id', 'state', 'wanted')) }
    if ($Tool -eq 'settings_get') {
        return (Pick-Fields $data @('url', 'profile', 'language', 'theme', 'close_action', 'auto_open_browser'))
    }
    if ($Tool -eq 'settings_set') { return (Pick-Fields $data @('key', 'value')) }
    return $data
}

# ---- normalization (mirror MCP redaction keys; normalize sandbox root / created_at)

function Test-SensitiveKey([string]$k) {
    $l = $k.ToLowerInvariant()
    $fixed = @('auth', 'authorization', 'apikey', 'api_key', 'cookie', 'set-cookie', 'password', 'passwd', 'credential', 'credentials', 'session')
    if ($fixed -contains $l) { return $true }
    if ($l.Contains('token') -or $l.Contains('secret')) { return $true }
    return $false
}

function Normalize-Value($v, [string]$root) {
    if ($null -eq $v) { return $null }
    if ($v -is [string]) {
        $s = $v
        if (-not [string]::IsNullOrEmpty($root)) {
            $s = $s.Replace($root, '<ROOT>')
            $s = $s.Replace($root.Replace('\', '/'), '<ROOT>')
        }
        return $s
    }
    if ($v -is [System.Array]) {
        $arr = [System.Collections.ArrayList]::new()
        foreach ($item in $v) { [void]$arr.Add((Normalize-Value $item $root)) }
        return ,($arr.ToArray())
    }
    if ($v -is [System.Collections.IDictionary]) {
        $keys = @($v.Keys | ForEach-Object { [string]$_ } | Sort-Object)
        $out = [ordered]@{}
        foreach ($k in $keys) {
            if (Test-SensitiveKey $k) { continue }
            if ($k -eq 'created_at') { $out[$k] = '<ts>'; continue }
            $out[$k] = Normalize-Value $v[$k] $root
        }
        return [pscustomobject]$out
    }
    if ($v -is [System.Management.Automation.PSCustomObject]) {
        $out = [ordered]@{}
        $names = @($v.PSObject.Properties | ForEach-Object { $_.Name } | Sort-Object)
        foreach ($k in $names) {
            if (Test-SensitiveKey $k) { continue }
            if ($k -eq 'created_at') { $out[$k] = '<ts>'; continue }
            $out[$k] = Normalize-Value $v.$k $root
        }
        return [pscustomobject]$out
    }
    return $v
}

function Canonical($v, [string]$root) {
    $n = Normalize-Value $v $root
    return (ConvertTo-Json -InputObject $n -Depth 30 -Compress)
}

function Test-NoSecrets([string]$raw) {
    if ([string]::IsNullOrEmpty($raw)) { return $true }
    if ($raw -match '"token"\s*:') { return $false }
    if ($raw -match '(?i)"(home|custom_home)"\s*:') { return $false }
    if ($raw -match '(?i)"(auth|authorization|apikey|api_key|cookie|password|passwd|credential|credentials|session|secret)"\s*:') { return $false }
    if ($raw -match '(?i)[?&](token|key|secret|auth|code|sig|session|password)=') { return $false }
    if ($raw -match '://[^"\s]*@') { return $false }
    if ($raw -match '(?i)m4secret') { return $false }
    return $true
}

# ---- sandbox env & processes

function Set-SandboxEnv([string]$Sandbox) {
    $env:TEMP = Join-Path $Sandbox 'temp'
    $env:TMP = $env:TEMP
    $env:DSH_HOME = Join-Path $Sandbox 'home'
    $env:DSH_LAUNCH_CONSOLE_DATA = Join-Path $Sandbox 'data'
    $env:DSH_LAUNCH_CONSOLE_URL = $script:BaseUrl
    $safe = ($Sandbox -replace '[^A-Za-z0-9]', '_')
    if ($safe.Length -gt 90) { $safe = $safe.Substring($safe.Length - 90) }
    $env:DSH_LAUNCH_CONSOLE_MUTEX = 'DSH_Launch_Console_M4_' + $script:RunId + '_' + $safe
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

function Send-McpFrame {
    param($Mcp, $Obj)
    $line = ($Obj | ConvertTo-Json -Compress -Depth 30)
    $Mcp.Proc.StandardInput.WriteLine($line)
    $Mcp.Proc.StandardInput.Flush()
}

function Read-McpLine {
    param($Mcp, [int]$TimeoutMs)
    $t = $Mcp.Proc.StandardOutput.ReadLineAsync()
    if ($t.Wait($TimeoutMs)) { return $t.GetAwaiter().GetResult() }
    return $null
}

function Invoke-McpRequest {
    param($Mcp, [string]$Method, $Params, [int]$TimeoutMs = 30000)
    $Mcp.NextId++
    $id = $Mcp.NextId
    Send-McpFrame -Mcp $Mcp -Obj @{ jsonrpc = '2.0'; id = $id; method = $Method; params = $Params }
    for ($i = 0; $i -lt 6; $i++) {
        $line = Read-McpLine -Mcp $Mcp -TimeoutMs $TimeoutMs
        if ($null -eq $line) { return $null }
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        try { $resp = $line | ConvertFrom-Json -ErrorAction Stop } catch { continue }
        if ($null -ne $resp.PSObject.Properties['id'] -and $null -ne $resp.id -and [int]$resp.id -eq $id) { return $resp }
    }
    return $null
}

function Invoke-McpTool {
    param($Mcp, [string]$Tool, $ToolArgs, [int]$TimeoutMs = 30000)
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
    $mcp = [pscustomobject]@{ Proc = $p; NextId = 0; ErrTask = $p.StandardError.ReadToEndAsync(); InitOk = $false; InitVersion = ''; InitProtocol = '' }
    $params = @{ protocolVersion = '2025-06-18'; capabilities = @{}; clientInfo = @{ name = 'm4-diff'; version = '1.0' } }
    $resp = Invoke-McpRequest -Mcp $mcp -Method 'initialize' -Params $params -TimeoutMs 20000
    if ($null -ne $resp -and $null -ne $resp.PSObject.Properties['result']) {
        $mcp.InitOk = $true
        $mcp.InitVersion = [string](Val (Val $resp.result 'serverInfo') 'version')
        $mcp.InitProtocol = [string](Val $resp.result 'protocolVersion')
    }
    Send-McpFrame -Mcp $mcp -Obj @{ jsonrpc = '2.0'; method = 'notifications/initialized' }
    return $mcp
}

function Stop-McpProcess {
    param($Mcp)
    if ($null -eq $Mcp) { return [pscustomobject]@{ Exit = -1; Stderr = '' } }
    try { $Mcp.Proc.StandardInput.Close() } catch { }
    $exited = $Mcp.Proc.WaitForExit(10000)
    if (-not $exited) {
        try { $Mcp.Proc.Kill() } catch { }
        [void]$Mcp.Proc.WaitForExit(3000)
    }
    $err = ''
    try { $err = $Mcp.ErrTask.GetAwaiter().GetResult() } catch { }
    return [pscustomobject]@{ Exit = [int]$Mcp.Proc.ExitCode; Stderr = $err }
}

function Convert-McpOutcome {
    param($Resp, [string]$Root)
    if ($null -eq $Resp) {
        return [pscustomobject]@{ Kind = 'no-response'; Code = -999; Message = 'no response'; Data = $null; EnvelopeOk = $false; NoSecrets = $false; IsError = $null; Raw = ''; McpExit = -1; McpInitOk = $false }
    }
    if ($null -ne $Resp.PSObject.Properties['error']) {
        return [pscustomobject]@{ Kind = 'protocol'; Code = [int]$Resp.error.code; Message = [string]$Resp.error.message; Data = $null; EnvelopeOk = $true; NoSecrets = $true; IsError = $null; Raw = ''; McpExit = -1; McpInitOk = $true }
    }
    $res = $Resp.result
    $sc = $res.structuredContent
    $text = ''
    try { $text = [string]$res.content[0].text } catch { }
    $raw = ''
    try { $raw = ($sc | ConvertTo-Json -Depth 30 -Compress) } catch { }
    $envOk = $false
    try {
        $cj = $text | ConvertFrom-Json -ErrorAction Stop
        $envOk = ((Canonical $sc '') -eq (Canonical $cj ''))
    }
    catch { $envOk = $false }
    $noSecrets = (Test-NoSecrets $raw) -and (Test-NoSecrets $text)
    if ($res.isError -eq $true) {
        $kind = 'business'; $code = [int]$sc.error.code; $msg = [string]$sc.error.message; $data = $null
    }
    else {
        $kind = 'ok'; $code = 0; $msg = ''; $data = $sc.data
    }
    return [pscustomobject]@{ Kind = $kind; Code = $code; Message = $msg; Data = $data; EnvelopeOk = $envOk; NoSecrets = $noSecrets; IsError = $res.isError; Raw = $raw; McpExit = -1; McpInitOk = $true }
}

function Convert-CliOutcome {
    param($R)
    $j = As-Json $R
    if ($R.Exit -eq 0 -and $null -ne $j -and $j.ok -eq $true) {
        return [pscustomobject]@{ Kind = 'ok'; Code = 0; Message = ''; Data = $j.data; Raw = $R.Out }
    }
    if ($null -ne $j -and $j.ok -eq $false -and $null -ne $j.error) {
        return [pscustomobject]@{ Kind = 'business'; Code = [int]$R.Exit; Message = [string]$j.error.message; Data = $null; Raw = $R.Out }
    }
    return [pscustomobject]@{ Kind = 'raw'; Code = [int]$R.Exit; Message = $R.Out; Data = $null; Raw = $R.Out }
}

function Get-SandboxSnapshot([string]$Sandbox) {
    $listData = Get-Data (Invoke-Cli @('instance', 'list', '--tree', '--json'))
    $setData = Get-Data (Invoke-Cli @('settings', 'get', '--json'))
    $persisted = $null
    $sf = Join-Path $Sandbox 'temp\DSH-Launch-Console-settings.json'
    if (Test-Path -LiteralPath $sf) {
        try { $persisted = Get-Content -LiteralPath $sf -Raw | ConvertFrom-Json -ErrorAction Stop } catch { $persisted = '<unparsable>' }
    }
    $dirs = @()
    $idir = Join-Path $Sandbox 'data\instances'
    if (Test-Path -LiteralPath $idir) {
        $dirs = @(Get-ChildItem -LiteralPath $idir -Directory | ForEach-Object { $_.Name } | Sort-Object)
    }
    return [pscustomobject]@{ List = $listData; Settings = $setData; Persisted = $persisted; Dirs = @($dirs) }
}

# ---- one side of a differential cell

function Invoke-CellSide {
    param(
        [string]$Kind,
        [string]$CellName,
        [string]$SeedDir,
        [bool]$Online,
        [string[]]$CliArgs,
        [string]$Tool,
        $McpArgs,
        [bool]$AllowWrite,
        [string]$Caller
    )
    $sb = Copy-Sandbox -Seed $SeedDir -Name ('cell-' + $CellName + '-' + $Kind)
    Set-SandboxEnv $sb
    if (-not [string]::IsNullOrEmpty($Caller)) { $env:DSH_LAUNCH_CONSOLE_INSTANCE = $Caller }
    $gui = $null
    try {
        if ($Online) {
            $gui = Start-GuiForSandbox $sb
            if (-not $gui.Ready) {
                return [pscustomobject]@{ SetupOk = $false; Outcome = $null; Snapshot = $null; Root = $sb }
            }
        }
        if ($Kind -eq 'cli') {
            $r = Invoke-Cli $CliArgs
            $outcome = Convert-CliOutcome $r
        }
        else {
            $mcp = Start-McpProcess -Sandbox $sb -AllowWrite:$AllowWrite
            $resp = Invoke-McpTool -Mcp $mcp -Tool $Tool -ToolArgs $McpArgs
            $outcome = Convert-McpOutcome -Resp $resp -Root $sb
            $stop = Stop-McpProcess $mcp
            $outcome.McpExit = $stop.Exit
            $outcome.McpInitOk = $mcp.InitOk
            $outcome | Add-Member -NotePropertyName McpInitVersionOk -NotePropertyValue ($mcp.InitVersion -eq $script:ExpectVersion) -Force
        }
        $snap = Get-SandboxSnapshot $sb
        return [pscustomobject]@{ SetupOk = $true; Outcome = $outcome; Snapshot = $snap; Root = $sb }
    }
    finally {
        if ($null -ne $gui) { Stop-Tracked $gui.Proc }
    }
}

function Compare-DiffCell {
    param($Cell)
    if ($Cell.Online -and $script:SkipOnline) {
        Write-Host ("  SKIP  cell " + $Cell.Name + " (online, --SkipOnline)")
        return
    }
    $cli = Invoke-CellSide -Kind 'cli' -CellName $Cell.Name -SeedDir $Cell.SeedDir -Online:$Cell.Online -CliArgs $Cell.CliArgs -Caller $Cell.Caller
    $mcp = Invoke-CellSide -Kind 'mcp' -CellName $Cell.Name -SeedDir $Cell.SeedDir -Online:$Cell.Online -Tool $Cell.Tool -McpArgs $Cell.McpArgs -AllowWrite:$Cell.AllowWrite -Caller $Cell.Caller
    $tag = 'cell ' + $Cell.Name
    if (-not $cli.SetupOk -or -not $mcp.SetupOk) {
        Check ($tag + ': setup ok (offline/online sandbox)') $false ("cliSetup=$($cli.SetupOk) mcpSetup=$($mcp.SetupOk)")
        return
    }
    $c = $cli.Outcome
    $m = $mcp.Outcome
    $wantCode = if ($null -ne $Cell.ExpectCode) { [int]$Cell.ExpectCode } else { 0 }
    Check ($tag + ': expected business code ' + $wantCode) (($c.Code -eq $wantCode) -and ($m.Code -eq $wantCode)) ("cli=$($c.Code) mcp=$($m.Code)")
    $codeOk = ($c.Code -eq $m.Code) -and (($c.Kind -eq 'ok') -eq ($m.Kind -eq 'ok'))
    Check ($tag + ': business code parity') $codeOk ("cli=$($c.Kind)/$($c.Code) mcp=$($m.Kind)/$($m.Code)")

    if ($c.Kind -eq 'ok' -and $m.Kind -eq 'ok') {
        # M3 contract: MCP returns a whitelisted projection of the CLI data. Compare CLI
        # data projected through the same whitelist against MCP data as-is; MCP must not
        # contain any extra/forbidden field.
        $cliData = Project-CliData $Cell.Tool $c.Data
        $cj = Canonical $cliData $cli.Root
        $mj = Canonical $m.Data $mcp.Root
        $short = ''
        if ($cj -ne $mj) {
            $minLen = [Math]::Min($cj.Length, $mj.Length)
            $idx = 0
            while ($idx -lt $minLen -and $cj[$idx] -eq $mj[$idx]) { $idx++ }
            $st = [Math]::Max(0, $idx - 60)
            $a = $cj.Substring($st, [Math]::Min(180, $cj.Length - $st))
            $b = $mj.Substring($st, [Math]::Min(180, $mj.Length - $st))
            $short = "firstDiff=$idx cli=...$a... mcp=...$b..."
        }
        Check ($tag + ': data parity (CLI projected by contract)') ($cj -eq $mj) $short
    }
    else {
        $cm = Canonical $c.Message $cli.Root
        $mm = Canonical $m.Message $mcp.Root
        Check ($tag + ': error message parity') ($cm -eq $mm) ("cli=$cm mcp=$mm")
    }

    $diffs = @()
    if ((Canonical $cli.Snapshot.List $cli.Root) -ne (Canonical $mcp.Snapshot.List $mcp.Root)) { $diffs += 'list' }
    if ((Canonical $cli.Snapshot.Settings $cli.Root) -ne (Canonical $mcp.Snapshot.Settings $mcp.Root)) { $diffs += 'settings' }
    if ((Canonical $cli.Snapshot.Persisted $cli.Root) -ne (Canonical $mcp.Snapshot.Persisted $mcp.Root)) { $diffs += 'persisted' }
    if ((Canonical $cli.Snapshot.Dirs $cli.Root) -ne (Canonical $mcp.Snapshot.Dirs $mcp.Root)) { $diffs += 'dirs' }
    Check ($tag + ': side effects parity') ($diffs.Count -eq 0) ('diff parts=' + ($diffs -join ','))

    $mcpOk = [bool]($m.EnvelopeOk -and $m.NoSecrets -and ($m.McpExit -eq 0) -and $m.McpInitOk -and $m.McpInitVersionOk)
    Check ($tag + ': MCP contract (envelope/redaction/exit)') $mcpOk ("envelope=$($m.EnvelopeOk) nosecrets=$($m.NoSecrets) exit=$($m.McpExit) init=$($m.McpInitOk)")
}

# ------------------------------------------------------------------ setup

$script:ExePath = (Resolve-Path -LiteralPath $Exe -ErrorAction Stop).Path
if ([string]::IsNullOrEmpty($WorkRoot)) {
    $projectDir = Split-Path $PSScriptRoot -Parent
    $workspace = Split-Path $projectDir -Parent
    $WorkRoot = Join-Path $workspace '.dev\m4-test\mcp-diff'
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
$script:SeedPort = Get-UniquePort @($script:BasePort)
$script:UpdatePort = Get-UniquePort @($script:BasePort, $script:SeedPort)
$script:CreatePort = Get-UniquePort @($script:BasePort, $script:SeedPort, $script:UpdatePort)
$script:SkipOnline = [bool]$SkipOnline
$script:OnlineWaitSeconds = $OnlineWaitSeconds
$script:ExpectVersion = $ExpectVersion

Write-Host "== CLI vs MCP differential regression =="
Write-Host ("exe     : " + $script:ExePath)
Write-Host ("sha256  : " + (Get-FileHash -LiteralPath $script:ExePath -Algorithm SHA256).Hash + "  size=" + (Get-Item -LiteralPath $script:ExePath).Length)
Write-Host ("run dir : " + $script:RunRoot)

try {
    # ---------------------------------------------------------- version gate
    $gate = Invoke-Cli @('--version')
    $expectHuman = 'DSH Launch Console ' + $ExpectVersion
    Check 'version gate: exe reports expected version' (($gate.Exit -eq 0) -and ($gate.Out -eq $expectHuman)) ("exit=$($gate.Exit) out=" + (Redact $gate.Out))
    if (-not (($gate.Exit -eq 0) -and ($gate.Out -eq $expectHuman))) { throw 'version mismatch; aborting' }

    # ---------------------------------------------------------- template sandbox
    Write-Host '--- Build CLI-seeded template sandbox ---'
    $tpl = Join-Path $script:RunRoot 'template'
    New-Item -ItemType Directory -Force -Path $tpl, (Join-Path $tpl 'temp'), (Join-Path $tpl 'home'), (Join-Path $tpl 'data'), (Join-Path $tpl 'npm') | Out-Null
    Set-SandboxEnv $tpl
    foreach ($pair in @(@('language', 'zh'), @('theme', 'light'), @('close_action', 'tray'), @('auto_open_browser', 'true'), @('profile', 'web'))) {
        $r = Invoke-Cli @('settings', 'set', $pair[0], $pair[1], '--json')
        if ($r.Exit -ne 0) { throw "seed settings failed: $($pair -join '=') exit=$($r.Exit)" }
    }
    $r = Invoke-Cli @('instance', 'create', '--name', 'm4-seed', '--dsh-version', '9.9.9-uninstalled', '--port', "$($script:SeedPort)", '--json')
    $seedData = Get-Data $r
    if ($null -eq $seedData) { throw ("seed instance create failed: exit=" + $r.Exit) }
    $script:SeedId = [string](Val $seedData 'id')
    Write-Host ("template: seedId=" + $script:SeedId + " seedPort=" + $script:SeedPort + " basePort=" + $script:BasePort)
    Check 'template: seed instance created (inst2)' (($r.Exit -eq 0) -and ($script:SeedId -match '^inst\d+$')) ("id=" + $script:SeedId)

    # ---------------------------------------------------------- 24-cell grid
    Write-Host '--- 24-cell grid: 12 tools x offline/online ---'
    $tplCells = @()
    foreach ($online in @($false, $true)) {
        $sfx = if ($online) { 'online' } else { 'offline' }
        $tplCells += @{ Name = "status-$sfx"; Tool = 'status'; McpArgs = @{}; CliArgs = @('status', '--json'); AllowWrite = $false; Online = $online }
        $tplCells += @{ Name = "list-tree-$sfx"; Tool = 'instance_list'; McpArgs = @{ tree = $true }; CliArgs = @('instance', 'list', '--tree', '--json'); AllowWrite = $false; Online = $online }
        $tplCells += @{ Name = "show-$sfx"; Tool = 'instance_show'; McpArgs = @{ target = $script:SeedId }; CliArgs = @('instance', 'show', $script:SeedId, '--json'); AllowWrite = $false; Online = $online }
        $tplCells += @{ Name = "create-$sfx"; Tool = 'instance_create'; McpArgs = @{ name = 'm4-created'; dsh_version = ''; port = $script:CreatePort }; CliArgs = @('instance', 'create', '--name', 'm4-created', '--dsh-version', '', '--port', "$($script:CreatePort)", '--json'); AllowWrite = $true; Online = $online }
        $tplCells += @{ Name = "update-$sfx"; Tool = 'instance_update'; McpArgs = @{ target = $script:SeedId; name = 'm4-updated'; port = $script:UpdatePort; profile = 'tui' }; CliArgs = @('instance', 'update', $script:SeedId, '--name', 'm4-updated', '--port', "$($script:UpdatePort)", '--profile', 'tui', '--json'); AllowWrite = $true; Online = $online }
        $tplCells += @{ Name = "delete-$sfx"; Tool = 'instance_delete'; McpArgs = @{ target = $script:SeedId }; CliArgs = @('instance', 'delete', $script:SeedId, '--json'); AllowWrite = $true; Online = $online }
        $tplCells += @{ Name = "start-$sfx"; Tool = 'instance_start'; McpArgs = @{ target = $script:SeedId; no_browser = $true }; CliArgs = @('instance', 'start', $script:SeedId, '--no-browser', '--json'); AllowWrite = $true; Online = $online }
        $tplCells += @{ Name = "stop-$sfx"; Tool = 'instance_stop'; McpArgs = @{ target = $script:SeedId }; CliArgs = @('instance', 'stop', $script:SeedId, '--json'); AllowWrite = $true; Online = $online }
        $tplCells += @{ Name = "open-$sfx"; Tool = 'instance_open'; McpArgs = @{ target = $script:SeedId }; CliArgs = @('instance', 'open', $script:SeedId, '--json'); AllowWrite = $true; Online = $online }
        $tplCells += @{ Name = "wait-$sfx"; Tool = 'instance_wait'; McpArgs = @{ target = $script:SeedId; state = 'stopped'; timeout = '3s' }; CliArgs = @('instance', 'wait', $script:SeedId, '--state', 'stopped', '--timeout', '3s', '--json'); AllowWrite = $false; Online = $online }
        $tplCells += @{ Name = "settings-get-$sfx"; Tool = 'settings_get'; McpArgs = @{}; CliArgs = @('settings', 'get', '--json'); AllowWrite = $false; Online = $online }
        $tplCells += @{ Name = "settings-set-$sfx"; Tool = 'settings_set'; McpArgs = @{ key = 'theme'; value = 'dark' }; CliArgs = @('settings', 'set', 'theme', 'dark', '--json'); AllowWrite = $true; Online = $online }
    }
    $gridPass = 0
    $gridRun = 0
    foreach ($c in $tplCells) {
        if ($c.Name -like 'start-*') { $c.ExpectCode = if ($c.Online) { 4 } else { 5 } }
        elseif ($c.Name -like 'stop-*') { $c.ExpectCode = if ($c.Online) { 0 } else { 5 } }
        elseif ($c.Name -like 'open-*') { $c.ExpectCode = if ($c.Online) { 4 } else { 5 } }
        elseif ($c.Name -like 'wait-*') { $c.ExpectCode = if ($c.Online) { 0 } else { 5 } }
        else { $c.ExpectCode = 0 }
    }
    foreach ($c in $tplCells) {
        if ($c.Online -and $script:SkipOnline) {
            Write-Host ("  SKIP  cell " + $c.Name + " (online, --SkipOnline)")
            continue
        }
        $beforeFail = $script:Fail
        $cell = [pscustomobject]@{ Name = $c.Name; Tool = $c.Tool; McpArgs = $c.McpArgs; CliArgs = $c.CliArgs; AllowWrite = [bool]$c.AllowWrite; Online = [bool]$c.Online; SeedDir = $tpl; Caller = $null; ExpectCode = [int]$c.ExpectCode }
        Compare-DiffCell $cell
        $gridRun++
        if ($script:Fail -eq $beforeFail) { $gridPass++ }
        # MCP init must report expected version
        # (checked implicitly per cell via InitOk; version checked in protocol group)
    }
    Write-Host ("DIFF-GRID: " + $gridPass + "/" + $gridRun + " cells fully passed (5 checks each)")

    # ---------------------------------------------------------- protocol & params
    Write-Host '--- Negative: protocol, params, authorization (read-only default) ---'
    $sbProto = Copy-Sandbox -Seed $tpl -Name 'sb-proto'
    Set-SandboxEnv $sbProto
    $mcpRw = Start-McpProcess -Sandbox $sbProto -AllowWrite:$true
    Check 'protocol: MCP initialize ok' ($mcpRw.InitOk -and ($mcpRw.InitVersion -eq $ExpectVersion)) ("init=" + $mcpRw.InitOk + " version=" + $mcpRw.InitVersion + " protocol=" + $mcpRw.InitProtocol)
    $toolsResp = Invoke-McpRequest -Mcp $mcpRw -Method 'tools/list' -Params @{}
    $toolNames = @()
    if ($null -ne $toolsResp -and $null -ne $toolsResp.result) { $toolNames = @($toolsResp.result.tools | ForEach-Object { [string]$_.name } | Sort-Object) }
    $expectedTools = @('instance_create', 'instance_delete', 'instance_list', 'instance_open', 'instance_show', 'instance_start', 'instance_stop', 'instance_update', 'instance_wait', 'settings_get', 'settings_set', 'status' | Sort-Object)
    Check 'protocol: tools/list exactly 12 expected tool names' (($toolNames.Count -eq 12) -and (($toolNames -join ',') -eq ($expectedTools -join ','))) ("got=" + ($toolNames -join ','))
    $badSchemas = @()
    if ($null -ne $toolsResp -and $null -ne $toolsResp.result) { $badSchemas = @($toolsResp.result.tools | Where-Object { -not $_.description -or $null -eq $_.inputSchema }) }
    Check 'protocol: every tool has description + inputSchema' ($badSchemas.Count -eq 0)

    foreach ($case in @(
            @{ Name = 'unknown tool'; Tool = 'bogus_tool'; Args = @{} },
            @{ Name = 'unknown field'; Tool = 'instance_list'; Args = @{ bogus = $true } },
            @{ Name = 'explicit null'; Tool = 'instance_show'; Args = @{ target = $null } },
            @{ Name = 'wrong type'; Tool = 'instance_create'; Args = @{ name = 'm4-x'; port = 'abc' } },
            @{ Name = 'caller arg rejected'; Tool = 'instance_create'; Args = @{ name = 'm4-x'; caller = $script:SeedId } }
        )) {
        $resp = Invoke-McpTool -Mcp $mcpRw -Tool $case.Tool -ToolArgs $case.Args
        if ($case.Tool -eq 'bogus_tool') {
            $isProtoErr = ($null -ne $resp) -and ($null -ne $resp.PSObject.Properties['error']) -and ($null -eq $resp.PSObject.Properties['result'])
            Check 'protocol: unknown tool -> JSON-RPC error (not business result)' $isProtoErr ''
        }
        else {
            # rmcp surfaces parameter-shape failures as CallToolResult.isError=true with text-only content
            # and NO structuredContent (so they are distinguishable from business codes).
            $txt = ''
            if ($null -ne $resp -and $null -ne $resp.PSObject.Properties['result']) {
                try { $txt = [string]$resp.result.content[0].text } catch { }
            }
            $isSdkParamError = ($null -ne $resp) -and ($null -ne $resp.PSObject.Properties['result']) -and
                ($resp.result.isError -eq $true) -and ($null -eq $resp.result.PSObject.Properties['structuredContent'])
            Check ('protocol: ' + $case.Name + ' -> SDK param error (isError, no business code)') ($isSdkParamError -and ($txt -match '(?i)deserialize|invalid|unknown field')) ("text=" + (Redact $txt))
        }
    }
    $r = Invoke-Cli @('instance', 'list', '--json')
    Check 'protocol: bad-args/unknown calls did not change state' ((Get-InstancesCount $r) -eq 2) ("count=$(Get-InstancesCount $r)")
    $rst = Stop-McpProcess $mcpRw
    Check 'protocol: MCP exits 0 after EOF' ($rst.Exit -eq 0) ("exit=$($rst.Exit)")

    # mcp unknown CLI arg -> usage 2 (no GUI/state touched)
    $badOut = Join-Path $script:RunRoot 'mcp-bogus-out.tmp'; $badErr = Join-Path $script:RunRoot 'mcp-bogus-err.tmp'
    $pb = Start-Process -FilePath $script:ExePath -ArgumentList 'mcp --bogus' -Wait -PassThru -NoNewWindow -RedirectStandardOutput $badOut -RedirectStandardError $badErr
    Check 'protocol: `mcp --bogus` exits 2' ([int]$pb.ExitCode -eq 2) ("exit=$($pb.ExitCode)")

    # handshake + tools/list + EOF leaves state untouched
    $sbEof = Copy-Sandbox -Seed $tpl -Name 'sb-eof'
    Set-SandboxEnv $sbEof
    $sfBefore = Join-Path $sbEof 'temp\DSH-Launch-Console-settings.json'
    $hashBefore = if (Test-Path -LiteralPath $sfBefore) { (Get-FileHash -LiteralPath $sfBefore -Algorithm SHA256).Hash } else { '' }
    $dirsBefore = @(Get-ChildItem -LiteralPath (Join-Path $sbEof 'data\instances') -Directory -ErrorAction SilentlyContinue | ForEach-Object { $_.Name } | Sort-Object)
    $mcpEof = Start-McpProcess -Sandbox $sbEof -AllowWrite:$false
    [void](Invoke-McpRequest -Mcp $mcpEof -Method 'tools/list' -Params @{})
    $rstEof = Stop-McpProcess $mcpEof
    $hashAfter = if (Test-Path -LiteralPath $sfBefore) { (Get-FileHash -LiteralPath $sfBefore -Algorithm SHA256).Hash } else { '' }
    $dirsAfter = @(Get-ChildItem -LiteralPath (Join-Path $sbEof 'data\instances') -Directory -ErrorAction SilentlyContinue | ForEach-Object { $_.Name } | Sort-Object)
    Check 'protocol: handshake/list/EOF does not modify settings or instance dirs' (($rstEof.Exit -eq 0) -and ($hashBefore -eq $hashAfter) -and (($dirsBefore -join ',') -eq ($dirsAfter -join ','))) ("exit=$($rstEof.Exit)")

    # read-only (default) authorization
    Write-Host '--- Negative: default read-only authorization ---'
    $sbRo = Copy-Sandbox -Seed $tpl -Name 'sb-ro'
    Set-SandboxEnv $sbRo
    $mcpRo = Start-McpProcess -Sandbox $sbRo -AllowWrite:$false
    $writeCases = @(
        @{ Tool = 'instance_create'; Args = @{ name = 'm4-denied'; dsh_version = '' } },
        @{ Tool = 'instance_update'; Args = @{ target = $script:SeedId; profile = 'tui' } },
        @{ Tool = 'instance_delete'; Args = @{ target = $script:SeedId; force = $true; recursive = $true } },
        @{ Tool = 'instance_start'; Args = @{ target = $script:SeedId; no_browser = $true } },
        @{ Tool = 'instance_stop'; Args = @{ target = $script:SeedId } },
        @{ Tool = 'instance_open'; Args = @{ target = $script:SeedId } },
        @{ Tool = 'settings_set'; Args = @{ key = 'theme'; value = 'dark' } }
    )
    foreach ($wc in $writeCases) {
        $resp = Invoke-McpTool -Mcp $mcpRo -Tool $wc.Tool -ToolArgs $wc.Args
        $o = Convert-McpOutcome -Resp $resp -Root $sbRo
        Check ('read-only: ' + $wc.Tool + ' denied with code 4 (needs --allow-write)') (($o.Kind -eq 'business') -and ($o.Code -eq 4) -and ($o.NoSecrets)) ("kind=$($o.Kind) code=$($o.Code)")
    }
    $r = Invoke-Cli @('instance', 'list', '--json')
    Check 'read-only: state unchanged after denied writes (list count 2)' ((Get-InstancesCount $r) -eq 2) ("count=$(Get-InstancesCount $r)")
    $g = Get-Data (Invoke-Cli @('settings', 'get', '--json'))
    Check 'read-only: settings unchanged (theme light)' ([string](Val $g 'theme') -eq 'light')
    foreach ($rc in @(@{ Tool = 'status'; Args = @{} }, @{ Tool = 'instance_list'; Args = @{} }, @{ Tool = 'instance_show'; Args = @{ target = $script:SeedId } }, @{ Tool = 'settings_get'; Args = @{} })) {
        $resp = Invoke-McpTool -Mcp $mcpRo -Tool $rc.Tool -ToolArgs $rc.Args
        $o = Convert-McpOutcome -Resp $resp -Root $sbRo
        Check ('read-only: read tool ' + $rc.Tool + ' still allowed') (($o.Kind -eq 'ok') -and $o.EnvelopeOk -and $o.NoSecrets) ("kind=$($o.Kind) code=$($o.Code)")
    }
    $resp = Invoke-McpTool -Mcp $mcpRo -Tool 'instance_wait' -ToolArgs @{ target = $script:SeedId; state = 'stopped'; timeout = '2s' }
    $o = Convert-McpOutcome -Resp $resp -Root $sbRo
    Check 'read-only: instance_wait offline -> business code 5 (not auth)' (($o.Kind -eq 'business') -and ($o.Code -eq 5)) ("kind=$($o.Kind) code=$($o.Code)")
    $rstRo = Stop-McpProcess $mcpRo
    Check 'read-only: MCP exits 0' ($rstRo.Exit -eq 0)

    # read-only online: write still denied, reads see running
    if (-not $script:SkipOnline) {
        $sbRoOn = Copy-Sandbox -Seed $tpl -Name 'sb-ro-online'
        Set-SandboxEnv $sbRoOn
        $guiRo = $null
        try {
            $guiRo = Start-GuiForSandbox $sbRoOn
            Check 'read-only online: isolated GUI ready' $guiRo.Ready
            if ($guiRo.Ready) {
                $mcpRo2 = Start-McpProcess -Sandbox $sbRoOn -AllowWrite:$false
                $resp = Invoke-McpTool -Mcp $mcpRo2 -Tool 'instance_create' -ToolArgs @{ name = 'm4-denied-online'; dsh_version = '' }
                $o = Convert-McpOutcome -Resp $resp -Root $sbRoOn
                Check 'read-only online: instance_create denied with code 4' (($o.Kind -eq 'business') -and ($o.Code -eq 4))
                $resp = Invoke-McpTool -Mcp $mcpRo2 -Tool 'status' -ToolArgs @{}
                $o2 = Convert-McpOutcome -Resp $resp -Root $sbRoOn
                Check 'read-only online: status sees launcher running' (($o2.Kind -eq 'ok') -and ([string](Val $o2.Data 'launcher') -eq 'running'))
                [void](Stop-McpProcess $mcpRo2)
            }
        }
        finally {
            if ($null -ne $guiRo) { Stop-Tracked $guiRo.Proc }
        }
    }

    # ---------------------------------------------------------- business error parity
    Write-Host '--- Negative: business error parity (CLI vs MCP) ---'
    $negCells = @(
        @{ Name = 'neg-show-missing'; Tool = 'instance_show'; McpArgs = @{ target = 'nope-xyz' }; CliArgs = @('instance', 'show', 'nope-xyz', '--json'); AllowWrite = $false; Online = $false },
        @{ Name = 'neg-update-no-fields'; Tool = 'instance_update'; McpArgs = @{ target = $script:SeedId }; CliArgs = @('instance', 'update', $script:SeedId, '--json'); AllowWrite = $true; Online = $false },
        @{ Name = 'neg-create-dup-name'; Tool = 'instance_create'; McpArgs = @{ name = 'm4-seed'; dsh_version = '' }; CliArgs = @('instance', 'create', '--name', 'm4-seed', '--dsh-version', '', '--json'); AllowWrite = $true; Online = $false },
        @{ Name = 'neg-create-reserved-name'; Tool = 'instance_create'; McpArgs = @{ name = 'global'; dsh_version = '' }; CliArgs = @('instance', 'create', '--name', 'global', '--dsh-version', '', '--json'); AllowWrite = $true; Online = $false },
        @{ Name = 'neg-create-ttl-ms'; Tool = 'instance_create'; McpArgs = @{ name = 'm4-ttl'; ttl = '500ms' }; CliArgs = @('instance', 'create', '--name', 'm4-ttl', '--ttl', '500ms', '--json'); AllowWrite = $true; Online = $false },
        @{ Name = 'neg-settings-unknown-key'; Tool = 'settings_set'; McpArgs = @{ key = 'foo'; value = 'bar' }; CliArgs = @('settings', 'set', 'foo', 'bar', '--json'); AllowWrite = $true; Online = $false },
        @{ Name = 'neg-settings-invalid-theme'; Tool = 'settings_set'; McpArgs = @{ key = 'theme'; value = 'blue' }; CliArgs = @('settings', 'set', 'theme', 'blue', '--json'); AllowWrite = $true; Online = $false }
    )
    $negExpect = @{
        'neg-show-missing' = 3; 'neg-update-no-fields' = 2; 'neg-create-dup-name' = 4;
        'neg-create-reserved-name' = 4; 'neg-create-ttl-ms' = 2; 'neg-settings-unknown-key' = 2;
        'neg-settings-invalid-theme' = 4
    }
    foreach ($c in $negCells) {
        Compare-DiffCell ([pscustomobject]@{ Name = $c.Name; Tool = $c.Tool; McpArgs = $c.McpArgs; CliArgs = $c.CliArgs; AllowWrite = [bool]$c.AllowWrite; Online = [bool]$c.Online; SeedDir = $tpl; Caller = $null; ExpectCode = [int]$negExpect[$c.Name] })
    }
    if (-not $script:SkipOnline) {
        Compare-DiffCell ([pscustomobject]@{ Name = 'neg-wait-running-timeout'; Tool = 'instance_wait'; McpArgs = @{ target = $script:SeedId; state = 'running'; timeout = '2s' }; CliArgs = @('instance', 'wait', $script:SeedId, '--state', 'running', '--timeout', '2s', '--json'); AllowWrite = $false; Online = $true; SeedDir = $tpl; Caller = $null; ExpectCode = 6 })
    }

    # ---------------------------------------------------------- depth & quota
    Write-Host '--- Negative: depth boundaries & quota ---'
    $dt = Copy-Sandbox -Seed $tpl -Name 'seed-depth'
    Set-SandboxEnv $dt
    $r = Invoke-Cli @('instance', 'create', '--name', 'm4-da', '--dsh-version', '', '--json'); $da = [string](Val (Get-Data $r) 'id')
    $r = Invoke-Cli @('instance', 'create', '--name', 'm4-db', '--dsh-version', '', '--parent', $da, '--json'); $db = [string](Val (Get-Data $r) 'id')
    $r = Invoke-Cli @('instance', 'create', '--name', 'm4-dc', '--dsh-version', '', '--parent', $db, '--json'); $dc = [string](Val (Get-Data $r) 'id')
    $r = Invoke-Cli @('instance', 'create', '--name', 'm4-dg1', '--dsh-version', '', '--parent', 'global', '--json'); $dg1 = [string](Val (Get-Data $r) 'id')
    $r = Invoke-Cli @('instance', 'create', '--name', 'm4-dg2', '--dsh-version', '', '--parent', $dg1, '--json'); $dg2 = [string](Val (Get-Data $r) 'id')
    Check 'depth seed: A->B->C and global->G1->G2 created' (($da -match '^inst\d+$') -and ($db -match '^inst\d+$') -and ($dc -match '^inst\d+$') -and ($dg1 -match '^inst\d+$') -and ($dg2 -match '^inst\d+$'))
    Compare-DiffCell ([pscustomobject]@{ Name = 'neg-depth-D-under-C'; Tool = 'instance_create'; McpArgs = @{ name = 'm4-dd'; dsh_version = ''; parent = $dc }; CliArgs = @('instance', 'create', '--name', 'm4-dd', '--dsh-version', '', '--parent', $dc, '--json'); AllowWrite = $true; Online = $false; SeedDir = $dt; Caller = $null; ExpectCode = 4 })
    Compare-DiffCell ([pscustomobject]@{ Name = 'neg-depth-G3-under-G2'; Tool = 'instance_create'; McpArgs = @{ name = 'm4-dg3'; dsh_version = ''; parent = $dg2 }; CliArgs = @('instance', 'create', '--name', 'm4-dg3', '--dsh-version', '', '--parent', $dg2, '--json'); AllowWrite = $true; Online = $false; SeedDir = $dt; Caller = $null; ExpectCode = 4 })

    $qt = Copy-Sandbox -Seed $tpl -Name 'seed-quota'
    Set-SandboxEnv $qt
    $quotaOk = $true
    for ($i = 1; $i -le 7; $i++) {
        $r = Invoke-Cli @('instance', 'create', '--name', ("m4-q$i"), '--dsh-version', '', '--json')
        if ($r.Exit -ne 0) { $quotaOk = $false }
    }
    Check 'quota seed: 8 user instances present (template seed + 7)' $quotaOk
    Compare-DiffCell ([pscustomobject]@{ Name = 'neg-quota-9th'; Tool = 'instance_create'; McpArgs = @{ name = 'm4-q9'; dsh_version = '' }; CliArgs = @('instance', 'create', '--name', 'm4-q9', '--dsh-version', '', '--json'); AllowWrite = $true; Online = $false; SeedDir = $qt; Caller = $null; ExpectCode = 4 })

    # ---------------------------------------------------------- caller identity
    Write-Host '--- Negative: caller identity (valid / self / ancestor / unrelated / stale) ---'
    $ct = Copy-Sandbox -Seed $tpl -Name 'seed-caller'
    Set-SandboxEnv $ct
    $r = Invoke-Cli @('instance', 'create', '--name', 'm4-parent', '--dsh-version', '', '--json'); $idP = [string](Val (Get-Data $r) 'id')
    $r = Invoke-Cli @('instance', 'create', '--name', 'm4-child', '--dsh-version', '', '--parent', $idP, '--json'); $idC = [string](Val (Get-Data $r) 'id')
    $r = Invoke-Cli @('instance', 'create', '--name', 'm4-grandchild', '--dsh-version', '', '--parent', $idC, '--json'); $idCC = [string](Val (Get-Data $r) 'id')
    $r = Invoke-Cli @('instance', 'create', '--name', 'm4-unrelated', '--dsh-version', '', '--json'); $idU = [string](Val (Get-Data $r) 'id')
    Check 'caller seed: parent/child/grandchild/unrelated created' (($idP -match '^inst\d+$') -and ($idC -match '^inst\d+$') -and ($idCC -match '^inst\d+$') -and ($idU -match '^inst\d+$'))
    $callerCells = @(
        @{ Name = 'neg-caller-update-ancestor'; Tool = 'instance_update'; McpArgs = @{ target = $idP; name = 'm4-hacked' }; CliArgs = @('instance', 'update', $idP, '--name', 'm4-hacked', '--json'); AllowWrite = $true; Online = $false; Caller = $idC },
        @{ Name = 'neg-caller-update-self'; Tool = 'instance_update'; McpArgs = @{ target = $idC; name = 'm4-self' }; CliArgs = @('instance', 'update', $idC, '--name', 'm4-self', '--json'); AllowWrite = $true; Online = $false; Caller = $idC },
        @{ Name = 'neg-caller-delete-ancestor'; Tool = 'instance_delete'; McpArgs = @{ target = $idP; force = $true; recursive = $true }; CliArgs = @('instance', 'delete', $idP, '--force', '--recursive', '--json'); AllowWrite = $true; Online = $false; Caller = $idC },
        @{ Name = 'neg-caller-delete-unrelated'; Tool = 'instance_delete'; McpArgs = @{ target = $idU; force = $true }; CliArgs = @('instance', 'delete', $idU, '--force', '--json'); AllowWrite = $true; Online = $false; Caller = $idC },
        @{ Name = 'pos-caller-delete-descendant'; Tool = 'instance_delete'; McpArgs = @{ target = $idCC; force = $true }; CliArgs = @('instance', 'delete', $idCC, '--force', '--json'); AllowWrite = $true; Online = $false; Caller = $idC }
    )
    foreach ($c in $callerCells) {
        $want = if ($c.Name -like 'pos-*') { 0 } else { 4 }
        Compare-DiffCell ([pscustomobject]@{ Name = $c.Name; Tool = $c.Tool; McpArgs = $c.McpArgs; CliArgs = $c.CliArgs; AllowWrite = [bool]$c.AllowWrite; Online = [bool]$c.Online; SeedDir = $ct; Caller = $c.Caller; ExpectCode = $want })
    }

    # stale caller: documented MCP-vs-CLI difference (design 0.5.0 section 3)
    $sbStaleM = Copy-Sandbox -Seed $tpl -Name 'sb-stale-mcp'
    Set-SandboxEnv $sbStaleM
    $env:DSH_LAUNCH_CONSOLE_INSTANCE = 'nope-stale'
    $mcpStale = Start-McpProcess -Sandbox $sbStaleM -AllowWrite:$true
    $resp = Invoke-McpTool -Mcp $mcpStale -Tool 'instance_create' -ToolArgs @{ name = 'm4-stale-mcp'; dsh_version = '' }
    $oS = Convert-McpOutcome -Resp $resp -Root $sbStaleM
    Check 'identity exception: MCP stale caller create rejected with code 4' (($oS.Kind -eq 'business') -and ($oS.Code -eq 4)) ("kind=$($oS.Kind) code=$($oS.Code)")
    [void](Stop-McpProcess $mcpStale)
    $r = Invoke-Cli @('instance', 'list', '--json')
    $r = Invoke-Cli @('instance', 'list', '--json')
    Check 'identity exception: MCP sandbox still 2 instances' ((Get-InstancesCount $r) -eq 2) ("count=$(Get-InstancesCount $r)")

    $sbStaleC = Copy-Sandbox -Seed $tpl -Name 'sb-stale-cli'
    Set-SandboxEnv $sbStaleC
    $env:DSH_LAUNCH_CONSOLE_INSTANCE = 'nope-stale'
    $r = Invoke-Cli @('instance', 'create', '--name', 'm4-stale-cli', '--dsh-version', '', '--json')
    Check 'identity exception: CLI stale caller create succeeds (documented old behavior)' ($r.Exit -eq 0) ("exit=$($r.Exit)")
    $r = Invoke-Cli @('instance', 'list', '--json')
    Check 'identity exception: CLI sandbox now 3 instances' ((Get-InstancesCount $r) -eq 3) ("count=$(Get-InstancesCount $r)")
    Remove-Item Env:DSH_LAUNCH_CONSOLE_INSTANCE -ErrorAction SilentlyContinue

    # stale caller update: both reject 4 (message may differ by design)
    $sbStaleU = Copy-Sandbox -Seed $tpl -Name 'sb-stale-update'
    Set-SandboxEnv $sbStaleU
    $env:DSH_LAUNCH_CONSOLE_INSTANCE = 'nope-stale'
    $r = Invoke-Cli @('instance', 'update', $script:SeedId, '--name', 'm4-x', '--json')
    Check 'identity exception: CLI stale caller update rejected with code 4' ($r.Exit -eq 4) ("exit=$($r.Exit)")
    $mcpStaleU = Start-McpProcess -Sandbox $sbStaleU -AllowWrite:$true
    $resp = Invoke-McpTool -Mcp $mcpStaleU -Tool 'instance_update' -ToolArgs @{ target = $script:SeedId; name = 'm4-x' }
    $oU = Convert-McpOutcome -Resp $resp -Root $sbStaleU
    Check 'identity exception: MCP stale caller update rejected with code 4' (($oU.Kind -eq 'business') -and ($oU.Code -eq 4)) ("kind=$($oU.Kind) code=$($oU.Code)")
    [void](Stop-McpProcess $mcpStaleU)
    Remove-Item Env:DSH_LAUNCH_CONSOLE_INSTANCE -ErrorAction SilentlyContinue

    # ---------------------------------------------------------- redaction
    Write-Host '--- Negative: MCP redaction of auth-bearing URLs ---'
    $sbRed = Copy-Sandbox -Seed $tpl -Name 'sb-redact'
    Set-SandboxEnv $sbRed
    Remove-Item Env:DSH_LAUNCH_CONSOLE_URL -ErrorAction SilentlyContinue
    $r = Invoke-Cli @('settings', 'set', 'url', 'http://127.0.0.1:3080/?token=m4secret', '--json')
    Check 'redaction: CLI can persist auth-bearing URL (original contract)' ($r.Exit -eq 0) ("exit=$($r.Exit)")
    $g = Get-Data (Invoke-Cli @('settings', 'get', '--json'))
    Check 'redaction: CLI settings_get keeps original URL' ([string](Val $g 'url') -match 'm4secret')
    $mcpRed = Start-McpProcess -Sandbox $sbRed -AllowWrite:$false
    $resp = Invoke-McpTool -Mcp $mcpRed -Tool 'settings_get' -ToolArgs @{}
    $oR = Convert-McpOutcome -Resp $resp -Root $sbRed
    Check 'redaction: MCP settings_get url redacted' (([string](Val $oR.Data 'url') -eq '[redacted-url]') -and $oR.NoSecrets -and (-not ($oR.Raw -match 'm4secret'))) ("url=" + [string](Val $oR.Data 'url'))
    $resp = Invoke-McpTool -Mcp $mcpRed -Tool 'status' -ToolArgs @{}
    $oR2 = Convert-McpOutcome -Resp $resp -Root $sbRed
    Check 'redaction: MCP status url redacted' (([string](Val $oR2.Data 'url') -eq '[redacted-url]') -and $oR2.NoSecrets -and (-not ($oR2.Raw -match 'm4secret')))
    [void](Stop-McpProcess $mcpRed)

    # ---------------------------------------------------------- MCP does not hold GUI mutex
    Write-Host '--- Negative: MCP server does not hold the GUI mutex ---'
    $sbLock = Copy-Sandbox -Seed $tpl -Name 'sb-lock'
    Set-SandboxEnv $sbLock
    $mcpLock = Start-McpProcess -Sandbox $sbLock -AllowWrite:$false
    $guiLock = $null
    try {
        $guiLock = Start-GuiForSandbox $sbLock
        Check 'lock: isolated GUI starts while MCP server is running' $guiLock.Ready
        if ($guiLock.Ready) {
            $resp = Invoke-McpTool -Mcp $mcpLock -Tool 'status' -ToolArgs @{}
            $oL = Convert-McpOutcome -Resp $resp -Root $sbLock
            Check 'lock: MCP status sees launcher running' (($oL.Kind -eq 'ok') -and ([string](Val $oL.Data 'launcher') -eq 'running')) ("launcher=" + [string](Val $oL.Data 'launcher'))
        }
    }
    finally {
        [void](Stop-McpProcess $mcpLock)
        if ($null -ne $guiLock) { Stop-Tracked $guiLock.Proc }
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
            try { Remove-Item -LiteralPath $script:RunRoot -Recurse -Force -ErrorAction Stop } catch { Start-Sleep -Milliseconds 250 }
        }
    }
    else {
        Write-Host ("kept run dir: " + $script:RunRoot)
    }
}

Write-Host ("== SUMMARY: " + $script:Pass + " passed, " + $script:Fail + " failed ==")
if ($script:Fail -gt 0) {
    Write-Host 'Failures:'
    foreach ($f in $script:Failures) { Write-Host ("  - " + (Redact $f)) }
    exit 1
}
exit 0
