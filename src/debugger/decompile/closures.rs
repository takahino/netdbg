//! 捕まえた変数を持つラムダ（表示用のクラス `<>c__DisplayClass0_0`）を、C# の書き方に戻す（TODO 268）。
//!
//! コンパイラは、ラムダが捕まえた変数を表示用のクラスのフィールドにし、ラムダをそのクラスのメソッドにする。外のメソッドは
//! `d = new <>c__DisplayClass0_0(); d.limit = limit; d.seen = 0; … new Action<int>(d.<Captured>b__0) …` の形になる。
//!
//! ここでは、外のメソッドの `d.seen` を変数 `seen` に、`d.limit`（引数を写したもの）を引数 `limit` に、`d.<>4__this` を
//! `this` に戻し、作る文と写す文を消す。ラムダは、印字のときに式の中へ入れる（`csharp.rs` の `lambda_text`。表示用の
//! クラスの `this.seen` は `seen` と書ける）。表示用のクラスの型は、メソッドをすべて入れたら書かない（`writer.rs`）。
//!
//! 一つでも入れられないラムダがあると、外のメソッドが消した変数を指すので、すべて入れられると分かったときだけ戻す:
//! ラムダの本体を C# にでき、goto が無く、表示用のクラスの `this` をフィールドを読む所だけで使い、入れ子の表示用のクラス
//! （親を指すフィールド）やデリゲートの使い回し（`<>9__0`）が無いこと。
//!
//! 捕まえた変数は、表示用のクラスを作ったブロックで宣言する（ループの中で作るものは、回るたびに別の変数。外で宣言すると
//! すべてのラムダが 1 つの変数を共有してしまう）。デバッグ中に値を読めるよう、表示用のクラスのローカル変数は、合成した
//! PDB で `CS$<>8__locals0` と名付ける（式の評価は、その名前のローカル変数のフィールドを、変数として見せる。`value.rs`）。

use super::ast::{assign_chain, is_null, mentions, mentions_in, visit, visit_expressions, Expr, Stmt, StmtKind};
use super::body;
use super::ilview;
use super::names::{ident, Names};
use super::sig::Ty;
use crate::debugger::metadata::{FIELD, MEMBER_REF, METHOD_DEF, TYPE_DEF};
use std::collections::{HashMap, HashSet};

mod structs;

/// 戻した結果。
#[derive(Default)]
pub struct Lifted {
    /// 捕まえた変数にした、新しいローカル変数（番号と名前）。IL のローカル変数ではないので、合成した PDB には入れない。
    pub captured: Vec<(u16, String)>,
    /// 表示用のクラスを入れていたローカル変数（合成した PDB で `CS$<>8__locals0` と名付ける）。
    pub slots: Vec<u16>,
    /// 式の中へ入れるラムダのメソッドの行。
    pub lambdas: HashSet<u32>,
    /// それらのラムダの引数の名前（外のローカル変数の名前に使わない）。
    pub parameters: Vec<String>,
    /// フィールドの名前と違う名前にした捕まえた変数（フィールドのトークン → 名前）。別々のスコープの表示用のクラスが、
    /// 同じ名前の変数を捕まえたとき（`call` と `call2`）。ラムダの中のフィールドも、この名前で書く。
    pub renamed: HashMap<u32, String>,
    /// 変数に戻した表示用のクラス（型の行）。自分のラムダを持たない外側のクラスも、型として書かない（`writer.rs`）。
    pub classes: HashSet<u32>,
    /// 外のメソッドの中に書く、表示用のクラスのローカル関数（D-123 の 2 版。メソッドの行 → 名前）。呼ぶ所は `F(…)`。
    pub functions: HashMap<u32, String>,
    /// ローカル変数に戻した捕まえた変数と、その表示用のクラスのメソッド（ラムダとローカル関数）。
    pub readers: Vec<(Vec<u16>, HashSet<u32>)>,
    /// 捕まえた変数と、その表示用のクラスを作るループ（`Scope`）。回ごとに別の変数になるかを、作る所で決める。
    pub scopes: Vec<Scope>,
    /// 外の本体に出てこない、捕まえた変数（`apply` が集め、`lift` が `readers` に入れる）。
    inner_only: Vec<u16>,
    /// ローカル関数を置く所を決めるための情報（表示用のクラスごと。`place_functions`）。
    pub placements: Vec<Placement>,
    /// 構造体の表示用のクラスを `ref` で受けるローカル関数（メソッドの行 → 外す末尾の引数の数）。呼ぶ所と頭から外す。
    pub struct_functions: HashMap<u32, usize>,
    /// その本体の `A_k.x`（構造体のフィールド）を書く名前（フィールドのトークン → 外のメソッドでの名前。外の this は `this`）。
    pub struct_names: HashMap<u32, String>,
}

/// 捕まえた変数の寿命。表示用のクラスは変数のスコープに入るときに作るので、作る文を囲むいちばん内側のループの、1 回分になる。
pub struct Scope {
    pub locals: Vec<u16>,
    /// そのループの本体の IL オフセット（書き方を戻したあとで、同じループを見つける）。ループの外で作るなら空。
    pub loop_body: Vec<u32>,
}

/// 表示用のクラス 1 つ分のローカル関数を、どのブロックに置くか決める材料。
pub struct Placement {
    /// 置く関数（メソッドの行の順）。
    pub functions: Vec<u32>,
    /// その表示用のクラスのメソッド（ラムダとローカル関数）。それを呼ぶ文と、デリゲートにする文の近くに置く。
    pub methods: HashSet<u32>,
    /// 捕まえた変数のうち、ローカル変数に戻したもの（入れ子の外側の表示用のクラスの分も）。宣言を関数より前に置くために
    /// 数える。
    pub captures: Vec<Expr>,
    /// そのうち、この表示用のクラスのもの。これを使う文の近くに置く（外側の分は、外側のブロックで使われるので見ない）。
    anchors: Vec<Expr>,
    /// 表示用のクラスを作った文の IL オフセット。そのブロックより内側には置かない（ループの外で作ったものの変数を、
    /// ループの中で宣言すると、回るたびに別の変数になる）。
    pub creation: Vec<u32>,
    holder: Expr,
}

/// 表示用のクラスのフィールドの名前（`<>4__this` は外の `this`）。
const OUTER_THIS: &str = "<>4__this";

/// フィールドのトークン（FieldDef か、ジェネリックな型の MemberRef）が、表示用のクラス `owner` のものなら、その名前。
fn field_name<'a>(names: &'a Names, token: u32, owner: u32) -> Option<&'a str> {
    let (declaring, name) = field_of(names, token)?;
    (declaring == owner).then_some(name)
}

/// フィールドのトークンを、宣言している型の行と名前にほどく。ジェネリックな表示用のクラス（`<>c__DisplayClass33_0<T>`）の
/// フィールドは MemberRef で指す。
pub(super) fn field_of<'a>(names: &'a Names, token: u32) -> Option<(u32, &'a str)> {
    let row = token & 0x00FF_FFFF;
    match (token >> 24) as usize {
        FIELD => {
            let (declaring, field) = names.md.field_declaration(row)?;
            Some((declaring, field.name))
        }
        MEMBER_REF => {
            let declaring = names.owner_type_row(token)?;
            let name = names.md.string(names.md.cell(MEMBER_REF, row, 1));
            names.md.fields(declaring).iter().any(|field| field.name == name).then_some((declaring, name))
        }
        _ => None,
    }
}

