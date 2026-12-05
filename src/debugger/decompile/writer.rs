//! 型とメンバーを、ソースのファイルに書く。メソッドの本体は C# で書き（`csharp.rs`）、戻せなければ IL で書く（`ilview.rs`）。

use super::ast::{Expr, StmtKind};
use super::body;
use super::decl::{Event, Property, TypeKind};
use super::names::{Generics, Names};
use super::{csharp, ilview, Method, Text};
use crate::debugger::metadata::{FIELD, METHOD_DEF, TYPE_DEF};
use std::collections::{HashMap, HashSet};

/// メソッドの本体を書いた結果。
#[derive(Default)]
pub struct BodyMap {
    /// 系列点（IL オフセットの昇順）。
    pub points: Vec<super::Point>,
    /// ローカル変数の「番号、名前」。
    pub locals: Vec<(u32, String)>,
    /// 閉じ括弧の行に打つ系列点の IL オフセット（外した末尾の `return;`）。
    pub end: Vec<u32>,
    /// 式の中にラムダとして書いたメソッド。
    pub lambdas: Vec<InlinedLambda>,
    /// 変数に戻した表示用のクラス（型の行）。
    pub classes: Vec<u32>,
    /// 本体の中で見える名前（引数とローカル変数）。ローカル関数の本体を書くときの、外側の名前（`csharp::Scope::outer`）。
    pub visible: Vec<String>,
}

/// 式の中にラムダとして書いたメソッド 1 つ: 行、系列点（ラムダを書いた文の行）、ローカル変数の名前。
#[derive(Default)]
pub struct InlinedLambda {
    pub row: u32,
    pub points: Vec<super::Point>,
    pub locals: Vec<(u32, String)>,
    /// async のローカル関数の本体（MoveNext）なら、待つ所と kickoff（`Method::awaits`、`Method::kickoff`）。
    pub awaits: Vec<(u32, u32)>,
    pub kickoff: Option<u32>,
}

/// モジュール 1 つ分を書く文脈。書いたメソッドの系列点を `methods` に集める。
pub struct ModuleWriter<'a> {
    pub names: &'a Names<'a>,
    /// PE の像（ファイルの並び）。
    pub image: &'a [u8],
    /// 型の行 → 入れ子の型の行。
    pub nested: HashMap<u32, Vec<u32>>,
    pub methods: Vec<Method>,
    /// 書いたメソッドの行。
    pub written: HashSet<u32>,
    /// ラムダとして式の中に書いたメソッドの行（宣言は書かない）。
    pub inlined: HashSet<u32>,
    /// 変数に戻した表示用のクラスの行（自分のラムダを持たない外側のクラスも、型として書かない）。
    pub lifted_classes: HashSet<u32>,
    /// コンストラクターの行 → フィールドの宣言に移した、本体の頭の文の数。
    pub moved: HashMap<u32, usize>,
    /// コンストラクターの行 → フィールドの宣言の行に打つ系列点（移した初期化子の分）。
    pub initializer_points: HashMap<u32, Vec<super::Point>>,
    /// 外のメソッドの中に書くローカル関数（D-123）: ローカル関数の行 → 外のメソッドと名前。型を書く前に決める。
    pub local_functions: HashMap<u32, super::locals::LocalFunction>,
    /// 同じ表の、ローカル関数の行 → 名前（呼ぶ所の書き方。`csharp::Scope`）。
    pub local_names: HashMap<u32, String>,
    /// いま書いているローカル関数の外のメソッドで見える名前（`csharp::Scope::outer`）。ローカル関数でなければ空。
    pub outer_names: Vec<String>,
    /// トップレベル文に戻した `Program` の型の行（D-126）。残りのメンバーは `partial class Program` に書く。
    pub top_level: Option<u32>,
    /// トップレベル文の `Program` で書かないメソッド（`<Main>$`、入口の `<Main>`、空の既定のコンストラクター）。
    pub top_level_hidden: HashSet<u32>,
}

/// フィールドの初期化子 1 つ: フィールドの行、値、コンストラクターごとの系列点の IL オフセット。
struct Initializer {
    field: u32,
    value: super::ast::Expr,
    offsets: Vec<(u32, Vec<u32>)>,
}

