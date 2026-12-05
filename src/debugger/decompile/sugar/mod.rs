//! 段階 3: 書き方の復元。組み直した文の木（`structure.rs` のあと）を、C# の書き方に近づける。
//!
//! 各変換は独立した関数で、`apply` が順に当てる。どれも意味を変えない条件を確かめてから当てる。消した文の系列点は、
//! まとめた先の文に残す（`Stmt::absorb`）ので、ブレークポイントとステップの位置は失われない。

mod blocks;
mod conditional;
mod expressions;
mod flow;
mod init_only;
mod nullable;
mod scopes;
mod strings;
mod switch;
mod temps;

use super::ast::{any_stmt, goto_count, is_null, label_counts, mentions, not_null, visit, visit_expressions, visit_expressions_mut, BinOp, Case, CmpOp, Expr, Label, Part, Section, Stmt, StmtKind};
use super::build::{caller_type, field_type, negate};
use super::names::Names;
use super::sig::Ty;
use blocks::*;
use conditional::*;
use expressions::*;
use flow::*;
pub use init_only::init_only_members;
use nullable::*;
pub use scopes::declare_in_loops;
use std::collections::{HashMap, HashSet};
use strings::*;
use switch::*;
pub use temps::used_in_lambdas;
use temps::*;

/// 変換の結果: 文の中で宣言するローカル変数（先頭で宣言しない）と、閉じ括弧の行に打つ系列点（外した末尾の `return;`）。
#[derive(Default)]
pub struct Applied {
    pub declared: HashSet<u16>,
    pub end: Vec<u32>,
    /// ラムダとローカル関数の中で使う、捕まえた変数（外の本体に出てこなくても宣言する）。
    pub in_lambdas: HashSet<u16>,
}

pub struct Context<'a> {
    pub names: &'a Names<'a>,
    pub returns_void: bool,
    /// ローカル変数の数。
    pub locals: usize,
    /// ローカル変数の型。このアセンブリで `IDisposable` だと分かるかを `using` の判定に使う。
    pub local_types: &'a [Ty],
    /// ラムダやローカル関数が捕まえた変数（表示用のクラスから戻したローカル変数）。呼び出しの中で書き換わることがあるので、
    /// 一時変数を、呼び出しをまたいで読む位置へ動かさない。
    pub captured: &'a [u16],
    /// 捕まえた変数と、それを読み書きするラムダとローカル関数のメソッド（`closures::Lifted::readers`）。
    pub readers: &'a [(Vec<u16>, HashSet<u32>)],
    /// 捕まえた変数の寿命（`closures::Lifted::scopes`）。
    pub scopes: &'a [crate::debugger::decompile::closures::Scope],
}

/// 宣言を最初の代入にまとめる（goto が残る本体は、まとめない）。ローカル関数の宣言（`StmtKind::LocalFunction`）は、
/// この前に入れる（その捕まえた変数の宣言を、関数より前に置くため）。
pub fn declare(context: &Context, body: &mut [Stmt], applied: &mut Applied) {
    if !has_gotos(body) {
        let mut outside = read_outside(context, body);
        outside.extend(scopes::narrower_than_scope(context, body));
        declare_at_first_assignment(body, context.locals, &outside, &mut applied.declared);
    }
}

/// 箱から出した値（`((DateTime)x).Ticks`）の受け手を、アドレスの形にする。`?.` の受け手にできない印（`null_conditional_receiver`）。
fn mark_unboxed(context: &Context, body: &mut Vec<Stmt>) {
    visit_expressions_mut(body, &mut |e| {
        if let Expr::Call { target: Some(target), .. } | Expr::Property { target: Some(target), .. } | Expr::Field { target: Some(target), .. } = e {
            if matches!(&**target, Expr::Cast { ty, .. } if context.names.is_value_type_token(*ty) == Some(true)) {
                let inner = std::mem::replace(&mut **target, Expr::Null);
                **target = Expr::AddressOf(inner.boxed());
            }
        }
    });
}

