//! 文と式の木を、C# として書く。演算子の優先順位に合わせて括弧を付け、系列点を打つ行（文の行、`if` / `while` の行、
//! `do` の終わりの `while` の行）を記録する。

use super::assigned::Var;
use super::ast::{BinOp, Case, CmpOp, Expr, Part, Stmt, StmtKind};
use super::body::{self, MethodBody};
use super::build::{self, temp_name};
use super::decl::{char_literal, float_literal};
use super::flow;
use super::ilview;
use super::names::{ident, string_literal, Generics, Names};
use super::sig::Ty;
use super::structure;
use super::sugar;
use super::writer::{BodyMap, InlinedLambda};
use super::{Point, Text, MARK};
use crate::debugger::il::{self, Instruction};
use crate::debugger::metadata::{METHOD_DEF, TYPE_DEF};
use std::collections::{BTreeMap, HashMap, HashSet};

mod lambdas;
use lambdas::PendingLambda;

/// 演算子の優先順位（大きいほど強い）。
mod precedence {
    pub const ASSIGN: u8 = 1;
    pub const CONDITIONAL: u8 = 2;
    pub const COALESCE: u8 = 3;
    pub const OR_ELSE: u8 = 4;
    pub const AND_ALSO: u8 = 5;
    pub const BIT_OR: u8 = 6;
    pub const BIT_XOR: u8 = 7;
    pub const BIT_AND: u8 = 8;
    pub const EQUALITY: u8 = 9;
    pub const RELATIONAL: u8 = 10;
    pub const SHIFT: u8 = 11;
    pub const ADDITIVE: u8 = 12;
    pub const MULTIPLICATIVE: u8 = 13;
    pub const UNARY: u8 = 14;
    pub const PRIMARY: u8 = 15;
}
use precedence as p;

/// モジュールの中で、メソッドの本体を書くのに使うもの。
pub struct Scope<'a> {
    pub names: &'a Names<'a>,
    /// PE の像（ラムダのメソッドの本体を読む）。
    pub image: &'a [u8],
    /// もう書いたメソッドの行（ラムダとして式の中に入れられない）。
    pub written: &'a HashSet<u32>,
    /// コンストラクターの行 → フィールドの宣言に移した、本体の頭の文の数。
    pub moved: &'a HashMap<u32, usize>,
    /// 外のメソッドの中に書くローカル関数の行 → 名前（D-123）。呼ぶ所は `F(…)`。
    pub local_functions: &'a HashMap<u32, String>,
    /// 外側のスコープで見える名前（外のメソッドの引数とローカル変数。ローカル関数の本体を書くとき）。同じ名前のメンバーは
    /// `this.` や型の名前を省けない（省くと外の変数を指してしまう）。
    pub outer: &'a [String],
}

/// メソッド 1 つを書く文脈。
pub struct Writer<'a> {
    pub names: &'a Names<'a>,
    image: &'a [u8],
    written: &'a HashSet<u32>,
    moved: &'a HashMap<u32, usize>,
    local_functions: &'a HashMap<u32, String>,
    /// 書いている文の中に入れたラムダ。文の行が決まったら `lambdas` に移す。
    pending_lambdas: std::cell::RefCell<Vec<PendingLambda>>,
    /// 式の中に入れたラムダのメソッド（メソッドの行ごと）。
    pub lambdas: BTreeMap<u32, InlinedLambda>,
    /// まだ行を置き直していないラムダ（メソッドの行 → 目印のメソッドの行）。
    anchors: std::collections::HashMap<u32, u32>,
    /// ラムダを式の中に入れるか。デリゲートの使い回しの形が残ったメソッドでは入れない（`<>c` の宣言が要るので）。
    inline_lambdas: bool,
    pub generics: &'a Generics,
    /// 引数の名前（`ldarg` の番号の順。インスタンスメソッドは 0 が `this`）。
    pub arguments: &'a [String],
    pub locals: &'a [String],
    /// ローカル変数の型（宣言つきの代入、`foreach` の変数を書くとき）。
    pub local_types: &'a [Ty],
    /// メソッドを宣言している型の名前（同じ型の静的メンバーは、型の名前を省く）。
    pub current_type: String,
    /// 系列点（IL オフセット → 点）。同じ IL オフセットの文が続くときは、最初の文の行。
    pub points: BTreeMap<u32, Point>,
    /// いま書いているメソッドの out の引数（`ldarg` の番号）。そのまま別の呼び出しに渡すときは `out` と書く。
    pub out_arguments: Vec<u32>,
    /// いま書いているメソッドを宣言している型（TypeDef の行）。初期化子の `this` と `base` を分ける。
    pub type_row: Option<u32>,
    /// いま書いているメソッドの引数の型（`ldarg` の番号の順。`this` は `None`）。
    pub argument_types: Vec<Option<Ty>>,
    /// いま書いている catch の入れ子の深さ（例外の変数の名前を分ける）。
    catch_depth: usize,
    /// 表示用のクラスを戻したラムダのメソッドの行（`closures.rs`。必ず式の中に入れる）。
    pub closures: HashSet<u32>,
    /// 表示用のクラスのラムダの本体を書いている（`this` は表示用のクラスで、`this.<>4__this` が外の `this`）。
    closure_body: bool,
    /// 書いているメソッドの行（C# 14 の `field`: そのプロパティ自身のアクセサーの中だけで、バッキング フィールドをこう書く）。
    pub method_row: Option<u32>,
    /// ref を返すメソッドか（`return ref x;`）。
    pub returns_ref: bool,
    /// ラベルの名前の頭（`IL_`）。ラムダの本体では、外のメソッドのラベルと重ならないよう、ラムダのメソッドの行を足す（CS0158）。
    label_prefix: String,
    /// 名前を変えた捕まえた変数（フィールドのトークン → 名前。`Lifted::renamed`）。ラムダの中のフィールドもこの名前で書く。
    pub captured_names: HashMap<u32, String>,
    /// 代入の所で宣言する ref とポインターの一時変数と、その型（`ref_temps_at_assignment`。ポインターの `stackalloc` は、
    /// 宣言の初期化子にしか書けない）。
    pub ref_temps: HashMap<u32, Ty>,
    /// `in` と `ref readonly` の引数。
    pub read_only_arguments: Vec<u32>,
    /// ref の一時変数（代入は `= ref …`）。
    pub ref_variables: HashSet<u32>,
    /// 外側のスコープで見える名前（中に入れたラムダやローカル関数の本体では、外のメソッドの引数、ローカル変数、捕まえた
    /// 変数）。`shadowed` で、同じ名前のメンバーの `this.` を残す。
    pub outer_names: Vec<String>,
    /// 外のメソッドの中に書く、表示用のクラスのローカル関数（D-123 の 2 版。メソッドの行 → 名前）。呼ぶ所は `F(…)`、
    /// デリゲートは `new D(F)`。中に入れるラムダとローカル関数の本体にも引き継ぐ。
    pub closure_functions: HashMap<u32, String>,
    /// 構造体の表示用のクラスを `ref` で受けるローカル関数（行 → 外す末尾の引数の数）と、その本体のフィールドの名前
    /// （`closures::Lifted::struct_functions`、`struct_names`）。
    pub struct_functions: HashMap<u32, usize>,
    pub struct_names: HashMap<u32, String>,
    /// いま書いているローカル関数の、外した構造体の引数（ldarg の番号）。`A_k.x` は `struct_names` の名前で書く。
    pub struct_args: Vec<u16>,
    /// 式木のラムダの引数の、書く名前（引数の番号 → 名前。外の名前と重なれば番号を付ける。D-125）と、いま書いている
    /// 式木のラムダ（入れ子の外側から）の引数の名前。
    tree_names: std::cell::RefCell<HashMap<u32, String>>,
    tree_scope: std::cell::RefCell<Vec<String>>,
}

impl<'a> Writer<'a> {
    pub fn new(scope: &Scope<'a>, generics: &'a Generics, arguments: &'a [String], locals: &'a [String], local_types: &'a [Ty], current_type: String) -> Writer<'a> {
        Writer {
            names: scope.names,
            image: scope.image,
            written: scope.written,
            moved: scope.moved,
            local_functions: scope.local_functions,
            pending_lambdas: Default::default(),
            lambdas: BTreeMap::new(),
            anchors: Default::default(),
            inline_lambdas: true,
            generics,
            arguments,
            locals,
            local_types,
            current_type,
            points: BTreeMap::new(),
            out_arguments: Vec::new(),
            type_row: None,
            argument_types: Vec::new(),
            catch_depth: 0,
            closures: HashSet::new(),
            closure_body: false,
            label_prefix: "IL_".to_string(),
            method_row: None,
            returns_ref: false,
            ref_temps: HashMap::new(),
            read_only_arguments: Vec::new(),
            ref_variables: HashSet::new(),
            captured_names: HashMap::new(),
            outer_names: scope.outer.to_vec(),
            closure_functions: HashMap::new(),
            struct_functions: HashMap::new(),
            struct_names: HashMap::new(),
            struct_args: Vec::new(),
            tree_names: std::cell::RefCell::default(),
            tree_scope: std::cell::RefCell::default(),
        }
    }

    fn scope(&self) -> Scope<'a> {
        Scope { names: self.names, image: self.image, written: self.written, moved: self.moved, local_functions: self.local_functions, outer: &[] }
    }

    /// 式が、いま書いているローカル関数の外した構造体の引数（`A_k` か `*A_k`）か。
    fn struct_argument(&self, target: &Expr) -> bool {
        let target = match target {
            Expr::Deref(inner) => inner.as_ref(),
            other => other,
        };
        matches!(target, Expr::Arg(a) if self.struct_args.contains(a))
    }

