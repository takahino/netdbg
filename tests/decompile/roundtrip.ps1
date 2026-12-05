<#
.SYNOPSIS
  エンジンの中の逆コンパイル（D-060）で戻した C# が、正しいかを確かめる。

.DESCRIPTION
  tests/decompile/samples/<名前>/Program.cs を、.NET 10 と net48、Debug と Release でビルドし、エンジンの
  `--decompile` で C# に戻す。戻した C# をビルドし直して動かし、もとのプログラムと同じ出力になるかを比べる。
  C# に戻せず IL で書いたメソッドの数、ビルドし直したときのエラーの数も出す。
  見本 Using は、別アセンブリの StringWriter が using に戻ることと、列挙子が using にならないことも見る。
  ビルドし直せたら、メソッドごとの IL を元と比べ（tools/decompile-measure の --il-diff）、違うメソッドの数を出す。
  これは判定に使わない（Debug の return の置き方や if の向きでも変わる）。違いの中身は -ShowIl で見る。

.PARAMETER Exe
  使うエンジン（既定は dist\x86\netdbg.exe）。

.PARAMETER Sample
  見本の名前（既定はすべて）。

.PARAMETER Library
  見本の代わりに NuGet のキャッシュの Newtonsoft.Json 13.0.3（netstandard2.0）を戻し、ライブラリとしてビルドし直す。
  動かせないので、ビルドのエラーの数と IL の違いだけを出す。

.PARAMETER ShowIl
  IL の違うメソッドごとに、最初に違う命令の前後を出す。
#>
param(
    [string]$Exe = '',
    [string]$Sample = '',
    [switch]$Library,
    [switch]$ShowIl
)
$ErrorActionPreference = 'Stop'
$root = Split-Path (Split-Path $PSScriptRoot -Parent) -Parent
if (-not $Exe) { $Exe = Join-Path $root 'dist\x86\netdbg.exe' }
$failures = 0

function New-Project([string]$Folder, [string]$Name, [string]$Tfm) {
    $project = @"
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <OutputType>Exe</OutputType>
    <TargetFramework>$Tfm</TargetFramework>
    <AssemblyName>$Name</AssemblyName>
    <Nullable>disable</Nullable>
    <ImplicitUsings>disable</ImplicitUsings>
    <LangVersion>latest</LangVersion>
    <AllowUnsafeBlocks>true</AllowUnsafeBlocks>
    <PlatformTarget>x86</PlatformTarget>
    <Prefer32Bit>false</Prefer32Bit>
    <NoWarn>CS0162;CS0164;CS0168;CS0219;CS0414;CS0649;CS8321</NoWarn>
  </PropertyGroup>
</Project>
"@
    [IO.File]::WriteAllText((Join-Path $Folder "$Name.csproj"), $project)
}

function Get-MethodText([string]$all, [string]$name) {
    $at = 0
    while (($found = $all.IndexOf("$name(", $at)) -ge 0) {
        $brace = $all.IndexOf('{', $found)
        if ($brace -lt 0) { return $null }
        $between = $all.Substring($found, $brace - $found)
        if ($between -notmatch ';') {
            $depth = 0
            for ($i = $brace; $i -lt $all.Length; $i++) {
                $ch = $all[$i]
                if ($ch -eq '{') { $depth++ }
                elseif ($ch -eq '}') {
                    $depth--
                    if ($depth -eq 0) { return $all.Substring($brace, $i - $brace + 1) }
                }
            }
            return $null
        }
        $at = $found + $name.Length + 1
    }
    return $null
}