/// 書き方を戻す変換を取り消した形から、デリゲートの使い回し（`<>c.<>9__0`。C# には書けない）だけを外す。
pub fn strip_delegate_caches(context: &Context, body: &mut Vec<Stmt>) {
    for_each_block(body, &mut |block| delegate_caches(context, block));
}

/// 値を返す本体の最後の switch の、既定の節（`switch::final_default`）。
pub fn finish_switch_returns(context: &Context, body: &mut Vec<Stmt>) {
    if !context.returns_void {
        switch::final_default(body);
    }
}

/// 書き方を戻す（宣言はまとめない。`declare`）。
pub fn apply_flow(context: &Context, body: &mut Vec<Stmt>) -> Applied {
    let mut applied = Applied::default();
    // 式の形（`?.`、`??`、三項、一時変数）を先に戻す。流れの形を変える変換（共有の return など）のあとでは、形が崩れる。
    copy_temps(body);
    span_copies(context, body);
    uniform_temps(body);
    receiver_temps(body, context.captured);
    for_each_block(body, &mut |block| empty_then(block));
    // switch 式の前とうしろの `if (1 == 0) { }`。
    remove_switch_markers(body);
    // 使い回しの一時変数を通る null（`int3 = default; s = int3;`）を、先に `s = null` にする。
    materialized_defaults(context, body);
    // `&&` `||` `?:` `??` は、分岐と goto のまま残る。`?.` の文と return も、ここで式に戻す。
    short_circuit(Some(context), body);
    mark_unboxed(context, body);
    return_null_conditionals(Some(context), body);
    // `t2 = x.Name; if (t2 == null) { s = null; goto L; } s = new int?(t2.Length);`（`x?.Name?.Length` の内側）。
    mark_unboxed(context, body);
    nullable_null_skips(context, body);
    for_each_block(body, &mut |block| statement_null_conditional(block));
    for_each_block(body, &mut |block| null_conditional(block));
    for_each_block(body, &mut |block| coalesce(block));
    cached_guards(context, body);
    for_each_block(body, &mut |block| delegate_caches(context, block));
    remove_dead_simple_temps(body);
    for_each_block(body, &mut |block| coalesce_assign(context, block));
    for_each_block(body, &mut |block| conditional(block));
    // 両側で持ち回していた値（`s1 = s0`）は、元が三項 1 つの代入になったので、置き換えられる。
    uniform_temps(body);
    mark_unboxed(context, body);
    // `t = X; … t == null ? 既定 : t.M()` を `X?.M()`（値型なら `?? 既定`）にする。三項にしたあと、一時変数をしまう前。
    for_each_block(body, &mut |block| null_conditional_values(Some(context), block));
    mark_unboxed(context, body);
    // 残った `x == null ? 既定 : x.M()`（x はローカル変数）を `x?.M()` にする。
    mark_unboxed(context, body);
    lift_simple_null_conditionals(Some(context), body);
    // 受け手が Nullable<T> の `?.`（`!t.HasValue ? 既定 : t.GetValueOrDefault().M`）。
    mark_unboxed(context, body);
    nullable_conditionals(context, body);
    inline_temps(body, context.captured);
    // 内側の `?.` を式にすると、外側の `if (!x.HasValue) { s = null; } else { s = x.GetValueOrDefault().Name?.Length; }` が残る。
    mark_unboxed(context, body);
    fold_member_assigns(context, body);
    mark_unboxed(context, body);
    nullable_conditionals(context, body);
    let mut counts = occurrences_with_lambdas(context, body);
    for_each_block(body, &mut |block| initializers(context, &mut counts, block, false));
    // 初期化子にまとめた値（`s = new List<int> { … }`）を、一度だけ使う所へ入れる。
    inline_temps(body, context.captured);
    shared_returns(body);
    remove_dead_code(body);
    fallthrough_gotos(body, &[]);
    // 少ない case の switch は、IL では比較の並びになる（`if (v != 1) { if (v == 2) goto L; goto D; }`）。
    let exits = loop_breaks_to_gotos(body);
    comparison_switches(body);
    switch_sections(body);
    switch_values(context, body);
    // 文字列の switch（ハッシュの形）を比較の並びにし、その並びを switch にする。
    string_switches(context, body);
    comparison_switches(body);
    // 文字列の switch（長さと文字で分ける形）。
    length_switches(context, body);
    gotos_to_loop_breaks(body, &exits);
    // switch の中からループを抜ける goto の先が return なら、return と書く。
    shared_returns(body);
    remove_unused_labels(body);
    // ラベルが消えて、届かなくなった文（文字列の switch の、goto で飛んでいた case の本体の残り）。
    remove_dead_code(body);
    return_values(body);
    // return を共有していた分岐は、ここで `if (x != null) { t = x.P; } else { t = 既定; return t; } return t;` になる。
    mark_unboxed(context, body);
    return_null_conditionals(Some(context), body);
    for_each_block(body, &mut |block| statement_null_conditional(block));
    // 配列の foreach は、GetEnumerator ではなく `for (i = 0; i < a.Length; i++)` になる。enumerator の形より先に戻す。
    array_foreach(Some(context), body, &mut applied.declared);
    foreach_loops(context, body, &mut applied.declared);
    using_blocks(context, body, &mut applied.declared);
    lock_blocks(context, body, &mut applied.declared);
    for_each_block(body, &mut |block| array_elements(block));
    // 値型のメソッドを呼ぶためのローカル変数を使う所へ戻す。foreach / using / lock の形（`v = e.Current;`）を崩さないよう、
    // それらを戻したあとに当てる。
    address_locals(context, body);
    // `GetValueOrDefault()` の結果のプロパティは、ローカル変数を通して読む（`l = x.GetValueOrDefault(); s = l.Name;`）。
    // それを式 1 つにしたので、`if (!x.HasValue) { s = null; } else { s = x.GetValueOrDefault().Name; }` を畳む。
    mark_unboxed(context, body);
    fold_member_assigns(context, body);
    mark_unboxed(context, body);
    nullable_conditionals(context, body);
    // 配列の初期化子にまとめた一時変数（`t0 = new string[] { … }`）を、一度だけ使う所（`string.Concat(t0)`）へ入れる。
    inline_temps(body, context.captured);
    // 一時変数をしまうと、前に読んだ相手（`t0 = clickLabel;`）が使う文のすぐ前に来る。もう一度入れる。
    inline_temps(body, context.captured);
    // 間に挟まっていた一時変数が消えて、初期化子の代入がつながったもの。
    let mut counts = occurrences_with_lambdas(context, body);
    for_each_block(body, &mut |block| initializers(context, &mut counts, block, true));
    inline_temps(body, context.captured);
    // 値型のプロパティを受け手にする所（`t.Offset.X`）は、`address_locals` で式 1 つになる。そこで `?.` をもう一度当てる
    // （`Markers[p]?.Offset.X ?? 0`）。
    for_each_block(body, &mut |block| null_conditional_values(Some(context), block));
    mark_unboxed(context, body);
    lift_simple_null_conditionals(Some(context), body);
    mark_unboxed(context, body);
    nullable_conditionals(context, body);
    // 一時変数をしまったあとで、同じ整数への比較が並ぶ。ここでも switch にする。
    let exits = loop_breaks_to_gotos(body);
    comparison_switches(body);
    gotos_to_loop_breaks(body, &exits);
    remove_unused_labels(body);
    remove_dead_code(body);
    span_concat(context, body);
    concat(context, body);
    // 文字列の補間（.NET の DefaultInterpolatedStringHandler と、.NET Framework の string.Format）。
    for_each_block(body, &mut |block| interpolated_handlers(context, block));
    visit_expressions_mut(body, &mut |e| {
        if let Some(interpolated) = format_interpolation(context, e) {
            *e = interpolated;
        }
    });
    for_each_block(body, &mut |block| compound(context, block));
    for_each_block(body, &mut |block| top_tested_loops(block));
    for_each_block(body, &mut |block| for_loops(block));
    // 拡張メソッドは静的呼び出しのまま残る（`T.M(x)`）。`x != null ? T.M(x) : 既定` は `x?.M() ?? 既定`。
    mark_unboxed(context, body);
    extension_null_conditionals(context, body);
    // 一時変数をしまったあとに残る `if (x == null) { T? t = default; dest = t; } else { dest = x.P; }`。
    mark_unboxed(context, body);
    fold_member_assigns(context, body);
    mark_unboxed(context, body);
    nullable_conditionals(context, body);
    if context.returns_void {
        if let Some(Stmt { kind: StmtKind::Return(None), .. }) = body.last() {
            let last = body.pop().unwrap_or_else(|| Stmt::new(StmtKind::Break, None));
            applied.end.extend(last.il.iter().chain(&last.merged));
        }
    }
    applied
}

