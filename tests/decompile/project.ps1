<#
.SYNOPSIS
  exe / dll を C# のプロジェクトに書き戻す（--decompile-project。D-112）と、そのままビルドでき、同じ出力になるかを確かめる。

.DESCRIPTION
  入力は、往復の試験（roundtrip.ps1）がビルドした見本（%TEMP%\netdbg-roundtrip\*\original-bin）と、画面の試験アプリ
  （target\apps\x86\Gui の SmokeGui.dll、Gui48 の SmokeGui48.exe。動かさず、ビルドだけを見る）。
  見本は、書き戻したプロジェクトを dotnet build し、もとと同じ出力になるかを比べる。IL の違うメソッドの数も出す
  （判定には使わない）。

.PARAMETER Exe
  使うエンジン（既定は dist\x86\netdbg.exe）。
#>
param([string]$Exe = '')
$ErrorActionPreference = 'Stop'
$root = Split-Path (Split-Path $PSScriptRoot -Parent) -Parent
if (-not $Exe) { $Exe = Join-Path $root 'dist\x86\netdbg.exe' }
$measure = Join-Path $root 'target\decompile-measure\decompile-measure.exe'
$work = Join-Path ([IO.Path]::GetTempPath()) 'netdbg-project'
$failures = 0

function Invoke-Quiet([scriptblock]$Command) {
    $ErrorActionPreference = 'Continue'
    $out = & $Command 2>&1 | ForEach-Object { "$_" }
    $code = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    return @{ Code = $code; Text = ($out -join "`n") }
}

$cases = @()
$roundtrip = Join-Path ([IO.Path]::GetTempPath()) 'netdbg-roundtrip'
foreach ($case in Get-ChildItem $roundtrip -Directory -ErrorAction SilentlyContinue | Where-Object { $_.Name -notlike 'Library-*' }) {
    $name = $case.Name.Split('-')[0]
    $file = @(Get-ChildItem (Join-Path $case.FullName 'original-bin') -File -ErrorAction SilentlyContinue | Where-Object { $_.Name -in "$name.exe", "$name.dll" } | Sort-Object Name)[0]
    $exeFile = Join-Path $case.FullName "original-bin\$name.exe"
    if ($file) { $cases += [pscustomobject]@{ Label = $case.Name; Assembly = $file.FullName; Run = $exeFile; Name = $name } }
}
foreach ($gui in 'Gui\SmokeGui.dll', 'Gui48\SmokeGui48.exe') {
    $path = Join-Path $root "target\apps\x86\$gui"
    if (Test-Path $path) { $cases += [pscustomobject]@{ Label = "gui-$(Split-Path $gui -Parent)"; Assembly = $path; Run = $null; Name = [IO.Path]::GetFileNameWithoutExtension($path) } }
}
if ($cases.Count -eq 0) { throw '入力が無い。先に roundtrip.ps1 と tests/apps/build.ps1 を回す。' }

foreach ($case in $cases) {
    $out = Join-Path $work $case.Label
    if (Test-Path $out) { Remove-Item -Recurse -Force $out }
    $written = Invoke-Quiet { & $Exe --decompile-project $case.Assembly $out }
    if ($written.Code -ne 0) { Write-Host "  FAIL  $($case.Label): 書き戻せない $($written.Text)" -ForegroundColor Red; $failures++; continue }
    $built = Invoke-Quiet { dotnet build $out -c Debug -o (Join-Path $out 'bin') -nologo -v q }
    if ($built.Code -ne 0) {
        Write-Host "  FAIL  $($case.Label): ビルドできない" -ForegroundColor Red
        [regex]::Matches($built.Text, '[^\s]+\(\d+,\d+\): error [^\r\n]*') | Select-Object -First 8 | ForEach-Object { Write-Host "          $($_.Value)" }
        $failures++
        continue
    }
    $report = (Get-Content (Join-Path $out 'decompile-report.txt') -Encoding UTF8) -join ' / '
    if (-not $case.Run) { Write-Host "  ok    $($case.Label): ビルドできる（$report）"; continue }
    $rebuilt = @(Get-ChildItem (Join-Path $out 'bin') -File | Where-Object { $_.Name -in "$($case.Name).exe" })[0]
    $expected = (Invoke-Quiet { & $case.Run }).Text
    $actual = if ($rebuilt) { (Invoke-Quiet { & $rebuilt.FullName }).Text } else { '(exe が無い)' }
    $il = '-'
    if (Test-Path $measure) {
        $rebuiltAssembly = Join-Path $out "bin\$([IO.Path]::GetFileName($case.Assembly))"
        if (Test-Path $rebuiltAssembly) { $il = @((Invoke-Quiet { & $measure --il-diff $case.Assembly $rebuiltAssembly }).Text -split "`n" | Where-Object { $_ -like 'DIFF *' }).Count }
    }
    if ($expected -eq $actual) {
        Write-Host "  ok    $($case.Label): ビルドでき、出力が同じ、IL の違うメソッド $il（$report）"
    } else {
        Write-Host "  FAIL  $($case.Label): 出力が違う`n          もと: $($expected -replace "`n", ' | ')`n          戻し: $($actual -replace "`n", ' | ')" -ForegroundColor Red
        $failures++
    }
}
Write-Host ''
Write-Host "$failures 件の失敗 (作業フォルダー: $work)"
if ($failures -gt 0) { exit 1 }