/// 捕まえた変数の型。MemberRef は、同じ名前の FieldDef の型を読む。
pub(super) fn field_type(names: &Names, token: u32) -> Ty {
    let Some((declaring, name)) = field_of(names, token) else { return Ty::Object };
    names.md.fields(declaring).into_iter().find(|field| field.name == name).and_then(|field| names.field_def_type(field.token & 0x00FF_FFFF)).unwrap_or(Ty::Object)
}

/// `method` が、表示用のクラス `owner` のローカル関数（`<M>g__F|N`。D-123 の 2 版）なら、そのメソッドの行。
fn closure_function(names: &Names, method: u32, owner: u32) -> Option<u32> {
    let md = names.md;
    let row = names.method_definition(method)?;
    (md.declaring_type(row) == Some(owner) && super::locals::split_name(md.string(md.cell(METHOD_DEF, row, 3))).is_some()).then_some(row)
}

/// 表示用のクラスの中で、ローカル関数として戻すもの（`lambda_parameters` が集める）。
#[derive(Default)]
struct Reached {
    lambdas: HashSet<u32>,
    functions: HashSet<u32>,
    parameters: Vec<String>,
}

/// メソッドの IL に、表示用のクラスのフィールド `field` か、表示用のクラスを持つほかの型のフィールドが出てくるか（トークンの並びで見る。
/// 偶然の一致は、使うとみなすだけ）。async のラムダと、フィールドが MemberRef（ジェネリック）のときは、使うとみなす。
fn uses_field(names: &Names, image: &[u8], method: u32, field: u32, holders: &[u32]) -> bool {
    let md = names.md;
    let field_table = crate::debugger::metadata::FIELD;
    let Ok(body) = body::read(image, md.cell(METHOD_DEF, method, 0)) else { return true };
    if field >> 24 != field_table as u32 {
        return true;
    }
    std::iter::once(&field).chain(holders).any(|token| body.code.windows(4).any(|w| w == token.to_le_bytes()))
}

/// 表示用のクラスを持つフィールド（同じ型の入れ子の型の `CS$<>8__locals1`、状態機械の `<>4__this`）。
fn holder_fields(names: &Names, owner: u32) -> Vec<u32> {
    let md = names.md;
    let field_table = crate::debugger::metadata::FIELD;
    let token_of = (TYPE_DEF as u32) << 24 | owner;
    let Some(outer) = md.enclosing_type(owner) else { return Vec::new() };
    let nested = |outer: u32| names.lookups().nested.get(&outer).cloned().unwrap_or_default();
    nested(outer)
        .into_iter()
        .chain(nested(owner))
        .flat_map(|ty| md.child_rows(TYPE_DEF, ty, 4, field_table))
        .filter(|&row| matches!(names.field_def_type(row).as_ref().map(Ty::unmodified), Some(Ty::Named { token, .. }) if *token == token_of))
        .map(|row| (field_table as u32) << 24 | row)
        .collect()
}

/// 表示用のクラスのラムダかローカル関数（とその中で作る、呼ぶ、同じ表示用のクラスのラムダとローカル関数）を、外のメソッドの
/// 中に入れられるか。入れられるなら、引数の名前と、メソッドの行を `reached` に足す。
fn lambda_parameters(names: &Names, image: &[u8], method: u32, owner: u32, reached: &mut Reached) -> Option<()> {
    let md = names.md;
    let row = names.method_definition(method)?;
    let raw = md.string(md.cell(METHOD_DEF, row, 3));
    let function = super::locals::split_name(raw).is_some();
    if md.declaring_type(row) != Some(owner) || !(function || raw.contains(">b__")) {
        return None;
    }
    // 同じラムダを 2 度作る本体と、互いに作り合う形は、一度だけ調べる。
    if !(if function { reached.functions.insert(row) } else { reached.lambdas.insert(row) }) {
        return Some(());
    }
    // ローカル関数: ジェネリックなもの（頭に型引数と制約が要る）と、構造体の表示用のクラスを受けるもの（ラムダの中の
    // ローカル関数の混ざった形）は、まだ戻さない。
    if function {
        let sig = names.method_def_sig(row)?;
        if !names.method_generics(row).is_empty() || sig.params.iter().any(|ty| super::locals::compiler_type(names, ty)) {
            return None;
        }
    }
    let body = body::read(image, md.cell(METHOD_DEF, row, 0)).ok()?;
    // async のラムダは、状態機械の MoveNext を本体として見る（kickoff は状態機械を作るだけ。D-120）。
    let prepared = match super::csharp::prepare_async_with(names, image, row, &body, true) {
        Some(asynced) => asynced.prepared,
        None => super::csharp::prepare_closure_lambda(names, image, row, &body).ok()?,
    };
    // 本体に goto が残っていてもよい（ラムダの本体のラベルは、名前を外と分けて書く。`Writer::label_prefix`）。
    let mut ok = true;
    // 表示用のクラスの `this` は、そのフィールドを読む所だけ（入れ子のラムダや、`this` そのものを渡す所は戻せない）。
    let mut this_uses = 0;
    let mut field_uses = 0;
    // 同じ表示用のクラスのラムダを作る所（`new D(this.<M>b__1)`。同じスコープの変数を捕まえた、ラムダの中のラムダ）。
    let mut nested = Vec::new();
    visit_expressions(&prepared.statements, &mut |e| match e {
        Expr::Arg(0) => this_uses += 1,
        Expr::Field { target: Some(target), token } if **target == Expr::Arg(0) => {
            field_uses += 1;
            // 入れ子の表示用のクラスのラムダは、外側の表示用のクラスのフィールドも読む（`flatten_parent_fields` で `this.x` にした）。
            ok &= field_name(names, *token, owner).or_else(|| field_of(names, *token).map(|(_, name)| name)).is_some_and(|name| name == OUTER_THIS || !name.contains("<>"));
        }
        Expr::NewDelegate { target: Some(target), method, .. } if **target == Expr::Arg(0) => {
            field_uses += 1;
            nested.push(*method);
        }
        // 同じ表示用のクラスのローカル関数を呼ぶ所（`this.<M>g__F|1(x)`）。
        Expr::Call { target: Some(target), method, .. } if **target == Expr::Arg(0) && closure_function(names, *method, owner).is_some() => {
            field_uses += 1;
            nested.push(*method);
        }
        // イテレーターのローカル関数（状態機械の型を作る）は、まだ戻さない（状態機械を本体に戻す道が無い）。
        Expr::New { method, .. } if function && names.owner_type_row(*method).is_some_and(|t| md.string(md.cell(TYPE_DEF, t, 1)).starts_with('<')) => ok = false,
        _ => {}
    });
    if !ok || this_uses != field_uses {
        return None;
    }
    let arguments = ilview::argument_names(names, row, &prepared.signature);
    // 引数の名前が、捕まえた変数の名前と重なるものは戻さない（本体の中では、その名前が引数を指してしまう）。捕まえた変数は
    // 表示用のクラス（と、本体が読む外側のクラス）のフィールド。
    let mut captured: HashSet<&str> = md.fields(owner).into_iter().map(|field| field.name).collect();
    visit_expressions(&prepared.statements, &mut |e| {
        if let Expr::Field { target: Some(target), token } = e {
            if **target == Expr::Arg(0) {
                if let Some((_, name)) = field_of(names, *token) {
                    captured.insert(name);
                }
            }
        }
    });
    if arguments.iter().skip(1).any(|a| captured.contains(a.as_str())) {
        return None;
    }
    reached.parameters.extend(arguments.into_iter().skip(1));
    for method in nested {
        lambda_parameters(names, image, method, owner, reached)?;
    }
    Some(())
}