# 見本 Using。StringWriter は別アセンブリの型で、using に戻す。列挙子は using にしない。インターフェイスの列挙子は foreach。
function Test-UsingShape([string]$Name, [string]$Folder) {
    if ($Name -ne 'Using') { return @() }
    $all = (Get-ChildItem $Folder -Filter *.cs -Recurse | ForEach-Object { [IO.File]::ReadAllText($_.FullName) }) -join "`n"
    $problems = @()
    foreach ($method in 'Quoted', 'FromCall') {
        $body = Get-MethodText $all $method
        if (-not $body) { $problems += "$method が無い"; continue }
        if ($body -notmatch 'using\s*\(') { $problems += "$method が using になっていない" }
        if ($body -match '\?\.Dispose\s*\(') { $problems += "$method が ?.Dispose のまま" }
    }
    $sum = Get-MethodText $all 'Sum'
    if (-not $sum) { $problems += 'Sum が無い' }
    elseif ($sum -match 'using\s*\(') { $problems += 'Sum の列挙子が using になっている' }
    # インターフェイスの列挙子（finally が `e?.Dispose()`）も foreach に戻す。
    $count = Get-MethodText $all 'Count'
    if (-not $count) { $problems += 'Count が無い' }
    elseif ($count -notmatch 'foreach\s*\(' -or $count -match '\?\.Dispose\s*\(') { $problems += 'Count の列挙子が foreach になっていない' }
    # foreach にできない、参照型の列挙子のループは using に戻す（値型の列挙子は using にしない: 読み取り専用の写しになる）。
    $squares = Get-MethodText $all 'Squares'
    if (-not $squares) { $problems += 'Squares が無い' }
    elseif ($squares -notmatch 'using\s*\(' -or $squares -match '\?\.Dispose\s*\(') { $problems += 'Squares の列挙子が using になっていない' }
    return $problems
}

# 見本 Lambdas。外の引数と同じ名前の引数を持つラムダと、ラムダの中のラムダは、式の中のラムダに戻す
# （表示用のクラスと `<>c` のメソッドを名前で呼ぶ形のままにしない）。
function Test-LambdaShape([string]$Name, [string]$Folder) {
    if ($Name -ne 'Lambdas') { return @() }
    $all = (Get-ChildItem $Folder -Filter *.cs -Recurse | ForEach-Object { [IO.File]::ReadAllText($_.FullName) }) -join "`n"
    $problems = @()
    # 3 つのスコープの鎖（ThreeScopes）と、外のラムダの引数を捕まえるラムダの中のラムダ（LambdaParameterCaptured）も。
    # 本体に goto が残るラムダ（Jumping）も、式の中に入れる。
    foreach ($method in 'Shadowed', 'NestedLambda', 'ThreeScopes', 'LambdaParameterCaptured', 'Jumping') {
        $body = Get-MethodText $all $method
        if (-not $body) { $problems += "$method が無い"; continue }
        if ($body -notmatch '=>' -or $body -match '__c|DisplayClass') { $problems += "$method のラムダが式の中に戻っていない" }
    }
    # 変数に戻した表示用のクラスは、自分のラムダを持たない外側のものも、型として書かない。
    if ($all -match 'class __c__DisplayClass') { $problems += '表示用のクラスが型として残っている' }
    return $problems
}

