<#
.SYNOPSIS
    逆コンパイルの速さを、netdbg と ILSpy 8.2 で測る。
.DESCRIPTION
    同じアセンブリを、捨てる 1 回のあと 9 回、毎回新しいプロセスで戻す。
    netdbg は --decompile の「逆コンパイル N ms」（読んだあと、書く前）と、プロセスの壁時計。
    ILSpy は DecompileWholeModuleAsString の時間と、プロセスの壁時計。
    続けて、ILSpy を 1 プロセスの中でウォームアップのあと 9 回回し、JIT で短くなる分を分ける。
#>
param(
    [string]$Assembly = (Join-Path $env:USERPROFILE '.nuget\packages\newtonsoft.json\13.0.3\lib\netstandard2.0\Newtonsoft.Json.dll'),
    [string]$Engine = (Join-Path (Split-Path -Parent (Split-Path -Parent $PSScriptRoot)) 'dist\x64\netdbg.exe'),
    [int]$Runs = 9,
    [string]$Out = (Join-Path (Split-Path -Parent (Split-Path -Parent $PSScriptRoot)) 'target\bench\decompile.json')
)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$work = Join-Path $env:TEMP 'bench\decompile'
$dll = Join-Path $work 'Newtonsoft.Json.dll'
$ilspy = Join-Path $work 'ilspy\decompile-bench.exe'
New-Item -ItemType Directory -Force $work, (Split-Path $Out) | Out-Null
Copy-Item $Assembly $dll -Force
if (-not (Test-Path $ilspy)) {
    & dotnet build (Join-Path $root 'tools\decompile-bench') -c Release -o (Join-Path $work 'ilspy') -nologo -v q
    if ($LASTEXITCODE -ne 0) { throw "decompile-bench のビルドに失敗しました ($LASTEXITCODE)" }
}

function Median([double[]]$values) {
    $sorted = @($values | Sort-Object)
    return [math]::Round($sorted[[math]::Floor($sorted.Count / 2)], 1)
}

function Summarize($rows, [string]$name) {
    $nums = @($rows | ForEach-Object { [double]$_.$name })
    return [ordered]@{
        median = (Median $nums)
        min = [math]::Round(($nums | Measure-Object -Minimum).Minimum, 1)
        max = [math]::Round(($nums | Measure-Object -Maximum).Maximum, 1)
        samples = @($nums | ForEach-Object { [math]::Round($_, 1) })
    }
}

function Invoke-Timed([string]$file, [string[]]$arguments) {
    $output = Join-Path $work 'stdout.txt'
    $errorFile = Join-Path $work 'stderr.txt'
    Remove-Item $output, $errorFile -ErrorAction SilentlyContinue
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $process = Start-Process -FilePath $file -ArgumentList $arguments -Wait -PassThru -NoNewWindow -RedirectStandardOutput $output -RedirectStandardError $errorFile
    $watch.Stop()
    return [pscustomobject]@{
        Exit = $process.ExitCode
        Wall = $watch.Elapsed.TotalMilliseconds
        Out = (Get-Content $output -Raw -Encoding UTF8)
        Err = (Get-Content $errorFile -Raw -Encoding UTF8)
    }
}

# ディスクに載せる。数えない。
$warmDir = Join-Path $work 'warmup'
if (Test-Path $warmDir) { Remove-Item $warmDir -Recurse -Force }
New-Item -ItemType Directory -Force $warmDir | Out-Null
Invoke-Timed $Engine @('--decompile', $dll, $warmDir) | Out-Null
Invoke-Timed $ilspy @($dll, 'once') | Out-Null

$netdbg = @()
for ($i = 1; $i -le $Runs; $i++) {
    $dir = Join-Path $work "netdbg-$i"
    if (Test-Path $dir) { Remove-Item $dir -Recurse -Force }
    New-Item -ItemType Directory -Force $dir | Out-Null
    $run = Invoke-Timed $Engine @('--decompile', $dll, $dir)
    if ($run.Exit -ne 0) { throw "netdbg $($run.Err)" }
    if ($run.Out -notmatch '(\d+)\D+(\d+)\D+(\d+)\D+([0-9.]+)\s*ms') { throw "要約を読めません: $($run.Out)" }
    $bytes = (Get-ChildItem $dir -Recurse -File | Measure-Object Length -Sum).Sum
    $netdbg += [pscustomobject]@{
        files = [int]$Matches[1]; methods = [int]$Matches[2]; points = [int]$Matches[3]
        compute = [double]$Matches[4]; wall = $run.Wall; bytes = [int64]$bytes
    }
    Write-Host ("netdbg {0}/{1} compute {2} wall {3:N0}" -f $i, $Runs, $Matches[4], $run.Wall)
}

$ilspyFresh = @()
for ($i = 1; $i -le $Runs; $i++) {
    $run = Invoke-Timed $ilspy @($dll, 'once')
    if ($run.Exit -ne 0) { throw "ilspy $($run.Err)" }
    if ($run.Out -notmatch 'compute ([0-9.]+) load ([0-9.]+) chars (\d+)') { throw "ILSpy の出力を読めません: $($run.Out)" }
    $ilspyFresh += [pscustomobject]@{ compute = [double]$Matches[1]; load = [double]$Matches[2]; chars = [int]$Matches[3]; wall = $run.Wall }
    Write-Host ("ilspy {0}/{1} compute {2} wall {3:N0}" -f $i, $Runs, $Matches[1], $run.Wall)
}

$warm = Invoke-Timed $ilspy @($dll, 'warm', "$Runs")
if ($warm.Exit -ne 0) { throw "ilspy warm $($warm.Err)" }
$warmRuns = @()
foreach ($line in ($warm.Out -split '\r?\n')) {
    if ($line -match '^run \d+ compute ([0-9.]+) load ([0-9.]+) chars (\d+)') {
        $warmRuns += [pscustomobject]@{ compute = [double]$Matches[1]; load = [double]$Matches[2]; chars = [int]$Matches[3] }
    }
}

$result = [ordered]@{
    date = (Get-Date).ToString('o')
    runs = $Runs
    assembly = $dll
    assemblyBytes = (Get-Item $dll).Length
    engine = $Engine
    note = 'Fresh process each run, after one discarded warmup. compute is decompile only. wall includes process start, read, and (netdbg) writing the files. ILSpy warm is one process after one warmup.'
    netdbg = [ordered]@{
        compute = (Summarize $netdbg 'compute')
        wall = (Summarize $netdbg 'wall')
        files = $netdbg[0].files
        methods = $netdbg[0].methods
        points = $netdbg[0].points
        bytes = $netdbg[0].bytes
    }
    ilspyFresh = [ordered]@{
        compute = (Summarize $ilspyFresh 'compute')
        load = (Summarize $ilspyFresh 'load')
        wall = (Summarize $ilspyFresh 'wall')
        chars = $ilspyFresh[0].chars
    }
    ilspyWarm = [ordered]@{
        compute = (Summarize $warmRuns 'compute')
        load = (Summarize $warmRuns 'load')
        chars = $warmRuns[0].chars
    }
}
$json = $result | ConvertTo-Json -Depth 6
[IO.File]::WriteAllText($Out, $json, (New-Object Text.UTF8Encoding $false))
Write-Host "wrote $Out"
$ratio = [math]::Round($result.netdbg.compute.median / $result.ilspyFresh.compute.median, 2)
Write-Host ("compute median netdbg {0} ilspy {1} ratio {2}" -f $result.netdbg.compute.median, $result.ilspyFresh.compute.median, $ratio)
