#requires -Version 5.1
<#
.SYNOPSIS
    Fallback installer for Tide on Windows (no Inno Setup needed).

.DESCRIPTION
    Copies the Tide binaries into %LOCALAPPDATA%\Programs\Tide, adds that
    directory to the *user* PATH, registers an HKCU Run entry so the daemon
    starts at sign-in, and registers the com.tide.dm native-messaging host for
    Chrome/Chromium, Edge, Brave and Firefox.

    Everything is per-user: no elevation, nothing written outside HKCU and
    %LOCALAPPDATA%, no machine-wide changes.

.PARAMETER Bindir
    Directory containing tided.exe, tide.exe, tide-host.exe (and optionally
    tide-gui.exe). Defaults to ..\..\target\release relative to this script.

.PARAMETER ExtensionId
    Browser extension ID. Chrome/Edge/Brave use the 32-character ID from
    chrome://extensions; a value containing "@" is also used as the Firefox ID.

.PARAMETER FirefoxExtensionId
    Firefox add-on ID (browser_specific_settings.gecko.id of the installed
    add-on, usually something like tide@tide.dm). Only needed for Firefox.

.EXAMPLE
    .\install.ps1 -ExtensionId abcdefghijklmnopabcdefghijklmnop

.EXAMPLE
    .\install.ps1 -Uninstall

.EXAMPLE
    .\install.ps1 -Uninstall -Purge
#>
[CmdletBinding()]
param(
    [string] $Bindir = '',
    [string] $ExtensionId = '',
    [string] $FirefoxExtensionId = '',
    [switch] $NoAutostart,
    [switch] $NoPath,
    [switch] $NoShortcut,
    [switch] $Uninstall,
    [switch] $Purge
)

$ErrorActionPreference = 'Stop'

# Was -FirefoxExtensionId bound explicitly? Checked here because
# $PSBoundParameters inside a function only sees that function's parameters.
$FFExplicit = $PSBoundParameters.ContainsKey('FirefoxExtensionId')

$HostName    = 'com.tide.dm'
$AppName     = 'Tide'
$InstallDir  = Join-Path $env:LOCALAPPDATA 'Programs\Tide'
$DataDir     = Join-Path $env:LOCALAPPDATA 'Tide'
$ConfigDir   = Join-Path $env:APPDATA 'Tide'
$ManifestDir = Join-Path $DataDir 'native-messaging'
$RunKey      = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$EnvKey      = 'HKCU:\Environment'
$StartMenuDir = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'

# Registry key whose (Default) value points at the manifest, per browser.
$BrowserKeys = [ordered]@{
    'chrome'   = 'HKCU:\Software\Google\Chrome\NativeMessagingHosts\com.tide.dm'
    'chromium' = 'HKCU:\Software\Chromium\NativeMessagingHosts\com.tide.dm'
    'edge'     = 'HKCU:\Software\Microsoft\Edge\NativeMessagingHosts\com.tide.dm'
    'brave'    = 'HKCU:\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.tide.dm'
}

function Write-Step {
    param([string] $Message)
    Write-Host "  $Message"
}

function Write-Note {
    param([string] $Message)
    Write-Host "note: $Message" -ForegroundColor Yellow
}

function Stop-WithError {
    param([string] $Message)
    Write-Host "error: $Message" -ForegroundColor Red
    exit 1
}

# --- PATH helpers ---------------------------------------------------------

function Get-UserPath {
    $key = Get-Item -LiteralPath $EnvKey
    $value = $key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    if ($null -eq $value) { return '' }
    return [string] $value
}

function Set-UserPath {
    param([string] $Value)
    if (-not (Test-Path -LiteralPath $EnvKey)) {
        New-Item -Path $EnvKey -Force | Out-Null
    }
    Set-ItemProperty -LiteralPath $EnvKey -Name 'Path' -Value $Value -Type ExpandString
    Send-EnvironmentChanged
}

function Send-EnvironmentChanged {
    # Tell already-running Explorer/shells that the environment changed;
    # without this the new PATH only shows up after a sign-out.
    try {
        if (-not ('TideSetup.Win32' -as [type])) {
            $signature = @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Auto)]
public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, UIntPtr wParam,
    string lParam, uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);
