#!/usr/bin/env pwsh
# Contract test for scripts/agent-bus-presence-hook.ps1 (the SessionStart hook that
# dtm-claude and dtm-codex settings call at ~/.local/bin) and for the bootstrap step
# that installs it.
#
# Why it exists: the hook lived only in ~/.local/bin on dtm-p1gen9, dtm-work and
# dtm-super-nuc (identical copies, sha256 a68696d5...) with no source repo, so every
# new host copied it by hand. Agent settings rely on two properties: it never writes
# hook stdout and always exits 0, and it announces presence under a per-host,
# per-session id so generic ids (claude, codex) cannot overwrite another session.
#
# Black-box cases run the real hook with pwsh against a fake agent-bus executable
# that logs its argv and answers `health` with a scripted ok value:
#   1. healthy bus: health, then presence with claude-<host>-s<sha12(session)>;
#   2. unhealthy bus: health only, no presence;
#   3. missing binary: no bus call at all;
#   4. an explicit, non-generic id is used verbatim (positive control for case 1's
#      derived id: the derivation really applies only to generic ids);
#   5. no session in the event: CLAUDE_SESSION_ID is used.
#   6. redirected home: preserve an unset AGENT_BUS_CONFIG so settings.rs can
#      prefer the sandbox. The healthy case checks an explicit synthetic path.
# Every case asserts exit 0 and empty stdout.
# Install cases load Install-AgentBusPresenceHook from scripts/bootstrap.ps1 (its
# top-level code is not run): installed, then unchanged, then updated after drift.
#
#   pwsh -NoLogo -NoProfile -File scripts/test-agent-bus-presence-hook.ps1
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$hook = Join-Path $PSScriptRoot 'agent-bus-presence-hook.ps1'
$pwshPath = (Get-Process -Id $PID).Path
function Assert-True([bool]$Condition, [string]$Message) { if (-not $Condition) { throw "FAIL: $Message" } }

