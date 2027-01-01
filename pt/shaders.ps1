# Compiles the path tracing's shaders, several at a time, into target\pt-shaders: for VODKA_PT_DEV and for pt\check.py.
# The program has its own from the build (crates/larp-gpu/build/shaders.rs); VODKA_PT_BIG=1 there is -Big here.
#   -Only paths,look   only those.   -Big   more than 2.1 million pixels per frame (DLAA at 1440p, DLSS Quality at 4K).
#   -Notes   writes the vehicles and panes that rays met in the log (slower).
param([string]$Dxc='',[switch]$Big,[switch]$Notes,[string[]]$Only=@(),[int]$Threads=8)
$ErrorActionPreference='Stop'
$full="$(Split-Path $PSScriptRoot)\crates\larp-gpu\src\full_pt"
$out="$(Split-Path $PSScriptRoot)\target\pt-shaders"; New-Item -ItemType Directory -Force $out | Out-Null
if(!$Dxc){$Dxc=Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\dxc.exe" -ErrorAction SilentlyContinue | Sort-Object FullName | Select-Object -Last 1 -ExpandProperty FullName}
if(!$Dxc){throw 'dxc.exe was not found: install the Windows SDK, or give its path with -Dxc.'}
$jobs=Get-Content "$full\passes.txt" | Where-Object {$_ -and !$_.StartsWith('#')} | ForEach-Object {,($_ -split ' ')}
$Only=@($Only | ForEach-Object {$_ -split ','} | Where-Object {$_})
if($Only.Count){$jobs=@($jobs | Where-Object {$Only -contains $_[2]})}
$logs=Join-Path ([IO.Path]::GetTempPath()) "pt-shaders-$PID"; New-Item -ItemType Directory -Force $logs | Out-Null
$run=@(); $bad=0
function Close-Job($r){
  $r.p.WaitForExit()
  if($r.p.ExitCode){$script:bad++; Write-Output "FAILED $($r.n)"; Get-Content "$logs\$($r.n).txt" | Select-String 'error' -Context 0,3 | Select-Object -First 4 | Out-String | Write-Output}
}
foreach($j in $jobs){
  while(@($run | Where-Object {!$_.p.HasExited}).Count -ge $Threads){Start-Sleep -Milliseconds 40}
  $o=@($j | Select-Object -Skip 3); if($Big){$o+='-DBIG'}; if($Notes){$o+='-DNOTES'}
  $a="-T cs_6_6 -E $($j[1]) -O3 -Ges -WX -HV 2021 $($o -join ' ') -Fo `"$out\$($j[2]).dxil`" `"$full\$($j[0]).hlsl`""
  $p=Start-Process $Dxc $a -NoNewWindow -PassThru -RedirectStandardError "$logs\$($j[2]).txt" -RedirectStandardOutput "$logs\$($j[2]).out"
  $null=$p.Handle # without it the exit code is lost
  $run+=@{p=$p;n=$j[2]}
}
foreach($r in $run){Close-Job $r; if($bad -ge 2){break}}
Remove-Item -Recurse -Force $logs
Write-Output "$($jobs.Count-$bad) shaders out of $($jobs.Count)"
exit $bad