/// 一時変数だけを片付ける（流れの形は変えない）。`apply` が C# の規則を崩したときの、戻す前の形に当てる
/// （IL の評価スタックの写しが、`ref` の一時変数や goto で飛ばされる一時変数のまま残らないように）。
pub fn apply_temps(context: &Context, body: &mut Vec<Stmt>) {
    copy_temps(body);
    span_copies(context, body);
    uniform_temps(body);
    receiver_temps(body, context.captured);
    remove_dead_simple_temps(body);
    inline_temps(body, context.captured);
    span_concat(context, body);
}

/// ブロック（文の並び）ごとに `f` を当てる（内側から）。
fn for_each_block(body: &mut Vec<Stmt>, f: &mut impl FnMut(&mut Vec<Stmt>)) {
    for stmt in body.iter_mut() {
        stmt.for_each_block_mut(&mut |inner| for_each_block(inner, f));
    }
    f(body);
}

/// 式の中の `Temp(t)` を `replacement` に置き換える。置き換えた数。
fn substitute(expr: &mut Expr, target: &Expr, replacement: &Expr) -> usize {
    if expr == target {
        *expr = replacement.clone();
        return 1;
    }
    let mut count = 0;
    expr.for_each_child_mut(&mut |child| count += substitute(child, target, replacement));
    count
}

