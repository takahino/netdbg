//! 構造体の表示用のクラスを `ref` で受けるローカル関数を、外のメソッドの中に戻す（D-123 の 2 版の段 2）。
//!
//! デリゲートにせず、ラムダとも変数を共有しないローカル関数が変数を捕まえると、Roslyn は捕まえた変数を値型の表示用のクラス
//! `<>c__DisplayClassN_K` のフィールドにする。外のメソッド M はそれをローカル変数 `d` に置き（initobj は出ない）、
//! `d.n = n;`（引数の写し）、`d.total = 0;`、呼ぶ所は `F(a, ref d)`。F は型のメソッドのままで、末尾に `ref S A_k` を受け
//! （スコープごとに 1 つ。外側が先）、`A_k.total` を読み書きする。F から兄弟のローカル関数 G を呼ぶ所は `G(x, ref A_k)`。
//!
//! M の中の構造体と、それを受ける表（`locals.rs`）のローカル関数を、すべて戻すか、すべて残す（片方だけ戻すと、頭と呼ぶ所が
//! 食い違う）。戻すときは、M の `d.x` を変数（引数の写しは引数、`<>4__this` は this）に、呼ぶ所の `ref d` を外す。F の頭からは
//! 末尾の `ref S` を外し、本体の `A_k.x` は M での名前で書く（`csharp.rs` の Writer）。残すときは、F は `ref S` を受ける
//! ローカル関数として書く（C# として正しい）。

use super::{captured_local, field_of, remove_where, Lifted, Placement, OUTER_THIS};
use crate::debugger::decompile::ast::{visit, visit_expressions_mut, Expr, Stmt, StmtKind};
use crate::debugger::decompile::locals::{display_struct, struct_parameters};
use crate::debugger::decompile::names::{ident, Names};
use crate::debugger::decompile::sig::Ty;
use crate::debugger::decompile::{body, csharp, ilview};
use crate::debugger::metadata::METHOD_DEF;
use std::collections::{HashMap, HashSet};

/// 呼び先が、外のメソッド `container` の表のローカル関数なら、その行と、構造体の表示用のクラスを受ける引数の位置（引数の
/// 並びの添字 → 構造体の型の行）。
fn struct_slots(names: &Names, method: u32, container: u32) -> Option<(u32, Vec<(usize, u32)>)> {
    let row = names.method_definition(method)?;
    let (owner, _) = names.local_function(row)?;
    if owner != container {
        return None;
    }
    let sig = names.method_def_sig(row)?;
    let start = sig.params.len() - struct_parameters(names, &sig.params);
    let slots = sig.params[start..]
        .iter()
        .enumerate()
        .filter_map(|(i, ty)| match ty.unmodified() {
            Ty::ByRef(inner) => display_struct(names, inner).map(|s| (start + i, s)),
            _ => None,
        })
        .collect();
    Some((row, slots))
}

/// 本体の中の、構造体の表示用のクラスの使い方。
#[derive(Default)]
struct Uses {
    /// 構造体（を入れた所）が出てくる数と、そのうち戻せる使い方（フィールドの相手、ローカル関数へ渡す引数、初期化）の数。
    total: usize,
    allowed: usize,
    /// 使ったフィールド（トークン）。
    fields: HashSet<u32>,
    /// 構造体を渡したローカル関数。
    functions: Vec<u32>,
    /// 戻せない使い方があった。
    refused: bool,
}

/// `body` の中で、`holder` に当たる式（M のローカル変数か、F の引数。答えはその構造体の型の行）がどう使われているかを数える。
fn count(names: &Names, body: &[Stmt], container: u32, holder: &dyn Fn(&Expr) -> Option<u32>) -> Uses {
    let mut uses = Uses::default();
    // 相手としての `d` と `ref d`（`&d`）、F の中の `A_k` と `*A_k`。
    let target_of = |e: &Expr| -> Option<u32> {
        match e {
            Expr::AddressOf(inner) | Expr::Deref(inner) => holder(inner),
            other => holder(other),
        }
    };
    visit(body, &mut |s| {
        // 初期化（`d = default;`。出ないことが多い）。
        if let StmtKind::Assign(target, Expr::Default(_)) = &s.kind {
            if holder(target).is_some() {
                uses.allowed += 1;
            }
        }
        if let StmtKind::Declare { local, .. } = &s.kind {
            uses.refused |= holder(&Expr::Local(*local)).is_some();
        }
        s.for_each_expression(&mut |e| {
            e.walk(&mut |e| match e {
                e if holder(e).is_some() => uses.total += 1,
                Expr::Field { target: Some(t), token } => {
                    if let Some(owner) = target_of(t) {
                        uses.allowed += 1;
                        uses.fields.insert(*token);
                        uses.refused |= field_of(names, *token).map(|(declaring, _)| declaring) != Some(owner);
                    }
                }
                Expr::Call { method, args, .. } => {
                    let passed: Vec<(usize, u32)> = args.iter().enumerate().filter_map(|(i, a)| target_of(a).map(|owner| (i, owner))).collect();
                    if passed.is_empty() {
                        return;
                    }
                    match struct_slots(names, *method, container) {
                        Some((row, slots)) if passed.iter().all(|p| slots.contains(p)) => {
                            uses.allowed += passed.len();
                            uses.functions.push(row);
                        }
                        _ => uses.refused = true,
                    }
                }
                _ => {}
            })
        });
    });
    uses
}