    /// 構造体の表示用のクラスを受けるローカル関数への呼び出しなら、末尾の構造体の引数を外した並び（ローカル関数の本体から
    /// 兄弟を呼ぶ所。外のメソッドの呼ぶ所は、`closures` が外してある）。
    fn without_struct_arguments<'e>(&self, method: u32, args: &'e [Expr], params: usize) -> &'e [Expr] {
        match self.names.method_definition(method).and_then(|row| self.struct_functions.get(&row)) {
            Some(&tail) if args.len() == params && tail <= args.len() => &args[..args.len() - tail],
            _ => args,
        }
    }

    /// `method` が、外のメソッドの中に書く表示用のクラスのローカル関数で、`target` がその相手（外した `None` か、表示用の
    /// クラスの本体の中の `this`）なら、その名前。
    fn closure_function(&self, method: u32, target: Option<&Expr>) -> Option<String> {
        let row = self.names.method_definition(method)?;
        let name = self.closure_functions.get(&row)?;
        (target.is_none() || (self.closure_body && target == Some(&Expr::Arg(0)))).then(|| name.clone())
    }

    /// 名前が、ローカル変数か引数（外側のスコープのものも）と重なるか（`this.` や型の名前を省けない）。
    fn shadowed(&self, name: &str) -> bool {
        self.locals.iter().chain(self.arguments).chain(&self.outer_names).any(|n| n == name)
    }

    /// 中に入れるラムダやローカル関数の本体から見える、外側の名前（この Writer の外側のもの、ローカル変数、引数）。
    /// 式木のラムダの引数 `id` の、書く名前。初めてなら、外の名前（引数、ローカル変数、外のメソッドの名前）と、外側の式木の
    /// ラムダの引数と重ならない名前を決める（C# 7.3 では、ラムダの引数は外の変数を隠せない。CS0136。兄弟のラムダとは重なってよい）。
    fn tree_parameter(&self, id: u32, name: &str) -> String {
        if let Some(found) = self.tree_names.borrow().get(&id) {
            return found.clone();
        }
        let base = super::names::ident(if name.is_empty() { "p" } else { name });
        let visible = self.visible_names();
        let mut chosen = base.clone();
        let mut counter = 2;
        while visible.contains(&chosen) || self.tree_scope.borrow().contains(&chosen) {
            chosen = format!("{base}{counter}");
            counter += 1;
        }
        self.tree_names.borrow_mut().insert(id, chosen.clone());
        chosen
    }

    pub(super) fn visible_names(&self) -> Vec<String> {
        let mut names = self.outer_names.clone();
        names.extend(self.locals.iter().chain(self.arguments).filter(|n| *n != "this").cloned());
        names
    }

    /// メンバーの持ち主の書き方: `this` と同じ型の静的メンバーは省く（名前が重ならなければ）。省くなら空。
    fn owner_prefix(&self, target: Option<&Expr>, declaring: &str, name: &str) -> String {
        match target {
            Some(Expr::Arg(0)) if self.arguments.first().map(String::as_str) == Some("this") && !self.shadowed(name) => String::new(),
            Some(Expr::Indirect(pointer)) => format!("{}->", self.expr(pointer, p::PRIMARY)),
            Some(target) => format!("{}.", self.target(target)),
            None if declaring == self.current_type && !self.shadowed(name) => String::new(),
            None if declaring.is_empty() => String::new(),
            None => format!("{declaring}."),
        }
    }

    /// コンストラクターの初期化子の行（`: base(x, y)`、同じ型なら `: this(…)`）。引数の無い基底の呼び出しは書かない。
    fn initializer_text(&self, stmt: &Stmt) -> Option<String> {
        let StmtKind::Expr(Expr::Call { method, args, .. }) = &stmt.kind else { return None };
        let m = self.names.method_ref(*method, self.generics)?;
        let own = self.names.owner_type_row(*method).is_some_and(|t| Some(t) == self.type_row);
        if !own && args.is_empty() {
            return None;
        }
        // 同じ型のほかのコンストラクター（多重定義）を呼ぶ所は、引数を相手の型にキャストして、呼び先を決める
        // （`JArray(params object[] content) : this((object)content)`）。
        let args: Vec<Expr> = args
            .iter()
            .zip(&m.sig.params)
            .map(|(a, param)| match a {
                Expr::Arg(i) if own && self.argument_types.get(*i as usize).is_some_and(|t| t.as_ref() != Some(param)) => Expr::Convert { to: param.clone(), checked: false, value: a.clone().boxed() },
                _ => a.clone(),
            })
            .collect();
        let keyword = if own { "this" } else { "base" };
        Some(format!(": {keyword}({})", self.arguments_text(&args, &m.sig.params, *method)))
    }

    /// 呼び先に、同じ名前で引数の数も同じメソッドがほかにあるか（このモジュールの中で分かるものだけ）。`null` の引数は、
    /// 型をキャストで書かないと、呼び先が決まらない。
    fn overloaded(&self, method: u32, count: usize) -> bool {
        use crate::debugger::metadata::{MEMBER_REF, METHOD_SPEC};
        let md = self.names.md;
        let row = method & 0x00FF_FFFF;
        // ジェネリックなメソッドの MethodSpec は中のメソッド、ジェネリックな型の MemberRef は宣言している型で数える。ほかの
        // アセンブリのメソッドは、参照先のメタデータで数える（`PostAsJsonAsync(…, null, ct)` の `JsonSerializerOptions?` と
        // `JsonTypeInfo<T>`。CS0121）。参照先が見つからなければ、多重定義でないとみなす。
        let (owner, name) = match (method >> 24) as usize {
            METHOD_DEF => (md.declaring_type(row), md.string(md.cell(METHOD_DEF, row, 3))),
            MEMBER_REF => {
                let name = md.string(md.cell(MEMBER_REF, row, 1));
                match self.names.owner_type_row(method) {
                    Some(owner) => (Some(owner), name),
                    None => {
                        let Some(owner) = self.names.method_owner(method) else { return false };
                        return self.names.external_overloads(owner, name, count).is_some_and(|n| n > 1);
                    }
                }
            }
            METHOD_SPEC => {
                let inner = md.cell(METHOD_SPEC, row, 0);
                let inner = if inner & 1 == 0 { (METHOD_DEF as u32) << 24 | inner >> 1 } else { (MEMBER_REF as u32) << 24 | inner >> 1 };
                return self.overloaded(inner, count);
            }
            _ => return false,
        };
        let Some(owner) = owner else { return false };
        md.method_rows_named(owner, name).into_iter().filter(|&r| self.names.method_def_sig(r).is_some_and(|s| s.params.len() == count)).count() > 1
    }

    /// `token` が、いま書いているアクセサーのプロパティのバッキング フィールド（`<X>k__BackingField`）か。C# 14 の `field` を使う
    /// プロパティ（自動プロパティでないもの）のアクセサーの中では、このフィールドを `field` と書く（ほかの所では名前を書けない）。
    fn is_own_backing_field(&self, token: u32) -> bool {
        let Some(row) = self.method_row else { return false };
        let md = self.names.md;
        // ジェネリックな型の中では MemberRef。
        let Some((owner, field)) = self.names.field_definition(token).and_then(|row| md.field_declaration(row)) else { return false };
        let Some(property) = field.name.strip_prefix('<').and_then(|rest| rest.strip_suffix(">k__BackingField")) else { return false };
        if md.declaring_type(row) != Some(owner) {
            return false;
        }
        // 明示的に実装したインターフェイスのプロパティは、名前の頭にインターフェイスが付く（`I.X` と `I.get_X`）。
        let (prefix, simple) = property.rsplit_once('.').map_or(("", property), |(interface, name)| (interface, name));
        let prefix = if prefix.is_empty() { String::new() } else { format!("{prefix}.") };
        let method = md.string(md.cell(METHOD_DEF, row, 3));
        method == format!("{prefix}get_{simple}") || method == format!("{prefix}set_{simple}")
    }

    fn local_declaration(&self, local: u16) -> String {
        let name = self.locals.get(local as usize).cloned().unwrap_or_else(|| format!("V_{local}"));
        let ty = self.local_types.get(local as usize).map_or_else(|| "var".to_string(), |t| declared_type(self.names, t, self.generics));
        format!("{ty} {name}")
    }

    fn point(&mut self, stmt: &Stmt, line: (u32, u32, u32)) {
        for &il in stmt.il.iter().chain(&stmt.merged) {
            self.points.entry(il).or_insert(Point { il_offset: il, line: line.0, start_column: line.1, end_column: line.2 });
        }
        // この行に入れたラムダの系列点も、この行に打つ（同じ式を二度書いたときは、最初の分）。
        for PendingLambda { row, offsets, body, locals } in self.pending_lambdas.take() {
            if let std::collections::btree_map::Entry::Vacant(entry) = self.lambdas.entry(row) {
                let points = match body {
                    Some((anchor, points)) => {
                        self.anchors.insert(row, anchor);
                        points
                    }
                    None => offsets.into_iter().map(|il| Point { il_offset: il, line: line.0, start_column: line.1, end_column: line.2 }).collect(),
                };
                entry.insert(InlinedLambda { row, points, locals, ..Default::default() });
            }
        }
    }

    pub fn block(&mut self, body: &[Stmt], depth: usize, text: &mut Text) {
        // 最後の文は、末尾に並べたローカル関数の宣言の前のもの（ラベルが最後なら `L: ;` と書く）。
        let end = body.iter().rposition(|s| !matches!(s.kind, StmtKind::LocalFunction { .. })).map_or(0, |i| i + 1);
        for (i, stmt) in body.iter().enumerate() {
            let last = i + 1 == end;
            self.stmt(stmt, depth, last, text);
        }
    }

    fn braced(&mut self, body: &[Stmt], depth: usize, text: &mut Text) {
        text.line(depth, "{");
        self.block(body, depth + 1, text);
        text.line(depth, "}");
    }

    fn stmt(&mut self, stmt: &Stmt, depth: usize, last: bool, text: &mut Text) {
        match &stmt.kind {
            StmtKind::LocalFunction { row, .. } => {
                text.blank();
                self.local_function(*row, depth, text);
            }
            StmtKind::Expr(e) => {
                let line = text.line(depth, &format!("{};", self.expr(e, 0)));
                self.point(stmt, line);
            }
            StmtKind::Assign(target @ Expr::Temp(temp), value) if self.ref_temps.contains_key(temp) => {
                let ty = declared_type(self.names, &self.ref_temps[temp], self.generics);
                let readonly = self.readonly_mark(target, value);
                let line = text.line(depth, &format!("{}{} = {};", ty.replacen("ref ", &format!("ref {readonly}"), 1), format_args!(" {}", temp_name(*temp)), self.assigned_text(target, value)));
                self.point(stmt, line);
            }
            StmtKind::Assign(target, value) => {
                let line = text.line(depth, &format!("{} = {};", self.expr(target, p::ASSIGN + 1), self.assigned_text(target, value)));
                self.point(stmt, line);
            }
            StmtKind::Return(value) => {
                let line = text.line(
                    depth,
                    &match value {
                        // ref を返すもの（ref の変数、ref を返す呼び出し）は `return ref x;`。
                        Some(value) if self.returns_ref && !matches!(value, Expr::AddressOf(_)) => format!("return ref {};", self.expr(value, 0)),
                        Some(value) => format!("return {};", self.expr(value, 0)),
                        None => "return;".into(),
                    },
                );
                self.point(stmt, line);
            }
            StmtKind::Throw(value) => {
                let line = text.line(
                    depth,
                    &match value {
                        // IL は object を投げられるが、C# は Exception だけ（async の await を含む catch / finally の退避 `obj`。
                        // CS0266）。C# のコンパイラが作るのは Exception なので、キャストしても動きは同じ。
                        Some(value) if self.switch_value_type(value) == Some(Ty::Object) => format!("throw (global::System.Exception){};", self.expr(value, p::UNARY)),
                        Some(value) => format!("throw {};", self.expr(value, 0)),
                        None => "throw;".into(),
                    },
                );
                self.point(stmt, line);
            }
            StmtKind::If { condition, then, otherwise } => {
                let line = text.line(depth, &format!("if ({})", self.expr(condition, 0)));
                self.point(stmt, line);
                self.braced(then, depth, text);
                self.else_chain(otherwise, depth, text);
            }
            StmtKind::While { condition, body } => {
                let line = text.line(depth, &format!("while ({})", self.expr(condition, 0)));
                self.point(stmt, line);
                self.braced(body, depth, text);
            }
            StmtKind::DoWhile { body, condition } => {
                text.line(depth, "do");
                self.braced(body, depth, text);
                let line = text.line(depth, &format!("while ({});", self.expr(condition, 0)));
                self.point(stmt, line);
            }
            StmtKind::Break => {
                let line = text.line(depth, "break;");
                self.point(stmt, line);
            }
            StmtKind::Continue => {
                let line = text.line(depth, "continue;");
                self.point(stmt, line);
            }
            StmtKind::Goto(label) => {
                let line = text.line(depth, &format!("goto {}{label:04x};", self.label_prefix));
                self.point(stmt, line);
            }
            // ラベルは文の前にしか書けない。ブロックの最後なら空の文を付ける。
            StmtKind::Label(label) => {
                text.line(depth, &if last { format!("{}{label:04x}: ;", self.label_prefix) } else { format!("{}{label:04x}:", self.label_prefix) });
            }
            StmtKind::Switch { value, targets, ty } => {
                let line = text.line(depth, &format!("switch ({})", self.expr(value, 0)));
                self.point(stmt, line);
                text.line(depth, "{");
                let cast = self.enum_cast(ty);
                for (case, label) in targets.iter().enumerate() {
                    text.line(depth + 1, &format!("case {cast}{case}: goto {}{label:04x};", self.label_prefix));
                }
                text.line(depth, "}");
            }
            StmtKind::Compound { target, op, value } => {
                let line = text.line(depth, &format!("{} {}= {};", self.expr(target, p::ASSIGN + 1), op.symbol(), self.expr(value, p::ASSIGN)));
                self.point(stmt, line);
            }
            StmtKind::Increment { target, decrement } => {
                let line = text.line(depth, &format!("{}{};", self.expr(target, p::UNARY), if *decrement { "--" } else { "++" }));
                self.point(stmt, line);
            }
            StmtKind::Declare { local, value } => {
                let target = Expr::Local(*local);
                let readonly = self.readonly_mark(&target, value);
                let declaration = self.local_declaration(*local).replacen("ref ", &format!("ref {readonly}"), 1);
                let line = text.line(depth, &format!("{declaration} = {};", self.assigned_text(&target, value)));
                self.point(stmt, line);
            }
            StmtKind::Foreach { local, collection, body, parts } => {
                let variable = if parts.is_empty() {
                    self.local_declaration(*local)
                } else {
                    let names: Vec<String> = parts.iter().map(|part| part.map_or_else(|| "_".to_string(), |l| self.locals.get(l as usize).cloned().unwrap_or_else(|| format!("V_{l}")))).collect();
                    format!("var ({})", names.join(", "))
                };
                let line = text.line(depth, &format!("foreach ({variable} in {})", self.expr(collection, 0)));
                self.point(stmt, line);
                self.braced(body, depth, text);
            }
            StmtKind::Using { local, resource, body } => {
                let head = match local {
                    Some(local) => format!("using ({} = {})", self.local_declaration(*local), self.expr(resource, p::ASSIGN)),
                    None => format!("using ({})", self.expr(resource, 0)),
                };
                let line = text.line(depth, &head);
                self.point(stmt, line);
                self.braced(body, depth, text);
            }
            StmtKind::SwitchBlock { value, sections, ty } => {
                // 比較の並びから戻した switch は、型を持たないか、比べた定数の型（int）しか持たないことがある。値の式から列挙型か
                // char と分かれば、それで case を書く（列挙型や char の値を整数の case で比べると CS0266）。
                let ty = match self.switch_value_type(value) {
                    Some(t @ (Ty::Named { value_type: true, .. } | Ty::Generic { value_type: true, .. } | Ty::Char)) => Some(t),
                    _ => ty.clone(),
                };
                let cast = self.enum_cast(&ty);
                let char_cases = ty == Some(Ty::Char);
                let line = text.line(depth, &format!("switch ({})", self.expr(value, 0)));
                self.point(stmt, line);
                text.line(depth, "{");
                for section in sections {
                    for case in &section.cases {
                        let label = match case {
                            Case::Int(case) if char_cases && (0..=0xFFFF).contains(case) => format!("case {}:", char_literal(*case as u16)),
                            // 負の値のキャストは括弧が要る（`(E)(-1)`。CS0075）。
                            Case::Int(case) if !cast.is_empty() && *case < 0 => format!("case {cast}({case}):"),
                            Case::Int(case) => format!("case {cast}{case}:"),
                            Case::Char(case) => format!("case {}:", char_literal(*case)),
                            Case::Str(case) => format!("case {}:", string_literal(case)),
                            Case::Range { low, high } => {
                                let bound = |n: i64| {
                                    if char_cases && (0..=0xFFFF).contains(&n) {
                                        char_literal(n as u16)
                                    } else if !cast.is_empty() && n < 0 {
                                        format!("{cast}({n})")
                                    } else {
                                        format!("{cast}{n}")
                                    }
                                };
                                match (low, high) {
                                    (Some(low), Some(high)) => format!("case >= {} and <= {}:", bound(*low), bound(*high)),
                                    (Some(low), None) => format!("case >= {}:", bound(*low)),
                                    (None, Some(high)) => format!("case <= {}:", bound(*high)),
                                    (None, None) => "default:".to_string(),
                                }
                            }
                        };
                        text.line(depth + 1, &label);
                    }
                    if section.default {
                        text.line(depth + 1, "default:");
                    }
                    self.block(&section.body, depth + 2, text);
                }
                text.line(depth, "}");
            }
            StmtKind::For { init, condition, step, body } => {
                let init = init.as_deref().and_then(|s| self.inline_text(s)).unwrap_or_default();
                let step = step.as_deref().and_then(|s| self.inline_text(s)).unwrap_or_default();
                let line = text.line(depth, &format!("for ({init}; {}; {step})", self.expr(condition, 0)));
                self.point(stmt, line);
                self.braced(body, depth, text);
            }
            StmtKind::Lock { target, body } => {
                let line = text.line(depth, &format!("lock ({})", self.expr(target, 0)));
                self.point(stmt, line);
                self.braced(body, depth, text);
            }
            StmtKind::Fixed { local, init, body, .. } => {
                let line = text.line(depth, &format!("fixed ({} = {})", self.local_declaration(*local), self.expr(init, p::ASSIGN)));
                self.point(stmt, line);
                self.braced(body, depth, text);
            }
            StmtKind::Try { body, catches, finally, fault } => {
                text.line(depth, "try");
                self.braced(body, depth, text);
                for catch in catches {
                    // `catch (object)`（例外でない値も受ける）は、C# では `Exception` で受ける（C# のアセンブリでは、
                    // 例外でない値は RuntimeWrappedException に包まれて届く）。
                    self.catch_depth += 1;
                    // 型の無い `catch when (…)`（フィルターの節は型を持たない。`build` が 0 にする）。
                    let mut header = if catch.ty == 0 {
                        "catch".to_string()
                    } else {
                        let ty = match self.names.type_token(catch.ty, &[], self.generics) {
                            ty if ty == "object" => self.names.system_type("Exception"),
                            ty => ty,
                        };
                        match &catch.variable {
                            Some(_) => format!("catch ({ty} {})", self.exception_name()),
                            None => format!("catch ({ty})"),
                        }
                    };
                    if let Some(filter) = &catch.filter {
                        header += &format!(" when ({})", self.expr(filter, 0));
                    }
                    text.line(depth, &header);
                    self.braced(&catch.body, depth, text);
                    self.catch_depth -= 1;
                }
                if let Some(fault) = fault {
                    // C# に fault は無い。例外のときだけ動いて投げ直す catch と同じ。
                    text.line(depth, "catch");
                    text.line(depth, "{");
                    self.block(fault, depth + 1, text);
                    text.line(depth + 1, "throw;");
                    text.line(depth, "}");
                }
                if let Some(finally) = finally {
                    text.line(depth, "finally");
                    self.braced(finally, depth, text);
                }
            }
        }
    }

    /// ref のローカル変数か一時変数か（代入は、指す先の付け替え）。
    fn is_ref_variable(&self, target: &Expr) -> bool {
        match target {
            Expr::Local(local) => self.local_types.get(*local as usize).is_some_and(|t| matches!(t.unmodified(), Ty::ByRef(_))),
            Expr::Temp(temp) => self.ref_variables.contains(temp),
            _ => false,
        }
    }

    /// 代入の右辺。ref の変数への代入は `= ref 式`（ref を返す呼び出しや、ほかの ref の変数の名前には、`ref` が付かない）。
    fn assigned_text(&self, target: &Expr, value: &Expr) -> String {
        match value {
            Expr::AddressOf(_) | Expr::StackAlloc { .. } | Expr::Null | Expr::Default(_) => self.expr(value, p::ASSIGN),
            _ if self.is_ref_variable(target) => format!("ref {}", self.expr(value, p::UNARY)),
            _ => self.expr(value, p::ASSIGN),
        }
    }

    /// `ref readonly` を返すもの（`ReadOnlySpan<T>` の添字。戻り値に modreq がある）を受ける ref の変数の宣言に足す印。
    fn readonly_mark(&self, target: &Expr, value: &Expr) -> &'static str {
        if self.is_ref_variable(target) && is_readonly_location(self.names, value, &self.read_only_arguments) {
            "readonly "
        } else {
            ""
        }
    }

    /// 列挙型の `switch` の case に付けるキャスト（`(Color)`）。列挙型でなければ空。
    /// switch の値の型のうち、式から確かに分かるもの（ローカル変数、引数、フィールド、プロパティと呼び出しの戻り値）。
    fn switch_value_type(&self, value: &Expr) -> Option<Ty> {
        self.plain_value_type(value).map(|ty| match ty.unmodified() {
            // `ref char` を返す添字（`span[0]`）。
            Ty::ByRef(inner) => inner.unmodified().clone(),
            _ => ty,
        })
    }

    fn plain_value_type(&self, value: &Expr) -> Option<Ty> {
        let names = self.names;
        match value {
            Expr::Local(local) => self.local_types.get(*local as usize).cloned(),
            Expr::Arg(index) => self.argument_types.get(*index as usize).cloned().flatten(),
            Expr::Field { token, .. } => super::build::field_type(names, *token).and_then(|t| super::build::caller_type(names, *token, t)),
            Expr::Property { method, .. } | Expr::Call { method, .. } => names.method_sig(*method).and_then(|s| super::build::caller_type(names, *method, s.ret)),
            Expr::Deref(inner) => self.plain_value_type(inner),
            Expr::Element { array, .. } => match self.switch_value_type(array)? {
                Ty::SzArray(element) => Some(*element),
                _ => None,
            },
            _ => None,
        }
    }

    fn enum_cast(&self, ty: &Option<Ty>) -> String {
        match ty {
            Some(t @ (Ty::Named { value_type: true, .. } | Ty::Generic { value_type: true, .. })) => format!("({})", self.names.ty(t, self.generics)),
            _ => String::new(),
        }
    }

    /// `for` の初期化と増分に書く、`;` の無い文（`int i = 0`、`i++`）。
    fn inline_text(&self, stmt: &Stmt) -> Option<String> {
        Some(match &stmt.kind {
            StmtKind::Declare { local, value } => format!("{} = {}", self.local_declaration(*local), self.expr(value, p::ASSIGN)),
            StmtKind::Assign(target, value) => format!("{} = {}", self.expr(target, p::ASSIGN + 1), self.expr(value, p::ASSIGN)),
            StmtKind::Increment { target, decrement } => format!("{}{}", self.expr(target, p::UNARY), if *decrement { "--" } else { "++" }),
            StmtKind::Compound { target, op, value } => format!("{} {}= {}", self.expr(target, p::ASSIGN + 1), op.symbol(), self.expr(value, p::ASSIGN)),
            StmtKind::Expr(e) => self.expr(e, 0),
            _ => return None,
        })
    }

    /// `else` の部分。中身が if 一つだけなら `else if` にする。
    fn else_chain(&mut self, otherwise: &[Stmt], depth: usize, text: &mut Text) {
        match otherwise {
            [] => {}
            [only @ Stmt { kind: StmtKind::If { condition, then, otherwise }, .. }] => {
                let line = text.line(depth, &format!("else if ({})", self.expr(condition, 0)));
                self.point(only, line);
                self.braced(then, depth, text);
                self.else_chain(otherwise, depth, text);
            }
            _ => {
                text.line(depth, "else");
                self.braced(otherwise, depth, text);
            }
        }
    }

    /// catch の変数の名前（入れ子の深さで `ex`、`ex2`…）。ローカル変数、引数、外の名前と重なれば番号を進める（async の
    /// 巻き上げた変数 `ex` を catch の中で宣言すると CS0136）。
    fn exception_name(&self) -> String {
        let mut counter = 1;
        // 外側の catch も同じ数え方なので、使える名前の、深さの数だけ先のもの。
        let mut remaining = self.catch_depth.max(1);
        loop {
            let name = if counter <= 1 { "ex".to_string() } else { format!("ex{counter}") };
            if !self.locals.contains(&name) && !self.arguments.contains(&name) && !self.outer_names.contains(&name) {
                remaining -= 1;
                if remaining == 0 {
                    return name;
                }
            }
            counter += 1;
        }
    }

    /// 式を、優先順位 `min` 以上の形で書く（弱ければ括弧を付ける）。
    fn expr(&self, expr: &Expr, min: u8) -> String {
        let (text, level) = self.expr_with_level(expr);
        if level < min {
            format!("({text})")
        } else {
            text
        }
    }

    fn expr_with_level(&self, expr: &Expr) -> (String, u8) {
        let g = self.generics;
        let n = self.names;
        let primary = |s: String| (s, p::PRIMARY);
        match expr {
            Expr::Local(index) => primary(self.locals.get(*index as usize).cloned().unwrap_or_else(|| format!("V_{index}"))),
            Expr::Base => primary("base".into()),
            Expr::Arg(index) => primary(self.arguments.get(*index as usize).cloned().unwrap_or_else(|| format!("A_{index}"))),
            Expr::Temp(temp) => primary(temp_name(*temp)),
            Expr::Exception => primary(self.exception_name()),
            Expr::Int(value) => (value.to_string(), if *value < 0 { p::UNARY } else { p::PRIMARY }),
            Expr::Long(value) => (format!("{value}L"), if *value < 0 { p::UNARY } else { p::PRIMARY }),
            Expr::Float(value) => (float_literal(*value, true), p::UNARY),
            Expr::Double(value) => (float_literal(*value, false), p::UNARY),
            Expr::Str(text) => primary(string_literal(text)),
            Expr::Null => primary("null".into()),
            Expr::Bool(value) => primary(value.to_string()),
            Expr::Char(unit) => primary(char_literal(*unit)),
            Expr::Default(ty) => primary(format!("default({})", n.ty(ty, g))),
            Expr::Literal(text) => primary(text.clone()),
            // 定数どうしの演算があふれるもの（匿名型の `GetHashCode` の `626899931 * -1521134295`）は、C# では定数式の
            // あふれがエラー（CS0220）になるので `unchecked(…)` で包む（IL は桁あふれを確かめない演算）。
            Expr::Binary(op, a, b) if constant_overflows(expr) == Some(true) => {
                let level = binary_level(op.symbol());
                primary(format!("unchecked({} {} {})", self.expr(a, level), op.symbol(), self.expr(b, level + 1)))
            }
            Expr::Binary(op, a, b) => {
                let level = binary_level(op.symbol());
                (format!("{} {} {}", self.expr(a, level), op.symbol(), self.expr(b, level + 1)), level)
            }
            Expr::Checked(op, a, b) => primary(format!("checked({} {} {})", self.expr(a, binary_level(op.symbol())), op.symbol(), self.expr(b, binary_level(op.symbol()) + 1))),
            Expr::Neg(value) => (format!("-{}", self.expr(value, p::UNARY + 1)), p::UNARY),
            Expr::BitNot(value) => (format!("~{}", self.expr(value, p::UNARY)), p::UNARY),
            Expr::Not(value) => (format!("!{}", self.expr(value, p::UNARY)), p::UNARY),
            // `x as T` と null の比較は、型の判定（値型でも書ける）。
            Expr::Compare(op @ (CmpOp::Ne | CmpOp::Eq), a, b) if matches!((&**a, &**b), (Expr::As { .. }, Expr::Null)) => {
                let Expr::As { ty, value } = &**a else { unreachable!() };
                let test = format!("{} is {}", self.expr(value, p::RELATIONAL), n.type_token(*ty, &[], g));
                if *op == CmpOp::Ne {
                    (test, p::RELATIONAL)
                } else {
                    (format!("!({test})"), p::UNARY)
                }
            }
            Expr::Compare(op, a, b) => {
                let level = if matches!(op.symbol(), "==" | "!=") { p::EQUALITY } else { p::RELATIONAL };
                // 箱詰めした値どうしの比較は、参照の比較（`(object)item == (object)list[i]`）。型引数の値は、`(object)` が
                // 無いと `==` を書けない（CS0019）。null との比較は、そのまま書ける。
                let operand = |side: &Expr, level: u8| match side {
                    Expr::Box { value, .. } if matches!(op, CmpOp::Eq | CmpOp::Ne) && **a != Expr::Null && **b != Expr::Null => format!("(object){}", self.expr(value, p::UNARY)),
                    // 参照の比較に、ほかの型の作ったもの（匿名型など）が来る（`==` を定義した型の値とは、`(object)` が無いと比べられない）。
                    Expr::New { method, .. } if matches!(op, CmpOp::Eq | CmpOp::Ne) && n.method_owner(*method).is_some_and(|owner| n.is_anonymous_type(owner)) => format!("(object){}", self.expr(side, p::UNARY)),
                    _ => self.expr(side, level),
                };
                (format!("{} {} {}", operand(a, level), op.symbol(), operand(b, level + 1)), level)
            }
            // 負の定数を符号なしの型にする所は、その値のリテラル（`(ulong)-1` は C# ではエラー）。
            Expr::Convert { to: to @ (Ty::U1 | Ty::U2 | Ty::U4 | Ty::U8), checked: false, value } if matches!(**value, Expr::Int(n) if n < 0) || matches!(**value, Expr::Long(n) if n < 0) => {
                let n = match **value {
                    Expr::Int(n) => n,
                    Expr::Long(n) => n,
                    _ => 0,
                };
                let literal = match to {
                    Ty::U1 => format!("(byte){}", n as u8),
                    Ty::U2 => format!("(ushort){}", n as u16),
                    Ty::U4 => format!("{}u", n as u32),
                    _ => format!("{}UL", n as u64),
                };
                (literal, p::UNARY)
            }
            Expr::Convert { to, checked, value } => {
                let ty = n.ty(to, g);
                let cast = format!("({ty}){}", cast_operand(&ty, self.expr(value, p::UNARY)));
                if *checked {
                    primary(format!("checked({cast})"))
                } else {
                    (cast, p::UNARY)
                }
            }
            // 表示用のクラスのラムダの中: `this.<>4__this` は外の `this`。
            // 戻していない表示用のクラスの中のラムダなら、`<>4__this` はフィールドのまま。
            Expr::Field { target: Some(target), token }
                if self.closure_body && **target == Expr::Arg(0) && n.is_outer_this_field(*token) && (self.type_row.is_none() || n.field_definition(*token).and_then(|row| n.md.field_declaration(row)).map(|(owner, _)| owner) != self.type_row) =>
            {
                primary("this".into())
            }
            Expr::Field { target: Some(target), token } if self.closure_body && **target == Expr::Arg(0) && self.captured_names.contains_key(token) => primary(self.captured_names[token].clone()),
            Expr::Field { target: Some(target), token } if self.struct_argument(target) => primary(self.struct_names.get(token).cloned().unwrap_or_else(|| n.field_parts(*token, g).1)),
            // 表示用のクラスのフィールドは、捕まえた変数そのもの（外のローカル変数の名前と同じなので、`shadowed` を見ない）。
            Expr::Field { target: Some(target), token } if self.closure_body && **target == Expr::Arg(0) => primary(n.field_parts(*token, g).1),
            Expr::Field { target, token } => {
                let (owner, name) = n.field_parts(*token, g);
                if self.is_own_backing_field(*token) {
                    return primary("field".into());
                }
                // decimal の定数は、リテラルで書く（`decimal.Zero` → `0m`）。
                if target.is_none() && owner == "decimal" {
                    match name.as_str() {
                        "Zero" => return primary("0m".into()),
                        "One" => return primary("1m".into()),
                        "MinusOne" => return ("-1m".into(), p::UNARY),
                        _ => {}
                    }
                }
                primary(format!("{}{name}", self.owner_prefix(target.as_deref(), &owner, &name)))
            }
            Expr::Property { target, method, args } => {
                let Some(m) = n.method_ref(*method, g) else { return primary(format!("[0x{method:08X}]")) };
                // アクセサーの名前の頭（get_、set_、イベントの add_、remove_）を外した名前。
                let name = ["get_", "set_", "add_", "remove_"].iter().find_map(|prefix| m.name.strip_prefix(prefix)).unwrap_or(&m.name);
                if !args.is_empty() {
                    let owner = match target {
                        Some(target) => self.target(target),
                        None => m.declaring.clone(),
                    };
                    let args: Vec<String> = args.iter().map(|a| self.expr(a, 0)).collect();
                    primary(format!("{owner}[{}]", args.join(", ")))
                } else {
                    let name = ident(name);
                    primary(format!("{}{name}", self.owner_prefix(target.as_deref(), &m.declaring, &name)))
                }
            }
            Expr::AddressOf(inner) => (format!("ref {}", self.expr(inner, p::UNARY)), p::UNARY),
            Expr::PointerTo(inner) => (format!("&{}", self.expr(inner, p::UNARY)), p::UNARY),
            Expr::Indirect(inner) => (format!("*{}", self.expr(inner, p::UNARY)), p::UNARY),
            // ref の引数やローカル変数の指す先は、名前そのものと同じ書き方。
            // アドレスの指す先（一時変数に入れたアドレスを、その場所に戻した形）は、変数そのもの。
            Expr::Deref(inner) => match &**inner {
                Expr::AddressOf(target) => self.expr_with_level(target),
                other => self.expr_with_level(other),
            },
            Expr::Call { method, target, args, .. } => {
                let Some(m) = n.method_ref(*method, g) else { return primary(format!("[0x{method:08X}]")) };
                if let Some(source) = target.as_deref().filter(|_| n.is_record_clone(expr)) {
                    return (format!("{} with {{ }}", self.expr(source, p::UNARY)), p::SHIFT);
                }
                // 表示用のクラスのローカル関数（D-123 の 2 版）。外のメソッドでは相手を外してあり、表示用のクラスの本体の中では
                // 相手が `this`（表示用のクラス）。
                let args = self.without_struct_arguments(*method, args, m.sig.params.len());
                if let Some(local) = self.closure_function(*method, target.as_deref()) {
                    return primary(format!("{}({})", ident(&local), self.arguments_text(args, &m.sig.params, *method)));
                }
                // 外のメソッドの中に書いたローカル関数（D-123）。受け手（`this`）も型も書かない。
                if let Some(local) = n.method_definition(*method).and_then(|row| self.local_functions.get(&row)) {
                    return primary(format!("{}({})", ident(local), self.arguments_text(args, &m.sig.params, *method)));
                }
                // 拡張メソッドを受け手つきで書く所（`x?.M()`）。
                if target.is_some() && !m.sig.has_this {
                    n.use_extension_namespace(*method);
                }
                let mut name = ident(&m.name);
                if !m.method_arguments.is_empty() {
                    name = format!("{name}<{}>", m.method_arguments.join(", "));
                }
                // 明示的なインターフェイスの実装を直接呼ぶ（IL ではできる）: C# では、インターフェイスへのキャストを通して呼ぶ。
                if let Some(row) = n.method_definition(*method) {
                    if let Some(interface) = n.explicit_interface(row) {
                        let simple = ident(m.name.rsplit('.').next().unwrap_or(&m.name));
                        let receiver = target.as_deref().map_or_else(|| "this".to_string(), |t| self.target(t));
                        return primary(format!("(({interface}){receiver}).{simple}({})", self.arguments_text(args, &m.sig.params, *method)));
                    }
                }
                // デリゲートの呼び出し `f.Invoke(x)` は `f(x)`（`f?.Invoke(x)` はそのまま）。
                if m.name == "Invoke" && n.is_delegate(*method) {
                    if let Some(target) = target.as_deref().filter(|t| !matches!(t, Expr::NullConditional(_))) {
                        return primary(format!("{}({})", self.target(target), self.arguments_text(args, &m.sig.params, *method)));
                    }
                }
                // 型の名前で書けない拡張メソッド（同じ名前の型が、ほかの参照にもある）は、受け手の形で書く。
                if let (None, [first, rest @ ..]) = (target, args) {
                    if !matches!(first, Expr::Null | Expr::NewDelegate { .. }) && n.needs_extension_form(*method) {
                        n.use_extension_namespace(*method);
                        return primary(format!("{}.{name}({})", self.target(first), self.arguments_text(rest, &m.sig.params[1..], *method)));
                    }
                }
                let owner = self.owner_prefix(target.as_deref(), &m.declaring, &ident(&m.name));
                primary(format!("{owner}{name}({})", self.arguments_text(args, &m.sig.params, *method)))
            }
            Expr::New { method, args } => {
                let Some(m) = n.method_ref(*method, g) else { return primary(format!("[0x{method:08X}]")) };
                // `new decimal(5)` は `5m`。
                if m.declaring == "decimal" {
                    if let [Expr::Int(value) | Expr::Long(value)] = args.as_slice() {
                        return (format!("{value}m"), if *value < 0 { p::UNARY } else { p::PRIMARY });
                    }
                    // `new decimal(lo, mid, hi, isNegative, scale)`（小数の定数。`1.5m`）。
                    if let Some(text) = decimal_literal(args) {
                        return (text.clone(), if text.starts_with('-') { p::UNARY } else { p::PRIMARY });
                    }
                }
                // 多次元の配列（`newobj double[,]::.ctor(int, int)`）は `new double[4, 2]`。
                if let Some((element, rank)) = n.method_owner(*method).and_then(|owner| n.multidimensional_array(owner)).filter(|(_, rank)| args.len() == *rank as usize) {
                    let sizes = args.iter().map(|a| self.expr(a, 0)).collect::<Vec<_>>().join(", ");
                    // 要素も配列なら、大きさを先に書く（`new int[4, 2][]`）。
                    let element = n.ty(&element, g);
                    let (name, rest) = element.find('[').map_or((element.as_str(), ""), |at| element.split_at(at));
                    let _ = rank;
                    return primary(format!("new {name}[{sizes}]{rest}"));
                }
                primary(format!("new {}({})", m.declaring, self.arguments_text(args, &m.sig.params, *method)))
            }
            Expr::NewDelegate { ty, target, method } => {
                let owner = n.method_ref(*ty, g).map(|m| m.declaring).unwrap_or_else(|| "Delegate".into());
                if let Some(lambda) = self.lambda_text(*method, target.as_deref()) {
                    return primary(format!("new {owner}({lambda})"));
                }
                if let Some(local) = n.method_definition(*method).and_then(|row| self.local_functions.get(&row)) {
                    return primary(format!("new {owner}({})", ident(local)));
                }
                if let Some(local) = self.closure_function(*method, target.as_deref()) {
                    return primary(format!("new {owner}({})", ident(&local)));
                }
                let Some(m) = n.method_ref(*method, g) else { return primary(format!("[0x{method:08X}]")) };
                let mut name = ident(&m.name);
                // ジェネリックなメソッドは、型引数を書く（メソッドのグループからは推論できない）。
                if !m.method_arguments.is_empty() {
                    name = format!("{name}<{}>", m.method_arguments.join(", "));
                }
                let source = format!("{}{name}", self.owner_prefix(target.as_deref(), &m.declaring, &ident(&m.name)));
                primary(format!("new {owner}({source})"))
            }
            Expr::NewArray { element, size } => {
                let element = n.type_token(*element, &[], g);
                // ジャグ配列（int[][]）は、大きさを最初の [] に入れる。型引数の中の [] （`(string, byte[])` など）は数えない。
                let mut base = element.as_str();
                while let Some(at) = base.ends_with(']').then(|| base.rfind('[')).flatten() {
                    base = &base[..at];
                }
                let rest = &element[base.len()..];
                primary(format!("new {base}[{}]{rest}", self.expr(size, 0)))
            }
            // 要素の型の無いもの（組み立てで断るので、ここには来ない）は、バイト数の byte の並び。
            Expr::StackAlloc { element, count, init, .. } => {
                let text = format!("stackalloc {}[{}]", element.as_ref().map_or_else(|| "byte".to_string(), |e| n.ty(e, g)), self.expr(count, 0));
                if init.is_empty() {
                    return (text, p::UNARY);
                }
                let values: Vec<String> = init.iter().map(|v| self.expr(v, 0)).collect();
                (format!("{text} {{ {} }}", values.join(", ")), p::UNARY)
            }
            Expr::ArrayInit { element, values } => {
                let element = n.type_token(*element, &[], g);
                // char の配列の要素は、IL では整数の定数（`new char[] { 35 }` は CS0266）。文字で書く。
                let values: Vec<String> = values
                    .iter()
                    .map(|v| match v {
                        Expr::Int(c) if element == "char" && (0..=0xFFFF).contains(c) => char_literal(*c as u16),
                        other => self.expr(other, 0),
                    })
                    .collect();
                primary(format!("new {element}[] {{ {} }}", values.join(", ")))
            }
            Expr::TypedArrayInit { element, values } => {
                let values: Vec<String> = values.iter().map(|v| self.expr(v, 0)).collect();
                primary(format!("new {}[] {{ {} }}", n.ty(element, g), values.join(", ")))
            }
            Expr::MultiArrayInit { method, sizes, values } => {
                let Some((element, _)) = n.method_owner(*method).and_then(|owner| n.multidimensional_array(owner)) else { return primary(format!("[0x{method:08X}]")) };
                let element_name = n.ty(&element, g);
                let values: Vec<String> = values
                    .iter()
                    .map(|v| match v {
                        Expr::Int(c) if element == Ty::Char && (0..=0xFFFF).contains(c) => char_literal(*c as u16),
                        other => self.expr(other, 0),
                    })
                    .collect();
                let dims: Vec<String> = sizes.iter().map(usize::to_string).collect();
                primary(format!("new {element_name}[{}] {}", dims.join(", "), nested_braces(&values, sizes)))
            }
            Expr::Element { array, index } => primary(format!("{}[{}]", self.target(array), self.expr(index, 0))),
            Expr::Elements { array, indices } => {
                let indices: Vec<String> = indices.iter().map(|i| self.expr(i, 0)).collect();
                primary(format!("{}[{}]", self.target(array), indices.join(", ")))
            }
            Expr::Length(array) => primary(format!("{}.Length", self.target(array))),
            Expr::Await { value, .. } => (format!("await {}", self.expr(value, p::UNARY)), p::UNARY),
            // `(T)(x as T)`（値型のパターン）は `(T)x`。
            Expr::Cast { ty, value } => {
                let inner = match &**value {
                    Expr::As { ty: inner_ty, value: inner } if inner_ty == ty => inner,
                    other => other,
                };
                let ty = n.type_token(*ty, &[], g);
                // 箱詰めした値のキャストは、`object` を通す（`(U)(object)token`）。型引数の値は、`(object)` が無いと別の型へ
                // キャストできない（CS0030）。
                if let Expr::Box { value, .. } = inner {
                    return (format!("({ty})(object){}", self.expr(value, p::UNARY)), p::UNARY);
                }
                (format!("({ty}){}", cast_operand(&ty, self.expr(inner, p::UNARY))), p::UNARY)
            }
            Expr::As { ty, value } => (format!("{} as {}", self.expr(value, p::RELATIONAL), n.type_token(*ty, &[], g)), p::RELATIONAL),
            // 値型の箱詰めは、C# では書かなくても起きる。
            Expr::Box { value, .. } => self.expr_with_level(value),
            Expr::TypeOf(ty) => primary(format!("typeof({})", n.open_type(*ty, g))),
            Expr::Token(ty) => primary(format!("typeof({}).TypeHandle", n.type_token(*ty, &[], g))),
            Expr::SizeOf(ty) => primary(format!("sizeof({})", n.type_token(*ty, &[], g))),
            Expr::FunctionPointer(method) => match n.method_ref(*method, g) {
                Some(m) => (format!("&{}.{}", m.declaring, ident(&m.name)), p::UNARY),
                None => primary(format!("[0x{method:08X}]")),
            },
            Expr::Assign(target, value) => (format!("{} = {}", self.expr(target, p::ASSIGN + 1), self.expr(value, p::ASSIGN)), p::ASSIGN),
            Expr::Conditional(condition, a, b) => (format!("{} ? {} : {}", self.expr(condition, p::COALESCE), self.expr(a, p::CONDITIONAL), self.expr(b, p::CONDITIONAL)), p::CONDITIONAL),
            Expr::Coalesce(a, b) => (format!("{} ?? {}", self.expr(a, p::COALESCE + 1), self.expr(b, p::COALESCE)), p::COALESCE),
            Expr::OrElse(a, b) => (format!("{} || {}", self.expr(a, p::OR_ELSE), self.expr(b, p::OR_ELSE + 1)), p::OR_ELSE),
            Expr::AndAlso(a, b) => (format!("{} && {}", self.expr(a, p::AND_ALSO), self.expr(b, p::AND_ALSO + 1)), p::AND_ALSO),
            Expr::Initializer { new, collection, members } => {
                let items: Vec<String> = if !collection.is_empty() {
                    collection
                        .iter()
                        .map(|args| match args.as_slice() {
                            [single] => self.expr(single, p::ASSIGN),
                            many => format!("{{ {} }}", many.iter().map(|a| self.expr(a, p::ASSIGN)).collect::<Vec<_>>().join(", ")),
                        })
                        .collect()
                } else {
                    members.iter().map(|(member, value)| format!("{member} = {}", self.expr(value, p::ASSIGN))).collect()
                };
                // 引数の無い `new C()` は、初期化子があれば `()` を省く。
                let created = match &**new {
                    Expr::New { method, args } if args.is_empty() => n.method_ref(*method, g).map_or_else(|| self.expr(new, p::PRIMARY), |m| format!("new {}", m.declaring)),
                    // 値型の `initobj` から作ったもの（`new Key { ColorType = 0 }`）。
                    Expr::Default(ty) => format!("new {}", n.ty(ty, g)),
                    other => self.expr(other, p::PRIMARY),
                };
                primary(format!("{created} {{ {} }}", items.join(", ")))
            }
            // 優先順位は関係演算より強く、単項より弱い。
            Expr::With { source, members } => {
                let items: Vec<String> = members.iter().map(|(member, value)| format!("{member} = {}", self.expr(value, p::ASSIGN))).collect();
                (format!("{} with {{ {} }}", self.expr(source, p::UNARY), items.join(", ")), p::SHIFT)
            }
            Expr::NullConditional(inner) => primary(format!("{}?", self.expr(inner, p::PRIMARY))),
            Expr::Interpolated(parts) => primary(self.interpolated_text(parts)),
            // 式木のラムダは、引数の型を書かない（置き場所の `Expression<D>` から決まる）。ラムダは代入と同じ、いちばん弱い優先順位。
            Expr::ExprLambda { parameters, body, .. } => {
                let names: Vec<String> = parameters.iter().map(|(id, name)| self.tree_parameter(*id, name)).collect();
                let head = if names.len() == 1 { names[0].clone() } else { format!("({})", names.join(", ")) };
                let depth = self.tree_scope.borrow().len();
                self.tree_scope.borrow_mut().extend(names.iter().cloned());
                let text = format!("{head} => {}", self.expr(body, 0));
                self.tree_scope.borrow_mut().truncate(depth);
                (text, 0)
            }
            Expr::LambdaParameter { id, name } => primary(self.tree_parameter(*id, name)),
            Expr::Collection(values) => primary(format!("[{}]", values.iter().map(|a| self.expr(a, 0)).collect::<Vec<_>>().join(", "))),
            Expr::NewOf { ty, args } => primary(format!("new {}({})", n.type_token(*ty, &[], g), args.iter().map(|a| self.expr(a, 0)).collect::<Vec<_>>().join(", "))),
        }
    }

    /// 文字列の補間（`$"{name} has {count,5:F2}"`）。文字列の部分は `{` `}` を二重にし、穴の値に `:` があれば括弧に入れる
    /// （`:` は書式の始まりなので、`?:` や `global::` はそのままでは書けない）。
    fn interpolated_text(&self, parts: &[Part]) -> String {
        let mut text = String::from("$\"");
        for part in parts {
            match part {
                Part::Text(literal) => {
                    let quoted = string_literal(literal);
                    text.push_str(&quoted[1..quoted.len() - 1].replace('{', "{{").replace('}', "}}"));
                }
                Part::Hole { value, alignment, format } => {
                    let inner = self.expr(value, p::COALESCE);
                    let inner = if inner.contains(':') { format!("({inner})") } else { inner };
                    let alignment = alignment.map(|a| format!(",{a}")).unwrap_or_default();
                    let format = format.as_ref().map(|f| format!(":{f}")).unwrap_or_default();
                    text.push_str(&format!("{{{inner}{alignment}{format}}}"));
                }
            }
        }
        text.push('"');
        text
    }
    /// メンバーを呼ぶ相手（`x.Method()` の `x`）。アドレスは、その指す先の名前。
    fn target(&self, target: &Expr) -> String {
        match target {
            Expr::AddressOf(inner) | Expr::Deref(inner) => self.expr(inner, p::PRIMARY),
            Expr::Box { value, .. } => self.expr(value, p::PRIMARY),
            other => self.expr(other, p::PRIMARY),
        }
    }

    /// 引数の並び。ByRef の引数は `ref x`（MethodDef で Out の印があれば `out x`）。
    fn arguments_text(&self, args: &[Expr], params: &[Ty], method: u32) -> String {
        // `ref readonly` の引数（C# 12。`Volatile.Read`）は、書き換えられるものなら `ref` で渡す（古い言語の版でも書ける）。
        let locations = if params.iter().any(|t| matches!(t.unmodified(), Ty::ByRef(_))) { self.names.location_parameters(method) } else { Vec::new() };
        let writable = |e: &Expr| match e {
            Expr::AddressOf(inner) => match &**inner {
                Expr::Local(_) | Expr::Element { .. } => true,
                Expr::Field { token, .. } => !self.names.is_readonly_field(*token),
                _ => false,
            },
            _ => false,
        };
        // out の印を読むのは、ref の引数があるときだけ（引数の表を引くので）。
        let outs = if params.iter().any(|t| matches!(t.unmodified(), Ty::ByRef(_))) { self.names.out_parameters(method) } else { Vec::new() };
        let ins = if params.iter().any(|t| matches!(t.unmodified(), Ty::ByRef(_))) { self.names.in_parameters(method) } else { Vec::new() };
        let modifier_of = |i: usize| {
            if outs.contains(&i) {
                "out"
            } else if ins.contains(&i) {
                "in"
            } else {
                "ref"
            }
        };
        let call = method;
        let overloaded = args.contains(&Expr::Null) && self.overloaded(method, args.len());
        args.iter()
            .enumerate()
            .map(|(i, a)| {
                let by_ref = params.get(i).is_some_and(|t| matches!(t.unmodified(), Ty::ByRef(_)));
                match a {
                    Expr::AddressOf(inner) if by_ref => {
                        let modifier = if locations.contains(&i) && writable(a) { "ref" } else { modifier_of(i) };
                        format!("{modifier} {}", self.expr(inner, p::UNARY))
                    }
                    // ref の引数をそのまま渡す（ref の先を渡し直す）。自分の out の引数を渡すなら、相手も out。
                    other if by_ref && !matches!(other, Expr::AddressOf(_)) => {
                        // 同じアセンブリのメソッドの印は確かなので、推測しない。
                        let known = self.names.knows_parameters(method);
                        let forwarded_out = !known && matches!(other, Expr::Arg(a) if self.out_arguments.contains(&(*a as u32)));
                        let modifier = if forwarded_out { "out" } else { modifier_of(i) };
                        format!("{modifier} {}", self.expr(other, p::UNARY))
                    }
                    // 小さい整数を受ける引数の定数: 同じ名前の、別の型を受けるメソッドに決まらないように、型を書く。
                    Expr::Int(_) if params.get(i).is_some_and(|t| matches!(t.unmodified(), Ty::I1 | Ty::U1 | Ty::I2 | Ty::U2 | Ty::U4)) && self.names.overloaded_at(method, i) => {
                        format!("({}){}", self.names.ty(&params[i], self.generics), self.expr(a, p::UNARY))
                    }
                    // `Expression.Quote(o => …)`: 受ける型が `Expression` では、ラムダの型が決まらない（CS8917）。
                    Expr::ExprLambda { lambda, .. } if params.get(i).is_some_and(|t| matches!(t.unmodified(), Ty::Named { .. })) => match self.names.instantiation(*lambda).and_then(|(_, methods)| methods.into_iter().next()) {
                        Some(delegate) => format!("(System.Linq.Expressions.Expression<{}>)({})", self.names.ty(&delegate, self.generics), self.expr(a, 0)),
                        None => self.expr(a, 0),
                    },
                    // 引数に渡すラムダは、デリゲートの型を書かない（`Where(n => n > 1)`）。受ける型が `Delegate` などなら、
                    // 型が決まらないので書く。
                    Expr::NewDelegate { target, method, .. } if params.get(i).is_some_and(|t| !matches!(self.names.ty(t, self.generics).as_str(), "Delegate" | "MulticastDelegate" | "System.Delegate" | "System.MulticastDelegate" | "object")) => {
                        match self.lambda_text_with(*method, target.as_deref(), self.names.lambda_overloaded_at(call, i)) {
                            Some(lambda) => lambda,
                            None => self.expr(a, 0),
                        }
                    }
                    // 引数の型は呼び先の署名のもの（`!0` / `!!0` は、呼び先の型引数の名前で書く。`AreEqual<Type>((Type)null, …)`）。
                    Expr::Null if overloaded => match (params.get(i), self.names.method_ref(method, self.generics)) {
                        (Some(ty), Some(callee)) => format!("({})null", self.names.ty(ty, &callee.generics)),
                        (Some(ty), None) => format!("({})null", self.names.ty(ty, self.generics)),
                        (None, _) => "null".to_string(),
                    },
                    other => self.expr(other, 0),
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// `decimal(int lo, int mid, int hi, bool isNegative, byte scale)` の引数が定数なら、そのリテラル（`1.5m`）。
fn decimal_literal(args: &[Expr]) -> Option<String> {
    let [Expr::Int(lo), Expr::Int(mid), Expr::Int(hi), negative, Expr::Int(scale)] = args else { return None };
    let negative = match negative {
        Expr::Bool(b) => *b,
        Expr::Int(n) => *n != 0,
        _ => return None,
    };
    let scale = usize::try_from(*scale).ok().filter(|&s| s <= 28)?;
    let bits = |v: i64| u128::from(v as i32 as u32);
    let magnitude = bits(*hi) << 64 | bits(*mid) << 32 | bits(*lo);
    let mut digits = magnitude.to_string();
    if scale > 0 {
        if digits.len() <= scale {
            digits = format!("{}{digits}", "0".repeat(scale + 1 - digits.len()));
        }
        digits.insert(digits.len() - scale, '.');
    }
    Some(format!("{}{digits}m", if negative { "-" } else { "" }))
}

/// 整数の定数式なら、計算の途中で 32 ビット（`Int`）か 64 ビット（`Long`）からあふれるか。定数式でなければ `None`。
fn constant_overflows(expr: &Expr) -> Option<bool> {
    fn eval(expr: &Expr) -> Option<(i64, bool, bool)> {
        match expr {
            Expr::Int(v) => Some((*v, false, false)),
            Expr::Long(v) => Some((*v, true, false)),
            Expr::Neg(inner) => {
                let (v, long, over) = eval(inner)?;
                let r = if long { v.checked_neg() } else { i32::try_from(v).ok().and_then(i32::checked_neg).map(i64::from) };
                Some((r.unwrap_or(0), long, over || r.is_none()))
            }
            Expr::Binary(op @ (BinOp::Add | BinOp::Sub | BinOp::Mul), a, b) => {
                let (x, long, over_a) = eval(a)?;
                let (y, long_b, over_b) = eval(b)?;
                if long != long_b {
                    return None;
                }
                let r = if long {
                    match op {
                        BinOp::Add => x.checked_add(y),
                        BinOp::Sub => x.checked_sub(y),
                        _ => x.checked_mul(y),
                    }
                } else {
                    let (x, y) = (i32::try_from(x).ok()?, i32::try_from(y).ok()?);
                    match op {
                        BinOp::Add => x.checked_add(y),
                        BinOp::Sub => x.checked_sub(y),
                        _ => x.checked_mul(y),
                    }
                    .map(i64::from)
                };
                Some((r.unwrap_or(0), long, over_a || over_b || r.is_none()))
            }
            _ => None,
        }
    }
    eval(expr).map(|(_, _, over)| over)
}

/// 二項演算子の優先順位。
fn binary_level(symbol: &str) -> u8 {
    match symbol {
        "*" | "/" | "%" => p::MULTIPLICATIVE,
        "+" | "-" => p::ADDITIVE,
        "<<" | ">>" => p::SHIFT,
        "&" => p::BIT_AND,
        "^" => p::BIT_XOR,
        _ => p::BIT_OR,
    }
}

/// フィールドの初期化子に移せる値（引数、`this`、ローカル変数、一時変数、ラムダを使わない）。
pub(super) fn is_initializer_value(value: &Expr) -> bool {
    let mut ok = true;
    value.walk(&mut |e| ok &= !matches!(e, Expr::Arg(_) | Expr::Local(_) | Expr::Temp(_) | Expr::NewDelegate { .. } | Expr::Exception));
    ok
}

/// メソッド `row` の文脈で、式を C# で書く（フィールドの初期化子の値）。
pub(super) fn expression_text(scope: &Scope, row: u32, generics: &Generics, value: &Expr) -> String {
    let names = scope.names;
    let arguments = names.method_def_sig(row).map(|s| ilview::argument_names(names, row, &s)).unwrap_or_default();
    let current_type = names.md.declaring_type(row).map(|t| names.type_def(t, &[], 0)).unwrap_or_default();
    let mut writer = Writer::new(scope, generics, &arguments, &[], &[], current_type);
    writer.type_row = names.md.declaring_type(row);
    writer.expr(value, p::ASSIGN)
}
/// メソッドのローカル変数の名前。捕まえた変数（戻した表示用のクラスのフィールド）は、もとの名前のまま。ほかの変数は、
/// それらと、式の中に入れるラムダの引数の名前を避けて、型から付ける。
fn method_local_names(names: &Names, locals: &[Ty], generics: &Generics, arguments: &[String], lifted: &super::closures::Lifted, functions: &HashMap<u32, String>) -> Vec<String> {
    // ローカル関数の名前も避ける（同じスコープに置くので、型から付けた `text` などと重なると CS0128）。
    let avoid: Vec<String> = arguments.iter().cloned().chain(lifted.captured.iter().map(|(_, n)| n.clone())).chain(lifted.parameters.iter().cloned()).chain(functions.values().cloned()).chain(lifted.functions.values().cloned()).collect();
    let mut list = local_names(names, locals, generics, &avoid);
    for (index, name) in &lifted.captured {
        if let Some(slot) = list.get_mut(*index as usize) {
            *slot = name.clone();
        }
    }
    list
}
/// ローカル変数の名前を、型から付ける（`num`、`text`、`list`）。引数の名前とも重ならないようにする。
pub fn local_names(names: &Names, locals: &[Ty], generics: &Generics, arguments: &[String]) -> Vec<String> {
    let mut used: HashSet<String> = arguments.iter().cloned().collect();
    locals
        .iter()
        .map(|ty| {
            let base = base_name(names, ty, generics);
            let mut name = base.clone();
            let mut counter = 2;
            while used.contains(&name) || super::names::is_keyword(&name) {
                name = format!("{base}{counter}");
                counter += 1;
            }
            used.insert(name.clone());
            name
        })
        .collect()
}

fn base_name(names: &Names, ty: &Ty, generics: &Generics) -> String {
    match ty.unmodified() {
        Ty::Bool => "flag".into(),
        Ty::Char => "c".into(),
        Ty::I1 | Ty::U1 | Ty::I2 | Ty::U2 | Ty::I4 | Ty::U4 | Ty::I8 | Ty::U8 => "num".into(),
        Ty::R4 | Ty::R8 => "value".into(),
        Ty::String => "text".into(),
        Ty::Object => "obj".into(),
        Ty::SzArray(_) | Ty::Array { .. } => "array".into(),
        Ty::Pointer(_) | Ty::IntPtr | Ty::UIntPtr => "ptr".into(),
        Ty::ByRef(inner) => base_name(names, inner, generics),
        Ty::Var(_) | Ty::MVar(_) => "item".into(),
        other => {
            // 型の名前の頭を小文字にする（`List<string>` → `list`、`IEnumerator<T>` → `enumerator`）。
            let full = names.ty(other, generics);
            let simple = full.split('<').next().unwrap_or(&full).rsplit('.').next().unwrap_or(&full).trim_end_matches('?');
            let simple = if simple.len() > 1 && simple.starts_with('I') && simple[1..].starts_with(|c: char| c.is_ascii_uppercase()) { &simple[1..] } else { simple };
            let mut chars = simple.chars().filter(|c| c.is_alphanumeric() || *c == '_');
            match chars.next() {
                Some(first) => first.to_lowercase().chain(chars).collect(),
                None => "local".into(),
            }
        }
    }
}

/// メソッドの本体を C# で書く。戻せなければ `Err` を返し、何も書かない（呼び出し側が IL の形で書く）。
pub fn write_method_body(scope: &Scope, row: u32, body: &MethodBody, generics: &Generics, depth: usize, text: &mut Text) -> Result<BodyMap, String> {
    let prepared = prepare(scope.names, scope.image, row, body)?;
    Ok(write_prepared(scope, row, prepared, generics, depth, text))
}

/// 組み立てた本体を C# で書く（`row` は書くメソッド。async メソッドは kickoff の行で、本体は MoveNext のもの）。
pub(super) fn write_prepared(scope: &Scope, row: u32, prepared: Prepared, generics: &Generics, depth: usize, text: &mut Text) -> BodyMap {
    let names = scope.names;
    let Prepared { signature, locals, mut statements, temps, applied, initializer, real_locals, lifted, .. } = prepared;
    // フィールドの宣言に移した初期化子（`writer.rs`）は、本体に書かない。
    if let Some(&moved) = scope.moved.get(&row) {
        statements.drain(..moved.min(statements.len()));
    }

    let arguments = ilview::argument_names(names, row, &signature);
    let local_names = method_local_names(names, &locals, generics, &arguments, &lifted, scope.local_functions);
    let current_type = names.md.declaring_type(row).map(|t| names.type_def(t, &[], 0)).unwrap_or_default();
    let mut writer = Writer::new(scope, generics, &arguments, &local_names, &locals, current_type);
    writer.closures = lifted.lambdas.clone();
    writer.captured_names = lifted.renamed.clone();
    writer.closure_functions = lifted.functions.clone();
    writer.struct_functions = lifted.struct_functions.clone();
    writer.struct_names = lifted.struct_names.clone();
    let has_this = signature.has_this && !signature.explicit_this;
    writer.out_arguments = names.out_parameters((METHOD_DEF as u32) << 24 | row).into_iter().map(|i| i as u32 + has_this as u32).collect();
    writer.type_row = names.md.declaring_type(row);
    writer.method_row = Some(row);
    // ローカル関数の本体のラベルは、外のメソッドのラベルと名前を分ける（同じスコープの中なので CS0158）。
    if scope.local_functions.contains_key(&row) {
        writer.label_prefix = format!("IL_{row:x}_");
    }
    writer.argument_types = has_this.then_some(None).into_iter().chain(signature.params.iter().map(|t| Some(t.clone()))).collect();
    let context = sugar::Context { names, returns_void: true, locals: 0, local_types: &[], captured: &[], readers: &[], scopes: &[] };
    let mut caches = false;
    super::ast::visit_expressions(&statements, &mut |e| caches |= sugar::is_cache_field(&context, e));
    writer.inline_lambdas = !caches;
    // 本体の括弧は、初期化子の行（頭の次の行）のあとに書く。
    if let Some(stmt) = &initializer {
        if let Some(line) = writer.initializer_text(stmt) {
            let line = text.line(depth, &line);
            writer.point(stmt, line);
        }
    }
    writer.returns_ref = matches!(signature.ret.unmodified(), Ty::ByRef(_));
    writer.read_only_arguments = names.in_parameters((METHOD_DEF as u32) << 24 | row).into_iter().map(|i| i as u32 + has_this as u32).collect();
    text.line(depth - 1, "{");
    writer.ref_temps = ref_temps_at_assignment(&statements, &temps);
    writer.ref_variables = temps.iter().filter(|(_, ty)| ty.as_ref().is_some_and(|t| matches!(t.unmodified(), Ty::ByRef(_)))).map(|(t, _)| *t).collect();
    write_declarations(names, generics, &statements, &locals, &local_names, &arguments, &applied, &temps, &writer.ref_temps, writer.returns_ref, &writer.read_only_arguments, depth, text);
    writer.block(&statements, depth, text);
    writer.resolve_lambdas(text);
    let visible = writer.visible_names();
    let points = writer.points.into_values().collect();
    let lambdas = std::mem::take(&mut writer.lambdas).into_values().collect();
    // 合成した PDB には IL のローカル変数だけ。表示用のクラスを入れたものは `CS$<>8__locals0`（式の評価が、そのフィールドを
    // 捕まえた変数として見せる）。
    let pdb_locals = local_names
        .into_iter()
        .take(real_locals)
        .enumerate()
        .map(|(i, name)| match lifted.slots.iter().position(|&s| s as usize == i) {
            Some(n) => (i as u32, format!("CS$<>8__locals{n}")),
            None => (i as u32, name),
        })
        .collect();
    BodyMap { points, locals: pdb_locals, end: applied.end, lambdas, classes: lifted.classes.iter().copied().collect(), visible }
}

/// メソッドの本体を、C# の文の木にしたもの（書く前）。
pub(super) struct Prepared {
    pub signature: super::sig::MethodSig,
    /// ローカル変数の型。戻した表示用のクラスの、捕まえた変数の分が後ろに付く（`real_locals` から）。
    pub locals: Vec<Ty>,
    pub statements: Vec<Stmt>,
    /// 一時変数と、その型（分かれば）。
    pub temps: Vec<(u32, Option<Ty>)>,
    pub applied: sugar::Applied,
    /// コンストラクターの初期化子にする呼び出し。
    pub initializer: Option<Stmt>,
    /// 初期化子の呼び出しより前にあった文の数（フィールドの初期化子。`writer.rs` がフィールドの宣言に移す）。
    pub before_initializer: usize,
    /// IL のローカル変数の数。
    pub real_locals: usize,
    /// 戻した表示用のクラス（`closures.rs`）。
    pub lifted: super::closures::Lifted,
    /// async メソッドの待つ所の「中断、再開」の IL オフセット（MoveNext の。合成した PDB に入れる）。
    pub awaits: Vec<(u32, u32)>,
}

/// IL から文の木を組み立て、制御構造と書き方を戻す。戻せなければ `Err`。
pub(super) fn prepare(names: &Names, image: &[u8], row: u32, body: &MethodBody) -> Result<Prepared, String> {
    prepare_with(names, image, row, body, false, None)
}

/// 表示用のクラスのラムダのメソッドを、式の中に入れるために組み立てる。入れ子の表示用のクラスの、外側を指すフィールドを
/// 書き方を戻す前にほどく（`closures::flatten_parent_fields`）。
pub(super) fn prepare_closure_lambda(names: &Names, image: &[u8], row: u32, body: &MethodBody) -> Result<Prepared, String> {
    prepare_with(names, image, row, body, true, None)
}

/// async メソッドの kickoff（`asyncs.rs`）。状態機械の `MoveNext` を、この kickoff の本体として組み立てるときの情報。
struct Kickoff {
    /// kickoff の MethodDef の行（引数の名前）。
    row: u32,
    /// 状態機械のフィールドの名前 → kickoff の引数と `this`。
    fields: HashMap<String, Expr>,
    signature: super::sig::MethodSig,
    this_type: Option<Ty>,
    /// 値を返さない（void、Task、ValueTask）。
    returns_void: bool,
}

/// async メソッドを、`async` / `await` の本体として組み立てたもの。
pub(super) struct AsyncPrepared {
    pub prepared: Prepared,
    pub machine: super::asyncs::Machine,
}

/// `row` が async メソッドの kickoff なら、状態機械の `MoveNext` を、その本体として組み立てる（D-120）。形が違えば `None`
/// （今までどおり、kickoff と状態機械のまま書く）。
pub(super) fn prepare_async(names: &Names, image: &[u8], row: u32, body: &MethodBody) -> Option<AsyncPrepared> {
    prepare_async_with(names, image, row, body, false)
}

/// `prepare_async` の、ラムダの版。表示用のクラスのラムダ（`closure_lambda`）は、入れ子の表示用のクラスの外側を指す
/// フィールドをほどく（`prepare_closure_lambda` と同じ）。
pub(super) fn prepare_async_with(names: &Names, image: &[u8], row: u32, body: &MethodBody, closure_lambda: bool) -> Option<AsyncPrepared> {
    let signature = names.method_def_sig(row)?;
    let locals = names.local_types(body.local_signature);
    let machine = super::asyncs::machine(names, row, &locals)?;
    let statements = built_statements(names, image, row, body, &signature, &locals).ok()?;
    let arguments = ilview::argument_names(names, row, &signature);
    let fields = super::asyncs::kickoff_fields(names, &machine, &statements, &arguments)?;
    // 構造体の `this`（`<>4__this` は写し）は、書き換えると意味が変わるので断る。
    let this_type = this_type(names, row, &signature);
    if matches!(this_type, Some(Ty::Named { value_type: true, .. } | Ty::Generic { value_type: true, .. })) {
        return None;
    }
    let returns_void = signature.ret.is_void() || matches!(signature.ret.unmodified(), Ty::Named { .. });
    let move_next = body::read(image, names.md.cell(METHOD_DEF, machine.move_next, 0)).ok()?;
    let kickoff = Kickoff { row, fields, signature, this_type, returns_void };
    let prepared = prepare_with(names, image, machine.move_next, &move_next, closure_lambda, Some(&kickoff)).ok()?;
    Some(AsyncPrepared { prepared, machine })
}

/// 組み立てただけの文（制御構造の前）。
fn built_statements(names: &Names, image: &[u8], row: u32, body: &MethodBody, signature: &super::sig::MethodSig, locals: &[Ty]) -> Result<Vec<Stmt>, String> {
    let code: Vec<Instruction> = il::instructions(body.code).collect();
    if code.last().map_or(0, Instruction::end) as usize != body.code.len() {
        return Err(tr!("Cannot read the IL to the end"));
    }
    let effect = |instruction: &Instruction| ilview::stack_effect(names, signature, instruction);
    let depths = flow::stack_depths(&code, &body.clauses, &effect);
    let this_type = this_type(names, row, signature);
    let built = build::build(&build::Method { names, signature, locals, code: &code, clauses: &body.clauses, depths: &depths, image, this_type, constructor: false, row: Some(row) })?;
    Ok(built.body)
}

fn prepare_with(names: &Names, image: &[u8], row: u32, body: &MethodBody, closure_lambda: bool, kickoff: Option<&Kickoff>) -> Result<Prepared, String> {
    let signature = names.method_def_sig(row).ok_or_else(|| tr!("Cannot read the signature"))?;
    let mut locals = names.local_types(body.local_signature);
    let real_locals = locals.len();
    let code: Vec<Instruction> = il::instructions(body.code).collect();
    if code.last().map_or(0, Instruction::end) as usize != body.code.len() {
        return Err(tr!("Cannot read the IL to the end"));
    }
    let effect = |instruction: &Instruction| ilview::stack_effect(names, &signature, instruction);
    let depths = flow::stack_depths(&code, &body.clauses, &effect);
    let this_type = this_type(names, row, &signature);
    let constructor = this_type.is_some() && names.md.string(names.md.cell(METHOD_DEF, row, 3)) == ".ctor";
    let value_type = matches!(this_type, Some(Ty::Named { value_type: true, .. } | Ty::Generic { value_type: true, .. }));
    let mut built = build::build(&build::Method { names, signature: &signature, locals: &locals, code: &code, clauses: &body.clauses, depths: &depths, image, this_type: this_type.clone(), constructor, row: kickoff.is_none().then_some(row) })?;
    let mut statements = std::mem::take(&mut built.body);
    // async メソッドの MoveNext は、制御構造を組む前に、状態機械を `await` に戻す（再開の振り分けは try の中へ飛ぶ goto）。
    let mut awaits = Vec::new();
    let mut hoisted = Vec::new();
    let mut clearable = Vec::new();
    if let Some(kickoff) = kickoff {
        let rewritten = super::asyncs::rewrite(names, &mut statements, &kickoff.fields, &mut locals, &mut built.temps)?;
        awaits = rewritten.awaits;
        hoisted = rewritten.hoisted;
        clearable = rewritten.clearable;
    }
    structure::structure(&mut statements)?;
    super::fixed::form(&mut statements, &locals)?;
    // 状態機械のフィールドにした変数の、スコープの終わりの片付け（`x = null;`）を消す（表示用のクラスを戻す前に）。
    super::asyncs::remove_scope_clears(&mut statements, &clearable);
    // 式木のラムダ（`Expression.Lambda` の組み立て）を C# のラムダに戻す（表示用のクラスを戻す前に。D-125）。
    super::exprtree::lift(names, &mut locals, &mut statements);
    // C# 12 のコレクション式（スパンを受ける所へのインライン配列）を `[a, b]` に戻す。
    super::inline_arrays::restore(names, &mut statements, &mut built.temps);
    if closure_lambda {
        super::closures::flatten_parent_fields(names, &mut statements);
    }
    // 捕まえた変数を、表示用のクラスのフィールドから変数に戻す（書き方の変換の前に。最初の代入での宣言にまとめるため）。
    // async メソッドの引数の名前は、kickoff のもの（MoveNext の引数は状態機械だけ）。
    let (signature, this_type) = match kickoff {
        Some(k) => (k.signature.clone(), k.this_type.clone()),
        None => (signature, this_type),
    };
    let arguments = ilview::argument_names(names, kickoff.map_or(row, |k| k.row), &signature);
    let mut lifted = super::closures::lift(names, image, kickoff.map_or(row, |k| k.row), &arguments, &mut locals, &mut statements);
    // ラムダとローカル関数が捕まえた変数（巻き上げた async の変数は含めない）。
    let captured: Vec<u16> = lifted.captured.iter().map(|(index, _)| *index).collect();
    // 巻き上げた変数（`<x>5__N`）は、捕まえた変数と同じく、新しいローカル変数として名前を付ける。
    lifted.captured.extend(hoisted);
    let returns_void = kickoff.map_or_else(|| signature.ret.is_void(), |k| k.returns_void);
    // 書き方を戻す変換が C# の規則（goto の届く範囲、switch の節の終わり）を崩したら、戻す前の形にする。戻す前の形は
    // `structure` が確かめてあるので、コンパイルできる（書き方は IL に近くなる）。
    // 戻した式木のラムダの本体には、書き方を戻す変換を効かせない（`?.` などは式木に書けない）。
    super::exprtree::seal(&mut statements);
    let before_sugar = statements.clone();
    let context = sugar::Context { names, returns_void, locals: locals.len(), local_types: &locals, captured: &captured, readers: &lifted.readers, scopes: &lifted.scopes };
    let mut applied = sugar::apply_flow(&context, &mut statements);
    sugar::finish_switch_returns(&context, &mut statements);
    let written = structure::check_written(&statements).is_ok();
    if !written {
        statements = before_sugar;
        applied = sugar::Applied::default();
        sugar::strip_delegate_caches(&context, &mut statements);
        sugar::apply_temps(&context, &mut statements);
        structure::remove_shadowed_labels(&mut statements);
    }
    // 要素の値に `?:` があるコレクション式は、一時変数を畳んだあとで形がそろう。
    super::inline_arrays::restore(names, &mut statements, &mut built.temps);
    structure::remove_shadowed_labels(&mut statements);
    // 表示用のクラスのローカル関数の宣言（D-123 の 2 版）を入れてから、宣言を最初の代入にまとめる。戻す前の形にしたときも
    // 入れる（外のメソッドは、表示用のクラスを消してある）。
    super::closures::place_functions(names, &mut statements, &lifted.placements);
    applied.in_lambdas = sugar::used_in_lambdas(&context, &statements);
    if written {
        if kickoff.is_none() && names.is_finalizer(row) {
            strip_base_finalize(&mut statements, &mut applied.end);
        }
        sugar::init_only_members(&context, &mut statements, &mut built.temps);
        sugar::declare(&context, &mut statements, &mut applied);
    }
    sugar::declare_in_loops(&context, &mut statements, &mut applied);
    // 型を見て直す: 否定（`!(a <= b)` → `a > b`）と、型の違う `??`。ローカル変数の型は、表示用のクラスを戻したあとの並び（前の分は同じ番号）。
    let typed = build::Method { names, signature: &signature, locals: &locals, code: &code, clauses: &body.clauses, depths: &depths, image, this_type, constructor, row: kickoff.is_none().then_some(row) };
    build::simplify_negations(&typed, &built.temps, &mut statements);
    build::fit_values(&typed, &built.temps, &mut statements);
    rename_colliding_temps(&mut statements, &mut built.temps, &arguments, &lifted.captured);
    let (initializer, before_initializer) = if constructor { take_initializer(&mut statements, value_type)?.map_or((None, 0), |(stmt, index)| (Some(stmt), index)) } else { (None, 0) };
    Ok(Prepared { signature, locals, statements, temps: built.temps, applied, initializer, before_initializer, real_locals, lifted, awaits })
}

/// 引数か捕まえた変数と同じ名前になる一時変数（`t1` という引数のある本体の `t1`）の番号を変える。
fn rename_colliding_temps(statements: &mut [Stmt], temps: &mut [(u32, Option<Ty>)], arguments: &[String], captured: &[(u16, String)]) {
    let taken = |temp: u32| {
        let name = build::temp_name(temp);
        arguments.contains(&name) || captured.iter().any(|(_, n)| *n == name)
    };
    let mut next = temps.iter().map(|(t, _)| *t).filter(|t| *t >= 0xF000_0000).max().unwrap_or(0xF000_0000) + 1;
    let mut renamed: HashMap<u32, u32> = HashMap::new();
    for (temp, _) in temps.iter_mut().filter(|(t, _)| taken(*t)) {
        while taken(next) {
            next += 1;
        }
        renamed.insert(*temp, next);
        *temp = next;
        next += 1;
    }
    if renamed.is_empty() {
        return;
    }
    super::ast::visit_expressions_mut(statements, &mut |e| {
        if let Expr::Temp(t) = e {
            if let Some(to) = renamed.get(t) {
                *t = *to;
            }
        }
    });
}

/// 本体の頭の、ローカル変数と一時変数の宣言。
#[allow(clippy::too_many_arguments)]
fn write_declarations(
    names: &Names,
    generics: &Generics,
    statements: &[Stmt],
    locals: &[Ty],
    local_names: &[String],
    arguments: &[String],
    applied: &sugar::Applied,
    temps: &[(u32, Option<Ty>)],
    ref_temps: &HashMap<u32, Ty>,
    by_ref_return: bool,
    read_only_arguments: &[u32],
    depth: usize,
    text: &mut Text,
) {
    // ref の変数は、宣言に初期化子が要る（CS8174）。ほかの変数を指すことがあるので、後ろに書く。
    let mut references = Vec::new();
    let on_stack = stack_variables(statements, &|variable| {
        let ty = match variable {
            Var::Local(l) => locals.get(l as usize),
            Var::Temp(t) => temps.iter().find(|(temp, _)| *temp == t).and_then(|(_, ty)| ty.as_ref()),
        };
        matches!(ty.map(Ty::unmodified), Some(Ty::Generic { token, .. }) if names.is_system_generic(*token, "Span`1") || names.is_system_generic(*token, "ReadOnlySpan`1"))
    });
    // 文の中で宣言する変数（foreach、using、最初の代入）と、使われなくなった変数は、先頭では宣言しない。
    let mut used = HashSet::new();
    super::ast::visit_expressions(statements, &mut |e| {
        if let Expr::Local(l) = e {
            used.insert(*l);
        }
    });
    // fixed 文のポインターの変数は、fixed の欄で宣言する（書き方を戻す変換を取り消したときも同じ）。
    super::ast::visit(statements, &mut |s| {
        if let StmtKind::Fixed { local, .. } = s.kind {
            used.remove(&local);
        }
    });
    // 先頭で宣言する変数は、C# のフロー解析で「代入されていない」とされることがある（構造体のフィールドだけに代入する、
    // goto で代入を飛び越す）。IL のローカル変数は 0 で初期化されるので、`= default` は IL と同じ意味。
    let has_gotos = {
        let mut found = false;
        super::ast::visit(statements, &mut |s| found |= matches!(s.kind, StmtKind::Goto(_) | StmtKind::Label(_)));
        found
    };
    // ラムダの中だけで使う、捕まえた変数。
    used.extend(&applied.in_lambdas);
    // 代入より前に読むかもしれない変数（C# の確実な代入で断られる。goto のある本体は、上の has_gotos ですべて）。
    let outs = |method: u32| names.knows_parameters(method).then(|| names.out_parameters(method));
    let unassigned = if has_gotos { HashSet::new() } else { super::assigned::read_before_assigned(statements, &outs) };
    // ラムダの中で使う捕まえた変数で、外の本体では代入しないもの（表示用のクラスのフィールドは 0 から始まる）。
    let mut stored = HashSet::new();
    super::ast::visit(statements, &mut |s| {
        if let StmtKind::Assign(Expr::Local(l), _) | StmtKind::Declare { local: l, .. } | StmtKind::Foreach { local: l, .. } | StmtKind::Using { local: Some(l), .. } = &s.kind {
            stored.insert(*l);
        }
    });
    for (index, (ty, name)) in locals.iter().zip(local_names).enumerate().filter(|(i, _)| !applied.declared.contains(&(*i as u16)) && used.contains(&(*i as u16))) {
        let value_type = matches!(ty.unmodified(), Ty::Named { value_type: true, .. } | Ty::Generic { value_type: true, .. } | Ty::Var(_) | Ty::MVar(_));
        let read_early = unassigned.contains(&Var::Local(index as u16)) || applied.in_lambdas.contains(&(index as u16)) && !stored.contains(&(index as u16));
        let initializer = if (has_gotos || value_type || read_early) && !matches!(ty.unmodified(), Ty::ByRef(_)) { " = default" } else { "" };
        if let Ty::ByRef(element) = ty.unmodified() {
            references.push((Expr::Local(index as u16), (**element).clone(), name.clone()));
            continue;
        }
        // 宣言のあとで `stackalloc` を入れるスパンは、`scoped` にしないと、外へ出せる変数とみなされる（CS8353）。
        let scoped = if on_stack.contains(&Var::Local(index as u16)) { "scoped " } else { "" };
        text.line(depth, &format!("{scoped}{} {name}{initializer};", declared_type(names, ty, generics)));
    }
    // 使われている一時変数だけを宣言する（消した代入の分は要らない）。
    let mut used = HashSet::new();
    collect_statement_temps(statements, &mut used);
    for (temp, ty) in temps.iter().filter(|(t, _)| used.contains(t) && !ref_temps.contains_key(t)) {
        // goto が残ると、C# のフロー解析は代入を飛び越すと見る（CS0165）。ローカル変数と同じく `= default` にする。
        let initializer = if (has_gotos || unassigned.contains(&Var::Temp(*temp))) && !ty.as_ref().is_some_and(|t| matches!(t.unmodified(), Ty::ByRef(_))) { " = default" } else { "" };
        if let Some(Ty::ByRef(element)) = ty.as_ref().map(Ty::unmodified) {
            references.push((Expr::Temp(*temp), (**element).clone(), temp_name(*temp)));
            continue;
        }
        let ty = ty.as_ref().map_or_else(|| "object".to_string(), |t| declared_type(names, t, generics));
        let scoped = if on_stack.contains(&Var::Temp(*temp)) { "scoped " } else { "" };
        text.line(depth, &format!("{scoped}{ty} {}{initializer};", temp_name(*temp)));
    }
    let returned = {
        let mut found = Vec::new();
        super::ast::visit(statements, &mut |s| {
            if let StmtKind::Return(Some(value)) = &s.kind {
                value.walk(&mut |e| found.push(e.clone()));
            }
        });
        found
    };
    for (variable, element, name) in references {
        let element = names.ty(&element, generics);
        // 初めに指す先は、読まれない。スパンは型引数にできないので、あとで指す変数か引数を、初めから指す（CS9244）。
        let first = element.starts_with("Span<") || element.starts_with("ReadOnlySpan<");
        let pointed = first.then(|| first_pointed(statements, &variable)).flatten().and_then(|e| match e {
            Expr::Local(l) => local_names.get(l as usize).cloned(),
            Expr::Arg(a) => arguments.get(a as usize).cloned(),
            _ => None,
        });
        // ローカル変数や、外へ出せない引数の先を指すことがあるので、`scoped`（CS8374、CS9079）。ref で返すものと、初めから
        // 指す先で範囲が決まるもの（スパン。CS8352）は除く。
        let scoped = if pointed.is_some() || by_ref_return && returned.contains(&variable) { "" } else { "scoped " };
        let initial = if let Some(name) = pointed {
            name
        } else if names.has_null_ref() {
            format!("System.Runtime.CompilerServices.Unsafe.NullRef<{element}>()")
        } else {
            format!("(new {element}[1])[0]")
        };
        // 読み取り専用のもの（`in` の引数、readonly のフィールド、`ref readonly` の戻り値）を指すことがあれば `ref readonly`。
        let mark = if points_to_readonly(names, statements, &variable, read_only_arguments) { "readonly " } else { "" };
        text.line(depth, &format!("{scoped}ref {mark}{element} {name} = ref {initial};"));
    }
}

/// ref の変数が、読み取り専用のものを指すことがあるか。
fn points_to_readonly(names: &Names, statements: &[Stmt], variable: &Expr, read_only_arguments: &[u32]) -> bool {
    let mut found = false;
    super::ast::visit(statements, &mut |s| {
        if let StmtKind::Assign(target, value) = &s.kind {
            if target == variable {
                found |= is_readonly_location(names, value, read_only_arguments);
            }
        }
    });
    found
}

/// ref の変数に入れる値が、読み取り専用のもの（`in` の引数、readonly のフィールド、`ref readonly` の戻り値）を指すか。
fn is_readonly_location(names: &Names, value: &Expr, read_only_arguments: &[u32]) -> bool {
    match if let Expr::AddressOf(inner) = value { &**inner } else { value } {
        Expr::Arg(a) => read_only_arguments.contains(&(*a as u32)),
        Expr::Field { token, .. } => names.is_readonly_field(*token),
        Expr::Property { method, .. } | Expr::Call { method, .. } => names.method_sig(*method).is_some_and(|s| is_readonly_ref(&s.ret)),
        _ => false,
    }
}

/// `ref readonly` の戻り値の型（modreq つきの ByRef）か。
fn is_readonly_ref(ty: &Ty) -> bool {
    match ty {
        Ty::ByRef(inner) => matches!(**inner, Ty::Modified { required: true, .. }),
        Ty::Modified { required: true, inner, .. } => matches!(**inner, Ty::ByRef(_)),
        _ => false,
    }
}

/// ref の変数が最初に指す、ローカル変数か引数。
fn first_pointed(statements: &[Stmt], variable: &Expr) -> Option<Expr> {
    let mut found = None;
    super::ast::visit(statements, &mut |s| {
        if let StmtKind::Assign(target, Expr::AddressOf(inner)) = &s.kind {
            if target == variable && found.is_none() && matches!(**inner, Expr::Local(_) | Expr::Arg(_)) {
                found = Some((**inner).clone());
            }
        }
    });
    found
}

/// `stackalloc` のスパンを（ほかの変数を通して）入れる変数。値を丸ごと写す代入（`?:` の枝を含む）だけをたどる。
fn stack_variables(statements: &[Stmt], is_span: &dyn Fn(Var) -> bool) -> HashSet<Var> {
    fn sources(value: &Expr, out: &mut Vec<Expr>) {
        match value {
            Expr::Conditional(_, a, b) => {
                sources(a, out);
                sources(b, out);
            }
            Expr::Convert { value, .. } => sources(value, out),
            // スパンの一部（`span.Slice(0, n)`）も、同じ所を指す。
            Expr::Call { target: Some(target), .. } => match &**target {
                Expr::AddressOf(inner) if matches!(**inner, Expr::Local(_) | Expr::Temp(_)) => out.push((**inner).clone()),
                other => sources(other, out),
            },
            other => out.push(other.clone()),
        }
    }
    let variable = |e: &Expr| match e {
        Expr::Local(l) => Some(Var::Local(*l)),
        Expr::Temp(t) => Some(Var::Temp(*t)),
        _ => None,
    };
    let mut assigned: Vec<(Var, Vec<Expr>)> = Vec::new();
    super::ast::visit(statements, &mut |s| {
        let (target, value) = match &s.kind {
            StmtKind::Assign(target, value) => (variable(target), value),
            StmtKind::Declare { local, value } => (Some(Var::Local(*local)), value),
            _ => return,
        };
        if let Some(target) = target {
            let mut found = Vec::new();
            sources(value, &mut found);
            let call = matches!(value, Expr::Call { .. } | Expr::Convert { .. });
            if !call || is_span(target) {
                assigned.push((target, found));
            }
        }
    });
    let mut out = HashSet::new();
    loop {
        let before = out.len();
        for (target, values) in &assigned {
            if values.iter().any(|v| matches!(v, Expr::StackAlloc { span: true, .. }) || variable(v).is_some_and(|v| out.contains(&v))) {
                out.insert(*target);
            }
        }
        if out.len() == before {
            return out;
        }
    }
}

/// ファイナライザーの本体（`try { … } finally { base.Finalize(); }`）から、コンパイラの足した外側を外す。
fn strip_base_finalize(statements: &mut Vec<Stmt>, closing: &mut Vec<u32>) {
    let [Stmt { kind: StmtKind::Try { body, catches, finally: Some(finally), .. }, .. }, rest @ ..] = statements.as_mut_slice() else { return };
    let base_only = matches!(finally.as_slice(), [Stmt { kind: StmtKind::Expr(Expr::Call { target: Some(target), .. }), .. }] if **target == Expr::Base);
    let after = rest.iter().position(|s| !matches!(s.kind, StmtKind::Label(_))).unwrap_or(rest.len());
    if !catches.is_empty() || !base_only || !matches!(&rest[after..], [] | [Stmt { kind: StmtKind::Return(None), .. }]) {
        return;
    }
    let mut body = std::mem::take(body);
    let labels: Vec<Stmt> = rest[..after].to_vec();
    // 消した文の系列点は、閉じ括弧に寄せる。
    let last = if matches!(body.last(), Some(Stmt { kind: StmtKind::Return(None), .. })) { body.pop() } else { None };
    for stmt in finally.iter().chain(rest.iter()).chain(&last) {
        closing.extend(stmt.il.iter().chain(&stmt.merged));
    }
    body.extend(labels);
    *statements = body;
}

/// コンストラクターの本体から、`this` に呼ぶコンストラクター（初期化子にするもの）を取り出す。C# の初期化子に書けるのは、
/// 本体の一番外の文で、引数がローカル変数を使わないもの。書けなければ C# に戻さない（IL の形で見せる）。
/// 取り出した呼び出しと、その前にあった文の数。
fn take_initializer(statements: &mut Vec<Stmt>, value_type: bool) -> Result<Option<(Stmt, usize)>, String> {
    // 呼び出しの前に分かれ道があると、`this` が一時変数を通るので、`this = new C(…)` の形で届く（一時変数は sugar で
    // `this` に戻る）。クラスでは `this` に代入できないので、これも初期化子。構造体では、本体の頭にあるときだけ
    // （途中の `this = new S(…)` は、ふつうの代入）。
    for (index, stmt) in statements.iter_mut().enumerate() {
        if value_type && index > 0 {
            break;
        }
        if let StmtKind::Assign(Expr::Arg(0) | Expr::Deref(_), Expr::New { method, args }) = &stmt.kind {
            if matches!(&stmt.kind, StmtKind::Assign(Expr::Deref(inner), _) if **inner != Expr::Arg(0)) {
                continue;
            }
            stmt.kind = StmtKind::Expr(Expr::Call { method: *method, target: Some(Expr::Arg(0).boxed()), args: args.clone(), virtual_call: false });
        }
    }
    let is_call = |s: &Stmt| matches!(&s.kind, StmtKind::Expr(Expr::Call { target: Some(t), .. }) if matches!(**t, Expr::Arg(0)));
    let Some(index) = statements.iter().position(is_call) else {
        let mut nested = false;
        super::ast::visit(statements, &mut |s| nested |= is_call(s));
        return if nested { Err(tr!("The call to the base constructor is inside a statement")) } else { Ok(None) };
    };
    let index = inline_initializer_arguments(statements, index);
    // 先にフィールドへ入れた引数（プライマリ コンストラクターの捕まえた引数）を初期化子で読む所は、引数で書く（CS0120）。
    let stored: Vec<(Expr, Expr)> = statements[..index]
        .iter()
        .filter_map(|s| match &s.kind {
            StmtKind::Assign(field @ Expr::Field { target: Some(t), .. }, value @ Expr::Arg(_)) if **t == Expr::Arg(0) => Some((field.clone(), value.clone())),
            _ => None,
        })
        .collect();
    statements[index].for_each_expression_mut(&mut |e| {
        e.walk_mut(&mut |x| {
            if let Some((_, value)) = stored.iter().find(|(field, _)| field == x) {
                *x = value.clone();
            }
        })
    });
    let mut uses_locals = false;
    for e in statements[index].expressions() {
        e.walk(&mut |e| uses_locals |= matches!(e, Expr::Local(_) | Expr::Temp(_)));
    }
    if uses_locals {
        return Err(tr!("The base constructor's arguments use local variables"));
    }
    Ok(Some((statements.remove(index), index)))
}

/// 初期化子にする呼び出し（`statements[index]`）のすぐ前で、引数を入れておくだけのローカル変数と一時変数
/// （`V = default(T); base(V)`、`t = new string[] { … }; base(t, …)`。C# のコンパイラが作る）を、引数の所に戻す。
/// 戻すのは、その変数がこの代入と呼び出しの 1 か所にしか出てこず、呼び出しの中でほかの副作用より先に読むものだけ
/// （評価の順番が変わらない）。後ろから順に戻す。呼び出しの新しい位置を返す。
fn inline_initializer_arguments(statements: &mut Vec<Stmt>, mut index: usize) -> usize {
    while index > 0 {
        // 書き方を戻す変換が、最初の代入を宣言（`T v = default;`）にしていることがある。宣言の変数は式の欄に無いので、数えるのは 1 回少ない。
        let (var, value, declared) = match &statements[index - 1].kind {
            StmtKind::Assign(var @ (Expr::Local(_) | Expr::Temp(_)), value) => (var.clone(), value.clone(), false),
            StmtKind::Declare { local, value } => (Expr::Local(*local), value.clone(), true),
            _ => break,
        };
        let mut count = 0;
        super::ast::visit_expressions(statements, &mut |e| count += (*e == var) as usize);
        let StmtKind::Expr(call) = &mut statements[index].kind else { break };
        if count + declared as usize != 2 || !build::read_first(call, &var) {
            break;
        }
        call.walk_mut(&mut |e| {
            if *e == var {
                *e = value.clone();
            }
        });
        let removed = statements.remove(index - 1);
        index -= 1;
        statements[index].absorb(&removed);
    }
    index
}

/// インスタンスメソッドの `this` の型（宣言している型。ジェネリックなら型引数をそのまま並べたもの）。
fn this_type(names: &Names, row: u32, signature: &super::sig::MethodSig) -> Option<Ty> {
    if !signature.has_this || signature.explicit_this {
        return None;
    }
    let owner = names.md.declaring_type(row)?;
    let token = 0x0200_0000 | owner;
    let value_type = matches!(names.type_kind(owner), super::decl::TypeKind::Struct | super::decl::TypeKind::Enum);
    let count = names.md.type_parameter_count(owner) as u32;
    Some(if count == 0 { Ty::Named { token, value_type } } else { Ty::Generic { token, value_type, arguments: (0..count).map(Ty::Var).collect() } })
}

/// 宣言に書く型。`pinned` と ByRef（ref のローカル変数）は、中の型で書く。
fn declared_type(names: &Names, ty: &Ty, generics: &Generics) -> String {
    match ty.unmodified() {
        Ty::ByRef(inner) => format!("ref {}", names.ty(inner, generics)),
        other => names.ty(other, generics),
    }
}
/// 代入の所で宣言する ref の一時変数。C# の ref のローカル変数は、宣言に初期化子が要る（CS8174）ので、先頭では宣言できない。
/// 一度だけ代入し、そのブロックの、代入より後ろだけで使うもの（`ref int t0 = ref _position.Index; t0 = t0 + 1;`）。
/// ポインターの一時変数も同じ（`byte* t0 = stackalloc byte[16];`。ポインターの `stackalloc` は宣言の初期化子にしか書けない。CS8346）。
fn ref_temps_at_assignment(statements: &[Stmt], temps: &[(u32, Option<Ty>)]) -> HashMap<u32, Ty> {
    let candidates: HashMap<u32, &Ty> = temps.iter().filter_map(|(t, ty)| ty.as_ref().filter(|ty| matches!(ty.unmodified(), Ty::ByRef(_) | Ty::Pointer(_))).map(|ty| (*t, ty))).collect();
    if candidates.is_empty() {
        return HashMap::new();
    }
    let count = |body: &[Stmt], temp: u32| {
        let mut n = 0;
        super::ast::visit_expressions(body, &mut |e| n += usize::from(*e == Expr::Temp(temp)));
        n
    };
    let mut assignments: HashMap<u32, usize> = HashMap::new();
    super::ast::visit(statements, &mut |s| {
        if let StmtKind::Assign(Expr::Temp(t), _) = &s.kind {
            *assignments.entry(*t).or_default() += 1;
        }
    });
    fn each_statement(block: &[Stmt], f: &mut impl FnMut(&[Stmt], usize)) {
        for (index, stmt) in block.iter().enumerate() {
            f(block, index);
            stmt.for_each_block(&mut |inner| each_statement(inner, f));
        }
    }
    let mut found = HashMap::new();
    each_statement(statements, &mut |block, index| {
        let StmtKind::Assign(Expr::Temp(temp), value) = &block[index].kind else { return };
        let Some(ty) = candidates.get(temp) else { return };
        if assignments.get(temp) == Some(&1) && !super::ast::mentions(value, &Expr::Temp(*temp)) && count(&block[index..], *temp) == count(statements, *temp) {
            found.insert(*temp, (*ty).clone());
        }
    });
    found
}

/// 文の中に出てくる一時変数（代入先も含む）。
fn collect_statement_temps(body: &[Stmt], used: &mut HashSet<u32>) {
    super::ast::visit_expressions(body, &mut |e| {
        if let Expr::Temp(t) = e {
            used.insert(*t);
        }
    });
}

/// 行の順に並んだ値 `values` を、次元の大きさ `sizes` で入れ子の `{ }` にする（`{ { 1, 2 }, { 3, 4 } }`）。
fn nested_braces(values: &[String], sizes: &[usize]) -> String {
    match sizes {
        [] | [_] => format!("{{ {} }}", values.join(", ")),
        [_, inner @ ..] => {
            let chunk = inner.iter().product::<usize>().max(1);
            let rows: Vec<String> = values.chunks(chunk).map(|row| nested_braces(row, inner)).collect();
            format!("{{ {} }}", rows.join(", "))
        }
    }
}

/// キャストの後ろの式。C# は `(T)-x` を、T がキーワードの型でなければ引き算と読む（CS0075。`(Access)-1`）。符号で始まる
/// 式は括弧で囲む。キーワードの型（`(int)-1`）はそのまま書ける。
fn cast_operand(ty: &str, operand: String) -> String {
    const KEYWORD_TYPES: &[&str] = &["sbyte", "byte", "short", "ushort", "int", "uint", "long", "ulong", "char", "float", "double", "decimal", "bool", "object", "string", "nint", "nuint"];
    if operand.starts_with(['-', '+']) && !KEYWORD_TYPES.contains(&ty) {
        format!("({operand})")
    } else {
        operand
    }
}

#[cfg(test)]
mod tests {
    use super::{cast_operand, nested_braces};

    #[test]
    fn negative_operands_of_named_casts_are_parenthesized() {
        assert_eq!(cast_operand("Access", "-2147483648".into()), "(-2147483648)");
        assert_eq!(cast_operand("int", "-1".into()), "-1");
        assert_eq!(cast_operand("Access", "x".into()), "x");
    }

    #[test]
    fn multidimensional_initializers_nest_by_row() {
        let values: Vec<String> = (1..=6).map(|n| n.to_string()).collect();
        assert_eq!(nested_braces(&values, &[3, 2]), "{ { 1, 2 }, { 3, 4 }, { 5, 6 } }");
        assert_eq!(nested_braces(&values, &[1, 2, 3]), "{ { { 1, 2, 3 }, { 4, 5, 6 } } }");
    }
}