# 見本 Async。async メソッド、ラムダ、ローカル関数を async / await に戻し、状態機械の型とフィールドを残さない（D-120）。
function Test-AsyncShape([string]$Name, [string]$Folder) {
    if ($Name -ne 'Async') { return @() }
    $all = (Get-ChildItem $Folder -Filter *.cs -Recurse | ForEach-Object { [IO.File]::ReadAllText($_.FullName) }) -join "`n"
    $problems = @()
    if ($all -match 'IAsyncStateMachine|__1__state|__t__builder|AwaitUnsafeOnCompleted') { $problems += '状態機械の型かフィールドが残っている' }
    foreach ($method in 'Add', 'Loop', 'Guarded', 'Choose', 'Fire', 'Captured', 'Nested', 'Locals', 'Mocked', 'Main') {
        $body = Get-MethodText $all $method
        if (-not $body) { $problems += "$method が無い"; continue }
        if ($body -notmatch '\bawait\b') { $problems += "$method に await が無い" }
    }
    # スコープの終わりの片付け（`x = null;`）を消して、using と 4 つの foreach（continue のあるものを含む）とループの中のラムダに戻す（D-124 の段 1）。Release は
    # 同じ型のフィールドを使い回すので、片付けが残ることがある（コンパイルでき、動きは同じ）。Debug だけ確かめる。
    $cleaned = Get-MethodText $all 'Task<string> Cleaned'
    if (-not $cleaned) { $problems += 'Cleaned が無い' }
    elseif ($Folder -match '-Debug\\' -and ($cleaned -notmatch 'using \(' -or [regex]::Matches($cleaned, 'foreach \(').Count -ne 4 -or $cleaned -match '= null;' -or $cleaned -match 'DisplayClass')) { $problems += 'Cleaned が using / foreach / ラムダに戻っていない' }
    # 捕まえる async のローカル関数（D-123 の 2 版。表示用のクラスのメソッド）は、外のメソッドの中に書く。
    foreach ($signature in 'async Task<int> Add\(', 'async Task<string> Loop\(', 'async Task Guarded\(', 'async void Fire\(', 'async \(\) =>', 'async x =>', 'async Task<int> Act\(\)', 'async Task<int> Scaled\(int y\)', 'void Gather\(int x\)', 'async Task<int> Doubled\(\)') {
        if ($all -notmatch $signature) { $problems += "$signature が無い" }
    }
    return $problems
}
# 見本 Expressions。式木のラムダ（Expression.Lambda の組み立て）は C# のラムダに戻す（D-125）。組み立てとトークンを残さず、
# 捕まえた変数は変数に戻す。
function Test-ExpressionsShape([string]$Name, [string]$Folder) {
    if ($Name -ne 'Expressions') { return @() }
    $all = (Get-ChildItem $Folder -Filter *.cs -Recurse | ForEach-Object { [IO.File]::ReadAllText($_.FullName) }) -join "`n"
    if ($all -match 'Expression\.Lambda|typeof\(\[0x|Expression\.Parameter') { return @('式木の組み立てが残っている') }
    foreach ($shape in 'i => i\.Id < limit', 'i\.Name\.StartsWith\(prefix\)', 'new Summary \{', 't => t > i\.Count') {
        if ($all -notmatch $shape) { return @("$shape が無い") }
    }
    return @()
}
# 見本 Names。戻した C# がコンパイルできるための名前の書き方（D-124）。外側の名前空間の子に隠される型と名前空間の頭は修飾
# する（global::）、呼び先の型引数で null をキャストする、あふれる定数の演算は unchecked。
function Test-NamesShape([string]$Name, [string]$Folder) {
    if ($Name -ne 'Names') { return @() }
    $all = (Get-ChildItem $Folder -Filter *.cs -Recurse | ForEach-Object { [IO.File]::ReadAllText($_.FullName) }) -join "`n"
    foreach ($shape in 'System\.Threading\.Timeout\.InfiniteTimeSpan', 'global::System\.Threading\.Timer', '\(Type\)null', 'unchecked\(') {
        if ($all -notmatch $shape) { return @("$shape が無い") }
    }
    if ($all -match '!!\d') { return @('型引数を !!0 と書いている') }
    # コレクション式（.NET だけ）は `[…]` に戻す（インライン配列と ref の一時変数を残さない）。
    if ($Folder -match 'net10' -and ($all -notmatch 'Sum\(\[' -or $all -match 'InlineArray')) { return @('コレクション式が戻っていない') }
    return @()
}
# 見本 Sugar。例外フィルターは catch when に戻す（IL で示すメソッドにしない）。
function Test-SugarShape([string]$Name, [string]$Folder) {
    if ($Name -ne 'Sugar') { return @() }
    $all = (Get-ChildItem $Folder -Filter *.cs -Recurse | ForEach-Object { [IO.File]::ReadAllText($_.FullName) }) -join "`n"
    $body = Get-MethodText $all 'Filtered'
    if (-not $body) { return @('Filtered が無い') }
    $whens = [regex]::Matches($body, 'catch[^\r\n{]*\bwhen\s*\(').Count
    if ($whens -ne 3) { return @("Filtered の catch when が 3 つでない ($whens)") }
    # 条件が分かれるフィルター（&&、||、?:）も catch when に戻す。
    $branched = Get-MethodText $all 'Branched'
    if (-not $branched) { return @('Branched が無い') }
    $whens = [regex]::Matches($branched, 'catch[^\r\n{]*\bwhen\s*\(').Count
    if ($whens -ne 6 -or $branched -match 'IL_[0-9a-f]{4}:') { return @("Branched の catch when が 6 つでない ($whens)") }
    # stackalloc は、ポインターに受けるものも Span<T> に受けるものも、IL で示すメソッドにしない（net48 は 2 つ、.NET は 4 つ）。
    $stacked = Get-MethodText $all 'Stacked'
    if (-not $stacked) { return @('Stacked が無い') }
    $allocs = [regex]::Matches($stacked, '\bstackalloc\s').Count
    if ($allocs -lt 2 -or $stacked -match 'IL_[0-9a-f]{4}:') { return @("Stacked の stackalloc が戻っていない ($allocs)") }
    # fixed 文（配列、文字列、アドレス）と、構造体へのポインターの p->X。try の中の fixed も、本体から return で抜ける fixed も fixed に戻す。
    foreach ($method in @{ Pinned = 4; Search = 2 }.GetEnumerator()) {
        $body = Get-MethodText $all $method.Key
        if (-not $body) { return @("$($method.Key) が無い") }
        $fixeds = [regex]::Matches($body, '\bfixed\s*\(').Count
        if ($fixeds -ne $method.Value -or $body -match 'IL_[0-9a-f]{4}|UIntPtr|\bref\s+\w+\s*=\s*ref\b') { return @("$($method.Key) の fixed が戻っていない ($fixeds)") }
    }
    if ((Get-MethodText $all 'Pinned') -notmatch '->X') { return @('Pinned の p->X が戻っていない') }
    # 基底のコンストラクターの引数に一時変数を使うもの（配列、値型の default）は、初期化子 : base(…) に戻す（IL で示さない）。
    if ($all -notmatch ':\s*base\(new string\[\][^\r\n]*default\(T\)[^\r\n]*default\(int\?\)\)') { return @('Square の : base(…) が戻っていない') }
    # 多次元の配列の初期化子と要素、ほかのアセンブリの列挙型の配列、箱の中のフィールド、初期化子つきの stackalloc。
    $initialized = Get-MethodText $all 'Initialized'
    if (-not $initialized) { return @('Initialized が無い') }
    foreach ($shape in @('new int\[3, 2\] \{ \{ 1, 2 \}', 'new byte\[2, 2, 2\] \{', '\w+\[2, 1\]', 'new DayOfWeek\[\] \{', '\)boxed\)\.Value', 'stackalloc int\[4\] \{ 7, 0, 9, ')) {
        if ($initialized -notmatch $shape) { return @("Initialized に $shape が無い") }
    }
    if ($initialized -match '\.Get\(|IL_[0-9a-f]{4}:') { return @('Initialized が戻っていない') }
    # 入れ子のオブジェクト初期化子（TUnit の生成コードの形）と、required のメンバー（.NET だけ）。代入の並びにしない。
    $nested = Get-MethodText $all 'Nested'
    if (-not $nested) { return @('Nested が無い') }
    if ([regex]::Matches($nested, 'new Node \{').Count -ne 3) { return @('Nested の初期化子が 3 つでない') }
    $required = Get-MethodText $all 'Required'
    if ($required -and $required -match '\.Name = ') { return @('Required の初期化子が戻っていない') }
    # 受け手の鎖の根だけが null になりうる `?.`（値型のフィールドとプロパティを通る。`?? 既定` と一緒）。
    $chained = Get-MethodText $all 'Chained'
    if (-not $chained) { return @('Chained が無い') }
    foreach ($shape in @('\?\.Offset\.X \?\? 0', '\]\?\.Corner\.Y \?\? -1', 'values\?\.Length', '\?\.Corner\.X \?\? 7')) {
        if ($chained -notmatch $shape) { return @("Chained に $shape が無い") }
    }
    # 受け手が Nullable<T> の `?.`（HasValue と GetValueOrDefault の `?:` のままにしない）。鎖の続きとラムダの中も。
    $lifted = Get-MethodText $all 'Lifted'
    if (-not $lifted) { return @('Lifted が無い') }
    foreach ($shape in @('line\?\.Width', 'line\?\.Name;', 'Bottom\?\.Twice\(\) \?\? -1', 'Bottom\?\.Start\.X', 'line\?\.Name\?\.Length')) {
        if ($lifted -notmatch $shape) { return @("Lifted に $shape が無い") }
    }
    if ($lifted -match 'HasValue') { return @('Lifted に HasValue が残っている') }
    # ほかのアセンブリの拡張メソッドの `?.`（参照先のメタデータで拡張メソッドと分かる）。
    $counted = Get-MethodText $all 'Counted'
    if (-not $counted) { return @('Counted が無い') }
    foreach ($shape in @('values\?\.ToArray', 'names\?\.FirstOrDefault')) {
        if ($counted -notmatch $shape) { return @("Counted に $shape が無い") }
    }
    $viewed = Get-MethodText $all 'Viewed'
    if (-not $viewed) { return @('Viewed が無い') }
    foreach ($shape in @('map\?\.Values\.AsEnumerable', '\?\.Sum\(\) \?\? -1')) {
        if ($viewed -notmatch $shape) { return @("Viewed に $shape が無い") }
    }
    # C# 14 の `field` を使うプロパティは、アクセサーの本体を書き、バッキング フィールドを `field` と書く（自動プロパティにしない）。
    foreach ($shape in @('return field;', 'return field \+ 1;', 'field = value', '\} = 7;', 'return field \?\? "none"')) {
        if ($all -notmatch $shape) { return @("Guarded に $shape が無い") }
    }
    if ($all -match 'string Name \{ get; \}') { return @('Guarded の Name が自動プロパティになっている') }
    return @()
}