impl ModuleWriter<'_> {
    /// 型 1 つ（入れ子の型を含む）を書く。
    pub fn write_type(&mut self, row: u32, depth: usize, text: &mut Text) {
        let names = self.names;
        let kind = names.type_kind(row);
        if kind == TypeKind::Delegate {
            text.line(depth, &names.delegate_declaration(row));
            return;
        }
        if depth == 0 && kind == TypeKind::Class && self.top_level.is_none() {
            if let Some(main) = top_level_main(names, row).filter(|&main| self.writes_as_statements(main)) {
                self.write_top_level(row, main, text);
                return;
            }
        }
        let mut header = names.type_header(row);
        if self.top_level == Some(row) {
            header = header.replacen("class ", "partial class ", 1);
        }
        text.line(depth, &header);
        text.line(depth, "{");
        let generics = Generics { types: names.type_generics(row), methods: Vec::new() };
        self.register_local_functions(row);
        // record にコンパイラが作るメンバー（D-126）。
        let synthesized: HashSet<u32> = names.record_members(row).into_iter().collect();
        self.written.extend(&synthesized);
        let properties: Vec<Property> = names.properties(row).into_iter().filter(|p| !p.getter.is_some_and(|g| synthesized.contains(&g))).collect();
        let events = names.events(row);
        // アクセサーは、プロパティとイベントの宣言の中に書く。
        let accessors: HashSet<u32> = properties.iter().flat_map(|p| p.getter.into_iter().chain(p.setter)).chain(events.iter().flat_map(|e| e.add.into_iter().chain(e.remove))).collect();
        // 自動プロパティのバッキング フィールドと、フィールドのようなイベントのデリゲートは、宣言に含まれるので書かない。
        let hidden: HashSet<u32> = properties.iter().filter_map(|p| names.field_backed(row, p)).chain(events.iter().filter_map(|e| e.backing_field)).collect();
        let mut first = true;
        let separate = |text: &mut Text, first: &mut bool| {
            if !*first {
                text.blank();
            }
            *first = false;
        };
        // コンストラクターの頭の、フィールドの初期化子（`count = 3;`）は、フィールドの宣言に戻す（`int count = 3;`）。
        // 自動プロパティの裏のフィールドの初期化子は、プロパティの宣言に書く（`{ get; } = new List<object>();`）。宣言を
        // 書かないほかのフィールド（イベントの裏）の初期化子は、動かさない。
        let event_fields: HashSet<u32> = events.iter().filter_map(|e| e.backing_field).collect();
        let initializers = if kind == TypeKind::Class { self.field_initializers(row, &event_fields) } else { Vec::new() };
        first &= !self.write_fields(row, kind, &generics, &hidden, &initializers, depth + 1, text);
        for event in &events {
            separate(text, &mut first);
            self.write_event(event, kind, &generics, depth + 1, text);
        }
        for property in &properties {
            separate(text, &mut first);
            match names.backing_field(row, property) {
                Some(backing) => {
                    let init = initializers.iter().find(|i| i.field == backing);
                    let value = init.map(|init| self.initializer_text(init, &generics));
                    let line = self.write_auto_property(property, kind, &generics, value.as_deref(), depth + 1, text);
                    if let Some(init) = init {
                        self.initializer_line(init, line);
                    }
                }
                None => {
                    // `field` を使うプロパティ（C# 14）の初期化子は、閉じ括弧のあと（`} = 値;`）。
                    let init = names.field_backed(row, property).and_then(|backing| initializers.iter().find(|i| i.field == backing));
                    let value = init.map(|init| self.initializer_text(init, &generics));
                    let line = self.write_property(property, kind, &generics, value.as_deref(), depth + 1, text);
                    if let Some(init) = init {
                        self.initializer_line(init, line);
                    }
                }
            }
        }
        // コンパイラの作るインライン配列の補助（`<PrivateImplementationDetails>.InlineArrayElementRef` など）は書かない。
        // コレクション式は `[…]` に戻し（`inline_arrays.rs`）、ビルドし直すとコンパイラが作り直す（書くと `ref` を返す形が
        // コンパイルできない。CS8329、CS8150）。
        let private_details = names.md.string(names.md.cell(TYPE_DEF, row, 1)).starts_with("<PrivateImplementationDetails>");
        // トップレベル文に戻せない `<Main>$`（async に戻せなかった kickoff）は、ふつうの `Main` として書き、それを待つ入口の
        // `<Main>` は書かない（コンパイラが作り直す）。
        let plain_main = top_level_main(names, row).filter(|_| self.top_level != Some(row));
        let entry_wrappers: Vec<u32> = match plain_main {
            Some(_) => names.md.child_rows(TYPE_DEF, row, 5, METHOD_DEF).filter(|&m| names.md.string(names.md.cell(METHOD_DEF, m, 3)) == "<Main>").collect(),
            None => Vec::new(),
        };
        let methods: Vec<u32> = names
            .md
            .child_rows(TYPE_DEF, row, 5, METHOD_DEF)
            .filter(|m| !accessors.contains(m) && !self.local_functions.contains_key(m) && !self.top_level_hidden.contains(m) && !entry_wrappers.contains(m) && !synthesized.contains(m))
            .filter(|&m| !(private_details && names.md.string(names.md.cell(METHOD_DEF, m, 3)).starts_with("InlineArray")))
            .collect();
        for method in methods {
            // 前のメソッドの中にラムダとして書いたもの。
            if self.inlined.contains(&method) {
                continue;
            } // 中身をすべてフィールドの初期化子に移した静的コンストラクター（系列点は、フィールドの行）。
            if self.moved.get(&method) == Some(&usize::MAX) {
                let points = self.initializer_points.remove(&method).unwrap_or_default();
                self.written.insert(method);
                self.methods.push(Method { row: method, document: 0, points, locals: Vec::new(), ..Default::default() });
                continue;
            }
            separate(text, &mut first);
            let generics = Generics { types: generics.types.clone(), methods: names.method_generics(method) };
            let pointer_locals = body::read(self.image, names.md.cell(METHOD_DEF, method, 0)).is_ok_and(|b| uses_pointers(names, &b));
            let mut header = names.method_header(method, kind, &generics, pointer_locals);
            if plain_main == Some(method) {
                header = header.replacen("_Main__(", "Main(", 1);
            }
            self.write_member(method, &header, &generics, depth + 1, text);
        }
        // 配列の初期化子のデータの器（`__StaticArrayInitTypeSize=16`）は、初期化子を戻したので書かない。
        // ラムダをすべて式の中に書いた `<>c` と表示用のクラス（ラムダの入れ物）も書かない。
        let inner: Vec<u32> = self
            .nested
            .get(&row)
            .into_iter()
            .flatten()
            .copied()
            .filter(|&n| !names.md.string(names.md.cell(TYPE_DEF, n, 1)).starts_with("__StaticArrayInitTypeSize=") && !self.only_lambdas(n) && !is_extension_group(names.md.string(names.md.cell(TYPE_DEF, n, 1))))
            .collect();
        for inner in inner {
            separate(text, &mut first);
            self.write_type(inner, depth + 1, text);
        }
        text.line(depth, "}");
    }

    /// 型のローカル関数を、メンバーを書く前に決める（外のメソッドより行が前のものも、メンバーとして書かない）。2 度目は何もしない
    /// （トップレベル文の `Program` は、文を書く前と `partial class` を書くときの 2 度来る）。
    fn register_local_functions(&mut self, row: u32) {
        let names = self.names;
        for (function, local) in super::locals::local_functions(names, self.image, row, &self.nested) {
            if self.local_functions.contains_key(&function) {
                continue;
            }
            self.local_names.insert(function, local.name.clone());
            names.add_local_function(function, local.container, &local.name);
            self.local_functions.insert(function, local);
        }
    }

    /// `<Main>$` の本体を文として書けるか。`Task` を返すのは async のときだけで、async / await に戻せなかったもの（`await foreach`
    /// など。kickoff と状態機械のまま）は、`return builder.Task;` がトップレベル文に書けない（CS0029）。
    fn writes_as_statements(&self, main: u32) -> bool {
        let Some(sig) = self.names.method_def_sig(main) else { return false };
        if sig.ret.is_void() || *sig.ret.unmodified() == super::sig::Ty::I4 {
            return true;
        }
        body::read(self.image, self.names.md.cell(METHOD_DEF, main, 0)).is_ok_and(|body| csharp::prepare_async(self.names, self.image, main, &body).is_some())
    }

    /// トップレベル文（C# 9。D-126）: `Program.<Main>$` の本体を、メソッドで包まずにファイルの頭に書く。ローカル関数も文と
    /// して書く（`write_member` が本体の最後に並べる）。そのあと、ほかのメンバーがあれば `partial class Program` に書く。
    /// 何も無く、型が public でもなければ（コンパイラが作る `internal class Program`）、型は書かない。
    fn write_top_level(&mut self, row: u32, main: u32, text: &mut Text) {
        let names = self.names;
        self.top_level = Some(row);
        self.register_local_functions(row);
        let generics = Generics { types: Vec::new(), methods: Vec::new() };
        let pointer_locals = body::read(self.image, names.md.cell(METHOD_DEF, main, 0)).is_ok_and(|b| uses_pointers(names, &b));
        let header = names.method_header(main, TypeKind::Class, &generics, pointer_locals);
        // いったん別の Text にメソッドとして書き（1 行目が頭、2 行目が `{`、最後が `}`）、本体の行だけを字下げを 1 段戻して
        // 写す。系列点も同じだけずらす（頭と括弧の行の系列点は捨てる）。
        let start = self.methods.len();
        let mut method = Text::new();
        self.write_member(main, &header, &generics, 0, &mut method);
        let lines: Vec<&str> = method.out.split("\r\n").collect();
        let count = method.lines as usize;
        let base = text.lines;
        for line in lines.iter().take(count - 1).skip(2) {
            text.line(0, line.strip_prefix("    ").unwrap_or(line.trim_start()));
        }
        let last = method.lines;
        for written in &mut self.methods[start..] {
            written.points.retain(|p| p.line > 2 && p.line < last);
            for point in &mut written.points {
                point.line = base + point.line - 2;
                point.start_column = point.start_column.saturating_sub(4).max(1);
                point.end_column = point.end_column.saturating_sub(4).max(1);
            }
        }

        // 入口の `<Main>`（async の `<Main>$` を待つ包み）と、空の既定のコンストラクターはコンパイラが作り直す。
        self.top_level_hidden.insert(main);
        for method in names.md.child_rows(TYPE_DEF, row, 5, METHOD_DEF) {
            let name = names.md.string(names.md.cell(METHOD_DEF, method, 3));
            if name == "<Main>" || (name == ".ctor" && is_empty_constructor(names, self.image, method)) {
                self.top_level_hidden.insert(method);
                self.written.insert(method);
            }
        }
        let (out_len, lines_before, methods_before) = (text.out.len(), text.lines, self.methods.len());
        text.blank();
        self.write_type(row, 0, text);
        // 頭、`{`、`}` だけの型（と前の空行）は消す。public なら（`public partial class Program { }`。WebApplicationFactory
        // などが型を名前で使う）残す。
        let empty = text.lines - lines_before == 4 && self.methods.len() == methods_before;
        if empty && !names.type_header(row).starts_with("public ") {
            text.out.truncate(out_len);
            text.lines = lines_before;
        }
    }

    /// 型のコンストラクターの頭にある、フィールドの初期化子。基底のコンストラクターを呼ぶ（`this(…)` を呼ばない）すべての
    /// インスタンスのコンストラクターで、基底の呼び出しより前に同じ並びの「自分のフィールド = 値」があるときだけ戻す
    /// （値は、引数やローカル変数を使わないもの）。静的コンストラクターは、頭から並ぶ「自分の静的フィールド = 値」。
    /// 戻したら、コンストラクターから消す文の数を `moved` に入れる（中身がすべてなら `usize::MAX`）。
    fn field_initializers(&mut self, type_row: u32, unmovable: &HashSet<u32>) -> Vec<Initializer> {
        let names = self.names;
        let md = names.md;
        let mut instance: Option<Vec<(u32, Expr)>> = None;
        let mut per_ctor: Vec<(u32, usize, Vec<Vec<u32>>)> = Vec::new();
        let mut consistent = true;
        let mut statics = Vec::new();
        for ctor in md.child_rows(TYPE_DEF, type_row, 5, METHOD_DEF) {
            let name = md.string(md.cell(METHOD_DEF, ctor, 3));
            if name != ".ctor" && name != ".cctor" {
                continue;
            }
            let Ok(body) = body::read(self.image, md.cell(METHOD_DEF, ctor, 0)) else {
                consistent &= name != ".ctor";
                continue;
            };
            let Ok(prepared) = csharp::prepare(names, self.image, ctor, &body) else {
                consistent &= name != ".ctor";
                continue;
            };
            if name == ".cctor" {
                statics.extend(self.static_initializers(type_row, unmovable, ctor, &prepared));
                continue;
            }
            // `this(…)` を呼ぶコンストラクターには、初期化子が無い。
            let calls_this = prepared.initializer.as_ref().is_some_and(|i| matches!(&i.kind, StmtKind::Expr(Expr::Call { method, .. }) if names.owner_type_row(*method) == Some(type_row)));
            if calls_this {
                continue;
            }
            // 移せない文があれば、その手前まで（残りは、これまでどおり本体に書く）。
            let head = &prepared.statements[..prepared.before_initializer.min(prepared.statements.len())];
            let found: Vec<_> = head.iter().map_while(|s| initializer_of(names, type_row, unmovable, s, false)).collect();
            let list: Vec<(u32, Expr)> = found.iter().map(|(f, v, _)| (*f, v.clone())).collect();
            match &instance {
                None => instance = Some(list),
                Some(existing) if *existing == list => {}
                Some(_) => consistent = false,
            }
            per_ctor.push((ctor, found.len(), found.into_iter().map(|(_, _, o)| o).collect()));
        }
        let mut out = statics;
        if let (true, Some(list)) = (consistent, instance) {
            if !list.is_empty() {
                for (index, (field, value)) in list.into_iter().enumerate() {
                    let offsets = per_ctor.iter().map(|(ctor, _, offsets)| (*ctor, offsets.get(index).cloned().unwrap_or_default())).collect();
                    out.push(Initializer { field, value, offsets });
                }
                for (ctor, count, _) in per_ctor {
                    self.moved.insert(ctor, count);
                }
            }
        }
        out
    }

    /// 静的コンストラクターの頭から並ぶ「自分の静的フィールド = 値」。中身がすべてなら、コンストラクターは書かない
    /// （`moved` に `usize::MAX`）。そのとき外した末尾の `return;` の系列点は、最後のフィールドの行に打つ。
    fn static_initializers(&mut self, type_row: u32, unmovable: &HashSet<u32>, ctor: u32, prepared: &csharp::Prepared) -> Vec<Initializer> {
        let found: Vec<_> = prepared.statements.iter().map_while(|s| initializer_of(self.names, type_row, unmovable, s, true)).collect();
        if found.is_empty() {
            return Vec::new();
        }
        // 型に beforefieldinit が無ければ、元のソースに静的コンストラクターが書いてあった（初期化の時機が変わる）。中身を
        // すべて移しても、空の `static X() { }` を残す。
        const BEFORE_FIELD_INIT: u32 = 0x0010_0000;
        let before_field_init = self.names.md.cell(TYPE_DEF, type_row, 0) & BEFORE_FIELD_INIT != 0;
        let all = found.len() == prepared.statements.len() && before_field_init;
        self.moved.insert(ctor, if all { usize::MAX } else { found.len() });
        let last = found.len() - 1;
        found
            .into_iter()
            .enumerate()
            .map(|(index, (field, value, mut offsets))| {
                if all && index == last {
                    offsets.extend(&prepared.applied.end);
                }
                Initializer { field, value, offsets: vec![(ctor, offsets)] }
            })
            .collect()
    }

    /// 型が `<>c` か表示用のクラス（`<>c__DisplayClass0_0`）で、コンストラクター以外のメソッドが、すべて式の中に書いた
    /// ラムダか。
    fn only_lambdas(&self, row: u32) -> bool {
        // async / await に戻した状態機械（D-120）: MoveNext を、kickoff かラムダの本体として書いたもの。
        let md = self.names.md;
        if let Some(move_next) = md.child_rows(TYPE_DEF, row, 5, METHOD_DEF).find(|&m| md.string(md.cell(METHOD_DEF, m, 3)).ends_with("MoveNext")) {
            if self.inlined.contains(&move_next) && md.interface_names(row).iter().any(|i| i == "System.Runtime.CompilerServices.IAsyncStateMachine") {
                return true;
            }
        }
        let name = md.string(md.cell(TYPE_DEF, row, 1));
        if name != "<>c" && !name.starts_with("<>c__DisplayClass") {
            return false;
        }
        let methods: Vec<u32> = md.child_rows(TYPE_DEF, row, 5, METHOD_DEF).filter(|&m| !md.string(md.cell(METHOD_DEF, m, 3)).ends_with("ctor")).collect();
        if methods.is_empty() {
            return self.lifted_classes.contains(&row);
        }
        methods.iter().all(|m| self.inlined.contains(m))
    }

    /// フィールドの宣言を書く（初期化子があれば ` = 値;`）。データの器と、宣言に含まれる裏のフィールド（`hidden`）は書かない。
    /// 1 つでも書いたか。
    #[allow(clippy::too_many_arguments)]
    fn write_fields(&mut self, row: u32, kind: TypeKind, generics: &Generics, hidden: &HashSet<u32>, initializers: &[Initializer], depth: usize, text: &mut Text) -> bool {
        let names = self.names;
        let mut wrote = false;
        for field in names.md.child_rows(TYPE_DEF, row, 4, FIELD).filter(|&f| !names.has_data(f) && !hidden.contains(&f)) {
            let Some(declaration) = names.field_declaration(field, kind, generics) else { continue };
            wrote = true;
            match initializers.iter().find(|i| i.field == field) {
                Some(init) => {
                    let value = self.initializer_text(init, generics);
                    let line = text.line(depth, &format!("{} = {value};", declaration.trim_end_matches(';')));
                    self.initializer_line(init, line);
                }
                None => {
                    text.line(depth, &declaration);
                }
            }
        }
        wrote
    }

    /// 初期化子の値を、C# で書く（最初のコンストラクターの文脈で）。
    fn initializer_text(&self, init: &Initializer, generics: &Generics) -> String {
        let ctor = init.offsets.first().map_or(0, |(ctor, _)| *ctor);
        let scope = csharp::Scope { names: self.names, image: self.image, written: &self.written, moved: &self.moved, local_functions: &self.local_names, outer: &[] };
        csharp::expression_text(&scope, ctor, generics, &init.value)
    }

    /// 移した初期化子の系列点は、宣言の行に打つ（Roslyn の PDB と同じ）。
    fn initializer_line(&mut self, init: &Initializer, line: (u32, u32, u32)) {
        for (ctor, offsets) in &init.offsets {
            let points = self.initializer_points.entry(*ctor).or_default();
            points.extend(offsets.iter().map(|&il_offset| super::Point { il_offset, line: line.0, start_column: line.1, end_column: line.2 }));
        }
    }

    fn init_only(&self, property: &Property) -> bool {
        property.setter.is_some_and(|setter| self.names.is_init_only((METHOD_DEF as u32) << 24 | setter))
    }

    /// 自動プロパティ: `public int X { get; private set; }`（初期化子があれば ` = 値;`）。アクセサーの系列点は、その行の
    /// `get;` / `set;` に打つ。書いた行を返す。
    fn write_auto_property(&mut self, property: &Property, kind: TypeKind, generics: &Generics, initializer: Option<&str>, depth: usize, text: &mut Text) -> (u32, u32, u32) {
        let mut parts = Vec::new();
        // 書き込むアクセサーは、戻り値に modreq(IsExternalInit) があれば `init`。
        let setter = if self.init_only(property) { "init;" } else { "set;" };
        for (keyword, accessor) in [("get;", property.getter), (setter, property.setter)] {
            let Some(accessor) = accessor else { continue };
            parts.push((self.names.accessor_visibility(property, accessor).map_or_else(|| keyword.to_string(), |v| format!("{v} {keyword}")), keyword, accessor));
        }
        let head = format!("{} {{ {} }}", self.names.property_header(property, kind, generics), parts.iter().map(|(p, _, _)| p.as_str()).collect::<Vec<_>>().join(" "));
        let written = match initializer {
            Some(value) => text.line(depth, &format!("{head} = {value};")),
            None => text.line(depth, &head),
        };
        let (line, start, _) = written;
        for (part, keyword, accessor) in parts {
            let at = head.find(&format!(" {part}")).map_or(0, |i| i + 1 + part.len() - keyword.len());
            let column = start + head[..at].chars().count() as u32;
            self.methods.push(Method { row: accessor, document: 0, points: vec![super::Point { il_offset: 0, line, start_column: column, end_column: column + keyword.len() as u32 }], locals: Vec::new(), ..Default::default() });
        }
        written
    }

    /// イベント 1 つ。フィールドのようなイベントは 1 行（`public event EventHandler Changed;`。アクセサーの系列点もその行）、
    /// そうでなければ `add` / `remove` の本体を書く。
    fn write_event(&mut self, event: &Event, kind: TypeKind, generics: &Generics, depth: usize, text: &mut Text) {
        let header = self.names.event_header(event, kind, generics);
        // 本体の無いアクセサーだけのイベント（インターフェイス、abstract）は、`{ add; remove; }` と書けない（CS0073）。1 行で書く。
        let bodiless = event.add.into_iter().chain(event.remove).all(|accessor| self.names.md.cell(METHOD_DEF, accessor, 0) == 0);
        if event.backing_field.is_some() || bodiless {
            let (line, start_column, end_column) = text.line(depth, &format!("{header};"));
            for accessor in event.add.into_iter().chain(event.remove) {
                self.methods.push(Method { row: accessor, document: 0, points: vec![super::Point { il_offset: 0, line, start_column, end_column }], locals: Vec::new(), ..Default::default() });
            }
            return;
        }
        text.line(depth, &header);
        text.line(depth, "{");
        for (keyword, accessor) in [("add", event.add), ("remove", event.remove)] {
            if let Some(accessor) = accessor {
                self.write_member(accessor, keyword, generics, depth + 1, text);
            }
        }
        text.line(depth, "}");
    }

    /// プロパティ 1 つ: 頭と、`get` / `set` の本体。
    fn write_property(&mut self, property: &Property, kind: TypeKind, generics: &Generics, initializer: Option<&str>, depth: usize, text: &mut Text) -> (u32, u32, u32) {
        text.line(depth, &self.names.property_header(property, kind, generics));
        text.line(depth, "{");
        let setter = if self.init_only(property) { "init" } else { "set" };
        for (keyword, accessor) in [("get", property.getter), (setter, property.setter)] {
            let Some(accessor) = accessor else { continue };
            let header = match self.names.accessor_visibility(property, accessor) {
                Some(visibility) => format!("{visibility} {keyword}"),
                None => keyword.to_string(),
            };
            self.write_member(accessor, &header, generics, depth + 1, text);
        }
        match initializer {
            Some(value) => text.line(depth, &format!("}} = {value};")),
            None => text.line(depth, "}"),
        }
    }

    /// メソッドかアクセサー 1 つ: 頭と本体。本体は C# で書き、戻せなければ IL で書く。本体が無ければ `;`。
    fn write_member(&mut self, row: u32, header: &str, generics: &Generics, depth: usize, text: &mut Text) {
        let mut method = Method { row, document: 0, points: Vec::new(), locals: Vec::new(), ..Default::default() };
        let rva = self.names.md.cell(METHOD_DEF, row, 0);
        if rva == 0 {
            text.line(depth, &format!("{header};"));
            self.methods.push(method);
            return;
        }
        let read = body::read(self.image, rva);
        // async メソッド（D-120）: 状態機械の MoveNext を、この kickoff の本体として書けるかを、頭を書く前に決める。
        let asynced = read.as_ref().ok().and_then(|body| csharp::prepare_async(self.names, self.image, row, body));
        match &asynced {
            Some(_) => text.line(depth, &async_header(self.names, row, header, generics)),
            None => text.line(depth, header),
        };
        let mut end = Vec::new();
        let mut visible = Vec::new();
        // 本体の系列点とローカル変数を付けるメソッド（async メソッドは MoveNext。kickoff には付けない）。
        let mut body_method: Option<Method> = None;
        match read {
            Ok(body) => {
                // C# の本体は、開き括弧を自分で書く（コンストラクターの初期化子が、頭と括弧の間に入る）。
                let scope = csharp::Scope { names: self.names, image: self.image, written: &self.written, moved: &self.moved, local_functions: &self.local_names, outer: &self.outer_names };
                let map = if let Some(asynced) = asynced {
                    let machine = asynced.machine;
                    let awaits = asynced.prepared.awaits.clone();
                    // 本体の型は、状態機械の型の型引数で書く（外の型とメソッドの型引数が、同じ名前で並ぶ）。
                    let body_generics = Generics { types: self.names.type_generics(machine.type_row), methods: Vec::new() };
                    let map = csharp::write_prepared(&scope, row, asynced.prepared, &body_generics, depth + 1, text);
                    for done in std::iter::once(machine.move_next).chain(super::asyncs::set_state_machine(self.names, &machine)) {
                        self.inlined.insert(done);
                        self.written.insert(done);
                    }
                    body_method = Some(Method { row: machine.move_next, document: 0, points: Vec::new(), locals: Vec::new(), awaits, kickoff: Some(row) });
                    map
                } else {
                    match csharp::write_method_body(&scope, row, &body, generics, depth + 1, text) {
                        Ok(map) => map,
                        Err(reason) => {
                            text.line(depth, "{");
                            text.line(depth + 1, &tr!("// It cannot be turned back into C#, so it is shown as IL ({reason}).", reason = reason));
                            ilview::write_body(self.names, row, &body, generics, depth + 1, text)
                        }
                    }
                };
                visible = map.visible;
                method.points = map.points;
                method.locals = map.locals;
                end = map.end;
                self.lifted_classes.extend(map.classes);
                for InlinedLambda { row: lambda, points, locals, awaits, kickoff } in map.lambdas {
                    self.inlined.insert(lambda);
                    self.written.insert(lambda);
                    self.methods.push(Method { row: lambda, document: 0, points, locals, awaits, kickoff });
                }
            }
            Err(e) => {
                text.line(depth, "{");
                text.line(depth + 1, &tr!("// Cannot read the body: {error}", error = e));
            }
        }
        // このメソッドのローカル関数（D-123）を、本体の最後に書く。ローカル関数の中のローカル関数も、ここに並べる。
        let mut functions: Vec<(u32, String)> = self.local_functions.iter().filter(|(_, f)| f.container == row).map(|(r, f)| (*r, f.name.clone())).collect();
        functions.sort();
        // ローカル関数の本体では、外のメソッドの引数とローカル変数が見える（同じ名前のメンバーは `this.` を残す）。
        let saved = std::mem::replace(&mut self.outer_names, visible);
        for (function, name) in functions {
            let function_generics = Generics { types: generics.types.clone(), methods: Vec::new() };
            let pointer_locals = super::body::read(self.image, self.names.md.cell(METHOD_DEF, function, 0)).is_ok_and(|b| uses_pointers(self.names, &b));
            // 本体の中に書いたもの（変数を捕まえるもの。D-123 の 2 版）は、もう書いてある。
            if self.written.contains(&function) {
                continue;
            }
            let Some(header) = self.names.local_function_header(function, &name, &function_generics, pointer_locals, None) else { continue };
            text.line(0, "");
            self.write_member(function, &header, &function_generics, depth + 1, text);
        }
        self.outer_names = saved;
        let (line, start_column, end_column) = text.line(depth, "}");
        // 外した末尾の `return;` の系列点は、閉じ括弧の行に打つ（Visual Studio と同じ所で止まれる）。
        for il_offset in end {
            method.points.push(super::Point { il_offset, line, start_column, end_column });
        }
        method.points.extend(self.initializer_points.remove(&row).unwrap_or_default());
        method.points.sort_by_key(|p| p.il_offset);
        self.written.insert(row);
        // async メソッドは、書いた本体の系列点とローカル変数が MoveNext のもの。kickoff には系列点を付けない（本物の PDB と
        // 同じ。ステップは Start を通って MoveNext に入る）。
        if let Some(mut body) = body_method {
            body.points = std::mem::take(&mut method.points);
            body.locals = std::mem::take(&mut method.locals);
            self.methods.push(body);
        }
        self.methods.push(method);
    }
}

