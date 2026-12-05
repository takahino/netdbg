<#
.SYNOPSIS
  書式を揃える (D-110)。Rust は cargo fmt、PowerShell は BOM 付き UTF-8 と CRLF。

.DESCRIPTION
  引数なしは、リポジトリ全体を揃える。
  -Check は書き換えず、揃っていないファイルがあれば終了コード 1 で終わる (CI)。
  -Staged はコミット前のフック (.githooks/pre-commit) が使う。ステージしたファイルだけを揃えて、ステージし直す。
  ステージしていない変更もあるファイルは、書き換えると混ざるので揃えず、直し方を出して止める。
#>
param(
    [switch]$Check,
    [switch]$Staged
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
Set-Location $root
$utf8Bom = New-Object Text.UTF8Encoding $true

# PowerShell のファイルが BOM 付きで CRLF か。揃えた中身と、揃っていたかを返す。
function Get-PowerShellText([string]$Path) {
    $bytes = [IO.File]::ReadAllBytes($Path)
    $hasBom = $bytes.Length -ge 3 -and $bytes[0] -eq 0xEF -and $bytes[1] -eq 0xBB -and $bytes[2] -eq 0xBF
    $text = [Text.Encoding]::UTF8.GetString($bytes, $(if ($hasBom) { 3 } else { 0 }), $bytes.Length - $(if ($hasBom) { 3 } else { 0 }))
    $fixed = ($text -replace "`r?`n", "`r`n")
    if (-not $fixed.EndsWith("`r`n")) { $fixed += "`r`n" }
    return @{ Text = $fixed; Ok = $hasBom -and $fixed -eq $text }
}

function Invoke-Native([scriptblock]$Command) {
    $ErrorActionPreference = 'Continue'
    & $Command
    $code = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    return $code
}

$failed = $false
if ($Staged) {
    $files = @(git diff --cached --name-only --diff-filter=ACMR) | Where-Object { $_ }
    $unstaged = @(git diff --name-only) | Where-Object { $_ }
    $targets = @($files | Where-Object { $_ -match '\.(rs|ps1|psm1)$' -and (Test-Path $_) })
    $mixed = @($targets | Where-Object { $_ -in $unstaged })
    if ($mixed.Count -gt 0) {
        Write-Host "書式: ステージしていない変更もあるファイルは揃えられません。./tools/format.ps1 を実行してからステージし直してください:" -ForegroundColor Red
        $mixed | ForEach-Object { Write-Host "  $_" }
        exit 1
    }
    $rust = @($targets | Where-Object { $_ -match '\.rs$' })
    if ($rust.Count -gt 0) {
        # rustfmt は、渡したファイルから mod でたどれる子も揃える。子はすでに揃っているので、変わらない。
        if ((Invoke-Native { rustfmt --edition 2021 @rust }) -ne 0) { Write-Host '書式: rustfmt が失敗しました。' -ForegroundColor Red; exit 1 }
    }
    foreach ($file in $targets | Where-Object { $_ -match '\.(ps1|psm1)$' }) {
        $result = Get-PowerShellText $file
        if (-not $result.Ok) { [IO.File]::WriteAllText((Join-Path $root $file), $result.Text, $utf8Bom) }
    }
    if ($targets.Count -gt 0) { git add -- @targets }
    exit 0
}

# 全体。作業空間 (エンジンと tools/idlgen) と、別の作業空間の ui/。
foreach ($manifest in 'Cargo.toml', 'ui/Cargo.toml') {
    $arguments = @('fmt', '--all', '--manifest-path', $manifest)
    if ($Check) { $arguments += @('--', '--check') }
    if ((Invoke-Native { cargo @arguments }) -ne 0) { $failed = $true }
}
foreach ($file in git ls-files '*.ps1' '*.psm1') {
    $result = Get-PowerShellText $file
    if ($result.Ok) { continue }
    if ($Check) {
        Write-Host "書式: BOM 付き UTF-8 と CRLF ではありません: $file" -ForegroundColor Red
        $failed = $true
    } else {
        [IO.File]::WriteAllText((Join-Path $root $file), $result.Text, $utf8Bom)
    }
}
if ($failed) {
    if ($Check) { Write-Host '書式が揃っていません。./tools/format.ps1 で揃えてください。' -ForegroundColor Red }
    exit 1
}
