<#
.SYNOPSIS
Tests gateway/install.ps1 and the binaries as Windows services, on a machine where it may
register services: CI's windows-latest runner, as an administrator.

.DESCRIPTION
It packs the binaries of target/debug as a release would (the archives and SHA256SUMS), installs
them with -Service from that directory, and checks:

- the services' account, start type, command line and recovery, and that %ProgramData%\postgrejs
  is closed to other users;
- that each service starts, serves /healthz on its metrics port and writes its log;
- that `sc.exe control <name> paramchange` reloads the configuration;
- that a stop ends it cleanly, and a configuration with an error ends it with an error and a line
  in its log saying what was wrong;
- that installing again over a running service works and leaves it running;
- that an archive that does not match SHA256SUMS is refused.

Everything it registers is removed at the end.
#>
[CmdletBinding()]
param(
    [string] $Binaries = (Join-Path $PSScriptRoot 'target\debug')
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$Version = (Select-String -Path (Join-Path $PSScriptRoot 'Cargo.toml') -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
$Target = 'x86_64-pc-windows-msvc'
$DataDir = Join-Path $env:ProgramData 'postgrejs'
$LogDir = Join-Path $DataDir 'logs'
$Prefix = Join-Path $env:ProgramFiles 'postgrejs'
$Services = @('postgrejs-gateway', 'postgrejs-agent')
$Metrics = @{ 'postgrejs-gateway' = 'http://127.0.0.1:9090'; 'postgrejs-agent' = 'http://127.0.0.1:9091' }

function Assert-Condition([bool] $Condition, [string] $Message) {
    if (-not $Condition) { throw "FAILED: $Message" }
    Write-Output "ok: $Message"
}

function Wait-Until([scriptblock] $Condition, [string] $What, [int] $Seconds = 30) {
    $deadline = [DateTime]::UtcNow.AddSeconds($Seconds)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (& $Condition) { return }
        Start-Sleep -Milliseconds 250
    }
    throw "FAILED: $What within $Seconds seconds"
}

function Get-Health([string] $Url) {
    try {
        return (Invoke-WebRequest -Uri "$Url/healthz" -UseBasicParsing -TimeoutSec 2).StatusCode
    } catch {
        return 0
    }
}

function Get-Log([string] $Bin) {
    $path = Join-Path $LogDir "$Bin.log"
    if (-not (Test-Path -LiteralPath $path)) { return '' }
    # Shared for writing: the service has the file open.
    $stream = [IO.File]::Open($path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
    try {
        return (New-Object IO.StreamReader($stream)).ReadToEnd()
    } finally {
        $stream.Dispose()
    }
}

function Get-ServiceInfo([string] $Bin) {
    return Get-CimInstance Win32_Service -Filter "Name='$Bin'"
}

function Write-Config {
    $gateway = @"
version = 1

[listen]
address = "127.0.0.1:18080"

[[upstream]]
address = "127.0.0.1:1"

[log]
level = "info"

[metrics]
listen = "127.0.0.1:9090"
"@
    $agent = @"
version = 1
gateway = "ws://127.0.0.1:1"
key_file = '$DataDir\agent.key'

[backend]
address = "127.0.0.1:1"
databases = ["postgres"]
monitor_url = "postgres://monitor@127.0.0.1:1/postgres"

[metrics]
listen = "127.0.0.1:9091"
"@
    Set-Content -LiteralPath (Join-Path $DataDir 'gateway.toml') -Value $gateway -Encoding ascii
    Set-Content -LiteralPath (Join-Path $DataDir 'agent.toml') -Value $agent -Encoding ascii
    Set-Content -LiteralPath (Join-Path $DataDir 'agent.key') -Value 'pgak_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA' -Encoding ascii -NoNewline
}

function Clear-Installation {
    foreach ($bin in $Services) {
        if (Get-Service -Name $bin -ErrorAction SilentlyContinue) {
            Stop-Service -Name $bin -Force -ErrorAction SilentlyContinue
            & sc.exe delete $bin | Out-Null
        }
    }
    Remove-Item -LiteralPath $DataDir, $Prefix -Recurse -Force -ErrorAction SilentlyContinue
}

$dist = Join-Path ([IO.Path]::GetTempPath()) ("postgrejs-dist-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $dist | Out-Null
try {
    Clear-Installation

    # The release's own archive names and SHA256SUMS lines, as rust-binaries writes them.
    $sums = @()
    foreach ($bin in $Services) {
        $archive = "$bin-$Version-$Target.zip"
        Compress-Archive -LiteralPath (Join-Path $Binaries "$bin.exe") -DestinationPath (Join-Path $dist $archive)
        $hash = (Get-FileHash -LiteralPath (Join-Path $dist $archive) -Algorithm SHA256).Hash.ToLowerInvariant()
        $sums += "$hash  $archive"
    }
    Set-Content -LiteralPath (Join-Path $dist 'SHA256SUMS') -Value $sums -Encoding ascii

    & (Join-Path $PSScriptRoot 'install.ps1') -Version $Version -From $dist -Service
    Write-Config

    foreach ($bin in $Services) {
        $info = Get-ServiceInfo $bin
        Assert-Condition ($null -ne $info) "$bin is registered"
        Assert-Condition ($info.StartName -eq "NT SERVICE\$bin") "$bin runs as NT SERVICE\$bin, not $($info.StartName)"
        Assert-Condition ($info.StartMode -eq 'Auto' -and $info.DelayedAutoStart) "$bin starts automatically, delayed"
        Assert-Condition ($info.PathName -eq "`"$Prefix\$bin.exe`" --service --config `"$DataDir\$($bin -replace 'postgrejs-', '').toml`"") "$bin's command line is quoted: $($info.PathName)"
        $failure = (& sc.exe qfailure $bin) -join "`n"
        Assert-Condition ($failure -match 'RESTART -- Delay = 2000') "$bin restarts after a failure"
        $flag = (& sc.exe qfailureflag $bin) -join "`n"
        Assert-Condition ($flag -match 'FAILURE_ACTIONS_ON_NONCRASH_FAILURES\s*:\s*TRUE') "$bin restarts after it stops with an error"
    }
    $acl = (& icacls.exe $DataDir) -join "`n"
    Assert-Condition ($acl -notmatch 'BUILTIN\\Users' -and $acl -notmatch 'Authenticated Users' -and $acl -notmatch 'Everyone') "$DataDir is closed to other users: $acl"
    Assert-Condition ($acl -match 'NT SERVICE\\postgrejs-gateway') "$DataDir is readable by the gateway's account"

    foreach ($bin in $Services) {
        Start-Service -Name $bin
        Wait-Until { (Get-Health $Metrics[$bin]) -eq 200 } "$bin serving /healthz"
        Assert-Condition ((Get-Service -Name $bin).Status -eq 'Running') "$bin is running"
    }
    Wait-Until { (Get-Log 'postgrejs-gateway') -match 'listening on ws://127\.0\.0\.1:18080' } 'the gateway logging where it listens'
    Assert-Condition ((Get-Log 'postgrejs-agent') -match 'metrics on http://127\.0\.0\.1:9091') 'the agent logs where its metrics are'
    Assert-Condition ((Get-Log 'postgrejs-gateway') -match '(?m)^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z info +listening on') 'each line starts with the time and the level'

    foreach ($bin in $Services) {
        & sc.exe control $bin paramchange | Out-Null
        Wait-Until { (Get-Log $bin) -match 'reloaded the configuration' } "$bin reloading on paramchange"
    }

    # Over a running service: the binary is renamed aside, the service keeps running.
    & (Join-Path $PSScriptRoot 'install.ps1') -Version $Version -From $dist -Service
    Assert-Condition ((Get-Service -Name 'postgrejs-gateway').Status -eq 'Running') 'an install over a running service leaves it running'
    Assert-Condition (Test-Path -LiteralPath "$Prefix\postgrejs-gateway.exe.old") 'the running binary was moved aside'

    foreach ($bin in $Services) {
        Stop-Service -Name $bin
        $info = Get-ServiceInfo $bin
        Assert-Condition ($info.State -eq 'Stopped' -and $info.ExitCode -eq 0) "$bin stops cleanly (exit $($info.ExitCode))"
    }
    Assert-Condition ((Get-Log 'postgrejs-gateway') -match 'reload') 'the log survives the stop'

    # An error in the file: the service ends with service-specific error 1 and says why. Without
    # its recovery actions here, which would start it again while this looks.
    & sc.exe failure postgrejs-gateway reset= 0 actions= none/0 | Out-Null
    Add-Content -LiteralPath (Join-Path $DataDir 'gateway.toml') -Value "`n[sessions]`nidle = `"5d`"" -Encoding ascii
    Start-Service -Name 'postgrejs-gateway' -ErrorAction SilentlyContinue
    Wait-Until { (Get-ServiceInfo 'postgrejs-gateway').State -eq 'Stopped' } 'the gateway stopping on a bad configuration'
    $info = Get-ServiceInfo 'postgrejs-gateway'
    Assert-Condition ($info.ExitCode -eq 1066 -and $info.ServiceSpecificExitCode -eq 1) "a bad configuration ends with a service-specific error (exit $($info.ExitCode), $($info.ServiceSpecificExitCode))"
    Assert-Condition ((Get-Log 'postgrejs-gateway') -match 'sessions\.idle') 'the log says what was wrong'

    # A tampered archive is refused before anything is installed.
    $archive = Join-Path $dist "postgrejs-agent-$Version-$Target.zip"
    Add-Content -LiteralPath $archive -Value 'tampered' -Encoding ascii
    $refused = $false
    try {
        & (Join-Path $PSScriptRoot 'install.ps1') -Version $Version -From $dist -Binary agent
    } catch {
        $refused = $_.Exception.Message -match 'does not match SHA256SUMS'
    }
    Assert-Condition $refused 'an archive that does not match SHA256SUMS is refused'

    Write-Output 'install.ps1 and the services: all checks passed'
} finally {
    foreach ($bin in $Services) {
        $log = Get-Log $bin
        if ($log) { Write-Output "--- $bin.log`n$log" }
    }
    Clear-Installation
    Remove-Item -LiteralPath $dist -Recurse -Force -ErrorAction SilentlyContinue
}