/// トップレベル文の `Program`（名前空間の無い `Program` で、静的な `<Main>$` を持つ）なら、`<Main>$` の行。
fn top_level_main(names: &Names, row: u32) -> Option<u32> {
    const STATIC: u32 = 0x10;
    let md = names.md;
    if md.string(md.cell(TYPE_DEF, row, 1)) != "Program" || !md.string(md.cell(TYPE_DEF, row, 2)).is_empty() {
        return None;
    }
    md.child_rows(TYPE_DEF, row, 5, METHOD_DEF).find(|&m| md.string(md.cell(METHOD_DEF, m, 3)) == "<Main>$" && md.cell(METHOD_DEF, m, 2) & STATIC != 0)
}

/// 引数の無い、基底のコンストラクターを呼ぶだけのコンストラクター（`ldarg.0; call .ctor; [nop;] ret`）。
fn is_empty_constructor(names: &Names, image: &[u8], row: u32) -> bool {
    let Some(sig) = names.method_def_sig(row) else { return false };
    if !sig.params.is_empty() {
        return false;
    }
    let Ok(body) = body::read(image, names.md.cell(METHOD_DEF, row, 0)) else { return false };
    match body.code {
        [0x02, 0x28, _, _, _, _, rest @ ..] => matches!(rest.split_last(), Some((0x2A, nops)) if nops.iter().all(|&b| b == 0x00)),
        _ => false,
    }
}