fn substitute_in(body: &mut [Stmt], target: &Expr, replacement: &Expr) -> usize {
    let mut count = 0;
    for stmt in body.iter_mut() {
        stmt.for_each_expression_mut(&mut |e| count += substitute(e, target, replacement));
        stmt.for_each_block_mut(&mut |inner| count += substitute_in(inner, target, replacement));
    }
    count
}

/// 式 `target`（ローカル変数か一時変数）が出てくる数（読みと書きの両方）。
fn occurrences(body: &[Stmt], target: &Expr) -> usize {
    let mut count = 0;
    visit(body, &mut |s| {
        // foreach / using / 宣言の変数は、式ではなく文の欄に入っている。
        if let (Expr::Local(local), Some(l)) = (target, declared_local(s)) {
            count += (l == *local) as usize;
        }
        s.for_each_expression(&mut |e| e.walk(&mut |e| count += (e == target) as usize));
    });
    count
}

/// 文の欄にある変数（`foreach (int x …)`、`using (R r = …)`、宣言 `int x = …;`）。
fn declared_local(stmt: &Stmt) -> Option<u16> {
    match &stmt.kind {
        StmtKind::Foreach { local, .. } | StmtKind::Declare { local, .. } | StmtKind::Using { local: Some(local), .. } | StmtKind::Fixed { local, .. } => Some(*local),
        _ => None,
    }
}

