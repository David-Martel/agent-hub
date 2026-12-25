param(
    [switch]$Claude = $true,
    [switch]$Codex = $true,
    [switch]$Gemini = $true,
    [switch]$Antigravity = $true,
    [string]$ClaudeConfigPath = (Join-Path $HOME ".claude.json"),
    [string]$CodexConfigPath = (Join-Path (Join-Path $HOME ".codex") "config.toml"),
    [string]$GeminiConfigPath = (Join-Path (Join-Path $HOME ".gemini") "settings.json"),
    [string]$AntigravityConfigPath = (Join-Path (Join-Path (Join-Path $HOME ".gemini") "config") "mcp_config.json"),
    [string]$ClientConfigPath = (Join-Path (Join-Path (Join-Path $HOME ".config") "agent-bus") "config.json"),
    [switch]$UseClientConfig,
    [string]$RedisUrl = "redis://localhost:6380/0",
    [string]$DatabaseUrl = "postgresql://postgres@localhost:5300/redis_backend",
    [string]$ServerUrl = "http://localhost:8400",
    [string]$ServerHost = "localhost",
    [string]$CommandPath = "",
    [switch]$NoBackup,
    [switch]$ValidateOnly,
    [switch]$DryRun
)

$ErrorActionPreference = "Stop"

if ($ServerHost -notin @("localhost", "127.0.0.1", "::1", "[::1]")) {
    throw "ServerHost must be a loopback host for stdio MCP clients. Use ServerUrl for remote client routing."
}

function Resolve-AgentBusCommand {
    param([string]$Requested)

    if ($Requested) {
        return [pscustomobject]@{ Command = $Requested; Args = @() }
    }

    $exeSuffix = if ($IsWindows) { ".exe" } else { "" }
    $homeMcpBinary = Join-Path (Join-Path $HOME "bin") "agent-bus-mcp$exeSuffix"
    if (Test-Path $homeMcpBinary) {
        return [pscustomobject]@{ Command = $homeMcpBinary; Args = @() }
    }

    $homeBinary = Join-Path (Join-Path $HOME "bin") "agent-bus$exeSuffix"
    if (Test-Path $homeBinary) {
        return [pscustomobject]@{ Command = $homeBinary; Args = @("serve", "--transport", "stdio") }
    }

    $resolvedMcp = Get-Command "agent-bus-mcp$exeSuffix" -ErrorAction SilentlyContinue
    if (-not $resolvedMcp) {
        $resolvedMcp = Get-Command "agent-bus-mcp" -ErrorAction SilentlyContinue
    }
    if ($resolvedMcp) {
        return [pscustomobject]@{ Command = $resolvedMcp.Source; Args = @() }
    }

    $resolved = Get-Command "agent-bus$exeSuffix" -ErrorAction SilentlyContinue
    if (-not $resolved) {
        $resolved = Get-Command "agent-bus" -ErrorAction SilentlyContinue
    }
    if ($resolved) {
        return [pscustomobject]@{ Command = $resolved.Source; Args = @("serve", "--transport", "stdio") }
    }

    throw "agent-bus-mcp.exe / agent-bus.exe was not found in ~/bin or PATH. Run scripts/setup-agent-hub-local.ps1 first."
}

function Backup-File {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [switch]$Skip
    )

    if ($Skip -or -not (Test-Path $Path)) {
        return
    }

    $stamp = Get-Date -Format "yyyyMMdd-HHmmss"
    Copy-Item -Path $Path -Destination "$Path.bak-$stamp" -Force
}