/// 入れ子の表示用のクラスが、外側の表示用のクラスを指すフィールドの名前の頭（`CS$<>8__locals1`）。
const PARENT: &str = "CS$<>8__locals";

fn is_parent_field(names: &Names, token: u32) -> bool {
    field_of(names, token).is_some_and(|(_, name)| name.starts_with(PARENT))
}

/// 入れ子の表示用のクラスのラムダの本体の `this.CS$<>8__locals1.x` を、`this.x`（外側の捕まえた変数 x）にする。何段の鎖でも
/// （`this.CS$<>8__locals2.CS$<>8__locals1.x`。3 つのスコープ）同じ。外のメソッドは `flatten_parents` で同じ変数に戻すので、
/// ラムダの中でも同じ名前で書ける（フィールドのトークンは、宣言した表示用のクラスのもののまま）。
pub(super) fn flatten_parent_fields(names: &Names, statements: &mut [Stmt]) {
    super::ast::visit_expressions_mut(statements, &mut |e| {
        // 外側を一時変数に入れてから読み書きする形（`t = this.CS$<>8__locals1; t.total = t.total + step;`）も、外側は `this` と
        // 同じに扱う（そのフィールドは `this.x` と書く）。
        if is_parent_chain(names, e) {
            *e = Expr::Arg(0);
            return;
        }
        if let Expr::Field { target: Some(t), .. } = e {
            if is_parent_chain(names, t) {
                **t = Expr::Arg(0);
            }
        }
    });
}

/// `this` から親を指すフィールドだけをたどる式（`this.CS$<>8__locals1`、`this.CS$<>8__locals2.CS$<>8__locals1`）か。
fn is_parent_chain(names: &Names, expr: &Expr) -> bool {
    match expr {
        Expr::Field { target: Some(t), token } if is_parent_field(names, *token) => **t == Expr::Arg(0) || is_parent_chain(names, t),
        _ => false,
    }
}

/// 外のメソッドの、入れ子の表示用のクラス（`inner.CS$<>8__locals1 = outer;`）をほどく。`inner.CS$<>8__locals1` を `outer` に
/// 置き換え、指す文を消す。どちらの表示用のクラスも、作るのが 1 か所のときだけ（作り直すと、指す先が変わる）。
/// ほどいたあとは、どちらも入れ子でない表示用のクラスとして `examine` が調べる。外側だけ戻して内側が残ると、内側のクラスが
/// 消した外側のクラスを指すので、ほどいてみて、両方とも戻せる組だけをほどく。
fn flatten_parents(names: &Names, image: &[u8], body: &mut Vec<Stmt>) -> Vec<(Expr, u32, Expr)> {
    let links = parent_links(names, body);
    if links.is_empty() {
        return Vec::new();
    }
    let outers: Vec<Expr> = links.iter().map(|(_, _, outer)| outer.clone()).collect();
    let mut trial = body.clone();
    unlink(&mut trial, &links);
    let owner = |holder: &Expr, tree: &[Stmt]| {
        let mut found = None;
        visit(tree, &mut |s| {
            if let Some((h, o)) = creation(names, s) {
                if &h == holder {
                    found = Some(o);
                }
            }
        });
        found
    };
    // ラムダの本体が作る表示用のクラスは、そのラムダの表示用のクラス（`this`）を指す。`this` は変数に戻さないので、調べない。
    let lifts = |holder: &Expr| *holder == Expr::Arg(0) || owner(holder, &trial).is_some_and(|o| examine(names, image, &trial, holder, o, outers.contains(holder)).is_some());
    let mut kept: Vec<(Expr, u32, Expr)> = links.iter().filter(|(inner, _, outer)| lifts(inner) && lifts(outer)).cloned().collect();
    // つながった組（3 つのスコープの鎖）は、全部ほどくか、全部残す。一部だけほどくと、外側を変数に戻したのに、残した内側の
    // ラムダが鎖をたどって外側を読む（null を読む）。
    loop {
        let dropped: Vec<&(Expr, u32, Expr)> = links.iter().filter(|link| !kept.contains(link)).collect();
        let before = kept.len();
        // 共に指す `this`（ラムダの本体の表示用のクラス）は、つながりに数えない。
        let shares = |h: &Expr, inner: &Expr, outer: &Expr| *h != Expr::Arg(0) && (h == inner || h == outer);
        kept.retain(|(inner, _, outer)| !dropped.iter().any(|(i, _, o)| shares(i, inner, outer) || shares(o, inner, outer)));
        if kept.len() == before {
            break;
        }
    }
    if !kept.is_empty() {
        unlink(body, &kept);
    }
    // 内側のラムダだけが読む外側の表示用のクラスは、自分のラムダを持たない。それも戻せるように、ほどいた組（内側、
    // フィールド、外側）を返す。
    kept
}

/// 入れ子の表示用のクラスの、外側を指す文（`inner.CS$<>8__locals1 = outer;`）の「内側、フィールド、外側」。
fn parent_links(names: &Names, body: &[Stmt]) -> Vec<(Expr, u32, Expr)> {
    let mut created: Vec<Expr> = Vec::new();
    visit(body, &mut |s| {
        if let Some((holder, _)) = creation(names, s) {
            created.push(holder);
        }
    });
    let once = |e: &Expr| created.iter().filter(|h| *h == e).count() == 1;
    let mut links: Vec<(Expr, u32, Expr)> = Vec::new();
    visit(body, &mut |s| {
        if let StmtKind::Assign(Expr::Field { target: Some(inner), token }, outer) = &s.kind {
            // 外側が `this` なのは、ラムダの本体が作る表示用のクラス（外のラムダの引数を捕まえる、ラムダの中のラムダ）。
            if is_parent_field(names, *token) && once(inner) && (once(outer) || *outer == Expr::Arg(0)) && inner.as_ref() != outer {
                links.push((inner.as_ref().clone(), *token, outer.clone()));
            }
        }
    });
    // 同じ相手に二度指すものは、ほどかない。
    let all = links.clone();
    links.retain(|(inner, token, _)| all.iter().filter(|(i, t, _)| i == inner && t == token).count() == 1);
    links
}