'@
            Add-Type -MemberDefinition $signature -Name 'Win32' -Namespace 'TideSetup' | Out-Null
        }
        $result = [UIntPtr]::Zero
        [TideSetup.Win32]::SendMessageTimeout([IntPtr] 0xffff, 0x1A, [UIntPtr]::Zero,
            'Environment', 2, 5000, [ref] $result) | Out-Null
    } catch {
        # Cosmetic only; never fail the install over it.
    }
}

function Add-DirToUserPath {
    param([string] $Dir)
    $current = Get-UserPath
    $parts = @()
    if ($current -ne '') {
        $parts = $current -split ';' | Where-Object { $_ -ne '' }
    }
    foreach ($p in $parts) {
        if ($p.TrimEnd('\') -ieq $Dir.TrimEnd('\')) { return $false }
    }
    $new = (@($parts) + $Dir) -join ';'
    Set-UserPath -Value $new
    return $true
}

function Remove-DirFromUserPath {
    param([string] $Dir)
    $current = Get-UserPath
    if ($current -eq '') { return $false }
    $parts = $current -split ';' | Where-Object { $_ -ne '' }
    $kept = @()
    $removed = $false
    foreach ($p in $parts) {
        if ($p.TrimEnd('\') -ieq $Dir.TrimEnd('\')) {
            $removed = $true
        } else {
            $kept += $p
        }
    }
    if ($removed) {
        Set-UserPath -Value (($kept) -join ';')
    }
    return $removed
}

# --- shortcuts ------------------------------------------------------------

function New-StartMenuShortcut {
    $exe = Join-Path $InstallDir 'tide-gui.exe'
    if (-not (Test-Path -LiteralPath $exe)) { return }
    try {
        if (-not (Test-Path -LiteralPath $StartMenuDir)) {
            New-Item -ItemType Directory -Path $StartMenuDir -Force | Out-Null
        }
        $shell = New-Object -ComObject WScript.Shell
        $link = $shell.CreateShortcut((Join-Path $StartMenuDir "$AppName.lnk"))
        $link.TargetPath = $exe
        $link.WorkingDirectory = $InstallDir
        $link.Description = 'Tide download manager'
        $link.Save()
    } catch {
        Write-Note "could not create the Start Menu shortcut: $($_.Exception.Message)"
    }
}

function Remove-StartMenuShortcut {
    $link = Join-Path $StartMenuDir "$AppName.lnk"
    if (Test-Path -LiteralPath $link) {
        Remove-Item -LiteralPath $link -Force -ErrorAction SilentlyContinue
    }
}

# --- native messaging -----------------------------------------------------

function Write-Manifest {
    param(
        [string] $Path,
        [hashtable] $Data
    )
    $json = $Data | ConvertTo-Json -Depth 4
    $utf8 = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($Path, $json, $utf8)
    Write-Step "manifest $Path"
}

function Register-NativeHost {
    param(
        [string] $ChromeId,
        [string] $FirefoxId
    )

    $hostExe = Join-Path $InstallDir 'tide-host.exe'
    if (-not (Test-Path -LiteralPath $hostExe)) {
        Stop-WithError "tide-host.exe is missing from $InstallDir"
    }
    if (-not (Test-Path -LiteralPath $ManifestDir)) {
        New-Item -ItemType Directory -Path $ManifestDir -Force | Out-Null
    }

    if ($ChromeId -ne '') {
        if ($ChromeId -notmatch '^[a-p]{32}$' -and $ChromeId -notmatch '@') {
            Write-Note "'$ChromeId' does not look like a Chromium extension ID (32 chars a-p)"
        }
        $origin = "chrome-extension://$ChromeId/"
        $chromeManifest = Join-Path $ManifestDir "$HostName.json"
        Write-Manifest -Path $chromeManifest -Data @{
            name            = $HostName
            description     = 'Tide download manager native messaging host'
            path            = $hostExe
            type            = 'stdio'
            allowed_origins = @($origin)
        }
        foreach ($name in @('chrome', 'chromium', 'edge', 'brave')) {
            $key = $BrowserKeys[$name]
            if (-not (Test-Path -LiteralPath $key)) {
                New-Item -Path $key -Force | Out-Null
            }
            Set-ItemProperty -LiteralPath $key -Name '(Default)' -Value $chromeManifest
            Write-Step "registered $name -> $key"
        }
    } else {
        Write-Note 'no -ExtensionId given; Chrome/Edge/Brave were not wired up'
    }

    if ($FirefoxId -ne '') {
        $firefoxManifest = Join-Path $ManifestDir "$HostName.firefox.json"
        Write-Manifest -Path $firefoxManifest -Data @{
            name               = $HostName
            description        = 'Tide download manager native messaging host'
            path               = $hostExe
            type               = 'stdio'
            allowed_extensions = @($FirefoxId)
        }
        $ffKey = 'HKCU:\Software\Mozilla\NativeMessagingHosts\com.tide.dm'
        if (-not (Test-Path -LiteralPath $ffKey)) {
            New-Item -Path $ffKey -Force | Out-Null
        }
        Set-ItemProperty -LiteralPath $ffKey -Name '(Default)' -Value $firefoxManifest
        Write-Step "registered firefox -> $ffKey"
    }
}

function Unregister-NativeHost {
    foreach ($name in @('chrome', 'chromium', 'edge', 'brave')) {
        $key = $BrowserKeys[$name]
        if (Test-Path -LiteralPath $key) {
            Remove-Item -LiteralPath $key -Recurse -Force -ErrorAction SilentlyContinue
            Write-Step "removed $key"
        }
    }
    $ffKey = 'HKCU:\Software\Mozilla\NativeMessagingHosts\com.tide.dm'
    if (Test-Path -LiteralPath $ffKey) {
        Remove-Item -LiteralPath $ffKey -Recurse -Force -ErrorAction SilentlyContinue
        Write-Step "removed $ffKey"
    }
    if (Test-Path -LiteralPath $ManifestDir) {
        Remove-Item -LiteralPath $ManifestDir -Recurse -Force -ErrorAction SilentlyContinue
        Write-Step "removed $ManifestDir"
    }
}

# --- autostart ------------------------------------------------------------

function Set-Autostart {
    $daemon = Join-Path $InstallDir 'tided.exe'
    if (-not (Test-Path -LiteralPath $daemon)) {
        Stop-WithError "tided.exe is missing from $InstallDir"
    }
    if (-not (Test-Path -LiteralPath $RunKey)) {
        New-Item -Path $RunKey -Force | Out-Null
    }
    Set-ItemProperty -LiteralPath $RunKey -Name $AppName -Value ('"' + $daemon + '"')
    Write-Step "autostart HKCU Run\$AppName -> $daemon"
}

function Clear-Autostart {
    if (Test-Path -LiteralPath $RunKey) {
        $existing = Get-ItemProperty -LiteralPath $RunKey -Name $AppName -ErrorAction SilentlyContinue
        if ($null -ne $existing) {
            Remove-ItemProperty -LiteralPath $RunKey -Name $AppName -ErrorAction SilentlyContinue
            Write-Step "removed HKCU Run\$AppName"
        }
    }
}

# --- install / uninstall --------------------------------------------------

function Install-Tide {
    if ($Bindir -eq '') {
        $Bindir = Join-Path $PSScriptRoot '..\..\target\release'
    }
    if (-not (Test-Path -LiteralPath $Bindir)) {
        Stop-WithError "binary directory not found: $Bindir
Build first:  packaging\scripts\build-release.sh  (from the repo root), then
rerun with -Bindir <path\to\release>."
    }

    foreach ($exe in @('tided.exe', 'tide.exe', 'tide-host.exe')) {
        if (-not (Test-Path -LiteralPath (Join-Path $Bindir $exe))) {
            Stop-WithError "missing $exe in $Bindir"
        }
    }

    Write-Host "Installing $AppName into $InstallDir"
    if (-not (Test-Path -LiteralPath $InstallDir)) {
        New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    }

    foreach ($exe in @('tided.exe', 'tide.exe', 'tide-host.exe', 'tide-gui.exe')) {
        $src = Join-Path $Bindir $exe
        if (Test-Path -LiteralPath $src) {
            try {
                Copy-Item -LiteralPath $src -Destination (Join-Path $InstallDir $exe) -Force
                Write-Step "installed $exe"
            } catch {
                Write-Note "could not copy $exe (quit Tide first, then rerun): $($_.Exception.Message)"
            }
        } elseif ($exe -eq 'tide-gui.exe') {
            Write-Note 'tide-gui.exe not found; installing the CLI and daemon only'
        } else {
            Stop-WithError "missing $exe in $Bindir"
        }
    }

    if (-not $NoPath) {
        if (Add-DirToUserPath -Dir $InstallDir) {
            Write-Step "added $InstallDir to the user PATH (new shells only)"
        } else {
            Write-Step "$InstallDir is already on the user PATH"
        }
    }

    if (-not $NoAutostart) {
        Set-Autostart
    } else {
        Write-Step 'autostart skipped (-NoAutostart)'
    }

    if (-not $NoShortcut) {
        New-StartMenuShortcut
    }

    # -ExtensionId may be either a Chromium ID (32 chars, a-p) or a Firefox
    # add-on ID (contains "@"); -FirefoxExtensionId overrides the latter.
    $chromeId = ''
    $ffId = ''
    if ($ExtensionId -match '@') {
        $ffId = $ExtensionId
    } elseif ($ExtensionId -ne '') {
        $chromeId = $ExtensionId
    }
    if ($FFExplicit) {
        $ffId = $FirefoxExtensionId
    }

    if ($chromeId -ne '' -or $ffId -ne '') {
        Register-NativeHost -ChromeId $chromeId -FirefoxId $ffId
    } else {
        Write-Note 'no extension ID given; the browser extension was not wired up'
    }

    Write-Host ''
    Write-Host "Done. Installed into $InstallDir"
    Write-Host ''
    Write-Host 'Next steps:'
    Write-Host '  1. Open a new terminal (so PATH is refreshed) and run:  tide ping'
    Write-Host '  2. Start the daemon now without signing out:'
    Write-Host ("       Start-Process `"" + (Join-Path $InstallDir 'tided.exe') + "`"")
    Write-Host '  3. Wire the browser extension if you skipped it:'
    Write-Host '       .\install.ps1 -ExtensionId <id>  (or tide-host install --browser all --extension-id <id>)'
    Write-Host '  4. Download state lives in %LOCALAPPDATA%\Tide; settings in %APPDATA%\Tide.'
    Write-Host ''
    Write-Host 'Uninstall with: .\install.ps1 -Uninstall [-Purge]'
}

function Uninstall-Tide {
    Write-Host "Uninstalling $AppName from $InstallDir"

    foreach ($proc in @('tide-gui', 'tide', 'tided')) {
        $running = Get-Process -Name $proc -ErrorAction SilentlyContinue
        if ($null -ne $running) {
            Write-Step "stopping $proc"
            $running | Stop-Process -Force -ErrorAction SilentlyContinue
        }
    }

    Clear-Autostart
    Unregister-NativeHost

    if (-not $NoPath) {
        if (Remove-DirFromUserPath -Dir $InstallDir) {
            Write-Step "removed $InstallDir from the user PATH"
        }
    }

    Remove-StartMenuShortcut

    if (Test-Path -LiteralPath $InstallDir) {
        # Guard: only ever delete the directory we install into.
        $expected = Join-Path $env:LOCALAPPDATA 'Programs\Tide'
        if ($InstallDir -ieq $expected) {
            Remove-Item -LiteralPath $InstallDir -Recurse -Force
            Write-Step "removed $InstallDir"
        } else {
            Write-Note "refusing to remove unexpected path $InstallDir"
        }
    }

    if ($Purge) {
        foreach ($dir in @($DataDir, $ConfigDir)) {
            if (Test-Path -LiteralPath $dir) {
                Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction SilentlyContinue
                Write-Step "removed $dir"
            }
        }
    } else {
        Write-Host ''
        Write-Host "Kept user data in $DataDir and $ConfigDir (use -Purge to remove it)."
        Write-Host 'Downloaded files were never touched.'
    }

    Write-Host ''
    Write-Host 'Done. Downloaded files were never touched.'
}

if ($Uninstall) {
    Uninstall-Tide
} else {
    Install-Tide
}
