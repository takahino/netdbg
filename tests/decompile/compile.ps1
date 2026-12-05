<#
.SYNOPSIS
    コーパスのアセンブリを C# のプロジェクトに書き戻してビルドし、ビルドのエラーと IL の一致を数える（D-124）。
.DESCRIPTION
    tests/decompile/corpus.ps1 がビルドしたアセンブリ（target/decompile-corpus/built.tsv）を、エンジンの --decompile-project で
    プロジェクトに書き戻し、元と同じ参照と言語の版で Debug でビルドし直す。
    - 参照: 元のプロジェクトに MSBuild で聞く（FindReferenceAssembliesForReferences の ReferencePathWithRefAssemblies。元の
      csc が見た参照そのもの）。書き戻しの参照と暗黙のフレームワークの参照は使わない。
    - 言語の版、checked の既定、unsafe も元のプロジェクトから。解析器とソース生成器は止める（生成したコードは、戻した C# に
      もう入っている）。
    - ビルドのエラーを一覧 tests/decompile/compile-<グループ>.txt と比べる。アセンブリごとに段（プロジェクト → 構文 →
      宣言 → 本体 → ビルドできた）を持つ。前の段のエラーがあると、C# のコンパイラは後の段のエラーを出さないので、段が
      進んだアセンブリの新しいエラーは「隠れていたもの」として落とさない。段が戻るか、同じ段で一覧に無いエラーが出たら落とす。
    - 元のプロジェクトの NoWarn も写す。同じリポジトリに同じ名前のアセンブリが複数あれば、一覧の鍵に出力のフォルダーを足す。
    - ビルドできたら、元と作り直しの IL をメソッドごとに比べ（tools/decompile-measure --il-diff）、同じだった数を出す
      （数だけ。落とさない。違えば調べる列）。
    結果は target/decompile-corpus/compile/ に書く（コミットしない）。
.PARAMETER Exe
    使うエンジン。既定は、release をビルドした target\i686-pc-windows-msvc\release\netdbg.exe。
.PARAMETER Group
    このグループだけ（famous / old / middle / minor）。
.PARAMETER Only
    アセンブリの名前（ファイル名。ワイルドカード可）で絞る。試すとき用。
.PARAMETER Reuse
    ビルドし直さず、前回の全体の結果（target/decompile-corpus/compile/ の compile.tsv と errors.tsv）を使う。-UpdatePending で
    一覧を書き直すときに、同じ版でもう一度ビルドしないため。前回が全体の実行でなければ断る。
.PARAMETER UpdatePending
    一覧を今回の結果で書き直す。-Group や -Only とは一緒に使えない（一部の実行から一覧を作らない）。
#>
[CmdletBinding()]
param(
    [string]$Exe = '',
    [string]$Group = '',
    [string]$Only = '',
    [switch]$Reuse,
    [switch]$UpdatePending
)
if ($UpdatePending -and ($Group -or $Only)) { throw '-UpdatePending は -Group / -Only と一緒に使えません（一部の実行から一覧を作らない）。' }

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$utf8 = New-Object System.Text.UTF8Encoding $false
if (-not $Exe) { $Exe = Join-Path $root 'target\i686-pc-windows-msvc\release\netdbg.exe' }
if (-not (Test-Path $Exe)) { throw "エンジンがありません: $Exe（先に cargo build --release）" }
$corpus = Join-Path $root 'target\decompile-corpus'
$builtTsv = Join-Path $corpus 'built.tsv'
if (-not (Test-Path $builtTsv)) { throw "built.tsv がありません: $builtTsv（先に tests/decompile/corpus.ps1）" }
# 一部の実行（-Group / -Only）は別の場所に書く。全体の結果と作業フォルダーを上書きすると、-Reuse が壊れる。
$partial = [bool]($Group -or $Only)
if ($partial -and $Reuse) { throw '-Reuse は全体の結果だけに使えます（-Group / -Only と一緒に使えない）。' }
$work = Join-Path $corpus $(if ($partial) { 'compile-partial' } else { 'compile' })
$shortWork = Join-Path $root 'target\dcc'
New-Item -ItemType Directory -Force -Path $work, $shortWork | Out-Null
Add-Type -AssemblyName System.Web.Extensions
$json = New-Object System.Web.Script.Serialization.JavaScriptSerializer
$json.MaxJsonLength = [int]::MaxValue

# エラーの文を英語にする（一覧を機械の言語に左右させない）。
$previousLanguage = $env:DOTNET_CLI_UI_LANGUAGE
$env:DOTNET_CLI_UI_LANGUAGE = 'en'