$work = Join-Path ([IO.Path]::GetTempPath()) ('agent-bus-presence-hook-' + [guid]::NewGuid().ToString('N').Substring(0, 8))
New-Item -ItemType Directory -Path $work | Out-Null
$saved = @{}
foreach ($name in 'AGENT_BUS_BIN', 'AGENT_BUS_CONFIG', 'AGENT_BUS_AGENT_ID', 'AGENT_BUS_SESSION_ID', 'CLAUDE_SESSION_ID', 'CODEX_THREAD_ID', 'FAKE_BUS_LOG', 'FAKE_BUS_HEALTH', 'FAKE_EXPECTED_CONFIG') {
    $saved[$name] = [Environment]::GetEnvironmentVariable($name)
    [Environment]::SetEnvironmentVariable($name, $null)
}
try {
    # Fake agent-bus: appends its argv to FAKE_BUS_LOG; `health` prints {"ok":<FAKE_BUS_HEALTH>}.
    if ($IsWindows) {
        $fakeBus = Join-Path $work 'agent-bus.cmd'
        [IO.File]::WriteAllText($fakeBus, @'
@echo off
if not "%AGENT_BUS_CONFIG%"=="%FAKE_EXPECTED_CONFIG%" echo config-mismatch>>"%FAKE_BUS_LOG%"
echo %*>>"%FAKE_BUS_LOG%"
if "%1"=="health" echo {"ok":%FAKE_BUS_HEALTH%}
exit /b 0
'@)
    } else {
        $fakeBus = Join-Path $work 'agent-bus'
        [IO.File]::WriteAllText($fakeBus, (@'
#!/bin/sh
if [ "$AGENT_BUS_CONFIG" != "$FAKE_EXPECTED_CONFIG" ]; then echo config-mismatch >> "$FAKE_BUS_LOG"; fi
echo "$*" >> "$FAKE_BUS_LOG"
if [ "$1" = health ]; then echo "{\"ok\":$FAKE_BUS_HEALTH}"; fi
exit 0
'@).ReplaceLineEndings("`n"))
        & chmod +x $fakeBus
    }
    $config = Join-Path $work 'config.json'
    [IO.File]::WriteAllText($config, '{}')
    $hostId = [Environment]::MachineName.ToLowerInvariant() -replace '[^a-z0-9-]', '-'
    function Get-SessionHash([string]$Session) {
        [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes($Session))).Substring(0, 12).ToLowerInvariant()
    }

    function Invoke-Hook {
        param([string]$Name, [string]$Event, [string[]]$HookArgs, [hashtable]$Env)
        $log = Join-Path $work "$Name.log"
        $env:FAKE_BUS_LOG = $log
        $env:AGENT_BUS_CONFIG = $config
        $previous = @{}
        foreach ($key in $Env.Keys) {
            $previous[$key] = [Environment]::GetEnvironmentVariable($key)
            [Environment]::SetEnvironmentVariable($key, $Env[$key])
        }
        $env:FAKE_EXPECTED_CONFIG = $env:AGENT_BUS_CONFIG
        try {
            $stdout = @($Event | & $pwshPath -NoLogo -NoProfile -File $hook @HookArgs 2>$null)
            $code = $LASTEXITCODE
        } finally {
            foreach ($key in $Env.Keys) { [Environment]::SetEnvironmentVariable($key, $previous[$key]) }
        }
        Assert-True ($code -eq 0) "${Name}: hook exited $code"
        Assert-True ($stdout.Count -eq 0) "${Name}: hook wrote stdout: $($stdout -join ' ')"
        $calls = if (Test-Path -LiteralPath $log) { @(Get-Content -LiteralPath $log | ForEach-Object { $_.Trim() }) } else { @() }
        return $calls
    }

    # 1. Healthy bus, generic id, session from the event.
    $calls = @(Invoke-Hook 'healthy' '{"session_id":"sess-1"}' @('claude') @{ AGENT_BUS_BIN = $fakeBus; FAKE_BUS_HEALTH = 'true' })
    $expectedId = "claude-$hostId-s$(Get-SessionHash 'sess-1')"
    Assert-True ($calls.Count -eq 2) "healthy: expected 2 bus calls, got $($calls.Count): $($calls -join ' | ')"
    Assert-True ($calls[0] -eq 'health --encoding json') "healthy: first call was '$($calls[0])'"
    Assert-True ($calls[1] -eq "presence --agent $expectedId --session-id sess-1 --status online --capability mcp --ttl-seconds 300") "healthy: presence call was '$($calls[1])'"
    Write-Output '[ok] healthy bus: presence announced under a per-host, per-session id'

    # 2. Unhealthy bus: no presence.
    $calls = @(Invoke-Hook 'unhealthy' '{"session_id":"sess-2"}' @('claude') @{ AGENT_BUS_BIN = $fakeBus; FAKE_BUS_HEALTH = 'false' })
    Assert-True (($calls -join '|') -eq 'health --encoding json') "unhealthy: expected only the health call, got $($calls -join ' | ')"
    Write-Output '[ok] unhealthy bus: no presence call'

    # 3. Missing binary: no call, still exit 0 and silent.
    $calls = @(Invoke-Hook 'missing' '{"session_id":"sess-3"}' @('claude') @{ AGENT_BUS_BIN = (Join-Path $work 'absent-agent-bus'); FAKE_BUS_HEALTH = 'true' })
    Assert-True ($calls.Count -eq 0) "missing: expected no bus calls, got $($calls -join ' | ')"
    Write-Output '[ok] missing binary: silent exit 0'

    # 4. Explicit non-generic id from the environment is used verbatim.
    $calls = @(Invoke-Hook 'explicit' '{"session_id":"sess-4"}' @('claude') @{ AGENT_BUS_BIN = $fakeBus; FAKE_BUS_HEALTH = 'true'; AGENT_BUS_AGENT_ID = 'codex-lane-7' })
    Assert-True ($calls.Count -eq 2 -and $calls[1] -like 'presence --agent codex-lane-7 --session-id sess-4 *') "explicit: presence call was '$($calls -join ' | ')'"
    Write-Output '[ok] explicit id kept verbatim'

    # 5. No session in the event: CLAUDE_SESSION_ID.
    $calls = @(Invoke-Hook 'env-session' '{}' @('claude') @{ AGENT_BUS_BIN = $fakeBus; FAKE_BUS_HEALTH = 'true'; CLAUDE_SESSION_ID = 'env-sess' })
    Assert-True ($calls.Count -eq 2 -and $calls[1] -like "presence --agent claude-$hostId-s$(Get-SessionHash 'env-sess') --session-id env-sess *") "env-session: presence call was '$($calls -join ' | ')'"
    Write-Output '[ok] session id falls back to CLAUDE_SESSION_ID'

    # 6. The CLI resolves config precedence in crates/agent-bus-core/src/settings.rs.
    # A fake CLI detects overrides on either call without logging any config path.
    $calls = @(Invoke-Hook 'redirected' '{"session_id":"sess-6"}' @('codex') @{
        AGENT_BUS_BIN = $fakeBus; FAKE_BUS_HEALTH = 'true'; USERPROFILE = $work; AGENT_BUS_CONFIG = $null
    })
    Assert-True ($calls.Count -eq 2 -and $calls[0] -eq 'health --encoding json' -and
        $calls[1] -like 'presence --agent codex-* --session-id sess-6 *') "redirected: unexpected calls $($calls -join ' | ')"
    # A host with no registered config must also catch reintroducing a profile override.
    $hookAst = [scriptblock]::Create([IO.File]::ReadAllText($hook)).Ast
    $override = $hookAst.Find({
        param($n)
        $n -is [Management.Automation.Language.AssignmentStatementAst] -and
            $n.Left.Extent.Text -eq '$env:AGENT_BUS_CONFIG'
    }, $true)
    Assert-True ($null -eq $override) 'the hook must not assign AGENT_BUS_CONFIG'
    Write-Output '[ok] explicit and unset config selection stay with the CLI'

    # Install step from bootstrap.ps1.
    $tokens = $null; $errors = $null
    $ast = [Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot 'bootstrap.ps1'), [ref]$tokens, [ref]$errors)
    Assert-True ($errors.Count -eq 0) "bootstrap.ps1 has parse errors: $(if ($errors.Count) { $errors[0].Message })"
    $fn = $ast.Find({ param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq 'Install-AgentBusPresenceHook' }, $false)
    Assert-True ($null -ne $fn) 'bootstrap.ps1 defines no Install-AgentBusPresenceHook'
    # A helper left disconnected from bootstrap would still pass isolated install tests.
    $installCalls = $ast.FindAll({
        param($n)
        $n -is [Management.Automation.Language.CommandAst] -and
            $n.GetCommandName() -eq 'Install-AgentBusPresenceHook'
    }, $false)
    Assert-True ($installCalls.Count -eq 1) 'bootstrap must actually invoke the installer'
    . ([scriptblock]::Create($fn.Extent.Text))
    # Use a visible fixture directory on Unix so protected-file cleanup remains strict.
    $dest = Join-Path $work 'home/local/bin'
    $installed = Join-Path $dest 'agent-bus-presence-hook.ps1'
    Assert-True ((Install-AgentBusPresenceHook -Source $hook -DestinationDir $dest) -eq 'installed') 'first install must report installed'
    Assert-True ((Get-FileHash $installed).Hash -eq (Get-FileHash $hook).Hash) 'installed hook differs from the source'
    Assert-True ((Install-AgentBusPresenceHook -Source $hook -DestinationDir $dest) -eq 'unchanged') 'identical copy must report unchanged'
    [IO.File]::WriteAllText($installed, '# drifted')
    # Do not clobber a sibling owned by a concurrent install or recovery.
    [IO.File]::WriteAllText("$installed.new", '# unrelated')
    Assert-True ((Install-AgentBusPresenceHook -Source $hook -DestinationDir $dest) -eq 'updated') 'drifted copy must report updated'
    Assert-True ((Get-FileHash $installed).Hash -eq (Get-FileHash $hook).Hash) 'drifted copy was not restored'
    Assert-True ([IO.File]::ReadAllText("$installed.new") -eq '# unrelated') 'clobbered an existing sibling'
    Assert-True (@(Get-ChildItem -LiteralPath $dest -Force).Count -eq 2) 'staged temp file was left behind'
    Write-Output '[ok] bootstrap install: installed, unchanged, updated'
    Write-Output 'PASS: agent-bus presence hook contract'
}
finally {
    foreach ($name in $saved.Keys) { [Environment]::SetEnvironmentVariable($name, $saved[$name]) }
    $root = Get-Item -LiteralPath $work -Force
    $protected = [IO.FileAttributes]'ReparsePoint, Hidden, ReadOnly, System'
    if ($root.FullName -ne [IO.Path]::GetFullPath($work) -or ($root.Attributes -band $protected) -or
        (Get-ChildItem -LiteralPath $work -Recurse -Force | Where-Object { $_.Attributes -band $protected })) {
        throw "Preserved protected fixture path: $work"
    }
    Remove-Item -LiteralPath $work -Recurse
}