/// async メソッドの頭: 戻り値の型の前に `async` を足す（`public static async Task<int> Add(int a, int b)`）。
pub(super) fn async_header(names: &Names, row: u32, header: &str, generics: &Generics) -> String {
    let Some(sig) = names.method_def_sig(row) else { return header.to_string() };
    let ret = names.ty(&sig.ret, generics);
    // 修飾子（キーワード）のあとの、最初の戻り値の型。明示的なインターフェイスの実装は、頭が戻り値の型。
    match header.find(&format!("{ret} ")) {
        Some(at) => format!("{}async {}", &header[..at], &header[at..]),
        None => header.to_string(),
    }
}

/// 文が、フィールドの初期化子に移せる代入（自分の型の、静的なら静的・インスタンスなら `this` の、`unmovable` でない
/// フィールドへの、引数やローカル変数を使わない値の代入）なら、フィールドの行、値、系列点の IL オフセット。
fn initializer_of(names: &Names, type_row: u32, unmovable: &HashSet<u32>, stmt: &super::ast::Stmt, statik: bool) -> Option<(u32, Expr, Vec<u32>)> {
    let StmtKind::Assign(Expr::Field { target, token }, value) = &stmt.kind else { return None };
    let row = *token & 0x00FF_FFFF;
    let own = (*token >> 24) as usize == FIELD && names.md.field_declaration(row).is_some_and(|(owner, _)| owner == type_row);
    let receiver = match target.as_deref() {
        None => statik,
        Some(t) => !statik && *t == Expr::Arg(0),
    };
    (own && receiver && !unmovable.contains(&row) && csharp::is_initializer_value(value)).then(|| (row, value.clone(), stmt.il.iter().chain(&stmt.merged).copied().collect()))
}

