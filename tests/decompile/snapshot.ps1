<#
.SYNOPSIS
  逆コンパイルの出力（ソースと、合成した PDB に入る系列点とローカル変数の名前）を取っておき、あとで同じかを比べる。

.DESCRIPTION
  出力を変えないリファクタリングの確かめに使う。入力は次のアセンブリ。
    - 往復の試験（roundtrip.ps1）がビルドした見本（%TEMP%\netdbg-roundtrip\*\original-bin）
    - NuGet のキャッシュの Newtonsoft.Json 13.0.3（netstandard2.0）
    - コーパス（corpus.ps1）がビルドしたアセンブリ（target\decompile-corpus\built.tsv）
  -Compare を付けると、取った出力を -Out の出力と比べ、違ったアセンブリを出して終了コード 1 で終わる。

.EXAMPLE
  ./tests/decompile/snapshot.ps1 -Out target/refactor-baseline
  ./tests/decompile/snapshot.ps1 -Out target/refactor-after -Compare target/refactor-baseline
#>
param(
    [Parameter(Mandatory)] [string]$Out,
    [string]$Compare = '',
    [string]$Exe = ''
)
$ErrorActionPreference = 'Stop'
$root = Split-Path (Split-Path $PSScriptRoot -Parent) -Parent
if (-not $Exe) { $Exe = Join-Path $root 'dist\x86\netdbg.exe' }
if (-not [IO.Path]::IsPathRooted($Out)) { $Out = Join-Path $root $Out }
if ($Compare -and -not [IO.Path]::IsPathRooted($Compare)) { $Compare = Join-Path $root $Compare }

# 入力の一覧。名前はフォルダーの名前になるので、入力ごとに重ならないようにする。
$inputs = [ordered]@{}
$roundtrip = Join-Path ([IO.Path]::GetTempPath()) 'netdbg-roundtrip'
if (Test-Path $roundtrip) {
    foreach ($case in Get-ChildItem $roundtrip -Directory) {
        $bin = Join-Path $case.FullName 'original-bin'
        $name = $case.Name.Split('-')[0]
        $file = @(Get-ChildItem $bin -File -ErrorAction SilentlyContinue | Where-Object { $_.Name -in "$name.dll", "$name.exe" } | Sort-Object Name)[0]
        if ($file) { $inputs["sample-$($case.Name)"] = $file.FullName }
    }
}
$newtonsoft = Join-Path $env:USERPROFILE '.nuget\packages\newtonsoft.json\13.0.3\lib\netstandard2.0\Newtonsoft.Json.dll'
if (Test-Path $newtonsoft) { $inputs['nuget-Newtonsoft.Json'] = $newtonsoft }
$built = Join-Path $root 'target\decompile-corpus\built.tsv'
if (Test-Path $built) {
    $index = 0
    foreach ($row in Import-Csv $built -Delimiter "`t") {
        $index++
        if (Test-Path $row.path) { $inputs["corpus-$index-$($row.assembly)"] = $row.path }
    }
}
if ($inputs.Count -eq 0) { throw '入力のアセンブリが 1 つも無い。先に roundtrip.ps1 か corpus.ps1 を回す。' }

# Remove-Item は 260 文字を超えるパスを消せない。
if (Test-Path $Out) { [IO.Directory]::Delete("\\?\$([IO.Path]::GetFullPath($Out))", $true) }
New-Item -ItemType Directory -Force $Out | Out-Null
$env:NETDBG_DECOMPILE_MAP = '1'
$failed = 0
$started = Get-Date
foreach ($key in $inputs.Keys) {
    $folder = Join-Path $Out $key
    $ErrorActionPreference = 'Continue'
    $summary = & $Exe --decompile $inputs[$key] $folder 2>&1 | Out-String
    $ErrorActionPreference = 'Stop'
    # 逆コンパイルできなかった入力も、その知らせを出力として残す（前後で同じかを比べるため）。
    if ($LASTEXITCODE -ne 0) {
        New-Item -ItemType Directory -Force $folder | Out-Null
        [IO.File]::WriteAllText((Join-Path $folder 'failed.txt'), $summary)
        $failed++
    }
}
Remove-Item Env:NETDBG_DECOMPILE_MAP
Write-Host "$($inputs.Count) 個のアセンブリ（逆コンパイルできなかったもの $failed）、$([int]((Get-Date) - $started).TotalSeconds) 秒: $Out"

if (-not $Compare) { exit 0 }

# 比べる。ファイルの一覧と中身（ハッシュ）が同じか。
function Get-Digest([string]$Folder) {
    $map = @{}
    if (-not (Test-Path $Folder)) { return $map }
    # 生成されたソースのファイル名は長く、260 文字を超える。Get-FileHash は読めないので、\\?\ を付けて読む。
    $sha = [Security.Cryptography.SHA256]::Create()
    foreach ($file in Get-ChildItem $Folder -File -Recurse) {
        $bytes = [IO.File]::ReadAllBytes("\\?\$($file.FullName)")
        $map[$file.FullName.Substring($Folder.Length)] = [BitConverter]::ToString($sha.ComputeHash($bytes))
    }
    return $map
}
$different = 0
$keys = @((Get-ChildItem $Out -Directory).Name) + @((Get-ChildItem $Compare -Directory).Name) | Sort-Object -Unique
foreach ($key in $keys) {
    $after = Get-Digest (Join-Path $Out $key)
    $before = Get-Digest (Join-Path $Compare $key)
    $files = @($after.Keys) + @($before.Keys) | Sort-Object -Unique
    $changed = @($files | Where-Object { $after[$_] -ne $before[$_] })
    if ($changed.Count -gt 0) {
        $different++
        Write-Host "  違う  $key ($($changed.Count) ファイル。最初は $($changed[0]))" -ForegroundColor Red
    }
}
Write-Host "$($keys.Count) 個のうち、違うもの $different"
if ($different -gt 0) { exit 1 }
