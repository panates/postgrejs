<#
.SYNOPSIS
Installs postgrejs-gateway and postgrejs-agent on Windows from a gateway release of
panates/postgrejs, and with -Service registers them as Windows services.

.DESCRIPTION
Each archive is checked against the release's SHA256SUMS before anything is installed. The
binaries go to -Prefix, C:\Program Files\postgrejs by default. A binary that is running is renamed
aside rather than overwritten, so a running service keeps its old file until it restarts.

With -Service, as an administrator, it also:

- registers the services postgrejs-gateway and postgrejs-agent, each running as its own virtual
  account (NT SERVICE\<name>), started automatically after boot (delayed) and restarted 2 seconds
  after it fails;
- creates %ProgramData%\postgrejs for the configuration files, readable by those accounts,
  SYSTEM and the Administrators only, and %ProgramData%\postgrejs\logs, where each service writes
  its log.

The services are not started: write their configuration files first. Running the script again
installs another release over the first and keeps the services and their files.

The gateway is versioned apart from the npm packages: its releases are tagged gateway-v1.0.0 and
on, and only the gateway's carry binaries.

.PARAMETER Version
The gateway release to install, such as 1.0.0 (tagged gateway-v1.0.0). Default: the latest.

.PARAMETER Binary
gateway, agent or all. Default: all.

.PARAMETER Prefix
The directory the binaries are installed to. Default: C:\Program Files\postgrejs.

.PARAMETER Service
Registers the Windows services as well. Needs an administrator.

.PARAMETER From
A directory to take the archives and SHA256SUMS from instead of downloading them; the tests use it.