/// 外のメソッド `container` の本体の、構造体の表示用のクラスを戻す。
pub(super) fn lift(names: &Names, image: &[u8], container: u32, arguments: &[String], locals: &mut Vec<Ty>, body: &mut Vec<Stmt>, lifted: &mut Lifted) {
    // 構造体を入れたローカル変数（型ごとに 1 つ）。
    let mut holders: HashMap<u16, u32> = HashMap::new();
    for (index, ty) in locals.iter().enumerate() {
        if let Some(owner) = display_struct(names, ty) {
            if holders.values().any(|&o| o == owner) {
                return;
            }
            holders.insert(index as u16, owner);
        }
    }
    if holders.is_empty() {
        return;
    }
    let Some(plan) = examine(names, image, container, body, &holders) else { return };
    apply(names, arguments, locals, body, &holders, plan, lifted);
}

/// 戻せると分かった中身。
struct Plan {
    /// 使ったフィールド（M と F の本体のすべて）。
    fields: HashSet<u32>,
    /// 戻すローカル関数と、外す末尾の引数の数。
    functions: HashMap<u32, usize>,
    /// ローカル関数ごとの、残す引数の名前と、本体が使うフィールド（名前が重なるかを見る）。
    parameters: Vec<(Vec<String>, HashSet<u32>)>,
}

fn examine(names: &Names, image: &[u8], container: u32, body: &[Stmt], holders: &HashMap<u16, u32>) -> Option<Plan> {
    let holder = |e: &Expr| match e {
        Expr::Local(l) => holders.get(l).copied(),
        _ => None,
    };
    let uses = count(names, body, container, &holder);
    if uses.refused || uses.total != uses.allowed {
        return None;
    }
    let types: HashSet<u32> = holders.values().copied().collect();
    let mut plan = Plan { fields: uses.fields, functions: HashMap::new(), parameters: Vec::new() };
    let mut queue = uses.functions;
    while let Some(row) = queue.pop() {
        if plan.functions.contains_key(&row) {
            continue;
        }
        let sig = names.method_def_sig(row)?;
        let has_this = (sig.has_this && !sig.explicit_this) as usize;
        let tail = struct_parameters(names, &sig.params);
        // 構造体の引数（ldarg の番号 → 型）。どれも M の中の構造体であること。
        let start = sig.params.len() - tail;
        let mut slots: HashMap<u16, u32> = HashMap::new();
        for (i, ty) in sig.params[start..].iter().enumerate() {
            let Ty::ByRef(inner) = ty.unmodified() else { return None };
            let owner = display_struct(names, inner)?;
            if !types.contains(&owner) {
                return None;
            }
            slots.insert((has_this + start + i) as u16, owner);
        }
        plan.functions.insert(row, tail);
        let method_body = body::read(image, names.md.cell(METHOD_DEF, row, 0)).ok()?;
        let prepared = csharp::prepare(names, image, row, &method_body).ok()?;
        let argument = |e: &Expr| match e {
            Expr::Arg(a) => slots.get(a).copied(),
            _ => None,
        };
        let inner = count(names, &prepared.statements, container, &argument);
        if inner.refused || inner.total != inner.allowed {
            return None;
        }
        let parameter_names = ilview::argument_names(names, row, &prepared.signature);
        let kept: Vec<String> = parameter_names.into_iter().skip(has_this).take(start).collect();
        plan.parameters.push((kept, inner.fields.clone()));
        plan.fields.extend(inner.fields);
        queue.extend(inner.functions);
    }
    // 構造体を受ける、M の表のローカル関数は、すべて戻す（呼ばれないものが残ると、書かない構造体の型を指す）。
    for row in names.local_functions_of(container) {
        let takes = names.method_def_sig(row).is_some_and(|sig| struct_parameters(names, &sig.params) > 0);
        if takes && !plan.functions.contains_key(&row) {
            return None;
        }
    }
    if plan.functions.is_empty() {
        return None;
    }
    Some(plan)
}