/// 指す文を消し、`inner.CS$<>8__locals1` を `outer` に置き換える。
fn unlink(body: &mut Vec<Stmt>, links: &[(Expr, u32, Expr)]) {
    let is_link = |s: &Stmt| matches!(&s.kind, StmtKind::Assign(Expr::Field { target: Some(inner), token }, outer) if links.iter().any(|(i, t, o)| i == inner.as_ref() && t == token && o == outer));
    fn remove_links(block: &mut Vec<Stmt>, is_link: &dyn Fn(&Stmt) -> bool) {
        let mut i = 0;
        while i < block.len() {
            if is_link(&block[i]) {
                let removed = block.remove(i);
                if let Some(next) = block.get_mut(i) {
                    next.absorb(&removed);
                }
                continue;
            }
            block[i].for_each_block_mut(&mut |inner| remove_links(inner, is_link));
            i += 1;
        }
    }
    remove_links(body, &is_link);
    // 鎖（`c.CS$<>8__locals2.CS$<>8__locals1`）は、内側から 1 段ずつ置き換わるので、変わらなくなるまで繰り返す。
    loop {
        let mut changed = false;
        super::ast::visit_expressions_mut(body, &mut |e| {
            if let Expr::Field { target: Some(t), token } = e {
                if let Some((_, _, outer)) = links.iter().find(|(i, tk, _)| i == t.as_ref() && tk == token) {
                    *e = outer.clone();
                    changed = true;
                }
            }
        });
        if !changed {
            break;
        }
    }
}

/// 表示用のクラスを作る文なら、それを入れる所（ローカル変数か、Release の評価スタックの値の一時変数）とクラスの行。
fn creation(names: &Names, stmt: &Stmt) -> Option<(Expr, u32)> {
    let (local, method) = match &stmt.kind {
        StmtKind::Assign(holder @ (Expr::Local(_) | Expr::Temp(_)), Expr::New { method, args }) if args.is_empty() => (holder.clone(), *method),
        StmtKind::Declare { local, value: Expr::New { method, args } } if args.is_empty() => (Expr::Local(*local), *method),
        _ => return None,
    };
    let owner = names.owner_type_row(method)?;
    names.md.string(names.md.cell(TYPE_DEF, owner, 1)).starts_with("<>c__DisplayClass").then_some((local, owner))
}

/// 表示用のクラス 1 つ分の調べた結果。
struct Candidate {
    /// 表示用のクラスを入れる所（`Expr::Local` か `Expr::Temp`）。
    holder: Expr,
    /// 表示用のクラスの型の行。
    owner: u32,
    /// それを写しただけの一時変数（`t1 = d; … t1.form = x;`。代入の相手を先に読む IL の形）。
    aliases: Vec<Expr>,
    /// 使っているフィールド（トークン → 名前）。
    fields: HashMap<u32, String>,
    /// 式の中に入れるラムダと、外のメソッドの中に書くローカル関数。
    reached: Reached,
}

/// 表示用のクラスに置いたデリゲートの使い回し（`t = d.<>9__0; … if (t == null) { u = new D(d.method); d.<>9__0 = u; }`）を、
/// 作る式だけにする。このフィールドが残っていると、表示用のクラスを変数に戻せない。
fn strip_cached_delegates(names: &Names, body: &mut Vec<Stmt>) {
    fn walk(names: &Names, block: &mut Vec<Stmt>) {
        let mut i = 0;
        while i < block.len() {
            if let Some((end, mut replacement)) = cached_delegate_at(names, block, i) {
                if let Some(first) = replacement.first_mut() {
                    for absorbed in &block[i..=end] {
                        first.absorb(absorbed);
                    }
                }
                block.splice(i..=end, replacement);
                continue;
            }
            block[i].for_each_block_mut(&mut |inner| walk(names, inner));
            i += 1;
        }
    }
    walk(names, body);
}

fn is_delegate_cache(names: &Names, token: u32) -> bool {
    field_of(names, token).is_some_and(|(_, name)| name.starts_with("<>9__"))
}

fn cached_delegate_at(names: &Names, block: &[Stmt], i: usize) -> Option<(usize, Vec<Stmt>)> {
    let StmtKind::Assign(slot @ (Expr::Temp(_) | Expr::Local(_)), Expr::Field { target: Some(holder), token }) = &block[i].kind else { return None };
    if !is_delegate_cache(names, *token) {
        return None;
    }
    let slot = slot.clone();
    let holder = (**holder).clone();
    let mut j = i + 1;
    while j < block.len() && matches!(&block[j].kind, StmtKind::Assign(target, value) if target != &slot && (value == &slot || !mentions(value, &slot))) {
        j += 1;
    }
    let StmtKind::If { condition, then, otherwise } = &block.get(j)?.kind else { return None };
    if !is_null_test(condition, &slot) || !otherwise.is_empty() {
        return None;
    }
    let outside = &block[i + 1..j];
    let (created_slot, created) = then.iter().find_map(|stmt| match &stmt.kind {
        StmtKind::Assign(dest @ (Expr::Temp(_) | Expr::Local(_)), created @ Expr::NewDelegate { target: Some(delegate_target), .. }) if same_holder(then, delegate_target, &holder) => Some((dest.clone(), created.clone())),
        _ => None,
    })?;
    let stores_cache =
        then.iter().any(|stmt| matches!(&stmt.kind, StmtKind::Assign(Expr::Field { target: Some(field_target), token: stored }, source) if *stored == *token && same_holder(then, field_target, &holder) && resolves_to(then, source, &created_slot)));
    if !stores_cache {
        return None;
    }
    let tail = &block[j + 1..];
    for stmt in then {
        let StmtKind::Assign(dest, source) = &stmt.kind else { return None };
        let cache_store = matches!(dest, Expr::Field { token: stored, .. } if *stored == *token);
        if source == &created || resolves_to(then, source, &created_slot) {
            if dest == &created_slot || cache_store {
                continue;
            }
            // 外でも同じ先へ、使い回す値を写している（分かれ道の両側へ渡す一時変数）。
            if outside.iter().any(|outer| matches!(&outer.kind, StmtKind::Assign(target, value) if target == dest && (value == &slot || resolves_to(outside, value, &slot)))) {
                continue;
            }
            // if の中だけで使う写し（`func = t2` を、フィールドへ戻す前に挟む）。
            if !mentions_in(outside, dest) && !mentions_in(tail, dest) {
                continue;
            }
            return None;
        }
        if source == &holder || resolves_to(then, source, &holder) {
            continue;
        }
        // 使い回しと関係の無い、評価スタックの写し（`list.Where` の list）。外の写しと同じ値であること。
        let Some(outer) = outside.iter().find_map(|outer| match &outer.kind {
            StmtKind::Assign(target, value) if target == dest => Some(value),
            _ => None,
        }) else {
            return None;
        };
        if resolve_assign(outside, outer) != resolve_assign(outside, source) {
            return None;
        }
    }
    if mentions_in(tail, &slot) || mentions_in(tail, &created_slot) {
        return None;
    }
    let replacement = block[i + 1..j]
        .iter()
        .map(|stmt| {
            let StmtKind::Assign(target, value) = &stmt.kind else { unreachable!() };
            let value = if value == &slot { created.clone() } else { value.clone() };
            Stmt::new(StmtKind::Assign(target.clone(), value), stmt.il)
        })
        .collect();
    Some((j, replacement))
}

fn is_null_test(condition: &Expr, slot: &Expr) -> bool {
    is_null(condition) == Some(slot)
}

/// `expr` が `holder` そのものか、`holder` を写した一時変数か。
fn same_holder(stmts: &[Stmt], expr: &Expr, holder: &Expr) -> bool {
    expr == holder || resolves_to(stmts, expr, holder)
}

/// `dest = source` をたどって、`expr` が `created` に行き着くか（循環しても、文の数より先へは行かない）。
fn resolves_to(stmts: &[Stmt], expr: &Expr, created: &Expr) -> bool {
    assign_chain(stmts, expr, stmts.len() + 1).any(|e| e == created)
}

