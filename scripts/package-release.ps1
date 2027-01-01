param(
    [ValidateSet("x64", "arm64")][string]$Architecture = "x64",
    [ValidateSet("release")][string]$Configuration = "release",
    [string]$OutputDirectory = "dist",
    [string]$Dll,
    [string]$Logger,
    [string]$Tag
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$target = if ($Architecture -eq "x64") { "x86_64-pc-windows-msvc" } else { "aarch64-pc-windows-msvc" }
if (-not $Dll) { $Dll = Join-Path $root "target/$target/$Configuration/BLoader.dll" }
if (-not $Logger) { $Logger = Join-Path $root "tools/bloader_crash_logger/target/$target/$Configuration/BLoaderCrashLogger.exe" }
if (-not [IO.Path]::IsPathRooted($OutputDirectory)) { $OutputDirectory = Join-Path $root $OutputDirectory }
$arguments = @((Join-Path $PSScriptRoot "package-release.py"), "package",
    "--arch", $Architecture, "--dll", $Dll, "--logger", $Logger, "--output", $OutputDirectory)
if ($Tag) { $arguments += @("--tag", $Tag) }
python @arguments
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