# 見本 Flow。continue が 2 つあるループも、foreach と while に戻す（goto のままにしない）。
# 見本 TopLevel。Program.<Main>$ はメソッドで包まずにトップレベル文に戻し（D-126）、入口の <Main> と空のコンストラクターは
# 書かない。利用者が書いた Program のメンバーは partial class Program に残す。
function Test-TopLevelShape([string]$Name, [string]$Folder) {
    if ($Name -ne 'TopLevel') { return @() }
    $all = (Get-ChildItem $Folder -Filter *.cs -Recurse | ForEach-Object { [IO.File]::ReadAllText($_.FullName) }) -join "`n"
    if ($all -match '_Main__|_Main_\(|<Main>') { return @('<Main>$ か <Main> がメソッドのまま') }
    if ($all -notmatch '(?m)^int total = 0;' -or $all -notmatch '(?m)^await Task\.Delay\(1\);' -or $all -notmatch '(?m)^return ') { return @('トップレベル文に戻っていない') }
    foreach ($shape in 'partial class Program', 'const string Version', 'int Twice\(int x\)', 'void Bump\(\)', 'x => x \+ total') {
        if ($all -notmatch $shape) { return @("$shape が無い") }
    }
    if ($all -match 'public Program\(\)') { return @('空のコンストラクターを書いている') }
    return @()
}