/// 代入をたどった先。代入が無ければ `expr` のまま。
fn resolve_assign(stmts: &[Stmt], expr: &Expr) -> Expr {
    // 前の書き方は、たどる回数を文の数 + 1 で打ち切った（循環していても止まる）。その先の一つまでを読む。
    assign_chain(stmts, expr, stmts.len() + 2).last().unwrap_or(expr).clone()
}

/// 表示用のクラスを写しただけの一時変数（`t = d;`。代入の相手を先に読む IL の形）。一度だけの写しに加え、両側の分岐で
/// 写してからフィールドの相手にだけ使う一時変数（`t = d; t.field = v`）も含める。
fn aliases_of(body: &[Stmt], holder: &Expr) -> Vec<Expr> {
    let mut assigned: HashMap<u32, usize> = HashMap::new();
    visit(body, &mut |s| {
        if let StmtKind::Assign(Expr::Temp(t), _) = &s.kind {
            *assigned.entry(*t).or_insert(0) += 1;
        }
    });
    let mut aliases = Vec::new();
    visit(body, &mut |s| {
        if let StmtKind::Assign(alias @ Expr::Temp(t), value) = &s.kind {
            if value == holder && assigned.get(t) == Some(&1) {
                aliases.push(alias.clone());
            }
        }
    });
    // 写しの写し（一時変数から一時変数へ写し、フィールドの相手にだけ使う）。キャッシュしたラムダの `??` の分岐をまたぐと、
    // 写しが 2 通りに分かれ（`t2 = t1; t3 = t1; if (…) { t2 = t3; } t2.x = …`）、写しがほかの写しの元にもなる。そこで、
    // 互いに写し合う一時変数の組を、すべての一時変数から外れるものを除いて求め、表示用のクラスから写したものだけを残す。
    let mut sources_of: HashMap<u32, Vec<Expr>> = HashMap::new();
    let mut bare: HashMap<u32, usize> = HashMap::new();
    let mut receivers: HashMap<u32, usize> = HashMap::new();
    let mut copies: Vec<(u32, u32)> = Vec::new();
    visit(body, &mut |s| {
        if let StmtKind::Assign(Expr::Temp(t), value) = &s.kind {
            sources_of.entry(*t).or_default().push(value.clone());
            if let Expr::Temp(source) = value {
                copies.push((*source, *t));
            }
        }
        s.for_each_expression(&mut |e| {
            e.walk(&mut |e| match e {
                Expr::Temp(t) => *bare.entry(*t).or_insert(0) += 1,
                Expr::Field { target: Some(target), .. } | Expr::NewDelegate { target: Some(target), .. } => {
                    if let Expr::Temp(t) = target.as_ref() {
                        *receivers.entry(*t).or_insert(0) += 1;
                    }
                }
                _ => {}
            });
        });
    });
    let mut set: HashSet<u32> = sources_of.keys().copied().filter(|t| !aliases.contains(&Expr::Temp(*t))).collect();
    loop {
        let known = |e: &Expr, set: &HashSet<u32>| e == holder || aliases.contains(e) || matches!(e, Expr::Temp(t) if set.contains(t));
        let removed: Vec<u32> = set
            .iter()
            .copied()
            .filter(|t| {
                // 使われ方: フィールドの相手、代入の相手、組の中か写しへの写しの元（写しの代入は `copy_mentions` が数える）。
                let into = copies.iter().filter(|(source, dest)| source == t && (set.contains(dest) || aliases.contains(&Expr::Temp(*dest)))).count();
                let allowed = receivers.get(t).copied().unwrap_or(0) + sources_of[t].len() + into;
                bare.get(t).copied().unwrap_or(0) > allowed || !sources_of[t].iter().all(|e| known(e, &set))
            })
            .collect();
        if removed.is_empty() {
            break;
        }
        for t in removed {
            set.remove(&t);
        }
    }
    // 表示用のクラスからたどれるもの（互いに写し合うだけの組は入れない）。
    loop {
        let mut reached: Vec<u32> = set.iter().copied().filter(|t| sources_of[t].iter().any(|e| e == holder || aliases.contains(e))).collect();
        if reached.is_empty() {
            break;
        }
        reached.sort();
        for t in reached {
            set.remove(&t);
            aliases.push(Expr::Temp(t));
        }
    }
    aliases
}

/// 写しの代入（両側が表示用のクラスかその写し）に出てくる数。`aliases.len() * 2` は、写しが一度だけのときにこれと一致する。
fn copy_mentions(body: &[Stmt], holder: &Expr, aliases: &[Expr]) -> usize {
    let is_holder = |e: &Expr| e == holder || aliases.contains(e);
    let mut count = 0;
    visit(body, &mut |s| {
        if let StmtKind::Assign(target, value) = &s.kind {
            if is_holder(target) && is_holder(value) {
                count += 2;
            }
        }
    });
    count
}

/// 表示用のクラス（と写し）の使われ方。
#[derive(Default)]
struct Uses {
    /// 式の中に出てくる数。
    total: usize,
    /// そのうち、フィールドを読み書きする所と、デリゲートを作る所の数（戻せる使い方）。
    allowed: usize,
    /// 作る文の数と、そのうち代入（`Assign`）で作るものの数。
    creations: usize,
    assigned_by_creation: usize,
    /// 戻せない使い方（入れ子の表示用のクラス、使い回しのデリゲート、宣言の形の再代入）があったか。
    refused: bool,
    /// 使っているフィールド（トークン → 名前）と、デリゲートにしたメソッド。
    fields: HashMap<u32, String>,
    delegates: HashSet<u32>,
    /// 呼ぶか、デリゲートにした、表示用のクラスのローカル関数（D-123 の 2 版）。
    functions: HashSet<u32>,
}

/// 本体の中で、`holder`（と写し `aliases`）がどう使われているかを数える。
fn count_uses(names: &Names, body: &[Stmt], holder: &Expr, aliases: &[Expr], owner: u32) -> Uses {
    let local = match holder {
        Expr::Local(l) => Some(*l),
        _ => None,
    };
    let is_holder = |e: &Expr| e == holder || aliases.contains(e);
    let mut uses = Uses::default();
    visit(body, &mut |s| {
        if creation(names, s).is_some_and(|(h, _)| h == *holder) {
            uses.creations += 1;
        } else if matches!(&s.kind, StmtKind::Declare { local: l, .. } if Some(*l) == local) {
            uses.refused = true;
        }
        // 作る文の代入先（Assign のとき）も、式の中で 1 回数える。
        uses.assigned_by_creation += matches!(&s.kind, StmtKind::Assign(h, _) if h == holder) as usize;
        s.for_each_expression(&mut |e| {
            e.walk(&mut |e| match e {
                e if is_holder(e) => uses.total += 1,
                Expr::Field { target: Some(t), token } if is_holder(t) => {
                    uses.allowed += 1;
                    match field_name(names, *token, owner) {
                        Some(name) if name == OUTER_THIS || !name.contains("<>") => {
                            uses.fields.insert(*token, name.to_string());
                        }
                        _ => uses.refused = true,
                    }
                }
                Expr::NewDelegate { target: Some(t), method, .. } if is_holder(t) => {
                    uses.allowed += 1;
                    if closure_function(names, *method, owner).is_some() {
                        uses.functions.insert(*method);
                    } else {
                        uses.delegates.insert(*method);
                    }
                }
                Expr::Call { target: Some(t), method, .. } if is_holder(t) && closure_function(names, *method, owner).is_some() => {
                    uses.allowed += 1;
                    uses.functions.insert(*method);
                }
                _ => {}
            });
        });
    });
    uses
}