function Escape-Toml {
    param([Parameter(Mandatory = $true)][string]$Value)

    return $Value.Replace('\', '\\').Replace('"', '\"')
}

$resolvedCommand = Resolve-AgentBusCommand -Requested $CommandPath
$command = $resolvedCommand.Command
$stdioArgs = @($resolvedCommand.Args)

$commandResolved = (Test-Path -LiteralPath $command -PathType Leaf) -or
    [bool](Get-Command $command -CommandType Application -ErrorAction SilentlyContinue)
if (-not $commandResolved) {
    throw "Resolved agent-bus MCP command does not exist on disk or PATH: $command"
}

$explicitLocalUrls = $PSBoundParameters.ContainsKey("RedisUrl") -or
    $PSBoundParameters.ContainsKey("DatabaseUrl") -or
    $PSBoundParameters.ContainsKey("ServerUrl")
$hasRemoteClientConfig = $false
if (-not $explicitLocalUrls -and (Test-Path -LiteralPath $ClientConfigPath -PathType Leaf)) {
    try {
        $parsedClientConfig = Get-Content -LiteralPath $ClientConfigPath -Raw | ConvertFrom-Json
        if ($parsedClientConfig.server_urls -and @($parsedClientConfig.server_urls).Count -gt 0) {
            $hasRemoteClientConfig = $true
        }
    }
    catch {
        # Fall back to explicit local URL environment below.
    }
}

if ($UseClientConfig -or $hasRemoteClientConfig) {
    $sharedEnv = [ordered]@{
        AGENT_BUS_CONFIG           = $ClientConfigPath
        AGENT_BUS_SERVICE_AGENT_ID = "agent-bus"
        AGENT_BUS_STARTUP_ENABLED  = "false"
        RUST_LOG                   = "error"
    }
}
else {
    $sharedEnv = [ordered]@{
        AGENT_BUS_REDIS_URL        = $RedisUrl
        AGENT_BUS_DATABASE_URL     = $DatabaseUrl
        AGENT_BUS_SERVER_HOST      = $ServerHost
        AGENT_BUS_SERVER_URL       = $ServerUrl
        AGENT_BUS_SERVICE_AGENT_ID = "agent-bus"
        AGENT_BUS_STARTUP_ENABLED  = "false"
        RUST_LOG                   = "error"
    }
}

$antigravityEnabled = if ($PSBoundParameters.ContainsKey("Antigravity")) {
    $Antigravity.IsPresent
}
elseif ($PSBoundParameters.ContainsKey("Gemini") -and -not $Gemini.IsPresent) {
    $false
}
else {
    $true
}

$antigravityTargets = New-Object System.Collections.Generic.List[string]
if ($antigravityEnabled) {
    if ($PSBoundParameters.ContainsKey("AntigravityConfigPath") -or (Test-Path -LiteralPath $AntigravityConfigPath -PathType Leaf)) {
        $antigravityTargets.Add($AntigravityConfigPath)
    }
    if (-not $PSBoundParameters.ContainsKey("AntigravityConfigPath")) {
        foreach ($extraPath in @(
            (Join-Path (Join-Path (Join-Path $HOME ".gemini") "antigravity") "mcp_config.json"),
            (Join-Path (Join-Path (Join-Path $HOME ".gemini") "antigravity-cli") "mcp_config.json")
        )) {
            if ((Test-Path -LiteralPath $extraPath -PathType Leaf) -and -not $antigravityTargets.Contains($extraPath)) {
                $antigravityTargets.Add($extraPath)
            }
        }
    }
}

if ($ValidateOnly) {
    $validator = Join-Path $PSScriptRoot "validate-agent-client-configs.ps1"
    if (-not (Test-Path $validator)) {
        throw "Validator not found at $validator"
    }
    & $validator -CodexConfigPath $CodexConfigPath -ExpectedServerUrl $ServerUrl -ExpectedRedisUrl $RedisUrl -ExpectedDatabaseUrl $DatabaseUrl
    exit $LASTEXITCODE
}

if ($DryRun) {
    Write-Host "[DRY-RUN] MCP client install plan:" -ForegroundColor Cyan
    Write-Host "  - Command: $command"
    Write-Host "  - Args: $($stdioArgs -join ' ')"
    Write-Host "  - Backups: $(if ($NoBackup) { 'disabled' } else { 'enabled when target exists' })"
    Write-Host "  - Shared environment:"
    foreach ($entry in $sharedEnv.GetEnumerator()) {
        Write-Host "      $($entry.Key)=$($entry.Value)"
    }
    if ($Claude) {
        Write-Host "  - Would update Claude MCP config: $ClaudeConfigPath"
    }
    if ($Codex) {
        Write-Host "  - Would update Codex MCP config: $CodexConfigPath"
    }
    if ($Gemini) {
        Write-Host "  - Would update Gemini MCP config: $GeminiConfigPath"
    }
    if ($antigravityEnabled -and $antigravityTargets.Count -gt 0) {
        foreach ($agPath in $antigravityTargets) {
            Write-Host "  - Would update Antigravity MCP config: $agPath"
        }
    }
    Write-Host "  No client config files were changed."
    exit 0
}

if ($Claude) {
    if (-not (Test-Path $ClaudeConfigPath)) {
        throw "Claude config not found at $ClaudeConfigPath"
    }

    Backup-File -Path $ClaudeConfigPath -Skip:$NoBackup
    $raw = Get-Content $ClaudeConfigPath -Raw
    $json = $raw | ConvertFrom-Json -AsHashtable -Depth 100
    if (-not $json.ContainsKey("mcpServers") -or $null -eq $json.mcpServers) {
        $json.mcpServers = [ordered]@{}
    }

    $json.mcpServers["agent-bus"] = [ordered]@{
        type = "stdio"
        command = $command
        args = $stdioArgs
        env = $sharedEnv
    }

    $json | ConvertTo-Json -Depth 100 | Set-Content -Path $ClaudeConfigPath -Encoding UTF8
    Write-Host "Updated Claude MCP config at $ClaudeConfigPath"
}

if ($Codex) {
    $codexDir = Split-Path -Parent $CodexConfigPath
    New-Item -ItemType Directory -Path $codexDir -Force | Out-Null
    Backup-File -Path $CodexConfigPath -Skip:$NoBackup

    $content = if (Test-Path $CodexConfigPath) {
        Get-Content $CodexConfigPath -Raw
    }
    else {
        ""
    }

    $codexTableKey = if (
        ($content -match '(?m)^\s*\[mcp_servers\.agent-bus\]\s*$') -and
        ($content -notmatch '(?m)^\s*\[mcp_servers\.agent_bus\]\s*$')
    ) {
        "agent-bus"
    }
    else {
        "agent_bus"
    }

    $envLines = New-Object System.Collections.Generic.List[string]
    foreach ($entry in $sharedEnv.GetEnumerator()) {
        $envLines.Add("$($entry.Key) = `"$(Escape-Toml ([string]$entry.Value))`"")
    }

    $managedBlock = @"
# BEGIN agent-bus MCP (managed by scripts/install-mcp-clients.ps1)
[mcp_servers.$codexTableKey]
command = "$(Escape-Toml $command)"
args = [$(($stdioArgs | ForEach-Object { '"' + (Escape-Toml $_) + '"' }) -join ", ")]
startup_timeout_sec = 10
tool_timeout_sec = 30

[mcp_servers.$codexTableKey.env]
$($envLines -join "`r`n")
# END agent-bus MCP (managed by scripts/install-mcp-clients.ps1)
"@

    $managedBlockPattern = '(?ms)^# BEGIN agent-bus MCP \(managed by scripts/install-mcp-clients\.ps1\)\r?\n.*?^# END agent-bus MCP \(managed by scripts/install-mcp-clients\.ps1\)\r?\n?'
    if ([regex]::IsMatch($content, $managedBlockPattern)) {
        $replacement = $managedBlock.TrimEnd() + "`r`n`r`n"
        $content = [regex]::Replace($content, $managedBlockPattern, $replacement, 1)
    }
    else {
        # Upgrade legacy unbounded installs without deleting unrelated sections
        # that follow agent-bus. Match only the exact base/env tables; custom
        # tool-approval tables and the rest of config.toml remain intact.
        $escapedKey = [regex]::Escape($codexTableKey)
        $content = [regex]::Replace(
            $content,
            "(?ms)^# Shared Redis-backed agent coordination bus\r?\n(?=\[mcp_servers\.$escapedKey\])",
            ''
        )
        $content = [regex]::Replace(
            $content,
            "(?ms)^\[mcp_servers\.$escapedKey(?:\.env)?\]\r?\n.*?(?=^[ \t]*\[|\z)",
            ''
        )
        $content = $content.TrimEnd()
        if ($content) {
            $content += "`r`n`r`n"
        }
        $content += $managedBlock
    }

    Set-Content -Path $CodexConfigPath -Value $content -Encoding UTF8
    Write-Host "Updated Codex MCP config at $CodexConfigPath"
}

if ($Gemini) {
    $geminiDir = Split-Path -Parent $GeminiConfigPath
    New-Item -ItemType Directory -Path $geminiDir -Force | Out-Null
    if (Test-Path $GeminiConfigPath) {
        Backup-File -Path $GeminiConfigPath -Skip:$NoBackup
        $json = (Get-Content $GeminiConfigPath -Raw) | ConvertFrom-Json -AsHashtable -Depth 100
    }
    else {
        $json = [ordered]@{}
    }
    if (-not $json.Contains("mcpServers") -or $null -eq $json["mcpServers"]) {
        $json["mcpServers"] = [ordered]@{}
    }
    $json["mcpServers"]["agent-bus"] = [ordered]@{
        command = $command
        args = $stdioArgs
        timeout = 30000
        env = $sharedEnv
    }
    $json | ConvertTo-Json -Depth 100 | Set-Content -Path $GeminiConfigPath -Encoding UTF8
    Write-Host "Updated Gemini MCP config at $GeminiConfigPath"
}

if ($antigravityEnabled -and $antigravityTargets.Count -gt 0) {
    foreach ($agPath in $antigravityTargets) {
        $agDir = Split-Path -Parent $agPath
        New-Item -ItemType Directory -Path $agDir -Force | Out-Null
        if (Test-Path -LiteralPath $agPath) {
            Backup-File -Path $agPath -Skip:$NoBackup
            $json = (Get-Content -LiteralPath $agPath -Raw) | ConvertFrom-Json -AsHashtable -Depth 100
        }
        else {
            $json = [ordered]@{}
        }
        if (-not $json.Contains("mcpServers") -or $null -eq $json["mcpServers"]) {
            $json["mcpServers"] = [ordered]@{}
        }
        $entry = [ordered]@{
            command = $command
            env     = $sharedEnv
        }
        if ($stdioArgs.Count -gt 0) {
            $entry["args"] = $stdioArgs
        }
        $json["mcpServers"]["agent-bus"] = $entry
        $json | ConvertTo-Json -Depth 100 | Set-Content -Path $agPath -Encoding UTF8
        Write-Host "Updated Antigravity MCP config at $agPath"
    }
}

$validator = Join-Path $PSScriptRoot "validate-agent-client-configs.ps1"
if (Test-Path $validator) {
    & $validator -CodexConfigPath $CodexConfigPath -ExpectedServerUrl $ServerUrl -ExpectedRedisUrl $RedisUrl -ExpectedDatabaseUrl $DatabaseUrl
}