/// 文の中に出てくるローカル変数を、出てくるたびに `f` に渡す（`occurrences` を、すべての変数について一度に数える）。
fn for_each_local(body: &[Stmt], f: &mut impl FnMut(u16)) {
    visit(body, &mut |s| {
        if let Some(local) = declared_local(s) {
            f(local);
        }
        s.for_each_expression(&mut |e| {
            e.walk(&mut |e| {
                if let Expr::Local(local) = e {
                    f(*local);
                }
            })
        });
    });
}

/// 本体全体での、ローカル変数ごとの出てくる数（変換を当てる前に一度だけ数える）。`occurrences(本体, Local(l))` と同じ数。
fn local_occurrences(body: &[Stmt]) -> HashMap<u16, usize> {
    let mut counts = HashMap::new();
    for_each_local(body, &mut |local| *counts.entry(local).or_insert(0) += 1);
    counts
}

/// `local_occurrences` に、ラムダの中の出番（数は分からないので 1 つ）を足したもの。
fn occurrences_with_lambdas(context: &Context, body: &[Stmt]) -> HashMap<u16, usize> {
    let mut counts = local_occurrences(body);
    for local in context.captured {
        *counts.entry(*local).or_insert(0) += 1;
    }
    counts
}

/// `local_occurrences` の表で、式 `target` の数。ローカル変数でなければ数えられないので、合わない数（`usize::MAX`）。
fn occurrences_in(counts: &HashMap<u16, usize>, target: &Expr) -> usize {
    match target {
        Expr::Local(local) => counts.get(local).copied().unwrap_or(0),
        _ => usize::MAX,
    }
}

/// ローカル変数ごとの、出てくる数。
fn local_counts(body: &[Stmt], locals: usize) -> Vec<usize> {
    let mut counts = vec![0; locals];
    for_each_local(body, &mut |local| {
        if let Some(count) = counts.get_mut(local as usize) {
            *count += 1;
        }
    });
    counts
}

/// 代入された数（`target = …`）。
fn assignments(body: &[Stmt], target: &Expr) -> usize {
    let mut count = 0;
    visit(body, &mut |s| count += matches!(&s.kind, StmtKind::Assign(t, _) if t == target) as usize);
    count
}

/// goto、ラベル、IL の switch が残っているか。
fn has_gotos(body: &[Stmt]) -> bool {
    any_stmt(body, |s| matches!(s.kind, StmtKind::Goto(_) | StmtKind::Label(_) | StmtKind::Switch { .. }))
}

/// `target = …;` の文を消す（系列点は次の文に移す）。
fn remove_assignment(body: &mut Vec<Stmt>, target: &Expr) -> bool {
    for i in 0..body.len() {
        if matches!(&body[i].kind, StmtKind::Assign(t, _) if t == target) {
            let removed = body.remove(i);
            if let Some(next) = body.get_mut(i) {
                next.absorb(&removed);
            }
            return true;
        }
        for inner in body[i].blocks_mut() {
            if remove_assignment(inner, target) {
                return true;
            }
        }
    }
    false
}

/// `?.` の連鎖（受け手の側をたどると `?.` がある式。`a?.B.C`）か。この式を受け手の位置（`.M` の左）に入れると、`?.` が
/// その先まで伸びて（`(a?.B).M()` が `a?.B.M()` に）、値が変わる。
fn is_null_conditional_chain(expr: &Expr) -> bool {
    match expr {
        Expr::NullConditional(_) => true,
        Expr::Call { target: Some(t), .. } | Expr::Property { target: Some(t), .. } | Expr::Field { target: Some(t), .. } => is_null_conditional_chain(t),
        Expr::AddressOf(t) | Expr::Length(t) | Expr::Element { array: t, .. } => is_null_conditional_chain(t),
        Expr::Convert { value, .. } if matches!(**value, Expr::Length(_)) => is_null_conditional_chain(value),
        _ => false,
    }
}