/// `holder` に入れた表示用のクラスを、戻せるか調べる。作るのは 1 か所で、フィールドの読み書き、デリゲートを作る所、写す文
/// （`t = d;`。写し先と写し元で 2 回）のほかに使われず、どのラムダも式の中に入れられること。
/// `outer` は入れ子の外側（内側のラムダが読むので、自分のラムダが無くてもよい）。
fn examine(names: &Names, image: &[u8], body: &[Stmt], holder: &Expr, owner: u32, outer: bool) -> Option<Candidate> {
    let aliases = aliases_of(body, holder);
    let uses = count_uses(names, body, holder, &aliases, owner);
    let expected = uses.allowed + uses.assigned_by_creation + copy_mentions(body, holder, &aliases);
    // 式木のラムダ（D-125）だけが読む表示用のクラスもある（EF の `Where(x => x.Id == id)`。デリゲートを作らない）。
    let in_tree = || tree_mentions(body, holder, &aliases);
    if uses.refused || uses.creations != 1 || uses.assigned_by_creation > 1 || uses.total != expected || (uses.delegates.is_empty() && uses.functions.is_empty() && !outer && !in_tree()) {
        return None;
    }
    let mut reached = Reached::default();
    for method in uses.delegates.iter().chain(&uses.functions) {
        lambda_parameters(names, image, *method, owner, &mut reached)?;
    }
    Some(Candidate { holder: holder.clone(), owner, aliases, fields: uses.fields, reached })
}

/// 式木のラムダの本体が、表示用のクラス（か写し）を読むか。
fn tree_mentions(body: &[Stmt], holder: &Expr, aliases: &[Expr]) -> bool {
    let mut found = false;
    visit(body, &mut |s| {
        s.for_each_expression(&mut |e| {
            e.walk(&mut |x| {
                if let Expr::ExprLambda { body, .. } = x {
                    body.walk(&mut |y| found |= y == holder || aliases.contains(y));
                }
            })
        })
    });
    found
}

/// 表示用のクラスのローカル関数の名前（メソッドの行 → 名前）。外のメソッドの中で書けない名前（型のメンバー、外のメソッドの
/// 引数、同じメソッドのほかのローカル関数と重なる、識別子でない）があれば `None`（表示用のクラスごと戻さない）。
fn function_names(names: &Names, candidate: &Candidate, arguments: &[String], lifted: &Lifted) -> Option<HashMap<u32, String>> {
    let md = names.md;
    let mut out: HashMap<u32, String> = HashMap::new();
    if candidate.reached.functions.is_empty() {
        return Some(out);
    }
    // 表示用のクラスを入れ子にしている、ユーザーの型（`<>c__DisplayClass` の外）。
    let mut user = candidate.owner;
    while md.string(md.cell(TYPE_DEF, user, 1)).starts_with('<') {
        user = md.enclosing_type(user)?;
    }
    // ジェネリックな表示用のクラス（ジェネリックなメソッドの中）は、捕まえた変数の型を、外のメソッドの型引数で書き直す
    // 必要がある。まだ戻さない。
    if !names.type_generics(candidate.owner).is_empty() {
        return None;
    }
    let members = member_names(names, user);
    for &row in &candidate.reached.functions {
        let raw = md.string(md.cell(METHOD_DEF, row, 3));
        let (container, name) = super::locals::split_name(raw)?;
        let taken = members.contains(name) || arguments.iter().any(|a| a == name) || lifted.functions.values().any(|n| n == name) || out.values().any(|n| n == name) || names.local_function_names_of(container, raw).iter().any(|n| n == name);
        if taken || ident(name) != name {
            return None;
        }
        out.insert(row, name.to_string());
    }
    Some(out)
}

/// 型のメンバー（メソッド、フィールド、プロパティ、入れ子の型）の名前。同じ名前のローカル関数は、外のメソッドの中で
/// メンバーを隠す。
fn member_names(names: &Names, type_row: u32) -> HashSet<String> {
    use crate::debugger::metadata::NESTED_CLASS;
    let md = names.md;
    let mut members: HashSet<String> = md.child_rows(TYPE_DEF, type_row, 5, METHOD_DEF).map(|m| md.string(md.cell(METHOD_DEF, m, 3)).to_string()).collect();
    members.extend(md.fields(type_row).into_iter().map(|field| field.name.to_string()));
    members.extend(names.properties(type_row).into_iter().map(|p| p.name));
    for row in 1..=md.rows(NESTED_CLASS) {
        if md.cell(NESTED_CLASS, row, 1) == type_row {
            members.insert(super::names::without_arity(md.string(md.cell(TYPE_DEF, md.cell(NESTED_CLASS, row, 0), 1))).to_string());
        }
    }
    members
}
/// 外のメソッドの本体の、表示用のクラスを戻す。`arguments` は引数の名前、`locals` はローカル変数の型（捕まえた変数の分を
/// 足す）。
/// `container` は外のメソッドの行（async なら kickoff）。構造体の表示用のクラスを受けるローカル関数を、その中に戻す。
pub fn lift(names: &Names, image: &[u8], container: u32, arguments: &[String], locals: &mut Vec<Ty>, body: &mut Vec<Stmt>) -> Lifted {
    // 捕まえたラムダの使い回し（`d.<>9__0`）を先に外す。残っていると、`<>` のフィールドとして戻せないと判断する。
    strip_cached_delegates(names, body);
    let links = flatten_parents(names, image, body);
    let outers: Vec<Expr> = links.iter().map(|(_, _, outer)| outer.clone()).collect();
    let mut lifted = Lifted::default();
    // 戻した表示用のクラスごとの、ローカル変数にした捕まえた変数（入れ子の内側のローカル関数は、外側の分も使う）。
    let mut captures_of: Vec<(Expr, Vec<Expr>)> = Vec::new();
    let mut found = Vec::new();
    visit(body, &mut |s| {
        if let Some(pair) = creation(names, s) {
            found.push(pair);
        }
    });
    for (holder, owner) in found {
        let Some(candidate) = examine(names, image, body, &holder, owner, outers.contains(&holder)) else { continue };
        let Some(functions) = function_names(names, &candidate, arguments, &lifted) else { continue };
        let captures = apply(names, image, arguments, locals, body, &candidate, &functions, &mut lifted);
        captures_of.push((holder, captures));
    }
    // 入れ子の内側のローカル関数は、外側の捕まえた変数も読む（`flatten_parent_fields` で `this.x` にした）。
    for placement in &mut lifted.placements {
        let mut at = placement.holder.clone();
        while let Some((_, _, outer)) = links.iter().find(|(inner, _, _)| *inner == at) {
            if let Some((_, captures)) = captures_of.iter().find(|(h, _)| h == outer) {
                let extra: Vec<Expr> = captures.iter().filter(|c| !placement.captures.contains(c)).cloned().collect();
                placement.captures.extend(extra);
            }
            at = outer.clone();
        }
    }
    // 外の本体に出てこない変数は、入れ子の内側のクラスのラムダだけが使うことがある。
    let inner_only = std::mem::take(&mut lifted.inner_only);
    if !inner_only.is_empty() {
        let methods = lifted.lambdas.iter().chain(lifted.functions.keys()).copied().collect();
        lifted.readers.push((inner_only, methods));
    }
    structs::lift(names, image, container, arguments, locals, body, &mut lifted);
    lifted
}