# IL の比べ（tools/decompile-measure）。無ければビルドする。
$measure = Join-Path $root 'target\decompile-measure\decompile-measure.exe'
$ErrorActionPreference = 'Continue'
& dotnet build (Join-Path $root 'tools\decompile-measure\decompile-measure.csproj') -c Release -o (Split-Path $measure) -nologo -v q 2>&1 | Out-Null
$ErrorActionPreference = 'Stop'

# 構文のエラー（これがあると、C# のコンパイラは意味のエラーを出さない）。
$syntaxCodes = @{}
foreach ($n in @(1001..1044) + @(1055, 1056, 1513, 1514, 1519, 1520, 1525, 1526, 1527, 1528, 1529, 1553, 1597, 1646, 1733, 7017, 8124, 8635, 8641, 9008)) { $syntaxCodes["CS$n"] = $true }
# メソッドの本体でしか出ないエラー。csc は宣言のエラー（基底の型、実装していないメンバー、修飾子など）があると、
# 本体をコンパイルせずに止まる。本体のエラーが 1 つも無いアセンブリは「宣言で止まった」とみなし、宣言を直したあとに
# 出てくる本体のエラーを「隠れていたもの」として扱う（ここに無い番号は宣言の側に倒す。隠れていたものを落とさない）。
# CS5001（入口が無い）も、本体をコンパイルする段で出る（宣言のエラーがあると出ない）。
$bodyCodes = @{}
foreach ($n in @(19, 23, 29, 30, 34, 37, 103, 117, 119, 120, 121, 126, 127, 128, 131, 136, 161, 165, 170, 173, 177, 188, 200, 206, 212, 266, 428, 571, 815, 826, 841, 1061, 1501, 1502, 1503, 1510, 1612, 1620, 1628, 1643, 1660, 1662, 1673, 1686, 1729, 1955, 4008, 4032, 8150, 8151, 8166, 8167, 8168, 8172, 8174, 8175, 8329, 8352, 8374, 8852, 8917, 9035) + @(5001)) { $bodyCodes['CS{0:D4}' -f $n] = $true }

# 段。プロジェクト（MSBuild や SDK のエラー）→ 構文 → 宣言 → 本体 → ビルドできた。前の段のエラーは後の段のエラーを隠す。
function Get-Stage([object[]]$Errors) {
    if (@($Errors | Where-Object { $_.Code -match '^(MSB|NETSDK|NU|BUILD)' }).Count -gt 0) { return 'project' }
    if (@($Errors | Where-Object { $syntaxCodes.ContainsKey($_.Code) }).Count -gt 0) { return 'syntax' }
    if (@($Errors | Where-Object { $bodyCodes.ContainsKey($_.Code) }).Count -gt 0) { return 'semantic' }
    return 'declaration'
}

function Get-AssemblyName([string]$Project) {
    $text = [IO.File]::ReadAllText($Project)
    if ($text -match '<AssemblyName>\s*([^<]+)\s*</AssemblyName>') {
        $name = $Matches[1].Trim()
        if ($name -notmatch '\$\(') { return $name }
    }
    return [IO.Path]::GetFileNameWithoutExtension($Project)
}