/// 文の式の中で、`temp` が受け手（メンバーの左、アドレス、配列）の位置にあるか。
fn used_as_receiver(stmt: &Stmt, temp: &Expr) -> bool {
    let mut found = false;
    stmt.for_each_expression(&mut |e| {
        e.walk(&mut |inner| {
            found |= match inner {
                Expr::Call { target: Some(t), .. } | Expr::Property { target: Some(t), .. } | Expr::Field { target: Some(t), .. } => refers_to(t, temp),
                // `temp?.M` に入れるのはよい（`(a?.B)?.M` と `a?.B?.M` は同じ値）。
                Expr::Length(t) | Expr::Element { array: t, .. } => refers_to(t, temp),
                _ => false,
            }
        })
    });
    found
}

/// コンパイラが作った、デリゲートを使い回すためのフィールドか（`<>O` の型のフィールド、`<>9__` で始まる名前）。
pub(super) fn is_cache_field(context: &Context, field: &Expr) -> bool {
    let Expr::Field { target: None, token } = field else { return false };
    let md = context.names.md;
    let row = token & 0x00FF_FFFF;
    // ジェネリックな型の `<>c<T>` のフィールドは、MemberRef で指す。
    if token >> 24 == 0x0A {
        return md.string(md.cell(crate::debugger::metadata::MEMBER_REF, row, 1)).starts_with("<>9__");
    }
    if token >> 24 != 0x04 {
        return false;
    }
    let Some((owner, declared)) = md.field_declaration(row) else { return false };
    declared.name.starts_with("<>9__") || md.string(md.cell(crate::debugger::metadata::TYPE_DEF, owner, 1)) == "<>O"
}

/// 呼び出しのメソッドの名前（と、宣言している型の名前）。
fn call_name(context: &Context, expr: &Expr) -> Option<(String, String)> {
    let method = match expr {
        Expr::Call { method, .. } | Expr::Property { method, .. } => *method,
        _ => return None,
    };
    let m = context.names.method_ref(method, &Default::default())?;
    // 名前が重なるときの修飾（`System.Threading.Monitor`）は外す。
    let declaring = if m.declaring == "System.Threading.Monitor" { "Monitor".to_string() } else { m.declaring };
    Some((m.name, declaring))
}

/// 式が、ローカル変数 `local` そのもの（アドレス、キャスト、箱詰めを通しても）を指すか。
fn refers_to(expr: &Expr, local: &Expr) -> bool {
    match expr {
        Expr::AddressOf(inner) | Expr::Deref(inner) | Expr::Cast { value: inner, .. } | Expr::Box { value: inner, .. } => refers_to(inner, local),
        other => other == local,
    }
}

/// 二度評価しても同じ代入先（変数、静的フィールド、変数のフィールドとプロパティ、配列の要素）。
fn stable_target(expr: &Expr) -> bool {
    match expr {
        Expr::Local(_) | Expr::Arg(_) | Expr::Temp(_) => true,
        Expr::Field { target: None, .. } => true,
        Expr::Field { target: Some(t), .. } => stable_target(t) || matches!(**t, Expr::AddressOf(ref inner) if stable_target(inner)),
        Expr::Property { target, args, .. } => args.is_empty() && target.as_deref().is_none_or(stable_target),
        Expr::Element { array, index } => stable_target(array) && (index.is_simple()),
        // ポインターの指す先（`p->X` の `*p`）。
        Expr::Indirect(pointer) => stable_target(pointer),
        _ => false,
    }
}

/// 同じ代入先か。プロパティは、get と set のアクセサーのトークンが違うので、受け手と名前（`get_` / `set_` を外したもの）で
/// 比べる。
fn same_target(context: &Context, a: &Expr, b: &Expr) -> bool {
    match (a, b) {
        (Expr::Property { target: ta, method: ma, args: aa }, Expr::Property { target: tb, method: mb, args: ab }) => {
            let name = |token: u32| context.names.method_ref(token, &Default::default()).map(|m| m.name.get(4..).unwrap_or_default().to_string());
            ta == tb && aa.is_empty() && ab.is_empty() && name(*ma).is_some() && name(*ma) == name(*mb)
        }
        _ => a == b,
    }
}

#[cfg(test)]
mod tests;