/// 表示用のクラスのローカル関数の宣言（`StmtKind::LocalFunction`）を、本体に入れる。書き方を戻す変換のあと、宣言を最初の
/// 代入にまとめる前に呼ぶ。置くのは、捕まえた変数を使う文と、その表示用のクラスの関数（ラムダとローカル関数）を呼ぶ・
/// デリゲートにする文を、すべて含むいちばん内側のブロックの最後（表示用のクラスを作った文のブロックより内側には入らない）。
/// 捕まえた変数は宣言の文の式として数えるので、その宣言は関数より前（同じブロックか外側）になる（CS0841）。
/// 入れ子の内側のものを先に置く（外側のものは、内側の宣言も含むブロックに置かれる）。
pub fn place_functions(names: &Names, body: &mut Vec<Stmt>, placements: &[Placement]) {
    for placement in placements.iter().rev() {
        let stmts: Vec<Stmt> = placement.functions.iter().map(|&row| Stmt::new(StmtKind::LocalFunction { row, captures: placement.captures.clone() }, None)).collect();
        if !place_in(names, body, placement, &stmts) {
            body.extend(stmts);
        }
    }
}

/// 文（の中の式）が、置く所を決める材料に触れるか。`own` なら、文そのものの式だけを見る（入れ子のブロックは見ない）。
fn touches(names: &Names, stmt: &Stmt, placement: &Placement, own: bool) -> bool {
    let mut found = false;
    let mut check = |s: &Stmt| {
        s.for_each_expression(&mut |e| {
            e.walk(&mut |e| match e {
                Expr::Call { method, .. } | Expr::NewDelegate { method, .. } => found |= names.method_definition(*method).is_some_and(|row| placement.methods.contains(&row)),
                e => found |= placement.anchors.contains(e),
            })
        })
    };
    if own {
        check(stmt);
    } else {
        visit(std::slice::from_ref(stmt), &mut |s| check(s));
    }
    found
}

fn place_in(names: &Names, block: &mut Vec<Stmt>, placement: &Placement, stmts: &[Stmt]) -> bool {
    let hits: Vec<usize> = (0..block.len()).filter(|&i| touches(names, &block[i], placement, false)).collect();
    if hits.is_empty() {
        return false;
    }
    // 捕まえた変数を using で宣言し、関数を使うのがその中だけなら、using の中に置く（外では、その変数が見えない。CS0103）。
    // 捕まえたほかの変数は外側のものなので、中からも見える。
    let calls = |s: &Stmt| {
        let mut found = false;
        visit(std::slice::from_ref(s), &mut |s| {
            s.for_each_expression(&mut |e| {
                e.walk(&mut |e| {
                    if let Expr::Call { method, .. } | Expr::NewDelegate { method, .. } = e {
                        found |= names.method_definition(*method).is_some_and(|row| placement.methods.contains(&row));
                    }
                })
            })
        });
        found
    };
    let declaring = hits.iter().copied().find(|&i| matches!(&block[i].kind, StmtKind::Using { local: Some(l), .. } if placement.captures.contains(&Expr::Local(*l))));
    if let Some(at) = declaring {
        if !hits.iter().any(|&i| i != at && calls(&block[i])) {
            if let StmtKind::Using { body, .. } = &mut block[at].kind {
                if !place_in(names, body, placement, stmts) {
                    body.extend(stmts.iter().cloned());
                }
                return true;
            }
        }
    }
    // 表示用のクラスを作った文（を吸った、入れ子のブロックを持たない文）がこのブロックにあれば、ここより内側には置かない。
    let created_here = block.iter().any(|s| s.blocks().is_empty() && s.il.iter().chain(&s.merged).any(|o| placement.creation.contains(o)));
    if let [only] = hits.as_slice() {
        if !created_here && !touches(names, &block[*only], placement, true) {
            let mut inner: Vec<&mut Vec<Stmt>> = Vec::new();
            block[*only].for_each_block_mut(&mut |b| inner.push(b));
            let touching: Vec<usize> = (0..inner.len()).filter(|&k| inner[k].iter().any(|s| touches(names, s, placement, false))).collect();
            if let [k] = touching.as_slice() {
                if place_in(names, inner[*k], placement, stmts) {
                    return true;
                }
            }
        }
    }
    block.extend(stmts.iter().cloned());
    true
}

