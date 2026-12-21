# SessionStart telemetry: CLI owns config/candidate selection and credentials.
# Explicit process environment is inherited unchanged. Never emits hook stdout.
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'Stop'

function Complete-Hook {
    param([string] $Status)
    Write-Verbose ("agent-bus presence hook: {0}" -f $Status)
    exit 0
}

# Read only the hook event. Some callers supply pipeline input, others stdin.
$event = $null
try {
    $eventText = (@($input) -join "`n")
    if ([string]::IsNullOrWhiteSpace($eventText) -and [Console]::IsInputRedirected) {
        $eventRead = [Console]::In.ReadToEndAsync()
        if ($eventRead.Wait(250)) { $eventText = $eventRead.Result }
    }
    if (-not [string]::IsNullOrWhiteSpace($eventText)) {
        $event = $eventText | ConvertFrom-Json -ErrorAction Stop
    }
}
catch { Write-Verbose 'agent-bus presence hook: event unavailable' }

$baseId = if ($env:AGENT_BUS_AGENT_ID) { $env:AGENT_BUS_AGENT_ID }
          elseif ($args[0]) { [string]$args[0] }
          else { 'unknown' }
$sessionId = $null
foreach ($name in @('session_id', 'sessionId', 'thread_id', 'conversation_id')) {
    if ($event -and $event.PSObject.Properties[$name] -and $event.$name) {
        $sessionId = [string]$event.$name
        break
    }
}
if (-not $sessionId) {
    foreach ($name in @('AGENT_BUS_SESSION_ID', 'CLAUDE_SESSION_ID', 'CODEX_THREAD_ID')) {
        $value = [Environment]::GetEnvironmentVariable($name, 'Process')
        if ($value) { $sessionId = $value; break }
    }
}
if (-not $sessionId) { $sessionId = [guid]::NewGuid().ToString() }

# Generic caller IDs must never overwrite another host/session's presence.
$agentId = $baseId
if ($baseId -match '^(claude|codex|gemini|unknown|all)$') {
    $hostId = [Environment]::MachineName.ToLowerInvariant() -replace '[^a-z0-9-]', '-'
    $sessionHash = [Convert]::ToHexString(
        [Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes($sessionId))
    ).Substring(0, 12).ToLowerInvariant()
    $agentId = '{0}-{1}-s{2}' -f $baseId.ToLowerInvariant(), $hostId, $sessionHash
}
# Sandboxed launchers (Claude Code agent homes) point USERPROFILE at a private home,
# which hides the CLI and the routing config. Resolve the account's real profile from
# the registry and use it only to fill values the caller did not set.
$userProfile = $env:USERPROFILE
try {
    $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $profileKey = "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\$sid"
    $registered = (Get-ItemProperty -LiteralPath $profileKey -ErrorAction Stop).ProfileImagePath
    if ($registered) { $userProfile = $registered }
}
catch { Write-Verbose 'agent-bus presence hook: registered profile unavailable' }
if (-not $env:AGENT_BUS_CONFIG) {
    $busConfig = Join-Path $userProfile '.config/agent-bus/config.json'
    if (Test-Path -LiteralPath $busConfig -PathType Leaf) { $env:AGENT_BUS_CONFIG = $busConfig }
}
$busBin = if ($env:AGENT_BUS_BIN) { $env:AGENT_BUS_BIN }
          else { Join-Path $userProfile 'bin/agent-bus.exe' }
if (-not (Test-Path -LiteralPath $busBin -PathType Leaf)) {
    Complete-Hook 'binary unavailable'
}

# One budget for both commands fits existing ten-second caller hook timeouts.
$budget = [Diagnostics.Stopwatch]::StartNew()
$commandBudgetMs = 6000
function Invoke-BoundedBus {
    param([string[]] $BusArguments)
    $process = $null
    try {
        $remaining = $commandBudgetMs - [int]$budget.ElapsedMilliseconds
        if ($remaining -le 0) { return @{ Success = $false; Output = $null } }
        $startInfo = [Diagnostics.ProcessStartInfo]::new()
        $startInfo.FileName = $busBin
        $startInfo.UseShellExecute = $false
        $startInfo.CreateNoWindow = $true
        $startInfo.RedirectStandardOutput = $true
        $startInfo.RedirectStandardError = $true
        foreach ($argument in $BusArguments) { $startInfo.ArgumentList.Add($argument) }
        $process = [Diagnostics.Process]::new()
        $process.StartInfo = $startInfo
        $null = $process.Start()
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        $remaining = [Math]::Max(0, $commandBudgetMs - [int]$budget.ElapsedMilliseconds)
        if (-not $process.WaitForExit($remaining)) {
            # Only this hook's child and its descendants; no name/PID discovery.
            $process.Kill($true)
            $null = $process.WaitForExit(1000)
            Write-Verbose 'agent-bus presence hook: own child timed out'
            return @{ Success = $false; Output = $null }
        }
        # A descendant holding pipes open must not delay startup indefinitely.
        $remaining = [Math]::Max(0, $commandBudgetMs - [int]$budget.ElapsedMilliseconds)
        if (-not $stdout.Wait($remaining)) { return @{ Success = $false; Output = $null } }
        return @{ Success = ($process.ExitCode -eq 0); Output = $stdout.Result }
    }
    catch {
        Write-Verbose 'agent-bus presence hook: child invocation failed'
        return @{ Success = $false; Output = $null }
    }
    finally {
        if ($process) {
            try {
                if (-not $process.HasExited) {
                    $process.Kill($true)
                    $null = $process.WaitForExit(1000)
                }
            }
            catch { Write-Verbose 'agent-bus presence hook: own child cleanup failed' }
            $process.Dispose()
        }
    }
}

$health = Invoke-BoundedBus @('health', '--encoding', 'json')
if (-not $health.Success) { Complete-Hook 'health unavailable' }
try {
    $healthResult = $health.Output | ConvertFrom-Json -ErrorAction Stop
    if ($healthResult.ok -ne $true) { Complete-Hook 'health unhealthy' }
}
catch { Complete-Hook 'health response unavailable' }

$presence = Invoke-BoundedBus @(
    'presence', '--agent', $agentId, '--session-id', $sessionId,
    '--status', 'online', '--capability', 'mcp', '--ttl-seconds', '300'
)
if ($presence.Success) { Complete-Hook 'presence announced' }
Complete-Hook 'presence unavailable'
