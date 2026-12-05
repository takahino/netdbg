<#
.SYNOPSIS
  一覧（pending-<グループ>.txt）のうち、足りないのが 1 つの書き方だけのメソッドを、元のソースで確かめる（D-105 の追記）。

.DESCRIPTION
  ILSpy（教師）は正しいとは限らない。足りない書き方が元のソースにも無ければ、教師の誤りとして allow.txt に
  「理由 source」で載せられる。この道具は、その候補を探す。
    - 元のソースは、corpus.ps1 が取った target\decompile-corpus\src\<グループ>\<リポジトリ> の .cs。
    - 型の名前（入れ子は最後の名前）の class / struct / record がある .cs から、同じ名前のメソッドの本体をすべて探す
      （同じ名前の多重定義は見分けないので、どれにもその書き方が無いときだけ候補にする）。
    - 書き方ごとの印: conditional は `?.` と `?[`、foreach は `foreach`、lambda は `=>` と `delegate`、switch は `switch`、
      using は `using (` と `using var x =`、lock は `lock`。印が文字列やコメントの中にあっても、あるとみなす（候補を減らす側に倒す）。
  メソッドの名前がコンストラクター（.ctor）やアクセサー（get_X）のものは、探さない。
  -Write を付けると、候補を allow.txt に足す（書き方の列はその書き方、理由は source）。

.EXAMPLE
  ./tests/decompile/allow-source.ps1 -Group famous -Kind conditional
  ./tests/decompile/allow-source.ps1 -Group famous -Kind conditional -Write
#>
param(
    [Parameter(Mandatory)] [ValidateSet('famous', 'old', 'middle', 'minor')] [string]$Group,
    [Parameter(Mandatory)] [ValidateSet('conditional', 'foreach', 'lambda', 'switch', 'using', 'lock')] [string]$Kind,
    [switch]$Write
)
$ErrorActionPreference = 'Stop'
$root = Split-Path (Split-Path $PSScriptRoot -Parent) -Parent
$utf8 = New-Object Text.UTF8Encoding $false
$marks = @{ conditional = '\?\.|\?\['; foreach = '\bforeach\b'; lambda = '=>|\bdelegate\b'; switch = '\bswitch\b'; using = '\busing\s*\(|\busing\s+(var|[A-Za-z_][\w<>,.\s]*?)\s+\w+\s*='; lock = '\block\s*\(' }

# メソッドの本体（宣言の名前の直後の `{` から、対になる `}` まで）。式の本体（`=> …;`）は、行の終わりの `;` まで。
function Get-Bodies([string]$Text, [string]$Name) {
    $bodies = @()
    foreach ($m in [regex]::Matches($Text, "\b$([regex]::Escape($Name))\s*(<[^>]*>)?\s*\(")) {
        # 宣言らしいか（前に型か修飾子がある。呼び出し `x.Name(` や `new Name(` は除く）。
        $before = $Text.Substring([Math]::Max(0, $m.Index - 80), [Math]::Min(80, $m.Index))
        if ($before -match '[.\w]\s*\.\s*$' -or $before -match '\bnew\s+$' -or $before -notmatch '[\w>\]?]\s+$') { continue }
        $depth = 0; $i = $m.Index + $m.Length - 1
        for (; $i -lt $Text.Length; $i++) { if ($Text[$i] -eq '(') { $depth++ } elseif ($Text[$i] -eq ')') { $depth--; if ($depth -eq 0) { break } } }
        $rest = $Text.Substring($i + 1)
        $head = [regex]::Match($rest, '^[^{;=]*')
        $at = $i + 1 + $head.Length
        if ($at -ge $Text.Length) { continue }
        if ($Text[$at] -eq ';') { continue }
        if ($Text[$at] -eq '=') {
            $end = $Text.IndexOf(';', $at)
            if ($end -gt 0) { $bodies += $Text.Substring($at, $end - $at) }
            continue
        }
        $depth = 0
        for ($j = $at; $j -lt $Text.Length; $j++) {
            if ($Text[$j] -eq '{') { $depth++ } elseif ($Text[$j] -eq '}') { $depth--; if ($depth -eq 0) { $bodies += $Text.Substring($at, $j - $at + 1); break } }
        }
    }
    return $bodies
}

$pending = Join-Path $root "tests\decompile\pending-$Group.txt"
$rows = [IO.File]::ReadAllLines($pending, $utf8) | Where-Object { $_ -and -not $_.StartsWith('#') } | ForEach-Object {
    $c = $_.Split("`t"); [pscustomobject]@{ Repo = $c[0]; Assembly = $c[1]; Type = $c[2]; Method = $c[3]; Params = $c[4]; Diff = $c[6] }
} | Where-Object { $_.Diff -eq "missing:$Kind" -and $_.Method -notmatch '^\.|^(get|set|add|remove)_' }
$allowPath = Join-Path $root 'tests\decompile\allow.txt'
$allowed = @{}
foreach ($line in [IO.File]::ReadAllLines($allowPath, $utf8)) { if ($line -and -not $line.StartsWith('#')) { $allowed[($line.Split("`t")[0..6] -join "`t")] = $true } }

$sources = @{}
$found = New-Object Collections.Generic.List[string]
$counts = @{ allow = 0; present = 0; missing = 0 }
foreach ($row in $rows) {
    $key = "$Group`t$($row.Repo)`t$($row.Assembly)`t$($row.Type)`t$($row.Method)`t$($row.Params)`t$Kind"
    if ($allowed.ContainsKey($key) -or $found.Contains($key)) { continue }
    $dir = Join-Path $root "target\decompile-corpus\src\$Group\$($row.Repo.Replace('/', '__'))"
    if (-not $sources.ContainsKey($dir)) {
        $sources[$dir] = @(Get-ChildItem -LiteralPath $dir -Recurse -Filter *.cs -ErrorAction SilentlyContinue | Where-Object { $_.FullName -notmatch '\\(obj|bin)\\' } | ForEach-Object { [pscustomobject]@{ Path = $_.FullName; Text = [IO.File]::ReadAllText($_.FullName) } })
    }
    $simple = ($row.Type.Split('.')[-1]) -replace '`\d+$', ''
    $method = $row.Method.Split('.')[-1]
    $bodies = @()
    foreach ($file in $sources[$dir] | Where-Object { $_.Text -match "\b(class|struct|record|interface)\s+$([regex]::Escape($simple))\b" }) {
        $bodies += Get-Bodies $file.Text $method
    }
    if ($bodies.Count -eq 0) { $counts.missing++; continue }
    if (@($bodies | Where-Object { $_ -match $marks[$Kind] }).Count -gt 0) { $counts.present++; continue }
    $counts.allow++
    $found.Add($key)
}
Write-Host "${Group} / ${Kind}: 候補 $($counts.allow)、元のソースにその書き方がある $($counts.present)、メソッドが見つからない $($counts.missing)"
$found | Select-Object -First 15 | ForEach-Object { Write-Host "  $($_.Replace("`t", ' '))" }
if ($Write -and $found.Count -gt 0) {
    $text = [IO.File]::ReadAllText($allowPath, $utf8).TrimEnd("`n") + "`n" + (($found | ForEach-Object { "$_`tsource" }) -join "`n") + "`n"
    [IO.File]::WriteAllText($allowPath, $text, $utf8)
    Write-Host "allow.txt に $($found.Count) 行を足した"
}
