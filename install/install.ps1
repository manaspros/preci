# preci installer for Windows (PowerShell 5.1 and later).
#
#   irm https://github.com/manaspros/preci/releases/latest/download/install.ps1 | iex
#
# Environment:
#   PRECI_VERSION         install this version instead of the latest
#   PRECI_DOWNLOAD_BASE   URL of the directory holding the archives and .sha256 files
#   PRECI_INSTALL_DIR     where preci.exe goes (default: %LOCALAPPDATA%\Programs\preci\bin)
#   PRECI_NO_MODIFY_PATH  set to 1 to leave your user Path alone
#   PRECI_PATH_REGISTRY_KEY  HKCU key holding Path (default: Environment; used by tests)

# Everything runs in a child scope so `irm | iex` leaves your session's settings alone.
& {
$Repo = 'manaspros/preci'
$DefaultVersion = ''

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$version = if ($env:PRECI_VERSION) { $env:PRECI_VERSION } else { $DefaultVersion }
$version = $version -replace '^v', ''
$release = "https://github.com/$Repo/releases/latest/download"
if ($version) { $release = "https://github.com/$Repo/releases/download/v$version" }
$base = if ($env:PRECI_DOWNLOAD_BASE) { $env:PRECI_DOWNLOAD_BASE.TrimEnd('/') } else { $release }
$retry = "irm $release/install.ps1 | iex"
$next = $retry
$tmp = $null
$staged = $null

# Fail '<what happened and why>' '<next command>'
function Fail([string]$message, [string]$command) {
    Set-Variable -Name next -Value $command -Scope 1
    throw $message
}

try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    # The registry holds the real processor even inside an emulated shell.
    $machine = [Microsoft.Win32.Registry]::GetValue('HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Control\Session Manager\Environment', 'PROCESSOR_ARCHITECTURE', $env:PROCESSOR_ARCHITECTURE)
    $arch = switch ($machine) { 'AMD64' { 'x86_64' } 'ARM64' { 'aarch64' } default { $null } }
    if (-not $arch) { Fail "there is no preci build for the $machine processor. Nothing was changed." "cargo install --git https://github.com/$Repo preci-cli" }
    $archive = "preci-$arch-pc-windows-msvc.zip"

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ('preci-' + [Guid]::NewGuid().ToString('N'))
    [void][IO.Directory]::CreateDirectory($tmp)
    $zip = Join-Path $tmp $archive

    Write-Host "Downloading $base/$archive"
    try { Invoke-WebRequest -UseBasicParsing -Uri "$base/$archive" -OutFile $zip }
    catch { Fail "could not download $base/$archive ($($_.Exception.Message)). Nothing was changed." $retry }
    try { Invoke-WebRequest -UseBasicParsing -Uri "$base/$archive.sha256" -OutFile "$zip.sha256" }
    catch { Fail "could not download the checksum file $base/$archive.sha256, so the archive cannot be verified. Nothing was changed." $retry }

    $expected = (([IO.File]::ReadAllText("$zip.sha256")).Trim() -split '\s+')[0].ToLowerInvariant()
    if ($expected -notmatch '^[0-9a-f]{64}$') { Fail "the checksum file $base/$archive.sha256 holds no SHA-256 checksum. Nothing was changed." $retry }
    $sha = [Security.Cryptography.SHA256]::Create()
    $stream = [IO.File]::OpenRead($zip)
    try { $actual = [BitConverter]::ToString($sha.ComputeHash($stream)).Replace('-', '').ToLowerInvariant() }
    finally { $stream.Dispose(); $sha.Dispose() }
    if ($actual -ne $expected) { Fail "checksum mismatch for $archive (expected $expected, got $actual). The download is damaged or has been altered. Nothing was changed." $retry }

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $unpacked = Join-Path $tmp 'unpacked'
    [IO.Compression.ZipFile]::ExtractToDirectory($zip, $unpacked)
    $new = Join-Path $unpacked 'preci.exe'
    & $new --version | Out-Null
    if ($LASTEXITCODE -ne 0) { Fail 'the downloaded preci does not run on this machine. Nothing was changed.' "cargo install --git https://github.com/$Repo preci-cli" }

    $dir = if ($env:PRECI_INSTALL_DIR) { $env:PRECI_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\preci\bin' }
    $dir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($dir).TrimEnd('\')
    [void][IO.Directory]::CreateDirectory($dir)
    $dest = Join-Path $dir 'preci.exe'
    $staged = "$dest.new"
    $old = "$dest.old"
    # Copies set aside by earlier upgrades go once nothing is running them.
    foreach ($stale in [IO.Directory]::GetFiles($dir, 'preci.exe*.old')) {
        try { [IO.File]::Delete($stale) } catch { }
    }
    [IO.File]::Copy($new, $staged, $true)
    # A running preci.exe cannot be overwritten, but it can be renamed.
    if ([IO.File]::Exists($dest)) {
        # Still there means a preci from before the last upgrade is running.
        if ([IO.File]::Exists($old)) { $old = "$dest.$([Guid]::NewGuid().ToString('N')).old" }
        [IO.File]::Move($dest, $old)
    }
    try { [IO.File]::Move($staged, $dest) }
    catch {
        if ([IO.File]::Exists($old)) { [IO.File]::Move($old, $dest) }
        throw
    }
    $staged = $null
    try { [IO.File]::Delete($old) } catch { Write-Host "The previous version is still running; delete $old later." }

    Write-Host ''
    Write-Host "Installed $dest"
    $undo = "Remove-Item '$($dest.Replace("'", "''"))'"

    if ($env:PRECI_NO_MODIFY_PATH -eq '1') {
        Write-Host "Path was left alone. Add $dir to it to run preci by name."
    }
    else {
        $keyName = if ($env:PRECI_PATH_REGISTRY_KEY) { $env:PRECI_PATH_REGISTRY_KEY } else { 'Environment' }
        $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($keyName)
        try {
            # Read unexpanded and keep the value's type, so %VARIABLES% in Path survive.
            $current = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $kind = if ($key.GetValueNames() -contains 'Path') { $key.GetValueKind('Path') } else { [Microsoft.Win32.RegistryValueKind]::ExpandString }
            $entries = @($current -split ';' | Where-Object { $_ })
            $present = @($entries | Where-Object { [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') -eq $dir })
            if ($present.Count) {
                Write-Host "$dir is already on your user Path. It was not changed."
            }
            else {
                $key.SetValue('Path', ((@($dir) + $entries) -join ';'), $kind)
                # Setting any user variable tells running programs that the environment changed.
                if ($keyName -eq 'Environment') { [Environment]::SetEnvironmentVariable('PRECI_PATH_CHANGED', $null, 'User') }
                Write-Host "Added $dir to your user Path (HKCU\$keyName). Open a new terminal to pick it up."
            }
        }
        finally { $key.Close() }
        if (($env:Path -split ';') -notcontains $dir) { $env:Path = "$dir;$env:Path" }
        $undo += ", then remove $dir from your user Path (run: rundll32 sysdm.cpl,EditEnvironmentVariables)"
    }
    Write-Host "To undo: $undo"
    Write-Host ''
    Write-Host (& $dest --version)
}
catch {
    Write-Host "preci install: $($_.Exception.Message)"
    Write-Host "Next: $next"
    $global:LASTEXITCODE = 1
    # `exit` under `irm | iex` would close your terminal, so only a script file exits.
    if ($PSCommandPath) { exit 1 }
    # A Dockerfile or CI step runs this as a command, and must not carry on. A
    # window that stays open afterwards is left alone.
    $switches = @([Environment]::GetCommandLineArgs() | Select-Object -Skip 1)
    $command = $switches -match '^[-/](c(o(m(m(a(n(d)?)?)?)?)?)?|e|ec|en[a-z]*|f(i(l(e)?)?)?|noni[a-z]*)$'
    if ($command -and -not ($switches -match '^[-/]noe[a-z]*$')) { $Host.SetShouldExit(1) }
}
finally {
    if ($staged -and [IO.File]::Exists($staged)) { [IO.File]::Delete($staged) }
    if ($tmp -and [IO.Directory]::Exists($tmp)) { try { [IO.Directory]::Delete($tmp, $true) } catch { } }
}
}