function Test-FlowShape([string]$Name, [string]$Folder) {
    if ($Name -ne 'Flow') { return @() }
    $all = (Get-ChildItem $Folder -Filter *.cs -Recurse | ForEach-Object { [IO.File]::ReadAllText($_.FullName) }) -join "`n"
    $body = Get-MethodText $all 'Skipping'
    if (-not $body) { return @('Skipping が無い') }
    if ($body -match '\bgoto\b|\?\.Dispose' -or $body -notmatch 'foreach\s*\('-or $body -notmatch 'while\s*\(') { return @('Skipping のループが foreach と while に戻っていない') }
    # 等しいかだけで分ける switch 式は、switch に戻す（goto と `if (1 == 0)` の印のままにしない）。
    # タプルの分解の foreach は `foreach (var (a, b) in …)` に戻す（MoveNext の while のままにしない）。
    $pairs = Get-MethodText $all 'Pairs'
    if (-not $pairs) { return @('Pairs が無い') }
    if (@([regex]::Matches($pairs, 'foreach \(var \(')).Count -ne 3 -or $pairs -match 'MoveNext|foreach \(var \(_, _\)') { return @('Pairs の分解の foreach が戻っていない') }
    # Deconstruct を持つ型の分解の foreach と、値型のオブジェクト初期化子。
    $areas = Get-MethodText $all 'Areas'
    if (-not $areas) { return @('Areas が無い') }
    if ($areas -notmatch 'foreach \(var \(' -or $areas -match 'Deconstruct|MoveNext') { return @('Areas の分解の foreach が戻っていない') }
    if ($areas -notmatch 'new Program\.Key \{|new Key \{') { return @('Areas の値型の初期化子が戻っていない') }
    # 文字列の foreach は foreach に戻す（for と s[i] と Debug の写しのままにしない）。
    $vowels = Get-MethodText $all 'Vowels'
    if (-not $vowels) { return @('Vowels が無い') }
    if ($vowels -notmatch 'foreach \(char \w+ in text\)' -or $vowels -match '\bfor \(') { return @('Vowels が foreach に戻っていない') }
    # 捕まえないローカル関数は、外のメソッドの中に書く（D-123。`_Compute_g__`のメソッドを残さない）。捕まえるもの（Offset）は残る。
    $compute = Get-MethodText $all 'Compute'
    if (-not $compute) { return @('Compute が無い') }
    foreach ($shape in @('int Twice\(int x\)', 'int Fact\(int x\)', 'static int Square\(int x\)', 'int Scale\(int x\)', 'int Both\(int x\)', '\(Square\)')) {
        if ($compute -notmatch $shape) { return @("Compute に $shape が無い") }
    }
    if ($all -match '_Compute_g__(Twice|Fact|Square|Scale|Both)') { return @('Compute のローカル関数が型のメソッドのまま') }
    # 捕まえるローカル関数のうち、表示用のクラスのメソッドになるもの（デリゲートにする、ラムダと共有する）は、外のメソッドの
    # 中に書く（D-123 の 2 版）。ジェネリックなメソッドの中のもの（Pick）は、まだ戻さない。
    foreach ($pair in @(@('Bumped', 'void Bump\(\)'), @('Bumped', 'int Times\(int x\)'), @('Looped', 'int Read\(\)'), @('Sectioned', 'int Add\(int x\)'), @('Scopes', 'void Accumulate\(\)'))) {
        $body = Get-MethodText $all $pair[0]
        if (-not $body) { return @("$($pair[0]) が無い") }
        if ($body -notmatch $pair[1]) { return @("$($pair[0]) に $($pair[1]) が無い") }
    }
    if ($all -match '_(Bumped|Looped|Sectioned|Scopes)_g__') { return @('捕まえるローカル関数が表示用のクラスのメソッドのまま') }
    # 構造体の表示用のクラスを ref で受けるもの（段 2）も、外のメソッドの中に書く。構造体の型と ref の引数を残さない。
    foreach ($pair in @(@('Shifted', 'int Offset\(int x\)'), @('Totals', 'void Add\(int x\)'), @('Scoped', 'int Twice\(int x\)'), @('TwoScopes', 'void Acc\(int x\)'), @('Visited', 'bool Seen\(\)'), @('Named', 'void Set\(\)'), @('SameParameter', 'int AddTo\(int x\)'), @('Ordered', 'int Bump\(\)'), @('Switched', 'int Plus\(int x\)'))) {
        $body = Get-MethodText $all $pair[0]
        if (-not $body) { return @("$($pair[0]) が無い") }
        if ($body -notmatch $pair[1]) { return @("$($pair[0]) に $($pair[1]) が無い") }
    }
    if ($all -match 'ref Calculator\.__c__DisplayClass|_(Shifted|Totals|Scoped|TwoScopes|Visited|Named|SameParameter|Ordered|Switched)_g__') { return @('構造体の表示用のクラスを受けるローカル関数が残っている') }
    # 名前の重なる外のメソッド（オーバーロード）のローカル関数も、それぞれの版の中に書く（3 つの版に Flag）。
    if ($all -match '_Over_g__') { return @('オーバーロードのローカル関数が型のメソッドのまま') }
    if ([regex]::Matches($all, 'int Flag\(').Count -lt 3) { return @('Over の 3 つの版に Flag が無い') }
    # 範囲で分ける switch は、関係パターンの case に戻す。
    foreach ($name in 'Rotation', 'HexDigit') {
        $switch = Get-MethodText $all $name
        if (-not $switch) { return @("$name が無い") }
        if ($switch -match '\bgoto\b' -or $switch -notmatch 'case (<=|>=)') { return @("$name が範囲の switch に戻っていない") }
    }
    foreach ($name in 'Dpi', 'Kind') {
        $switch = Get-MethodText $all $name
        if (-not $switch) { return @("$name が無い") }
        if ($switch -match '\bgoto\b|1 == 0' -or $switch -notmatch 'switch') { return @("$name が switch に戻っていない") }
    }
    return @()
}