/// C# 14 の拡張ブロックの、コンパイラの作る印の型（`<G>$…`）。本体は外側のクラスの静的なメソッドにあるので、書かない。
fn is_extension_group(name: &str) -> bool {
    name.starts_with("<G>$") || name.starts_with("<M>$")
}

/// 本体がポインターを使うか（`unsafe` が要る）: ローカル変数にポインターの型があるか、`localloc` を `dup` で使い回す
/// （Release で、ポインターを変数に入れずに使う。戻した C# では `byte*` の一時変数になる）。
fn uses_pointers(names: &Names, body: &body::MethodBody) -> bool {
    if names.local_types(body.local_signature).iter().any(|t| t.has_pointer()) {
        return true;
    }
    let code: Vec<_> = crate::debugger::il::instructions(body.code).collect();
    // ポインターのフィールドと、ポインターを受け渡しする呼び出し。`(T*)&x`（ローカル変数か引数のアドレスをポインターにする）。
    let pointer_member = code.iter().any(|c| match (c.op.name, &c.value) {
        ("ldfld" | "ldsfld" | "stfld" | "stsfld" | "ldflda" | "ldsflda", crate::debugger::il::Value::Token(token)) => super::build::field_type(names, *token).is_some_and(|t| t.has_pointer()),
        ("call" | "callvirt" | "newobj", crate::debugger::il::Value::Token(token)) => {
            names.method_sig(*token).is_some_and(|s| s.ret.has_pointer() || s.params.iter().any(|t| t.has_pointer()) && !names.method_owner(*token).is_some_and(|o| names.is_system_generic(o, "Span`1") || names.is_system_generic(o, "ReadOnlySpan`1")))
        }
        _ => false,
    });
    let address = code.windows(2).any(|pair| matches!(pair[0].op.name, "ldloca" | "ldloca.s" | "ldarga" | "ldarga.s") && matches!(pair[1].op.name, "conv.u" | "conv.i"));
    if pointer_member || address {
        return true;
    }
    code.windows(2).any(|pair| pair[0].op.name == "localloc" && pair[1].op.name == "dup")
}