fn apply(names: &Names, arguments: &[String], locals: &mut Vec<Ty>, body: &mut Vec<Stmt>, holders: &HashMap<u16, u32>, plan: Plan, lifted: &mut Lifted) {
    // フィールドの行き先: 外の this、同じ名前の引数（捕まえた引数）、新しいローカル変数（捕まえた変数）。
    let mut tokens: Vec<u32> = plan.fields.iter().copied().collect();
    tokens.sort();
    let mut mapped: HashMap<u32, Expr> = HashMap::new();
    let mut spelled: HashMap<u32, String> = HashMap::new();
    // 新しいローカル変数の名前は `captured_local` と同じ決め方（先に戻した変数と重なれば番号を付ける）で、先に決める。
    // 名前の重なりを確かめてから作る（作ったあとで断ると、外のメソッドに使わない変数が残る）。
    let mut taken: Vec<String> = lifted.captured.iter().map(|(_, n)| n.clone()).collect();
    let mut fresh: Vec<u32> = Vec::new();
    for token in tokens {
        let Some((_, name)) = field_of(names, token) else { return };
        if name == OUTER_THIS {
            mapped.insert(token, Expr::Arg(0));
            spelled.insert(token, "this".to_string());
        } else if let Some(j) = arguments.iter().position(|a| *a == ident(name) && a != "this") {
            mapped.insert(token, Expr::Arg(j as u16));
            spelled.insert(token, arguments[j].clone());
        } else {
            let base = ident(name);
            let mut text = base.clone();
            let mut counter = 2;
            while taken.contains(&text) {
                text = format!("{base}{counter}");
                counter += 1;
            }
            taken.push(text.clone());
            spelled.insert(token, text);
            fresh.push(token);
        }
    }
    // ローカル関数の引数の名前が、本体が使う捕まえた変数の名前と重なれば、戻さない（本体の中で引数を指してしまう）。
    if plan.parameters.iter().any(|(kept, fields)| fields.iter().any(|t| spelled.get(t).is_some_and(|n| kept.contains(n)))) {
        return;
    }
    for token in fresh {
        let Some((_, name)) = field_of(names, token) else { continue };
        mapped.insert(token, captured_local(names, token, name, locals, lifted));
    }
    let holder_of = |e: &Expr| -> Option<u16> {
        match e {
            Expr::Local(l) if holders.contains_key(l) => Some(*l),
            Expr::AddressOf(inner) | Expr::Deref(inner) => match inner.as_ref() {
                Expr::Local(l) if holders.contains_key(l) => Some(*l),
                _ => None,
            },
            _ => None,
        }
    };
    // 初期化と、引数や外の this を写す文（`d.n = n;`）を消す。
    remove_where(body, &|s: &Stmt| match &s.kind {
        StmtKind::Assign(target, Expr::Default(_)) => holder_of(target).is_some(),
        StmtKind::Assign(Expr::Field { target: Some(t), token }, value @ Expr::Arg(_)) => holder_of(t).is_some() && mapped.get(token) == Some(value),
        _ => false,
    });
    visit_expressions_mut(body, &mut |e| match e {
        Expr::Field { target: Some(t), token } if holder_of(t).is_some() => {
            if let Some(replacement) = mapped.get(token) {
                *e = replacement.clone();
            }
        }
        // 呼ぶ所の `ref d` を外す（`F(a)`）。
        Expr::Call { method, args, .. } if names.method_definition(*method).is_some_and(|row| plan.functions.contains_key(&row)) => args.retain(|a| holder_of(a).is_none()),
        _ => {}
    });
    let mut captures: Vec<Expr> = mapped.values().filter(|e| matches!(e, Expr::Local(_))).cloned().collect();
    captures.sort_by_key(|e| if let Expr::Local(l) = e { *l } else { 0 });
    let mut rows: Vec<u32> = plan.functions.keys().copied().collect();
    rows.sort();
    let mut slots: Vec<u16> = holders.keys().copied().collect();
    slots.sort();
    lifted.slots.extend(slots.iter().copied());
    lifted.classes.extend(holders.values().copied());
    for &row in &rows {
        if let Some((_, name)) = names.local_function(row) {
            lifted.functions.insert(row, name);
        }
    }
    lifted.struct_functions.extend(plan.functions.iter().map(|(r, n)| (*r, *n)));
    lifted.struct_names.extend(spelled);
    let holder = Expr::Local(slots[0]);
    lifted.placements.push(Placement { functions: rows.clone(), methods: rows.into_iter().collect(), captures: captures.clone(), anchors: captures, creation: Vec::new(), holder });
}