# IL の比べ（tools/decompile-measure）。無ければビルドする。
$measure = Join-Path $root 'target\decompile-measure\decompile-measure.exe'
$ErrorActionPreference = 'Continue'
& dotnet build (Join-Path $root 'tools\decompile-measure\decompile-measure.csproj') -c Release -o (Split-Path $measure) -nologo -v q 2>&1 | Out-Null
$ErrorActionPreference = 'Stop'

# 元と作り直しの IL を比べ、違うメソッドの数を返す（-ShowIl なら中身も出す）。
function Get-IlDifferences([string]$Original, [string]$Rebuilt) {
    if (-not (Test-Path $measure) -or -not (Test-Path $Rebuilt)) { return '-' }
    $ErrorActionPreference = 'Continue'
    $lines = @(& $measure --il-diff $Original $Rebuilt $(if ($ShowIl) { '--show' }) 2>$null)
    $ErrorActionPreference = 'Stop'
    if ($ShowIl) { $lines | ForEach-Object { Write-Host "          $_" } }
    return @($lines | Where-Object { $_ -like 'DIFF *' }).Count
}

function Invoke-Build([string]$Folder, [string]$Configuration, [string]$Output) {
    $ErrorActionPreference = 'Continue'
    $log = & dotnet build $Folder -c $Configuration -o $Output -nologo -v q 2>&1 | Out-String
    $ErrorActionPreference = 'Stop'
    return @{ Ok = ($LASTEXITCODE -eq 0); Log = $log }
}