# アセンブリを出した元の csproj。リポジトリの csproj から、出力の名前が同じもの（複数なら、出力のパスに近いもの）。
$projectCache = @{}
function Find-OriginalProject([string]$RepoDir, [string]$Assembly, [string]$Output) {
    if (-not $projectCache.ContainsKey($RepoDir)) {
        $projectCache[$RepoDir] = @(Get-ChildItem -LiteralPath $RepoDir -Recurse -File -Filter '*.csproj' -ErrorAction SilentlyContinue | Where-Object { $_.FullName -notmatch '\\(\.git|node_modules|packages)\\' } | ForEach-Object {
            [pscustomobject]@{ Path = $_.FullName; Dir = $_.DirectoryName; Name = (Get-AssemblyName $_.FullName).ToLowerInvariant() }
        })
    }
    $name = [IO.Path]::GetFileNameWithoutExtension($Assembly).ToLowerInvariant()
    $matching = @($projectCache[$RepoDir] | Where-Object { $_.Name -eq $name })
    if ($matching.Count -eq 0) { return $null }
    $inside = @($matching | Where-Object { $Output.StartsWith($_.Dir + '\', [StringComparison]::OrdinalIgnoreCase) })
    if ($inside.Count -gt 0) { return $inside[0].Path }
    return $matching[0].Path
}

# 出力のパスの、対象のフレームワークの部分（bin\Debug\net8.0\、artifacts\bin\X\debug_net10.0\）。
function Get-OutputFramework([string]$Path) {
    $tfm = $null
    foreach ($part in $Path.Split('\')) {
        $piece = $part
        if ($piece -match '^[a-z]+_(net.*)$') { $piece = $Matches[1] }
        if ($piece -match '^(net\d|netstandard|netcoreapp)') { $tfm = $piece }
    }
    return $tfm
}

# 元のプロジェクトに、csc に渡した参照と、言語の版などを聞く。
function Get-OriginalSettings([string]$Project, [string]$Framework, [string]$Log) {
    $arguments = @('msbuild', $Project, '-nologo', '-p:BuildProjectReferences=false', '-t:FindReferenceAssembliesForReferences', '-getItem:ReferencePathWithRefAssemblies', '-getProperty:LangVersion', '-getProperty:CheckForOverflowUnderflow', '-getProperty:AllowUnsafeBlocks', '-getProperty:TargetFramework', '-getProperty:NoWarn')
    if ($Framework) { $arguments += "-p:TargetFramework=$Framework" }
    $ErrorActionPreference = 'Continue'
    # 標準エラー（警告 NU1510 など）は分ける。混ぜると、回によって JSON の途中に割り込み、読めなくなる（LiteDB.dll）。
    $lines = @(& dotnet @arguments 2>&1)
    $text = ($lines | Where-Object { $_ -isnot [System.Management.Automation.ErrorRecord] }) -join "`r`n"
    $warnings = ($lines | Where-Object { $_ -is [System.Management.Automation.ErrorRecord] } | ForEach-Object { "$_" }) -join "`r`n"
    $code = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    [IO.File]::WriteAllText($Log, "$text`r`n$warnings", $utf8)
    if ($code -ne 0) { return $null }
    $start = $text.IndexOf('{')
    if ($start -lt 0) { return $null }
    try { $data = $json.DeserializeObject($text.Substring($start)) } catch { return $null }
    $references = @($data['Items']['ReferencePathWithRefAssemblies'] | ForEach-Object { $_['Identity'] } | Where-Object { $_ })
    if ($references.Count -eq 0) { return $null }
    return [pscustomobject]@{ References = $references; LangVersion = $data['Properties']['LangVersion']; Checked = $data['Properties']['CheckForOverflowUnderflow']; Unsafe = $data['Properties']['AllowUnsafeBlocks']; NoWarn = $data['Properties']['NoWarn'] }
}

# 書き戻したプロジェクトの参照を、元の参照に置き換える。
function Set-OriginalSettings([string]$Csproj, [object]$Settings) {
    $text = [IO.File]::ReadAllText($Csproj)
    $text = [regex]::Replace($text, '(?s)\s*<Reference Include="[^"]*"\s*/>', '')
    $text = [regex]::Replace($text, '(?s)\s*<Reference Include="[^"]*">.*?</Reference>', '')
    $text = [regex]::Replace($text, '(?s)\s*<ItemGroup>\s*</ItemGroup>', '')
    if ($Settings.LangVersion) { $text = [regex]::Replace($text, '<LangVersion>[^<]*</LangVersion>', "<LangVersion>$($Settings.LangVersion)</LangVersion>") }
    # 元のプロジェクトが止めた診断（[Experimental] の ASP0029 など。既定でエラーになる）も止める。
    if ($Settings.NoWarn) {
        $original = [Security.SecurityElement]::Escape($Settings.NoWarn)
        $text = [regex]::Replace($text, '<NoWarn>([^<]*)</NoWarn>', { param($m) "<NoWarn>$($m.Groups[1].Value);$original</NoWarn>" })
    }
    $extra = "    <DisableImplicitFrameworkReferences>true</DisableImplicitFrameworkReferences>`n    <UseAppHost>false</UseAppHost>`n    <GenerateRuntimeConfigurationFiles>false</GenerateRuntimeConfigurationFiles>`n    <RunAnalyzers>false</RunAnalyzers>`n    <TreatWarningsAsErrors>false</TreatWarningsAsErrors>`n"
    if ($Settings.Checked -eq 'true') { $extra += "    <CheckForOverflowUnderflow>true</CheckForOverflowUnderflow>`n" }
    $text = $text.Replace('  </PropertyGroup>', "$extra  </PropertyGroup>")
    $items = New-Object System.Text.StringBuilder
    foreach ($path in $Settings.References) {
        $name = [IO.Path]::GetFileNameWithoutExtension($path)
        [void]$items.AppendLine("    <Reference Include=`"$([Security.SecurityElement]::Escape($name))`">`n      <HintPath>$([Security.SecurityElement]::Escape($path))</HintPath>`n      <Private>false</Private>`n    </Reference>")
    }
    # 解析器とソース生成器を止める（SDK とパッケージが足すものも）。
    $text = $text.Replace('</Project>', "  <!-- compile.ps1: 元のプロジェクトが csc に渡した参照。 -->`n  <ItemGroup>`n$($items.ToString())  </ItemGroup>`n  <Target Name=`"NetdbgRemoveAnalyzers`" BeforeTargets=`"CoreCompile`">`n    <ItemGroup>`n      <Analyzer Remove=`"@(Analyzer)`" />`n    </ItemGroup>`n  </Target>`n</Project>")
    [IO.File]::WriteAllText($Csproj, $text, $utf8)
    # 逆コンパイルが隣に写した DLL（lib フォルダー）は消す。既定の項目（None）に入り、MSBuild が HintPath より先に見つけるので、元と違う版の
    # DLL で解決される（Polly.RateLimiting の libPolly.Core.dll。CS1705）。
    $lib = Join-Path ([IO.Path]::GetDirectoryName($Csproj)) 'lib'
    if (Test-Path -LiteralPath $lib) { Remove-Item -LiteralPath $lib -Recurse -Force }
}

# ビルドのログから、エラーを（ファイル、番号）で拾う。同じ所の同じエラー（MSBuild が要約でもう一度出す）は 1 つにする。
function Get-BuildErrors([string]$Log, [string]$Source) {
    $seen = @{}
    $errors = New-Object System.Collections.Generic.List[object]
    foreach ($m in [regex]::Matches($Log, '(?m)^\s*(?:(?<file>[^\r\n(]+?)\((?<line>\d+),(?<col>\d+)\)|(?<file>[^\r\n:]+?))\s*:\s*error (?<code>[A-Z][A-Z0-9_]+): (?<text>[^\r\n]*?)(?: \[[^\]\r\n]*\])?\s*$')) {
        $where = "$($m.Groups['file'].Value)|$($m.Groups['line'].Value)|$($m.Groups['col'].Value)|$($m.Groups['code'].Value)|$($m.Groups['text'].Value)"
        if ($seen.ContainsKey($where)) { continue }
        $seen[$where] = $true
        $file = $m.Groups['file'].Value.Trim()
        if ($file.StartsWith($Source, [StringComparison]::OrdinalIgnoreCase)) { $file = $file.Substring($Source.Length).TrimStart('\') }
        elseif ($file -match '\.(cs|csproj)$') { $file = [IO.Path]::GetFileName($file) }
        else { $file = '-' }
        $errors.Add([pscustomobject]@{ File = $file; Code = $m.Groups['code'].Value; Text = $m.Groups['text'].Value.Trim(); Line = $m.Groups['line'].Value })
    }
    return $errors
}

$stageRank = @{ 'no-project' = 0; 'decompile-failed' = 0; 'project' = 1; 'syntax' = 2; 'declaration' = 3; 'semantic' = 4; 'built' = 5 }

$rows = @(Get-Content -LiteralPath $builtTsv -Encoding UTF8 | Select-Object -Skip 1 | Where-Object { $_.Trim() } | ForEach-Object {
    $c = $_.Split("`t")
    [pscustomobject]@{ group = $c[0]; repo = $c[1]; assembly = $c[2]; path = $c[3]; key = $c[2] }
})
# 同じリポジトリに同じ名前の別のアセンブリがあるとき（Humanizer の版ごとの見本）は、一覧の鍵に出力のフォルダー
# （リポジトリからの相対パス）を足して区別する。区別しないと、1 つが悪くなっても残りに紛れる。
$nameCount = @{}
foreach ($row in $rows) { $k = "$($row.group)`t$($row.repo)`t$($row.assembly)"; $nameCount[$k] = 1 + [int]$nameCount[$k] }
foreach ($row in $rows) {
    if ($nameCount["$($row.group)`t$($row.repo)`t$($row.assembly)"] -le 1) { continue }
    $repoDir = Join-Path $corpus ("src\$($row.group)\" + $row.repo.Replace('/', '__'))
    $folder = Split-Path -Parent $row.path
    if ($folder.StartsWith($repoDir + '\', [StringComparison]::OrdinalIgnoreCase)) { $folder = $folder.Substring($repoDir.Length + 1) }
    $row.key = "$($row.assembly)@$($folder.Replace('\', '/'))"
}
if ($Group) { $rows = @($rows | Where-Object { $_.group -eq $Group }) }
if ($Only) { $rows = @($rows | Where-Object { $_.assembly -like $Only }) }

$results = New-Object System.Collections.Generic.List[object]
if ($Reuse) {
    $previous = @([IO.File]::ReadAllLines((Join-Path $work 'compile.tsv'), $utf8) | Select-Object -Skip 1 | Where-Object { $_.Trim() })
    if ($previous.Count -ne $rows.Count) { throw "前回の結果は $($previous.Count) アセンブリで、今回の対象 $($rows.Count) と合いません（全体の実行の結果だけを使う）。" }
    # 結果の行は built.tsv と同じ順。エラーは各フォルダーの build.log から読み直し、段もいまの規則で決め直す
    # （段の規則や一覧の鍵を変えたときに、ビルドし直さずに一覧を引き直せる）。
    for ($i = 0; $i -lt $previous.Count; $i++) {
        $c = $previous[$i].Split("`t")
        $row = $rows[$i]
        $name = ($c[2] -split '@')[0]
        if ($c[0] -ne $row.group -or $c[1] -ne $row.repo -or $name -ne $row.assembly) { throw "前回の結果の $($i + 1) 行目（$($c[1]) $($c[2])）が built.tsv（$($row.repo) $($row.assembly)）と合いません。" }
        $r = [pscustomobject]@{ folder = $c[9]; group = $c[0]; repo = $c[1]; assembly = $row.key; stage = $c[3]; errors = @(); same = [int]$c[5]; different = [int]$c[6]; onlyOriginal = [int]$c[7]; onlyRebuilt = [int]$c[8] }
        $results.Add($r)
        $log = Join-Path $r.folder 'build.log'
        if ($r.stage -eq 'no-project' -or $r.stage -eq 'decompile-failed' -or -not (Test-Path -LiteralPath $log)) { continue }
        $r.errors = @(Get-BuildErrors ([IO.File]::ReadAllText($log, $utf8)) (Join-Path $r.folder 'src'))
        if ($r.stage -ne 'built') {
            if ($r.errors.Count -eq 0) { $r.errors = @([pscustomobject]@{ File = '-'; Code = 'BUILD'; Text = 'build failed without an error line (build.log)'; Line = '' }) }
            $r.stage = Get-Stage $r.errors
        }
    }
    $rows = @()
}
$index = 0
foreach ($row in $rows) {
    $index++
    $repoDir = Join-Path $corpus ("src\$($row.group)\" + $row.repo.Replace('/', '__'))
    # 作業フォルダーは短くする（戻した C# は名前空間のフォルダーが深く、260 文字を超えると Windows PowerShell が扱えない）。
    $dir = Join-Path $shortWork ("{0}{1}{2}" -f $(if ($partial) { 'x' } else { '' }), $row.group.Substring(0, 1), $index)
    if (Test-Path -LiteralPath $dir) { [IO.Directory]::Delete("\\?\$dir", $true) }
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $source = Join-Path $dir 'src'
    $bin = Join-Path $dir 'bin'
    Write-Host ("[{0}/{1}] {2} {3} {4}" -f $index, $rows.Count, $row.group, $row.repo, $row.assembly)
    $result = [pscustomobject]@{ folder = $dir; group = $row.group; repo = $row.repo; assembly = $row.key; stage = ''; errors = @(); same = 0; different = 0; onlyOriginal = 0; onlyRebuilt = 0 }
    $results.Add($result)
    $ErrorActionPreference = 'Continue'
    & $Exe --decompile-project $row.path $source 2>&1 | Out-Null
    $decompileCode = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    if ($decompileCode -ne 0) {
        $result.stage = 'decompile-failed'
        continue
    }
    $csproj = @(Get-ChildItem -LiteralPath $source -Filter '*.csproj' -File)[0].FullName
    $original = Find-OriginalProject $repoDir $row.assembly $row.path
    $settings = $null
    if ($original) {
        $framework = Get-OutputFramework $row.path
        $settings = Get-OriginalSettings $original $framework (Join-Path $dir 'references.log')
        # ほかのプロジェクトの出力へ写されたもの（Polly の samples\…\net11.0\Polly.Core.dll）は、出力のパスの
        # フレームワークが元のプロジェクトに無い。アセンブリ自身の TargetFramework（書き戻した csproj）で聞き直す。
        $own = if ([IO.File]::ReadAllText($csproj) -match '<TargetFramework>([^<]+)</TargetFramework>') { $Matches[1] } else { $null }
        if (-not $settings -and $own -and $own -ne $framework) { $settings = Get-OriginalSettings $original $own (Join-Path $dir 'references.log') }
    }
    if (-not $settings) {
        # 元のプロジェクトに参照を聞けないものは、判定しない（偽の差を一覧に入れない）。
        $result.stage = 'no-project'
        Write-Host '        元のプロジェクトの参照を聞けない（references.log）'
        continue
    }
    Set-OriginalSettings $csproj $settings
    $ErrorActionPreference = 'Continue'
    $log = & dotnet build $csproj -c Debug -o $bin -nologo -v q -nodeReuse:false 2>&1 | Out-String
    $buildCode = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    [IO.File]::WriteAllText((Join-Path $dir 'build.log'), $log, $utf8)
    $errors = @(Get-BuildErrors $log $source)
    if ($buildCode -ne 0 -and $errors.Count -eq 0) { $errors = @([pscustomobject]@{ File = '-'; Code = 'BUILD'; Text = 'build failed without an error line (build.log)'; Line = '' }) }
    $result.errors = $errors
    $rebuilt = Join-Path $bin $row.assembly
    if ($buildCode -eq 0 -and (Test-Path -LiteralPath $rebuilt)) {
        $result.stage = 'built'
        $ErrorActionPreference = 'Continue'
        $il = @(& $measure --il-diff $row.path $rebuilt 2>&1 | ForEach-Object { "$_" })
        $ErrorActionPreference = 'Stop'
        $line = $il | Where-Object { $_ -like 'il-diff same *' } | Select-Object -Last 1
        if ($line -match 'same (\d+) different (\d+) only-original (\d+) only-rebuilt (\d+)') {
            $result.same = [int]$Matches[1]; $result.different = [int]$Matches[2]; $result.onlyOriginal = [int]$Matches[3]; $result.onlyRebuilt = [int]$Matches[4]
        }
        [IO.File]::WriteAllText((Join-Path $dir 'il-diff.txt'), (($il -join "`n") + "`n"), $utf8)
    } else {
        $result.stage = Get-Stage $errors
    }
    Write-Host ("        {0}、エラー {1}、参照 {2}、IL が同じ {3} / 違う {4} / 元だけ {5}" -f $result.stage, $errors.Count, $settings.References.Count, $result.same, $result.different, $result.onlyOriginal)
}
$env:DOTNET_CLI_UI_LANGUAGE = $previousLanguage

# 結果の表。
$tsv = New-Object System.Text.StringBuilder
[void]$tsv.AppendLine("group`trepo`tassembly`tstage`terrors`tsame`tdifferent`tonly-original`tonly-rebuilt`tfolder")
foreach ($r in $results) { [void]$tsv.AppendLine("$($r.group)`t$($r.repo)`t$($r.assembly)`t$($r.stage)`t$(@($r.errors).Count)`t$($r.same)`t$($r.different)`t$($r.onlyOriginal)`t$($r.onlyRebuilt)`t$($r.folder)") }
[IO.File]::WriteAllText((Join-Path $work 'compile.tsv'), $tsv.ToString(), $utf8)
$detail = New-Object System.Text.StringBuilder
foreach ($r in $results) { foreach ($e in @($r.errors)) { [void]$detail.AppendLine("$($r.group)`t$($r.repo)`t$($r.assembly)`t$($e.File)($($e.Line))`t$($e.Code)`t$($e.Text)") } }
[IO.File]::WriteAllText((Join-Path $work 'errors.tsv'), $detail.ToString(), $utf8)

$report = New-Object System.Text.StringBuilder
[void]$report.AppendLine('逆コンパイルした C# のビルドし直し（D-124）。Debug、元と同じ参照と言語の版。IL はメソッドごとに、ローカル変数の番号と分岐の長さとトークンを正規化して比べる（同じなら確かに戻せている。違えば調べる）。')
$problems = New-Object System.Collections.Generic.List[string]
foreach ($name in 'famous', 'old', 'middle', 'minor') {
    $members = @($results | Where-Object { $_.group -eq $name })
    if ($members.Count -eq 0 -and ($Group -or $Only)) { continue }
    $judged = @($members | Where-Object { $_.stage -ne 'no-project' })
    $built = @($members | Where-Object { $_.stage -eq 'built' }).Count
    $errorTotal = 0
    foreach ($m in $members) { $errorTotal += @($m.errors).Count }
    $same = 0; $methods = 0
    foreach ($m in $members) { $same += $m.same; $methods += $m.same + $m.different + $m.onlyOriginal }
    $percent = if ($methods -gt 0) { '{0:0.0}%' -f (100.0 * $same / $methods) } else { '-' }
    $stageCount = @{}
    foreach ($s in 'project', 'syntax', 'declaration', 'semantic') { $stageCount[$s] = @($members | Where-Object { $_.stage -eq $s }).Count }
    [void]$report.AppendLine(("{0,-8} アセンブリ {1}（参照を聞けない {2}）  ビルドできた {3}  止まった段: プロジェクト {4}  構文 {5}  宣言 {6}  本体 {7}  エラー {8}  IL が同じ {9}（{10} / {11} メソッド。ビルドできたものだけ）" -f $name, $members.Count, ($members.Count - $judged.Count), $built, $stageCount['project'], $stageCount['syntax'], $stageCount['declaration'], $stageCount['semantic'], $errorTotal, $percent, $same, $methods))
    $codes = @{}
    foreach ($m in $members) { foreach ($e in @($m.errors)) { if ($codes.ContainsKey($e.Code)) { $codes[$e.Code]++ } else { $codes[$e.Code] = 1 } } }
    if ($codes.Count -gt 0) {
        [void]$report.AppendLine('         ' + (($codes.GetEnumerator() | Sort-Object -Property Value -Descending | Select-Object -First 15 | ForEach-Object { "$($_.Key) $($_.Value)" }) -join '  '))
    }

    # 一覧: 「stage`trepo`tassembly`t段」と「error`trepo`tassembly`tファイル`t番号`t数」。
    $pendingPath = Join-Path $root "tests\decompile\compile-$name.txt"
    $pendingStage = @{}
    $pendingErrors = @{}
    # ビルドできたアセンブリの、IL が同じメソッドの数。全体の割合は、難しいアセンブリがビルドできるようになると
    # 自然に下がるので使わず、アセンブリごとに減っていないことを見る。
    $pendingSame = @{}
    if (Test-Path -LiteralPath $pendingPath) {
        foreach ($line in [IO.File]::ReadAllLines($pendingPath, $utf8)) {
            if (-not $line.Trim() -or $line.StartsWith('#')) { continue }
            $cells = $line.Split("`t")
            if ($cells[0] -eq 'stage' -and $cells.Count -eq 4) { $pendingStage["$($cells[1])`t$($cells[2])"] = $cells[3] }
            elseif ($cells[0] -eq 'error' -and $cells.Count -eq 6) { $pendingErrors[($cells[1..4] -join "`t")] = [int]$cells[5] }
            elseif ($cells[0] -eq 'il' -and $cells.Count -eq 4) { $pendingSame["$($cells[1])`t$($cells[2])"] = [int]$cells[3] }
            else { throw "compile-$name.txt の行の形が違います: $line" }
        }
    }
    $nowStage = @{}
    $nowErrors = @{}
    $nowSame = @{}
    foreach ($m in $judged) {
        $assemblyKey = "$($m.repo)`t$($m.assembly)"
        $nowStage[$assemblyKey] = $m.stage
        if ($m.stage -eq 'built') { $nowSame[$assemblyKey] = $m.same }
        foreach ($e in @($m.errors)) {
            $k = "$assemblyKey`t$($e.File)`t$($e.Code)"
            if ($nowErrors.ContainsKey($k)) { $nowErrors[$k]++ } else { $nowErrors[$k] = 1 }
        }
    }
    $regressed = New-Object System.Collections.Generic.List[string]
    $newErrors = New-Object System.Collections.Generic.List[string]
    $fewerSame = New-Object System.Collections.Generic.List[string]
    $revealed = 0
    $fixed = 0
    foreach ($assemblyKey in @($nowStage.Keys)) {
        $before = $pendingStage[$assemblyKey]
        $after = $nowStage[$assemblyKey]
        # 宣言と本体の段は、エラーの番号からの推定。本体のエラーが減って、一覧にあるエラーだけが残ったときは、番号だけでは
        # 宣言の段に見えるが、悪くなってはいない（新しいエラーは下の「一覧に無いエラー」で落ちる）。
        if ($before -eq 'semantic' -and $after -eq 'declaration' -and @($nowErrors.Keys | Where-Object { $_.StartsWith("$assemblyKey`t") -and ((-not $pendingErrors.ContainsKey($_)) -or $nowErrors[$_] -gt $pendingErrors[$_]) }).Count -eq 0) { $after = 'semantic'; $nowStage[$assemblyKey] = 'semantic' }
        if ($before -and $stageRank[$after] -lt $stageRank[$before]) { $regressed.Add("$assemblyKey $before → $after") }
        $advanced = (-not $before) -or ($stageRank[$after] -gt $stageRank[$before])
        if ($before -and $stageRank[$after] -gt $stageRank[$before]) { $fixed++ }
        foreach ($k in @($nowErrors.Keys | Where-Object { $_.StartsWith("$assemblyKey`t") })) {
            $was = if ($pendingErrors.ContainsKey($k)) { $pendingErrors[$k] } else { 0 }
            if ($nowErrors[$k] -gt $was) {
                if ($advanced) { $revealed++ } else { $newErrors.Add("$k（$was → $($nowErrors[$k])）") }
            }
        }
        foreach ($k in @($pendingErrors.Keys | Where-Object { $_.StartsWith("$assemblyKey`t") })) {
            if (-not $nowErrors.ContainsKey($k) -or $nowErrors[$k] -lt $pendingErrors[$k]) { $fixed++ }
        }
        if ($nowSame.ContainsKey($assemblyKey) -and $pendingSame.ContainsKey($assemblyKey)) {
            if ($nowSame[$assemblyKey] -lt $pendingSame[$assemblyKey]) { $fewerSame.Add("$assemblyKey $($pendingSame[$assemblyKey]) → $($nowSame[$assemblyKey])") }
            elseif ($nowSame[$assemblyKey] -gt $pendingSame[$assemblyKey]) { $fixed++ }
        }
    }
    Write-Host ("一覧 {0}  ビルドできた {1}  段が戻った {2}  一覧に無いエラー {3}  IL が同じ数が減った {4}  隠れていたエラー {5}  直った {6}" -f $name, $built, $regressed.Count, $newErrors.Count, $fewerSame.Count, $revealed, $fixed)
    if ($UpdatePending) {
        # 今回測れなかったアセンブリ（built.tsv に無い、参照を聞けない）の行は、そのまま残す（corpus.ps1 と同じ）。
        foreach ($k in @($pendingStage.Keys | Where-Object { -not $nowStage.ContainsKey($_) })) {
            $nowStage[$k] = $pendingStage[$k]
            if ($pendingSame.ContainsKey($k)) { $nowSame[$k] = $pendingSame[$k] }
            foreach ($e in @($pendingErrors.Keys | Where-Object { $_.StartsWith("$k`t") })) { $nowErrors[$e] = $pendingErrors[$e] }
            Write-Host "    測れなかったので行を残す: $k"
        }
        $lines = New-Object System.Collections.Generic.List[string]
        foreach ($k in ($nowStage.Keys | Sort-Object)) { $lines.Add("stage`t$k`t$($nowStage[$k])") }
        foreach ($k in ($nowSame.Keys | Sort-Object)) { $lines.Add("il`t$k`t$($nowSame[$k])") }
        foreach ($k in ($nowErrors.Keys | Sort-Object)) { $lines.Add("error`t$k`t$($nowErrors[$k])") }
        $header = "# 逆コンパイルした C# のビルドし直し（$name）。compile.ps1 -UpdatePending が書く。手で足さない（D-124）。`n# stage`trepo`tassembly`t段（project / syntax / declaration / semantic / built）。同じ名前のアセンブリが複数あれば assembly@出力のフォルダー`n# il`trepo`tassembly`tIL が同じメソッドの数（ビルドできたものだけ。減ったら落とす）`n# error`trepo`tassembly`tファイル`tエラーの番号`t数`n"
        [IO.File]::WriteAllText($pendingPath, $header + (($lines -join "`n") + $(if ($lines.Count) { "`n" } else { '' })), $utf8)
        Write-Host "    書き直した: $pendingPath（$($lines.Count) 行）"
    } elseif ($regressed.Count -gt 0 -or $newErrors.Count -gt 0 -or $fewerSame.Count -gt 0 -or $revealed -gt 0 -or $fixed -gt 0) {
        $regressed | Select-Object -First 10 | ForEach-Object { Write-Host "    段が戻った: $_" -ForegroundColor Red }
        $newErrors | Select-Object -First 10 | ForEach-Object { Write-Host "    一覧に無い: $_" -ForegroundColor Red }
        $fewerSame | Select-Object -First 10 | ForEach-Object { Write-Host "    IL が同じ数が減った: $_" -ForegroundColor Red }
        if ($regressed.Count -gt 0 -or $newErrors.Count -gt 0 -or $fewerSame.Count -gt 0) {
            $problems.Add("一覧 compile-$name.txt より悪くなりました（段が戻った $($regressed.Count)、一覧に無いエラー $($newErrors.Count)、IL が同じ数が減った $($fewerSame.Count)）。直してください（一覧に足して済ませない）。")
        } else {
            $problems.Add("一覧 compile-$name.txt より良くなりました（直った $fixed、段が進んで見えたエラー $revealed）。-UpdatePending で書き直します。")
        }
    }
}
[IO.File]::WriteAllText((Join-Path $work 'report.txt'), $report.ToString(), $utf8)
Write-Host ''
Write-Host $report.ToString()
if ($problems.Count -gt 0 -and -not $Only) {
    $problems | ForEach-Object { Write-Host $_ }
    exit 1
}
exit 0
