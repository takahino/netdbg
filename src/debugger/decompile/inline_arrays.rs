//! C# 12 のコレクション式を、スパンを受ける所に渡したもの（`Task.WhenAll([a, b])`、`params ReadOnlySpan<T>`）を戻す（D-124 の
//! ビルドし直しで見つけた CS8172）。
//!
//! Roslyn は、コンパイラの作るインライン配列（`<>y__InlineArray2<T>`）をローカル変数に置き、要素ごとに
//! `ref T t = <PrivateImplementationDetails>.InlineArrayElementRef<…>(ref buf, k); t = 値;` と書き込み、
//! `InlineArrayAsReadOnlySpan<…>(ref buf, n)`（か `InlineArrayAsSpan`）を渡す。これをそのまま書くと、`ref` の一時変数に値を
//! 入れる形がコンパイルできない（CS8172）。
//!
//! 同じブロックの中で、この形がそろっていれば、スパンを渡す所を `[t0, t1, …]`（`Expr::Collection`）にし、要素の代入は
//! ふつうの一時変数への代入として、その位置に残す（評価の順を変えない。畳めるものは、あとの一時変数の畳み込みが畳む）。
//! インライン配列の変数の `default` と、要素の参照を取る文は消す。

use super::ast::{Expr, Stmt, StmtKind};
use super::names::Names;
use super::sig::Ty;
use crate::debugger::metadata::{MEMBER_REF, METHOD_DEF, METHOD_SPEC, TYPE_DEF};

/// コレクション式を戻す。`temps` は一時変数の型（要素の参照の `ref T` を `T` にする）。
pub fn restore(names: &Names, body: &mut Vec<Stmt>, temps: &mut Vec<(u32, Option<Ty>)>) {
    let mut any = false;
    super::ast::visit_expressions(body, &mut |e| any |= helper(names, e).is_some_and(|n| n == "InlineArrayElementRef"));
    if !any {
        return;
    }
    block(names, body, temps);
}

fn block(names: &Names, block_stmts: &mut Vec<Stmt>, temps: &mut Vec<(u32, Option<Ty>)>) {
    for stmt in block_stmts.iter_mut() {
        stmt.for_each_block_mut(&mut |inner| block(names, inner, temps));
    }
    let mut i = 0;
    while i < block_stmts.len() {
        if !rewrite_at(names, block_stmts, i, temps) {
            i += 1;
        }
    }
}