if ($Library) {
    $dll = Join-Path $env:USERPROFILE '.nuget\packages\newtonsoft.json\13.0.3\lib\netstandard2.0\Newtonsoft.Json.dll'
    if (-not (Test-Path $dll)) { throw "Newtonsoft.Json 13.0.3 が NuGet のキャッシュにありません: $dll" }
    $work = Join-Path ([IO.Path]::GetTempPath()) 'netdbg-roundtrip\Library-Newtonsoft.Json'
    if (Test-Path $work) { Remove-Item -Recurse -Force $work }
    $decompiled = Join-Path $work 'decompiled'
    $summary = & $Exe --decompile $dll $decompiled
    $fallback = @(Get-ChildItem $decompiled -Filter *.cs -Recurse | Select-String -Pattern 'C# に戻せないので').Count
    New-Project $decompiled 'Newtonsoft.Json' 'netstandard2.0'
    $text = [IO.File]::ReadAllText((Join-Path $decompiled 'Newtonsoft.Json.csproj')).Replace('<OutputType>Exe</OutputType>', '<OutputType>Library</OutputType>')
    [IO.File]::WriteAllText((Join-Path $decompiled 'Newtonsoft.Json.csproj'), $text)
    $rebuilt = Invoke-Build $decompiled 'Release' (Join-Path $work 'decompiled-bin')
    $errors = @([regex]::Matches($rebuilt.Log, '(\S+\.cs)\((\d+),\d+\): error (CS\d+): ([^\[\r\n]*)') | ForEach-Object { "$([IO.Path]::GetFileName($_.Groups[1].Value))($($_.Groups[2].Value)): $($_.Groups[3].Value) $($_.Groups[4].Value.Trim())" } | Sort-Object -Unique)
    $il = Get-IlDifferences $dll (Join-Path $work 'decompiled-bin\Newtonsoft.Json.dll')
    Write-Host "  Newtonsoft.Json: IL に落ちたメソッド $fallback、ビルドのエラー $($errors.Count)、IL の違うメソッド $il  ($summary)"
    $errors | Select-Object -First 15 | ForEach-Object { Write-Host "          $_" }
    exit 0
}

