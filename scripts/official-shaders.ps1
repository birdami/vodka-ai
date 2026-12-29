<#
.SYNOPSIS
Fills target\shader-replace with the files of the last official release in this history.
.DESCRIPTION
Another DXC version compiles other bytes, and build-release.ps1 refuses them. After an update
of the sources that touches an include under shaders\, the build would compile every program
again. This script takes the files of the release instead. The build then compiles only the
programs edited since, with the DXC that made their pinned files. The script downloads that one
and names it in DXC, for this process and for the later steps of a GitHub job.
.EXAMPLE
powershell -ExecutionPolicy Bypass -Command ".\scripts\official-shaders.ps1; .\scripts\build-release.ps1 -SkipInstaller"
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$target = Join-Path $repo 'target'
$out = Join-Path $target 'shader-replace'
$temp = Join-Path $target 'official-shaders'
$hub = 'https://git.gtahub.st/ClemEsBot1/vodka-continued'
$dxcVersion = '1.9.2602.17'
$dxcSha256 = '95703ca504f1c42b8fc3f0d1c4a7fed56bae16299cf253d432bc90c24a86ae9a'
Add-Type -AssemblyName System.IO.Compression.FileSystem

function Get-Download([string]$Url, [string]$Name) {
    $path = Join-Path $temp $Name
    curl.exe -fsSL --retry 5 -o $path $Url
    if ($LASTEXITCODE) { throw "Could not download $Url" }
    $path
}

# A copy of the project has no releases, so its tags come from GTA Hub.
git -C $repo fetch --no-tags $hub '+refs/tags/vodka-continued-*:refs/tags/vodka-continued-*'
if ($LASTEXITCODE) { throw 'Could not get the release tags from GTA Hub' }
$tag = git -C $repo describe --tags --abbrev=0 --match 'vodka-continued-*'
if ($LASTEXITCODE -or -not $tag) { throw 'No official release in this history' }
$edited = @(git -C $repo diff --name-only --no-renames $tag HEAD -- shaders)
if ($LASTEXITCODE) { throw "Could not compare shaders/ with $tag" }
$others = @($edited -notmatch '^shaders/replace/[0-9a-f]{16}\.\w+\.hlsl$')
if ($others) { throw "Not only single programs changed in shaders/ since ${tag}: $($others -join ', '). Build this release by hand." }

if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Recurse -Force }
New-Item -ItemType Directory -Path $temp | Out-Null
try {
    Write-Host "Taking the shader files of $tag"
    $zip = Get-Download "$hub/releases/download/$tag/vodka-continued-win64.zip" 'release.zip'
    $sums = Get-Download "$hub/releases/download/$tag/SHA256SUMS.txt" 'SHA256SUMS.txt'
    $hash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
    if (-not (Select-String -Quiet -SimpleMatch $hash -LiteralPath $sums)) { throw "Wrong checksum of the $tag package" }
    $unpacked = Join-Path $temp 'release'
    [IO.Compression.ZipFile]::ExtractToDirectory($zip, $unpacked)
    $from = Get-ChildItem -LiteralPath $unpacked -Recurse -Directory -Filter shader-replace | Select-Object -First 1
    if (-not $from) { throw "The $tag package has no shader files" }

    if ($edited) {
        # Kept for the next builds. The empty file says that it was unpacked to the end.
        $dxc = Join-Path $target "dxc-$dxcVersion"
        $whole = Join-Path $dxc 'unpacked'
        if (-not (Test-Path -LiteralPath $whole)) {
            Write-Host "Getting DXC $dxcVersion"
            $package = Get-Download "https://api.nuget.org/v3-flatcontainer/microsoft.direct3d.dxc/$dxcVersion/microsoft.direct3d.dxc.$dxcVersion.nupkg" 'dxc.nupkg'
            if ((Get-FileHash -LiteralPath $package -Algorithm SHA256).Hash -ne $dxcSha256) { throw 'Wrong checksum of DXC' }
            if (Test-Path -LiteralPath $dxc) { Remove-Item -LiteralPath $dxc -Recurse -Force }
            [IO.Compression.ZipFile]::ExtractToDirectory($package, $dxc)
            New-Item -ItemType File -Path $whole | Out-Null
        }
        $env:DXC = Join-Path $dxc 'build\native\bin\x64\dxc.exe'
        if ($env:GITHUB_ENV) { "DXC=$env:DXC" | Out-File -LiteralPath $env:GITHUB_ENV -Encoding utf8 -Append }
    }

    # Everything is here and checked, so the old files can go.
    if (Test-Path -LiteralPath $out) { Remove-Item -LiteralPath $out -Recurse -Force }
    Copy-Item -LiteralPath $from.FullName -Destination $out -Recurse
    # The build compiles a file again when its source or any include is newer.
    Get-ChildItem -LiteralPath $out -Recurse -File | ForEach-Object { $_.LastWriteTime = Get-Date }
    foreach ($file in $edited) {
        Get-ChildItem -LiteralPath $out -Recurse -File -Filter "$([IO.Path]::GetFileNameWithoutExtension($file)).dxil" | Remove-Item
    }
    Write-Host "$(@(Get-ChildItem -LiteralPath $out -Recurse -File).Count) shader files are ready, $(@($edited).Count) edited since $tag and left to the build"
} finally {
    Remove-Item -LiteralPath $temp -Recurse -Force -ErrorAction SilentlyContinue
}