/// 調べた表示用のクラスを、変数と引数に戻す。ローカル変数にした捕まえた変数を返す。
fn apply(names: &Names, image: &[u8], arguments: &[String], locals: &mut Vec<Ty>, body: &mut Vec<Stmt>, candidate: &Candidate, functions: &HashMap<u32, String>, lifted: &mut Lifted) -> Vec<Expr> {
    let target = candidate.holder.clone();
    // 作る文の IL オフセット（ローカル関数を、作ったブロックより内側に置かない）。消す前に覚える。
    let mut creation_il = Vec::new();
    visit(body, &mut |s| {
        if creation(names, s).is_some_and(|(h, _)| h == target) {
            creation_il.extend(s.il.iter().chain(&s.merged).copied());
        }
    });
    let mut created_in = Vec::new();
    creation_loops(names, body, &target, &[], &mut created_in);
    // 作る文のすぐあとの、引数（と外の this）を写す文。そのフィールドは、引数そのものにする。
    let mut mapped: HashMap<u32, Expr> = HashMap::new();
    find_copies(body, candidate, arguments, &mut mapped, names);
    // ラムダの中でしか使わないフィールド（`() => wb = …`）も、外のメソッドの変数にする（宣言が要る）。
    let md = names.md;
    let mut inner_only: Vec<(u32, String)> = Vec::new();
    if md.type_parameter_count(candidate.owner) == 0 {
        for row in md.child_rows(TYPE_DEF, candidate.owner, 4, crate::debugger::metadata::FIELD) {
            let name = md.string(md.cell(crate::debugger::metadata::FIELD, row, 1));
            if !name.contains('<') && !name.contains('$') && !candidate.fields.values().any(|n| n == name) {
                inner_only.push(((crate::debugger::metadata::FIELD as u32) << 24 | row, name.to_string()));
            }
        }
    }
    for (token, name) in inner_only {
        let variable = captured_local(names, token, &name, locals, lifted);
        if let Expr::Local(local) = variable {
            lifted.inner_only.push(local);
        }
        mapped.insert(token, variable);
    }
    // 残りのフィールドは、新しいローカル変数（捕まえた変数）。
    let mut tokens: Vec<(&u32, &String)> = candidate.fields.iter().filter(|(t, _)| !mapped.contains_key(t)).collect();
    tokens.sort();
    for (&token, name) in tokens {
        mapped.insert(token, captured_local(names, token, name, locals, lifted));
    }
    remove_setup(body, candidate, &mapped);
    let is_holder = |e: &Expr| *e == target || candidate.aliases.contains(e);
    super::ast::visit_expressions_mut(body, &mut |e| match e {
        Expr::Field { target: Some(t), token } if is_holder(t) => {
            if let Some(replacement) = mapped.get(token) {
                *e = replacement.clone();
            }
        }
        // デリゲートの相手（表示用のクラス）は外す。印字では、ラムダとして式の中に入れる（`Lifted::lambdas`）。
        Expr::NewDelegate { target: t @ Some(_), .. } if t.as_deref().is_some_and(is_holder) => *t = None,
        // ローカル関数の呼び出しの相手も外す（`F(x)`）。
        Expr::Call { target: t @ Some(_), method, .. } if t.as_deref().is_some_and(is_holder) && names.method_definition(*method).is_some_and(|row| functions.contains_key(&row)) => *t = None,
        _ => {}
    });
    if let Expr::Local(local) = target {
        lifted.slots.push(local);
    }
    let mut captures: Vec<Expr> = mapped.values().filter(|e| matches!(e, Expr::Local(_))).cloned().collect();
    captures.sort_by_key(|e| if let Expr::Local(l) = e { *l } else { 0 });
    // 作る所が 1 つでないもの（と作る所の見つからないもの）は、寿命を決められないので、何もしない。
    if let [loop_body] = created_in.as_slice() {
        let locals = captures.iter().filter_map(|e| if let Expr::Local(l) = e { Some(*l) } else { None }).collect();
        lifted.scopes.push(Scope { locals, loop_body: loop_body.clone() });
    }
    let methods: HashSet<u32> = candidate.reached.lambdas.iter().chain(&candidate.reached.functions).copied().collect();
    // フィールドごとに、それを使うメソッドだけを数える（別の節の変数を捕まえたラムダは数えない）。入れ子の表示用のクラスへ `this` を
    // 渡すメソッドは、その中で使うかもしれないので、すべてのフィールドを使うとみなす。
    let holders = if methods.len() > 1 { holder_fields(names, candidate.owner) } else { Vec::new() };
    for (token, variable) in &mapped {
        let Expr::Local(local) = variable else { continue };
        let using = methods.iter().copied().filter(|&m| methods.len() == 1 || uses_field(names, image, m, *token, &holders)).collect();
        lifted.readers.push((vec![*local], using));
    }
    if !functions.is_empty() {
        let mut rows: Vec<u32> = functions.keys().copied().collect();
        rows.sort();
        lifted.placements.push(Placement { functions: rows, methods, captures: captures.clone(), anchors: captures.clone(), creation: creation_il, holder: target.clone() });
    }
    lifted.functions.extend(functions.iter().map(|(row, name)| (*row, name.clone())));
    lifted.lambdas.extend(&candidate.reached.lambdas);
    lifted.classes.insert(candidate.owner);
    lifted.parameters.extend(candidate.reached.parameters.iter().cloned());
    captures
}

/// `holder` の表示用のクラスを作る文ごとに、それを囲むいちばん内側のループの本体の IL オフセット（ループの外なら空）を集める。
fn creation_loops(names: &Names, block: &[Stmt], holder: &Expr, enclosing: &[u32], found: &mut Vec<Vec<u32>>) {
    for stmt in block {
        if creation(names, stmt).is_some_and(|(h, _)| h == *holder) {
            found.push(enclosing.to_vec());
        }
        for inner in stmt.blocks() {
            if stmt.is_loop() {
                creation_loops(names, inner, holder, &super::ast::offsets(inner), found);
            } else {
                creation_loops(names, inner, holder, enclosing, found);
            }
        }
    }
}

/// 捕まえた変数（表示用のクラスのフィールド `token`、名前 `name`）を、新しいローカル変数にする。先に戻した表示用のクラスと
/// 同じ名前なら、番号を付ける（宣言はどちらも本体の頭なので、重なると CS0128）。
fn captured_local(names: &Names, token: u32, name: &str, locals: &mut Vec<Ty>, lifted: &mut Lifted) -> Expr {
    let index = locals.len() as u16;
    locals.push(field_type(names, token));
    let base = ident(name);
    let mut name = base.clone();
    let mut counter = 2;
    while lifted.captured.iter().any(|(_, n)| *n == name) {
        name = format!("{base}{counter}");
        counter += 1;
    }
    if name != base {
        lifted.renamed.insert(token, name.clone());
    }
    lifted.captured.push((index, name));
    Expr::Local(index)
}

/// 作る文のすぐあとに並ぶ「`d.x = x;`（同じ名前の引数）」と「`d.<>4__this = this;`」を見つける。
fn find_copies(body: &[Stmt], candidate: &Candidate, arguments: &[String], mapped: &mut HashMap<u32, Expr>, names: &Names) {
    let target = candidate.holder.clone();
    let mut search = |block: &[Stmt]| {
        let Some(at) = block.iter().position(|s| creation(names, s).is_some_and(|(h, _)| h == target)) else { return };
        for stmt in &block[at + 1..] {
            let StmtKind::Assign(Expr::Field { target: Some(t), token }, Expr::Arg(index)) = &stmt.kind else { break };
            if **t != target {
                break;
            }
            let name = candidate.fields.get(token).map(String::as_str).unwrap_or("");
            let same = if *index == 0 && arguments.first().map(String::as_str) == Some("this") { name == OUTER_THIS } else { arguments.get(*index as usize).is_some_and(|a| *a == ident(name)) };
            if !same {
                break;
            }
            mapped.insert(*token, Expr::Arg(*index));
        }
    };
    search(body);
    visit(body, &mut |s| s.for_each_block(&mut |block| search(block)));
}

/// 作る文と、引数を写す文を消す（系列点は、次の文にまとめる）。捕まえた変数への最初の代入は、そのまま残す（宣言は、
/// あとで最初の代入にまとめる）。
fn remove_setup(body: &mut Vec<Stmt>, candidate: &Candidate, mapped: &HashMap<u32, Expr>) {
    let target = candidate.holder.clone();
    let is_setup = |stmt: &Stmt| match &stmt.kind {
        StmtKind::Assign(holder, Expr::New { .. }) => *holder == target,
        // 写す文（`t = d;` と、分岐で分かれた写しの写し `t3 = t2;`）。
        StmtKind::Assign(alias, value) if (*value == target || candidate.aliases.contains(value)) && candidate.aliases.contains(alias) => true,
        StmtKind::Declare { local, value: Expr::New { .. } } => Expr::Local(*local) == target,
        StmtKind::Assign(Expr::Field { target: Some(t), token }, value @ Expr::Arg(_)) => **t == target && mapped.get(token) == Some(value),
        _ => false,
    };
    remove_where(body, &is_setup);
}

/// `remove` に当たる文を消す（入れ子のブロックも）。消した文の系列点は、次の文にまとめる（次が無ければ前の文）。
fn remove_where(block: &mut Vec<Stmt>, remove: &dyn Fn(&Stmt) -> bool) {
    let mut i = 0;
    let mut carried: Vec<Stmt> = Vec::new();
    while i < block.len() {
        if remove(&block[i]) {
            carried.push(block.remove(i));
            continue;
        }
        for removed in carried.drain(..) {
            block[i].absorb(&removed);
        }
        block[i].for_each_block_mut(&mut |inner| remove_where(inner, remove));
        i += 1;
    }
    if let Some(last) = block.last_mut() {
        for removed in carried.drain(..) {
            last.absorb(&removed);
        }
    }
}