$samples = Get-ChildItem (Join-Path $PSScriptRoot 'samples') -Directory | Where-Object { -not $Sample -or $_.Name -eq $Sample }
foreach ($s in $samples) {
    foreach ($tfm in 'net10.0', 'net48') {
        foreach ($configuration in 'Debug', 'Release') {
            $label = "$($s.Name) $tfm $configuration"
            $work = Join-Path ([IO.Path]::GetTempPath()) "netdbg-roundtrip\$($s.Name)-$tfm-$configuration"
            if (Test-Path $work) { Remove-Item -Recurse -Force $work }
            $original = Join-Path $work 'original'
            $decompiled = Join-Path $work 'decompiled'
            New-Item -ItemType Directory -Force $original | Out-Null
            Copy-Item (Join-Path $s.FullName '*.cs') $original
            New-Project $original $s.Name $tfm
            $built = Invoke-Build $original $configuration (Join-Path $work 'original-bin')
            if (-not $built.Ok) {
                Write-Host "  FAIL  ${label}: 見本をビルドできない`n$($built.Log)" -ForegroundColor Red
                $failures++
                continue
            }
            $assembly = Join-Path $work "original-bin\$($s.Name).$(if ($tfm -eq 'net48') { 'exe' } else { 'dll' })"
            $summary = & $Exe --decompile $assembly $decompiled
            $fallback = @(Select-String -Path (Join-Path $decompiled '*.cs') -Pattern 'C# に戻せないので' -ErrorAction SilentlyContinue).Count
            New-Project $decompiled "$($s.Name)" $tfm
            $rebuilt = Invoke-Build $decompiled $configuration (Join-Path $work 'decompiled-bin')
            $errors = @([regex]::Matches($rebuilt.Log, '(\S+\.cs)\((\d+),\d+\): error (CS\d+): ([^\[\r\n]*)') | ForEach-Object { "$([IO.Path]::GetFileName($_.Groups[1].Value))($($_.Groups[2].Value)): $($_.Groups[3].Value) $($_.Groups[4].Value.Trim())" } | Sort-Object -Unique)
            $same = $false
            if ($rebuilt.Ok) {
                $ErrorActionPreference = 'Continue'
                $expected = (& (Join-Path $work "original-bin\$($s.Name).exe") 2>&1) -join "`n"
                $actual = (& (Join-Path $work "decompiled-bin\$($s.Name).exe") 2>&1) -join "`n"
                $ErrorActionPreference = 'Stop'
                $same = $expected -eq $actual
            }
            $shape = @(Test-UsingShape $s.Name $decompiled) + @(Test-LambdaShape $s.Name $decompiled) + @(Test-SugarShape $s.Name $decompiled) + @(Test-FlowShape $s.Name $decompiled) + @(Test-AsyncShape $s.Name $decompiled) + @(Test-NamesShape $s.Name $decompiled) + @(Test-ExpressionsShape $s.Name $decompiled) + @(Test-TopLevelShape $s.Name $decompiled)
            $ext = if ($tfm -eq 'net48') { 'exe' } else { 'dll' }
            $il = if ($rebuilt.Ok) { Get-IlDifferences $assembly (Join-Path $work "decompiled-bin\$($s.Name).$ext") } else { '-' }
            $ok = $rebuilt.Ok -and $same -and $fallback -eq 0 -and $shape.Count -eq 0
            $line = "${label}: IL に落ちたメソッド $fallback、ビルドのエラー $($errors.Count)、出力 $(if ($same) { '同じ' } elseif ($rebuilt.Ok) { '違う' } else { '-' })、IL の違うメソッド $il  ($summary)"
            if ($ok) {
                Write-Host "  ok    $line"
            } else {
                Write-Host "  FAIL  $line" -ForegroundColor Red
                $shape | ForEach-Object { Write-Host "          $_" }
                $errors | Select-Object -First 15 | ForEach-Object { Write-Host "          $_" }
                if ($rebuilt.Ok -and -not $same) {
                    Write-Host "          もと: $($expected -replace "`n", ' | ')"
                    Write-Host "          戻し: $($actual -replace "`n", ' | ')"
                }
                $failures++
            }
        }
    }
}
Write-Host ''
Write-Host "$failures 件の失敗 (作業フォルダー: $(Join-Path ([IO.Path]::GetTempPath()) 'netdbg-roundtrip'))"
if ($failures -gt 0) { exit 1 }