.EXAMPLE
& ([scriptblock]::Create((Invoke-RestMethod https://raw.githubusercontent.com/panates/postgrejs/main/gateway/install.ps1))) -Service
#>
[CmdletBinding()]
param(
    [string] $Version = '',
    [ValidateSet('gateway', 'agent', 'all')]
    [string] $Binary = 'all',
    [string] $Prefix = (Join-Path $env:ProgramFiles 'postgrejs'),
    [switch] $Service,
    [string] $From = ''
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$Repo = 'panates/postgrejs'
$Target = 'x86_64-pc-windows-msvc'
$DataDir = Join-Path $env:ProgramData 'postgrejs'
$LogDir = Join-Path $DataDir 'logs'

# Windows PowerShell 5.1 offers TLS 1.0 by default, which GitHub refuses.
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

function Test-Administrator {
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

# The version of the latest gateway release. /releases/latest is no help: it is the driver's
# release, which carries no binaries. So it asks the API for the newest releases and takes the
# first gateway-vX.Y.Z, newest first as the API lists them; a prerelease (gateway-v1.1.0-rc.1) is
# skipped. The API allows 60 unauthenticated requests an hour, one per install.
function Get-LatestVersion {
    $url = "https://api.github.com/repos/$Repo/releases?per_page=100"
    try {
        $releases = Invoke-RestMethod -Uri $url -UseBasicParsing -Headers @{ 'User-Agent' = 'postgrejs-install' }
    } catch {
        throw "cannot ask $url for the latest gateway release ($($_.Exception.Message)); pass -Version"
    }
    foreach ($release in $releases) {
        if ($release.tag_name -match '^gateway-v(\d+\.\d+\.\d+)$') {
            return $Matches[1]
        }
    }
    throw "$url lists no gateway release; pass -Version"
}

# Puts the release file $Name in $Work, from -From or the release.
function Get-ReleaseFile([string] $Name, [string] $Work, [string] $Tag) {
    $out = Join-Path $Work $Name
    if ($From) {
        $source = Join-Path $From $Name
        if (-not (Test-Path -LiteralPath $source)) { throw "$source does not exist" }
        Copy-Item -LiteralPath $source -Destination $out
    } else {
        $url = "https://github.com/$Repo/releases/download/$Tag/$Name"
        try {
            Invoke-WebRequest -Uri $url -OutFile $out -UseBasicParsing
        } catch {
            throw "cannot download $url ($($_.Exception.Message))"
        }
    }
    return $out
}

function Install-Binary([string] $Name, [string] $Work, [string] $Tag, [string] $Sums) {
    $bin = "postgrejs-$Name"
    $archive = "$bin-$script:Version-$Target.zip"
    $path = Get-ReleaseFile $archive $Work $Tag
    $expected = $null
    foreach ($line in Get-Content -LiteralPath $Sums) {
        $fields = $line -split '\s+', 2
        if ($fields.Count -eq 2 -and ($fields[1] -eq $archive -or $fields[1] -eq "*$archive")) {
            $expected = $fields[0].ToLowerInvariant()
        }
    }
    if (-not $expected) { throw "SHA256SUMS lists no $archive" }
    $actual = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) { throw "$archive does not match SHA256SUMS: refusing to install it" }

    $unpacked = Join-Path $Work $bin
    Expand-Archive -LiteralPath $path -DestinationPath $unpacked -Force
    New-Item -ItemType Directory -Force -Path $Prefix | Out-Null
    $exe = Join-Path $Prefix "$bin.exe"
    # Windows lets a running executable be renamed but not overwritten: the old one moves aside
    # and is deleted by the next install that finds it no longer running.
    $old = "$exe.old"
    if (Test-Path -LiteralPath $old) {
        Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue
    }
    if (Test-Path -LiteralPath $exe) {
        if (Test-Path -LiteralPath $old) {
            $old = "$exe.$([DateTime]::UtcNow.ToString('yyyyMMddHHmmss')).old"
        }
        Move-Item -LiteralPath $exe -Destination $old
    }
    Copy-Item -LiteralPath (Join-Path $unpacked "$bin.exe") -Destination $exe
    $installed = & $exe --version
    Write-Output "installed $exe ($installed)"
}

# Runs sc.exe, which reports a failure only in its output and exit code.
function Invoke-Sc {
    $output = & sc.exe @args 2>&1
    if ($LASTEXITCODE -ne 0) { throw "sc.exe $($args -join ' ') failed: $output" }
}

function Register-PostgrejsService([string] $Name) {
    $bin = "postgrejs-$Name"
    $exe = Join-Path $Prefix "$bin.exe"
    $config = Join-Path $DataDir "$Name.toml"
    # Quoted, or a path with a space in it, as under Program Files, could start another program.
    $command = "`"$exe`" --service --config `"$config`""
    $description = if ($Name -eq 'gateway') {
        'A WebSocket proxy that lets browsers reach PostgreSQL.'
    } else {
        'Dials postgrejs-gateway proxies and relays their logins to a PostgreSQL server.'
    }
    if (Get-Service -Name $bin -ErrorAction SilentlyContinue) {
        # Through CIM rather than sc.exe binPath=, whose quotes Windows PowerShell 5.1 would pass
        # on unescaped.
        $result = Get-CimInstance Win32_Service -Filter "Name='$bin'" |
            Invoke-CimMethod -MethodName Change -Arguments @{ PathName = $command }
        if ($result.ReturnValue -ne 0) { throw "cannot change the command of the service $bin (error $($result.ReturnValue))" }
        Write-Output "updated the service $bin"
    } else {
        New-Service -Name $bin -BinaryPathName $command -DisplayName $bin -Description $description -StartupType Automatic | Out-Null
        Write-Output "registered the service $bin"
    }
    # Its own virtual account rather than LocalSystem: the service SID it needs comes first.
    Invoke-Sc sidtype $bin unrestricted
    Invoke-Sc config $bin obj= "NT SERVICE\$bin" start= delayed-auto
    # Restarted after 2 seconds, as systemd's Restart=on-failure does; the failure flag makes a
    # service that stops itself with an error count as failed too, not only one that crashes.
    Invoke-Sc failure $bin reset= 86400 actions= restart/2000/restart/2000/restart/2000
    Invoke-Sc failureflag $bin 1
}

# %ProgramData% lets every user read what is in it, and the binaries do not check a file's
# permissions on Windows, so this directory's own list is what keeps a password in a configuration
# file private: SYSTEM and the Administrators (by SID, which every language of Windows shares)
# with full control, the services' accounts reading, and writing only in logs.
function Initialize-DataDirectory([string[]] $Services) {
    New-Item -ItemType Directory -Force -Path $LogDir | Out-Null
    $grants = @('*S-1-5-18:(OI)(CI)F', '*S-1-5-32-544:(OI)(CI)F')
    foreach ($bin in $Services) { $grants += "NT SERVICE\$($bin):(OI)(CI)RX" }
    $output = & icacls.exe $DataDir /inheritance:r /grant:r @grants 2>&1
    if ($LASTEXITCODE -ne 0) { throw "icacls $DataDir failed: $output" }
    $grants = @()
    foreach ($bin in $Services) { $grants += "NT SERVICE\$($bin):(OI)(CI)M" }
    $output = & icacls.exe $LogDir /grant:r @grants 2>&1
    if ($LASTEXITCODE -ne 0) { throw "icacls $LogDir failed: $output" }
    Write-Output "set up $DataDir, readable by the services' accounts and the administrators only"
}

# Absolute, as the services' command line must be: a relative -Prefix is taken from where the
# script was run.
$Prefix = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Prefix)
$names = if ($Binary -eq 'all') { @('gateway', 'agent') } else { @($Binary) }
# 1.0.0, v1.0.0 and gateway-v1.0.0 all name the same release.
$Version = $Version -replace '^gateway-', '' -replace '^v', ''
if ($Version -and $Version -notmatch '^\d+\.\d+\.\d+$') {
    throw "-Version takes a version such as 1.0.0, not $Version"
}
if (-not $Version -and $From) { throw '-From needs -Version, to name the archives' }
if ($Service -and -not (Test-Administrator)) { throw '-Service needs an administrator' }
# Windows on Arm runs them too, emulated.
if (-not [Environment]::Is64BitOperatingSystem) {
    throw 'the release has Windows binaries for x86_64 only; build one with cargo build --release in gateway/'
}

$work = Join-Path ([IO.Path]::GetTempPath()) ("postgrejs-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
try {
    if (-not $Version) { $Version = Get-LatestVersion }
    $tag = "gateway-v$Version"
    Write-Output "postgrejs gateway $Version for $Target"
    $sums = Get-ReleaseFile 'SHA256SUMS' $work $tag
    foreach ($name in $names) { Install-Binary $name $work $tag $sums }
    if ($Service) {
        foreach ($name in $names) { Register-PostgrejsService $name }
        Initialize-DataDirectory ($names | ForEach-Object { "postgrejs-$_" })
        Write-Output ''
        Write-Output "Next: write $DataDir\<gateway|agent>.toml, as described at"
        Write-Output "https://www.postgrejs.com/docs/guides/gateway/configuration, then"
        foreach ($name in $names) { Write-Output "  Start-Service postgrejs-$name" }
        Write-Output "Each service logs to $LogDir. A running service keeps the old binary until it restarts."
    }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
