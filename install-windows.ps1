<#
.SYNOPSIS
Build and install Adapack for the current Windows user.
.EXAMPLE
.\install-windows.ps1
.EXAMPLE
.\install-windows.ps1 -Prefix C:\Tools\Adapack
#>
[CmdletBinding()]
param(
    [string]$Prefix,
    [switch]$NoPath,
    [switch]$Help
)

$ErrorActionPreference = 'Stop'

if ($Help) {
    Write-Output @'
Usage: .\install-windows.ps1 [-Prefix DIR] [-NoPath] [-Help]

Build and install Adapack to DIR\bin.
The default prefix is %LOCALAPPDATA%\Adapack.
The installer adds the bin directory to the user PATH and this process's PATH.
-NoPath  Leave PATH unchanged.
'@
    return
}

if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
    throw 'This installer is intended for Windows.'
}

if (-not $Prefix) {
    if (-not $env:LOCALAPPDATA) { throw 'LOCALAPPDATA is not set. Specify -Prefix.' }
    $Prefix = Join-Path $env:LOCALAPPDATA 'Adapack'
}
$Prefix = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Prefix)
if ($Prefix.Contains(';')) { throw 'The install prefix cannot contain a semicolon.' }
$binDir = Join-Path $Prefix 'bin'
$projectDir = $PSScriptRoot

function Get-NormalizedPathEntry([string]$Entry) {
    $entryValue = [Environment]::ExpandEnvironmentVariables($Entry.Trim().Trim('"'))
    try {
        return [IO.Path]::GetFullPath($entryValue).TrimEnd('\', '/')
    } catch {
        return $entryValue.TrimEnd('\', '/')
    }
}

function Test-PathContainsDirectory([string]$PathValue, [string]$Directory) {
    $normalizedDirectory = Get-NormalizedPathEntry $Directory
    foreach ($entry in ($PathValue -split ';')) {
        if ($entry.Trim() -and [string]::Equals(
            (Get-NormalizedPathEntry $entry), $normalizedDirectory,
            [StringComparison]::OrdinalIgnoreCase
        )) { return $true }
    }
    return $false
}

function Send-EnvironmentChangeNotification {
    try {
        if (-not ('Adapack.EnvironmentNotification' -as [type])) {
            Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
namespace Adapack {
    public static class EnvironmentNotification {
        [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        public static extern IntPtr SendMessageTimeout(
            IntPtr window, uint message, UIntPtr wParam, string lParam,
            uint flags, uint timeout, out UIntPtr result);
    }
}
'@
        }
        $result = [UIntPtr]::Zero
        [void][Adapack.EnvironmentNotification]::SendMessageTimeout(
            [IntPtr]0xffff, 0x001a, [UIntPtr]::Zero, 'Environment', 2, 1000, [ref]$result
        )
    } catch {
        Write-Warning 'Could not notify other applications of the PATH change. Sign out and back in if needed.'
    }
}

foreach ($tool in @('rustc', 'cargo')) {
    if (-not (Get-Command $tool -CommandType Application -ErrorAction SilentlyContinue)) {
        throw "$tool is required. Install Rust from https://rust-lang.org/install."
    }
}
$rustcPath = (Get-Command rustc -CommandType Application | Select-Object -First 1).Source
$cargoPath = (Get-Command cargo -CommandType Application | Select-Object -First 1).Source
$rustVersion = & $rustcPath --version
if ($LASTEXITCODE -ne 0 -or $rustVersion -notmatch '^rustc (\d+\.\d+\.\d+)') {
    throw 'Could not determine the Rust version.'
}
if ([version]$Matches[1] -lt [version]'1.85.0') {
    throw "Rust 1.85 or newer is required. Found $rustVersion."
}

Write-Output 'Building Adapack...'
$oldCargoHome = $env:CARGO_HOME
try {
    if (-not $env:CARGO_HOME) { $env:CARGO_HOME = Join-Path $projectDir '.cargo-home' }
    & $cargoPath build --manifest-path (Join-Path $projectDir 'Cargo.toml') `
        --target-dir (Join-Path $projectDir 'target') --release --locked --bin adapack
    if ($LASTEXITCODE -ne 0) {
        throw 'Cargo build failed. Check the output and ensure Visual Studio C++ Build Tools and the Windows SDK are installed.'
    }
} finally {
    $env:CARGO_HOME = $oldCargoHome
}

$binary = Join-Path $projectDir 'target\release\adapack.exe'
if (-not (Test-Path -LiteralPath $binary -PathType Leaf)) {
    throw 'Release executable not found. Check Cargo target configuration.'
}
[IO.Directory]::CreateDirectory($binDir) | Out-Null
$installedBinary = Join-Path $binDir 'adapack.exe'
Copy-Item -LiteralPath $binary -Destination $installedBinary -Force
& $installedBinary --help | Out-Null
if ($LASTEXITCODE -ne 0) { throw 'Installed Adapack failed its verification.' }
Write-Output "Installed $installedBinary"

if (-not $NoPath) {
    # Preserve unexpanded references such as %USERPROFILE% in the registry.
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
    try {
        $userPath = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        if (-not (Test-PathContainsDirectory $userPath $binDir)) {
            $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
            if ($key.GetValueNames() -contains 'Path') {
                $kind = $key.GetValueKind('Path')
                if ($kind -ne [Microsoft.Win32.RegistryValueKind]::String -and
                    $kind -ne [Microsoft.Win32.RegistryValueKind]::ExpandString) {
                    throw 'The user PATH has an unexpected registry type. Add the directory manually.'
                }
            }
            $newPath = $binDir
            if ($userPath) { $newPath = "$binDir;$userPath" }
            $key.SetValue('Path', $newPath, $kind)
            Send-EnvironmentChangeNotification
            Write-Output 'Added the install directory to the user PATH.'
        } else {
            Write-Output 'The install directory is already in the user PATH.'
        }
    } finally {
        $key.Dispose()
    }
    if (-not (Test-PathContainsDirectory $env:Path $binDir)) {
        $env:Path = "$binDir;$env:Path"
    }
}

Write-Output 'Installation verified. Run adapack --help to get started.'
