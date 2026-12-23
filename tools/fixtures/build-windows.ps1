param(
    [string]$OutputDirectory,
    [string]$VCTools,
    [string]$SdkVersion,
    [switch]$SkipRar
)

$ErrorActionPreference = 'Stop'
$workspaceParent = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))
if (-not $OutputDirectory) {
    $OutputDirectory = Join-Path $workspaceParent ('work/wdeck-fixtures/' + (Get-Date -Format 'yyyyMMdd-HHmmss-fff'))
}
$OutputDirectory = [System.IO.Path]::GetFullPath($OutputDirectory)
if (Test-Path -LiteralPath $OutputDirectory) {
    throw 'Choose a new output directory for the synthetic fixtures.'
}
$programFilesX86 = [System.Environment]::GetEnvironmentVariable('ProgramFiles(x86)')
$programFiles64 = [System.Environment]::GetEnvironmentVariable('ProgramFiles')
if (-not $VCTools) {
    $vswhere = Join-Path $programFilesX86 'Microsoft Visual Studio/Installer/vswhere.exe'
    $installation = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (-not $installation) { throw 'MSVC x86/x64 build tools are required.' }
    $toolsetRoot = Join-Path $installation 'VC/Tools/MSVC'
    $toolset = Get-ChildItem -Directory -LiteralPath $toolsetRoot | Sort-Object { [version]$_.Name } | Select-Object -Last 1
    if (-not $toolset) { throw 'MSVC toolset was not found.' }
    $VCTools = $toolset.FullName
}
$sdk = Join-Path $programFilesX86 'Windows Kits/10'
if (-not $SdkVersion) {
    $sdkHeader = Get-ChildItem -Directory -LiteralPath (Join-Path $sdk 'Include') |
        Where-Object { $_.Name -match '^10\.\d+\.\d+\.\d+$' } |
        Sort-Object { [version]$_.Name } | Select-Object -Last 1
    if (-not $sdkHeader) { throw 'Windows SDK headers are required.' }
    $SdkVersion = $sdkHeader.Name
}
$sdkInclude = Join-Path $sdk ('Include/' + $SdkVersion)
$sdkLib = Join-Path $sdk ('Lib/' + $SdkVersion)
$source = Join-Path $PSScriptRoot 'windows.c'
$generator = Join-Path $PSScriptRoot 'windows_assets.py'
New-Item -ItemType Directory -Path $OutputDirectory | Out-Null
$layoutText = & python -B $generator generate $OutputDirectory
if ($LASTEXITCODE) { throw 'Synthetic media generation failed.' }
$layout = $layoutText | ConvertFrom-Json
$oldInclude = [System.Environment]::GetEnvironmentVariable('INCLUDE')
$oldLib = [System.Environment]::GetEnvironmentVariable('LIB')
try {
    $env:INCLUDE = @((Join-Path $VCTools 'include'), (Join-Path $sdkInclude 'um'),
                     (Join-Path $sdkInclude 'shared'), (Join-Path $sdkInclude 'ucrt')) -join ';'
    $resource = Join-Path $OutputDirectory 'fixture.res'
    $resourceCompiler = Join-Path $sdk ('bin/' + $SdkVersion + '/x64/rc.exe')
    & $resourceCompiler /nologo /i $OutputDirectory /fo $resource (Join-Path $PSScriptRoot 'windows.rc')
    if ($LASTEXITCODE) { throw 'Synthetic resources could not be compiled.' }
    foreach ($arch in @('x86', 'x64')) {
        $env:LIB = @((Join-Path $VCTools ('lib/' + $arch)),
                     (Join-Path $sdkLib ('um/' + $arch)), (Join-Path $sdkLib ('ucrt/' + $arch))) -join ';'
        $cl = Join-Path $VCTools ('bin/Hostx64/' + $arch + '/cl.exe')
        $game = Join-Path $OutputDirectory $layout.$arch
        $exe = Join-Path $game ('wdeck-fixture-' + $arch + '.exe')
        $object = Join-Path $OutputDirectory ('fixture-' + $arch + '.obj')
        & $cl /nologo /utf-8 /W4 /O2 /MT "/Fe$exe" "/Fo$object" $source $resource /link /subsystem:windows user32.lib gdi32.lib d3d11.lib winmm.lib vfw32.lib ole32.lib
        if ($LASTEXITCODE) { throw "MSVC compilation failed for $arch." }
    }
}
finally {
    [System.Environment]::SetEnvironmentVariable('INCLUDE', $oldInclude)
    [System.Environment]::SetEnvironmentVariable('LIB', $oldLib)
}
if (-not $SkipRar) {
    $rar = Join-Path $programFiles64 'WinRAR/Rar.exe'
    if (-not (Test-Path -LiteralPath $rar)) { throw 'Install WinRAR or build with -SkipRar.' }
    New-Item -ItemType Directory -Path (Join-Path $OutputDirectory 'archives') | Out-Null
    Push-Location -LiteralPath $OutputDirectory
    try {
        # This is a deliberately public, synthetic password.
        & $rar a -cfg- -idq -ma5 -m0 -v512k -rv1 -hpsynthetic-wdeck-fixture 'archives/wdeck-synthetic.rar' 'games'
        if ($LASTEXITCODE) { throw 'Encrypted fixture creation failed.' }
        & $rar t -cfg- -idq -psynthetic-wdeck-fixture 'archives/wdeck-synthetic.part1.rar'
        if ($LASTEXITCODE) { throw 'Encrypted fixture verification failed.' }
    }
    finally {
        Pop-Location
    }
}
& python -B $generator verify $OutputDirectory
if ($LASTEXITCODE) { throw 'PE or fixture verification failed.' }
Write-Output $OutputDirectory