/// `block[i]` が `buf = default(…)` で、そのあとにコレクション式の形がそろっていれば書き換える。
fn rewrite_at(names: &Names, block: &mut Vec<Stmt>, i: usize, temps: &mut Vec<(u32, Option<Ty>)>) -> bool {
    let StmtKind::Assign(buffer @ Expr::Local(_), Expr::Default(_)) = &block[i].kind else { return false };
    let buffer = buffer.clone();
    let address = Expr::AddressOf(buffer.clone().boxed());
    // 要素の参照（k → 一時変数）、要素の代入の位置、スパンを渡す文の位置。
    let mut elements: Vec<Option<u32>> = Vec::new();
    // 一時変数を通さずに書き込む要素（`ElementRef(ref buf, k) = v;`）: k → 値と文の位置。
    let mut direct: Vec<(usize, Expr, usize, Option<Ty>)> = Vec::new();
    let mut reference_at: Vec<usize> = Vec::new();
    let mut use_at = None;
    let mut count = 0usize;
    for (j, stmt) in block.iter().enumerate().skip(i + 1) {
        if let StmtKind::Assign(Expr::Temp(t), call) = &stmt.kind {
            if let Some((name, args)) = helper_call(names, call) {
                if name == "InlineArrayElementRef" {
                    let [a, Expr::Int(k)] = args else { return false };
                    if *a != address || *k < 0 {
                        return false;
                    }
                    let k = *k as usize;
                    if elements.len() <= k {
                        elements.resize(k + 1, None);
                    }
                    if elements[k].replace(*t).is_some() {
                        return false;
                    }
                    reference_at.push(j);
                    continue;
                }
            }
        }
        if let StmtKind::Assign(target, value) = &stmt.kind {
            let inner = match target {
                Expr::Deref(inner) => &**inner,
                other => other,
            };
            if let Some(("InlineArrayElementRef", [a, Expr::Int(k)])) = helper_call(names, inner) {
                if *a != address || *k < 0 {
                    return false;
                }
                let element = names
                    .instantiation(match inner {
                        Expr::Call { method, .. } => *method,
                        _ => 0,
                    })
                    .and_then(|(_, methods)| methods.get(1).cloned());
                direct.push((*k as usize, value.clone(), j, element));
                continue;
            }
        }
        let mut span = None;
        stmt.for_each_expression(&mut |e| {
            e.walk(&mut |x| {
                if let Some((name, [a, Expr::Int(n)])) = helper_call(names, x) {
                    if matches!(name, "InlineArrayAsReadOnlySpan" | "InlineArrayAsSpan") && *a == address {
                        span = Some(*n);
                    }
                }
            })
        });
        if let Some(n) = span {
            count = usize::try_from(n).unwrap_or(usize::MAX);
            use_at = Some(j);
            break;
        }
    }
    let Some(use_at) = use_at else { return false };
    // 直接書き込む要素のうち、スパンを渡す文の直前の並び（間にほかの直接の書き込みだけ）にあるものは、値をそのままコレクション
    // 式に入れる（評価の順が変わらない）。ほかのものは、新しい一時変数に入れて、その位置で評価する。
    let mut trailing = 0usize;
    while trailing < direct.len() && direct[direct.len() - 1 - trailing].2 == use_at - 1 - trailing {
        trailing += 1;
    }
    let moved = direct.len() - trailing;
    if direct[..moved].iter().any(|(_, _, _, element)| element.is_none()) {
        return false;
    }
    let mut values: Vec<Option<Expr>> = vec![None; count];
    for (k, t) in elements.iter().enumerate() {
        if let Some(t) = t {
            if k >= count {
                return false;
            }
            values[k] = Some(Expr::Temp(*t));
        }
    }
    let mut next_temp = temps.iter().map(|(t, _)| *t).filter(|t| *t >= 0xF000_0000).max().map_or(0xF000_0000, |t| t + 1);
    let mut fresh: Vec<(usize, u32, Ty)> = Vec::new();
    for (n, (k, value, at, element)) in direct.iter().enumerate() {
        if *k >= count || values[*k].is_some() {
            return false;
        }
        if n < moved {
            fresh.push((*at, next_temp, element.clone().unwrap_or(Ty::Object)));
            values[*k] = Some(Expr::Temp(next_temp));
            next_temp += 1;
        } else {
            values[*k] = Some(value.clone());
        }
    }
    if count == 0 || values.iter().any(Option::is_none) {
        return false;
    }
    let values: Vec<Expr> = values.into_iter().flatten().collect();
    let elements: Vec<u32> = elements.into_iter().flatten().collect();
    // インライン配列の変数は、この形の中だけ（default、要素の参照、スパン）。
    let mut buffer_uses = 0usize;
    super::ast::visit_expressions(block, &mut |e| buffer_uses += (*e == buffer) as usize);
    if buffer_uses != 1 + count + 1 {
        return false;
    }
    // 要素の一時変数は、参照を取る文と、値を入れる文（1 回）だけ。
    for &t in &elements {
        let temp = Expr::Temp(t);
        let mut uses = 0usize;
        super::ast::visit_expressions(block, &mut |e| uses += (*e == temp) as usize);
        let stores = block[i + 1..use_at].iter().filter(|s| matches!(&s.kind, StmtKind::Assign(target, _) if *target == temp || matches!(target, Expr::Deref(inner) if **inner == temp))).count();
        // 参照を取る代入と値を入れる代入（どちらも代入先）のほかに出てこないこと。
        if uses != 2 || stores != 2 {
            return false;
        }
    }
    // 書き換え: スパンを `[t0, …]` に、値を入れる `*t = v` を `t = v` に。default と参照を取る文は消す。
    let collection = Expr::Collection(values);
    block[use_at].for_each_expression_mut(&mut |e| {
        e.walk_mut(&mut |x| {
            if helper_call(names, x).is_some_and(|(name, args)| matches!(name, "InlineArrayAsReadOnlySpan" | "InlineArrayAsSpan") && args.first() == Some(&address)) {
                *x = collection.clone();
            }
        })
    });
    for stmt in &mut block[i + 1..use_at] {
        if let StmtKind::Assign(target @ Expr::Deref(_), _) = &mut stmt.kind {
            if let Expr::Deref(inner) = target {
                if matches!(**inner, Expr::Temp(t) if elements.contains(&t)) {
                    *target = (**inner).clone();
                }
            }
        }
    }
    for (temp, ty) in temps.iter_mut() {
        if elements.contains(temp) {
            if let Some(Ty::ByRef(inner)) = ty.as_ref().map(Ty::unmodified) {
                *ty = Some((**inner).clone());
            }
        }
    }
    // 動かさない直接の書き込みは、新しい一時変数への代入にする。
    for (at, temp, ty) in &fresh {
        if let StmtKind::Assign(target, _) = &mut block[*at].kind {
            *target = Expr::Temp(*temp);
        }
        temps.push((*temp, Some(ty.clone())));
    }
    let mut removed: Vec<usize> = std::iter::once(i).chain(reference_at).chain(direct[moved..].iter().map(|(_, _, at, _)| *at)).collect();
    removed.sort_unstable();
    for &at in removed.iter().rev() {
        let stmt = block.remove(at);
        if let Some(next) = block.get_mut(at) {
            next.absorb(&stmt);
        }
    }
    true
}

/// `<PrivateImplementationDetails>` の補助（`InlineArrayElementRef` など）の呼び出しなら、その名前と引数。
fn helper_call<'e>(names: &Names, e: &'e Expr) -> Option<(&'static str, &'e [Expr])> {
    let Expr::Call { target: None, args, .. } = e else { return None };
    let name = helper(names, e)?;
    let known = ["InlineArrayElementRef", "InlineArrayAsReadOnlySpan", "InlineArrayAsSpan"].into_iter().find(|n| *n == name)?;
    Some((known, args.as_slice()))
}

fn helper<'a>(names: &Names<'a>, e: &Expr) -> Option<&'a str> {
    let Expr::Call { method, target: None, .. } = e else { return None };
    let md = names.md;
    let mut token = *method;
    if (token >> 24) as usize == METHOD_SPEC {
        let coded = md.cell(METHOD_SPEC, token & 0x00FF_FFFF, 0);
        token = if coded & 1 == 0 { (METHOD_DEF as u32) << 24 | coded >> 1 } else { (MEMBER_REF as u32) << 24 | coded >> 1 };
    }
    if (token >> 24) as usize != METHOD_DEF {
        return None;
    }
    let row = token & 0x00FF_FFFF;
    let owner = md.declaring_type(row)?;
    md.string(md.cell(TYPE_DEF, owner, 1)).starts_with("<PrivateImplementationDetails>").then(|| md.string(md.cell(METHOD_DEF, row, 3)))
}
