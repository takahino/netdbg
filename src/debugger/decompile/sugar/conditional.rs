//! 分岐と goto のまま残った式を戻す: `?.`（値、文、return、拡張メソッド）、`??`、`?:`、`&&` / `||`。

use super::*;

/// `t = X; if (t != null) { t.M(…); }` → `X?.M(…);`（t はここでしか使わない）。
pub(super) fn null_conditional(block: &mut Vec<Stmt>) {
    let mut i = 0;
    while i + 1 < block.len() {
        let rewritten = (|| {
            let StmtKind::Assign(temp @ Expr::Temp(_), value) = &block[i].kind else { return None };
            let StmtKind::If { condition, then, otherwise } = &block[i + 1].kind else { return None };
            if not_null(condition) != Some(temp) || !otherwise.is_empty() || then.len() != 1 || occurrences(block, temp) != 3 {
                return None;
            }
            let StmtKind::Expr(Expr::Call { method, target: Some(target), args, virtual_call }) = &then[0].kind else { return None };
            if **target != *temp {
                return None;
            }
            let call = Expr::Call { method: *method, target: Some(Expr::NullConditional(value.clone().boxed()).boxed()), args: args.clone(), virtual_call: *virtual_call };
            let mut stmt = Stmt::new(StmtKind::Expr(call), block[i].il);
            stmt.absorb(&block[i]);
            stmt.absorb(&block[i + 1]);
            stmt.absorb(&then[0]);
            Some(stmt)
        })();
        if let Some(stmt) = rewritten {
            block.splice(i..=i + 1, [stmt]);
        }
        i += 1;
    }
}

/// `t = X; if (X == null) { t = Y; } … t …`（t はここでしか使わない、X は変数か定数）→ `… X ?? Y …`。
pub(super) fn coalesce(block: &mut Vec<Stmt>) {
    let mut i = 0;
    while i + 2 < block.len() {
        let rewritten = (|| {
            let StmtKind::Assign(temp @ Expr::Temp(_), value) = &block[i].kind else { return None };
            let StmtKind::If { condition, then, otherwise } = &block[i + 1].kind else { return None };
            let tested = is_null(condition)?;
            if (tested != value && tested != temp) || !value.is_simple() || !otherwise.is_empty() {
                return None;
            }
            let [Stmt { kind: StmtKind::Assign(again, fallback), .. }] = then.as_slice() else { return None };
            if again != temp || occurrences(block, temp) != 3 || occurrences(&block[i + 2..i + 3], temp) != 1 {
                return None;
            }
            let mut next = block[i + 2].clone();
            for e in next.expressions_mut() {
                substitute(e, temp, &Expr::Coalesce(value.clone().boxed(), fallback.clone().boxed()));
            }
            let mut stmt = Stmt::new(next.kind.clone(), block[i].il);
            stmt.absorb(&block[i]);
            stmt.absorb(&block[i + 1]);
            stmt.absorb(&next);
            Some(stmt)
        })();
        if let Some(stmt) = rewritten {
            block.splice(i..=i + 2, [stmt]);
        }
        i += 1;
    }
}

/// `if (c) { t = A; } else { t = B; } … t …`（t はここでしか使わない）→ `… c ? A : B …`。
pub(super) fn conditional(block: &mut Vec<Stmt>) {
    let mut i = 0;
    while i + 1 < block.len() {
        let rewritten = (|| {
            let StmtKind::If { condition, then, otherwise } = &block[i].kind else { return None };
            let ([Stmt { kind: StmtKind::Assign(t1 @ Expr::Temp(_), a), .. }], [Stmt { kind: StmtKind::Assign(t2, b), .. }]) = (then.as_slice(), otherwise.as_slice()) else { return None };
            if t1 != t2 || occurrences(block, t1) != 3 || occurrences(&block[i + 1..i + 2], t1) != 1 {
                return None;
            }
            let mut next = block[i + 1].clone();
            // 否定の条件（`!c ? a : b`）は、両側を入れ替えて `c ? b : a` にする。
            let ternary = match condition {
                Expr::Not(inner) => Expr::Conditional(inner.clone(), b.clone().boxed(), a.clone().boxed()),
                other => Expr::Conditional(other.clone().boxed(), a.clone().boxed(), b.clone().boxed()),
            };
            for e in next.expressions_mut() {
                substitute(e, t1, &ternary);
            }
            let mut stmt = Stmt::new(next.kind.clone(), block[i].il);
            stmt.absorb(&block[i]);
            stmt.absorb(&next);
            Some(stmt)
        })();
        if let Some(stmt) = rewritten {
            block.splice(i..=i + 1, [stmt]);
        }
        i += 1;
    }
}

/// `t = X; … (t == null ? 既定 : t.M())` → `X?.M()`。既定が null でなければ `X?.M() ?? 既定`
/// （`Value?.GetDeepHashCode() ?? 0`、`_value?.GetType()`）。t はこの代入と、その比較と、受け手だけ。
pub(super) fn null_conditional_values(context: Option<&Context>, block: &mut Vec<Stmt>) {
    let mut i = 0;
    while i + 1 < block.len() {
        let rewritten = (|| {
            let StmtKind::Assign(temp @ Expr::Temp(_), value) = &block[i].kind else { return None };
            if mentions(value, temp) || occurrences(block, temp) != 3 {
                return None;
            }
            let temp = temp.clone();
            let value = value.clone();
            let mut next = block[i + 1].clone();
            if !rewrite_null_conditional(context, &mut next, &temp, &value) {
                return None;
            }
            let mut stmt = Stmt::new(next.kind.clone(), block[i].il);
            stmt.absorb(&block[i]);
            stmt.absorb(&block[i + 1]);
            Some(stmt)
        })();
        if let Some(stmt) = rewritten {
            block.splice(i..=i + 1, [stmt]);
        }
        i += 1;
    }
}

/// 式の中の `temp == null ? fallback : temp.メンバー` を、`value?.メンバー` に置き換える。1 か所でも置き換えたら true。
fn rewrite_null_conditional(context: Option<&Context>, stmt: &mut Stmt, temp: &Expr, value: &Expr) -> bool {
    let mut found = false;
    stmt.for_each_expression_mut(&mut |expr| found |= rewrite_null_conditional_expr(context, expr, temp, value));
    found
}

fn rewrite_null_conditional_expr(context: Option<&Context>, expr: &mut Expr, temp: &Expr, value: &Expr) -> bool {
    if let Some(rewritten) = null_conditional_of(context, expr, temp, value) {
        *expr = rewritten;
        return true;
    }
    let mut found = false;
    expr.for_each_child_mut(&mut |child| found |= rewrite_null_conditional_expr(context, child, temp, value));
    found
}

/// `temp` が null なら fallback、そうでなければ `temp` のメンバー、という式なら、`value` の `?.`。
fn null_conditional_of(context: Option<&Context>, expr: &Expr, temp: &Expr, value: &Expr) -> Option<Expr> {
    let Expr::Conditional(condition, a, b) = expr else { return None };
    let (access, fallback) = match condition.as_ref() {
        Expr::Compare(CmpOp::Eq, left, right) if null_and(left, right, temp) => (b.as_ref(), a.as_ref()),
        Expr::Compare(CmpOp::Ne, left, right) if null_and(left, right, temp) => (a.as_ref(), b.as_ref()),
        _ => return None,
    };
    with_fallback(context, null_conditional_access(access, temp, value)?, access, fallback)
}

/// `x == null ? 既定 : x.M()`（x はローカル変数や引数）を `x?.M()` にする。既定が null でなければ `x?.M() ?? 既定`。
/// 一時変数へ入れた形は `null_conditional_values` が先に、受け手そのものへ戻している。
pub(super) fn lift_simple_null_conditionals(context: Option<&Context>, body: &mut Vec<Stmt>) {
    visit_expressions_mut(body, &mut |expr| {
        if let Some(rewritten) = simple_null_conditional(context, expr) {
            *expr = rewritten;
        }
    });
}

fn simple_null_conditional(context: Option<&Context>, expr: &Expr) -> Option<Expr> {
    let Expr::Conditional(condition, _, _) = expr else { return None };
    let tested = match condition.as_ref() {
        Expr::Compare(CmpOp::Eq | CmpOp::Ne, left, right) if **right == Expr::Null && left.is_simple() => left.as_ref(),
        Expr::Compare(CmpOp::Eq | CmpOp::Ne, left, right) if **left == Expr::Null && right.is_simple() => right.as_ref(),
        _ => return None,
    };
    null_conditional_of(context, expr, tested, tested)
}

fn null_and(left: &Expr, right: &Expr, temp: &Expr) -> bool {
    (left == temp && *right == Expr::Null) || (right == temp && *left == Expr::Null)
}

/// 分岐のまま残った `&&`、`||`、`?:`、`??` を式にする。
/// `if (a) { if (!b) goto F; t = c; goto E; } F: t = false; E:` は `t = a && b && c`。
/// `if (c) { t = a; } else { t = b; }` は `t = c ? a : b`（bool なら `&&` / `||`、null なら `??`）。
pub(super) fn short_circuit(context: Option<&Context>, body: &mut Vec<Stmt>) {
    for_each_block(body, &mut |block| {
        let mut i = 0;
        while i < block.len() {
            if !fold_if_else_assign(None, block, i) && !fold_goto_assign(context, block, i) {
                i += 1;
            }
        }
    });
    visit_expressions_mut(body, &mut |expr| {
        let simplified = simplify_logic(context, expr.clone());
        if simplified != *expr {
            *expr = simplified;
        }
    });
}

/// `if (x == null) return 既定; return x.M();` と、`if (x != null) { t = x.M(); } else { t = 既定; return t; } return t;`
/// を `return x?.M() ?? 既定` にする。
pub(super) fn return_null_conditionals(context: Option<&Context>, body: &mut Vec<Stmt>) {
    for_each_block(body, &mut |block| {
        let mut i = 0;
        while i < block.len() {
            if !fold_return_null(context, block, i) && !fold_assigned_return_null(context, block, i) && !fold_assigned_then_return(context, block, i) && !fold_null_if_else_assign(context, block, i) {
                i += 1;
            }
        }
    });
    fold_null_skips(None, body, &[]);
}

/// `fold_null_skips` を、`new Nullable<T>(x.M)` の値（`x?.M` と同じ値）にも当てる。
pub(super) fn nullable_null_skips(context: &Context, body: &mut Vec<Stmt>) {
    fold_null_skips(Some(context), body, &[]);
}

/// `if (x == null) { t = 既定; goto L; } t = x.M();` で、L が `t = x.M()` の流れ落ちる先なら `t = x?.M() ?? 既定`。
fn fold_null_skips(context: Option<&Context>, block: &mut Vec<Stmt>, following: &[Label]) {
    let mut i = 0;
    while i < block.len() {
        if !fold_null_skip(context, block, i, following) {
            i += 1;
        }
    }
    for index in 0..block.len() {
        let after = labels_after(block, index, following);
        for nested in block[index].blocks_mut() {
            fold_null_skips(context, nested, &after);
        }
    }
}

fn fold_null_skip(context: Option<&Context>, block: &mut Vec<Stmt>, i: usize, following: &[Label]) -> bool {
    if i + 1 >= block.len() {
        return false;
    }
    let StmtKind::If { condition, then, otherwise } = &block[i].kind else { return false };
    if !otherwise.is_empty() || then.len() != 2 {
        return false;
    }
    let Some(tested) = is_null(condition).cloned() else { return false };
    let StmtKind::Assign(temp, fallback) = &then[0].kind else { return false };
    let StmtKind::Goto(label) = &then[1].kind else { return false };
    let StmtKind::Assign(again, access) = &block[i + 1].kind else { return false };
    if again != temp || !labels_after(block, i + 1, following).contains(label) {
        return false;
    }
    let (temp, fallback, access) = (temp.clone(), fallback.clone(), peel_nullable(context, access.clone()));
    let value = match null_conditional_value(context, &tested, &access, &fallback) {
        Some(value) => value,
        // `??` にまとめられない（x.M が null になりうる）ものは、`x != null ? x.M : 既定` にする（goto を残さない）。
        None if matches!(temp, Expr::Temp(_)) && null_conditional_access(&access, &tested, &tested).is_some() => {
            let StmtKind::Assign(_, original) = &block[i + 1].kind else { return false };
            Expr::Conditional(condition.clone().boxed(), fallback.boxed(), original.clone().boxed())
        }
        None => return false,
    };
    let mut stmt = Stmt::new(StmtKind::Assign(temp, value), block[i].il);
    stmt.absorb(&block[i]);
    stmt.absorb(&block[i + 1]);
    block.splice(i..=i + 1, [stmt]);
    true
}

/// `if (x == null) t = 既定; else t = x.M();` を `t = x?.M() ?? 既定` にする。次の文へはしまわない。
fn fold_null_if_else_assign(context: Option<&Context>, block: &mut Vec<Stmt>, i: usize) -> bool {
    let StmtKind::If { condition, then, otherwise } = &block[i].kind else { return false };
    let ([Stmt { kind: StmtKind::Assign(left, when_null_side), .. }], [Stmt { kind: StmtKind::Assign(right, other), .. }]) = (then.as_slice(), otherwise.as_slice()) else { return false };
    if left != right {
        return false;
    }
    let (access, fallback) = if let Some(tested) = is_null(condition) {
        let Some(value) = null_conditional_value(context, tested, other, when_null_side) else { return false };
        (left.clone(), value)
    } else if let Some(tested) = not_null(condition) {
        let Some(value) = null_conditional_value(context, tested, when_null_side, other) else { return false };
        (left.clone(), value)
    } else {
        return false;
    };
    let mut stmt = Stmt::new(StmtKind::Assign(access, fallback), block[i].il);
    stmt.absorb(&block[i]);
    block[i] = stmt;
    true
}

/// `T.M(x)` が拡張メソッドのとき、`x != null ? T.M(x, …) : 既定` を `x?.M(…) ?? 既定` にする。
/// `if (x != null) T.M(x);` も `x?.M();` にする。拡張メソッドでない静的呼び出しはそのまま。
pub(super) fn extension_null_conditionals(context: &Context, body: &mut Vec<Stmt>) {
    for_each_block(body, &mut |block| {
        for stmt in block.iter_mut() {
            let StmtKind::If { condition, then, otherwise } = &stmt.kind else { continue };
            if !otherwise.is_empty() || then.len() != 1 {
                continue;
            }
            let Some(tested) = null_tested(condition) else { continue };
            let StmtKind::Expr(call) = &then[0].kind else { continue };
            let Some(lifted) = extension_call(context, call, &tested) else { continue };
            let inner = then[0].clone();
            let mut rewritten = Stmt::new(StmtKind::Expr(lifted), stmt.il);
            rewritten.absorb(stmt);
            rewritten.absorb(&inner);
            *stmt = rewritten;
        }
    });
    visit_expressions_mut(body, &mut |expr| {
        let Expr::Conditional(condition, when_true, when_false) = &expr.clone() else { return };
        let (tested, call, fallback) = if let Some(tested) = not_null(&condition) {
            (tested.clone(), when_true.clone(), when_false.clone())
        } else if let Some(tested) = is_null(&condition) {
            (tested.clone(), when_false.clone(), when_true.clone())
        } else {
            return;
        };
        let Some(lifted) = extension_chain(context, call.as_ref(), &tested) else { return };
        // `?.` の値は Nullable になるので、ref 構造体（`Span<T>`）を返すものは `?:` のまま。
        let span = |ty: &Ty| matches!(ty.unmodified(), Ty::Generic { token, .. } if context.names.is_system_generic(*token, "Span`1") || context.names.is_system_generic(*token, "ReadOnlySpan`1"));
        if matches!(call.as_ref(), Expr::Call { method, .. } | Expr::Property { method, .. } if context.names.method_sig(*method).is_some_and(|s| span(&s.ret))) {
            return;
        }
        if let Some(value) = with_fallback(Some(context), lifted, call.as_ref(), &fallback) {
            *expr = value;
        }
    });
}

/// 受け手の鎖の根が `tested` の拡張メソッドの呼び出しなら、根を `tested?.` にする（`T.First(x)?.ToUpper()` →
/// `x?.First()?.ToUpper()`。C# の `?.` は鎖の最後までを null にするので、続きもそのまま）。
fn extension_chain(context: &Context, expr: &Expr, tested: &Expr) -> Option<Expr> {
    if let Some(lifted) = extension_call(context, expr, tested) {
        return Some(lifted);
    }
    let free = |args: &[Expr]| !args.iter().any(|arg| mentions(arg, tested));
    match expr {
        // 拡張メソッドの最初の引数が、tested を根にする鎖（`T.ToArray(T.Cast(x))`、`T.AsEnumerable(x.Values)`）。
        Expr::Call { method, target: None, args, virtual_call } if !args.is_empty() && free(&args[1..]) && context.names.is_extension_method(*method) => {
            let receiver = if args[0] == *tested { Expr::NullConditional(tested.clone().boxed()) } else { extension_chain(context, &args[0], tested).or_else(|| receiver_chain(context, &args[0], tested))? };
            Some(Expr::Call { method: *method, target: Some(receiver.boxed()), args: args[1..].to_vec(), virtual_call: *virtual_call })
        }
        Expr::Call { method, target: Some(target), args, virtual_call } if free(args) => Some(Expr::Call { method: *method, target: Some(extension_chain(context, target, tested)?.boxed()), args: args.clone(), virtual_call: *virtual_call }),
        Expr::Property { method, target: Some(target), args } if free(args) => Some(Expr::Property { method: *method, target: Some(extension_chain(context, target, tested)?.boxed()), args: args.clone() }),
        Expr::Field { token, target: Some(target) } => Some(Expr::Field { token: *token, target: Some(extension_chain(context, target, tested)?.boxed()) }),
        Expr::NullConditional(inner) => Some(Expr::NullConditional(extension_chain(context, inner, tested)?.boxed())),
        Expr::AddressOf(inner) if matches!(**inner, Expr::Cast { .. }) => None,
        Expr::AddressOf(inner) => Some(Expr::AddressOf(extension_chain(context, inner, tested)?.boxed())),
        // 受け手にじかに付いたキャスト（参照型。`null_conditional_receiver` と同じ）。
        Expr::Cast { ty, value } => Some(Expr::Cast { ty: *ty, value: extension_chain(context, value, tested)?.boxed() }),
        Expr::Length(inner) => Some(Expr::Length(extension_chain(context, inner, tested)?.boxed())),
        _ => None,
    }
}

/// tested を根にするメンバーの鎖（`x.Values`）の根を `x?.` にする（拡張メソッドの最初の引数の中だけで使う）。
fn receiver_chain(context: &Context, expr: &Expr, tested: &Expr) -> Option<Expr> {
    let _ = context;
    null_conditional_access(expr, tested, tested)
}

/// 最初の引数が `tested` である拡張メソッドの静的呼び出しを、`tested?.` の呼び出しにする。
fn extension_call(context: &Context, call: &Expr, tested: &Expr) -> Option<Expr> {
    let Expr::Call { method, target: None, args, virtual_call } = call else { return None };
    if args.first() != Some(tested) || args.iter().skip(1).any(|arg| mentions(arg, tested)) || !context.names.is_extension_method(*method) {
        return None;
    }
    Some(Expr::Call { method: *method, target: Some(Expr::NullConditional(tested.clone().boxed()).boxed()), args: args[1..].to_vec(), virtual_call: *virtual_call })
}

/// `if (x != null) x.M(…);` を `x?.M(…);` にする。本体がその呼び出しだけのとき。
pub(super) fn statement_null_conditional(block: &mut [Stmt]) {
    for stmt in block.iter_mut() {
        let StmtKind::If { condition, then, otherwise } = &stmt.kind else { continue };
        if !otherwise.is_empty() || then.len() != 1 {
            continue;
        }
        let Some(tested) = null_tested(condition) else { continue };
        let StmtKind::Expr(access) = &then[0].kind else { continue };
        let Some(lifted) = null_conditional_access(access, &tested, &tested) else { continue };
        let inner = then[0].clone();
        let mut rewritten = Stmt::new(StmtKind::Expr(lifted), stmt.il);
        rewritten.absorb(stmt);
        rewritten.absorb(&inner);
        *stmt = rewritten;
    }
}

/// `x != null` か `!(x == null)` の x。
fn null_tested(condition: &Expr) -> Option<Expr> {
    if let Expr::Not(inner) = condition {
        return is_null(inner).cloned();
    }
    not_null(condition).cloned()
}

fn fold_if_else_assign(context: Option<&Context>, block: &mut Vec<Stmt>, i: usize) -> bool {
    let (condition, left, a, right, b, slot) = {
        let StmtKind::If { condition, then, otherwise } = &block[i].kind else { return false };
        let Some((left, a)) = branch_value(context, then) else { return false };
        let Some((right, b)) = branch_value(context, otherwise) else { return false };
        let slot = materialized_slot(then).or_else(|| materialized_slot(otherwise));
        (condition.clone(), left, a, right, b, slot)
    };
    if left != right || slot.as_ref().is_some_and(|slot| local_reads(block, slot) != 1) {
        return false;
    }
    let (target, value) = (left, logic_value(context, condition, peel_nullable(context, a), peel_nullable(context, b)));
    let mut stmt = Stmt::new(StmtKind::Assign(target, value), block[i].il);
    stmt.absorb(&block[i]);
    block[i] = stmt;
    true
}

/// `new Nullable<T>(x.member)` は、null 側が null のときに `x?.member` と同じ値。
fn peel_nullable(context: Option<&Context>, expr: Expr) -> Expr {
    let Some(context) = context else { return expr };
    let Expr::New { method, args } = &expr else { return expr };
    if args.len() == 1 && context.names.method_owner(*method).is_some_and(|owner| context.names.is_nullable_type(owner)) {
        return args[0].clone();
    }
    expr
}

/// 一時変数をしまったあとの `if (x == null) { t = default; dest = t; } else { dest = x.member; }` を `dest = x?.member` にする。
pub(super) fn fold_member_assigns(context: &Context, body: &mut Vec<Stmt>) {
    for_each_block(body, &mut |block| {
        let mut i = 0;
        while i < block.len() {
            if !fold_if_else_assign(Some(context), block, i) {
                i += 1;
            }
        }
    });
    visit_expressions_mut(body, &mut |expr| {
        if let Some(value) = nullable_conditional(context, expr) {
            *expr = value;
        }
    });
}

/// `x == null ? null : new Nullable<T>(x.member)` を `x?.member` にする。
fn nullable_conditional(context: &Context, expr: &Expr) -> Option<Expr> {
    let Expr::Conditional(condition, when_true, when_false) = expr else { return None };
    let (tested, access, fallback) = if let Some(tested) = not_null(condition) {
        (tested, when_true.as_ref(), when_false.as_ref())
    } else {
        let tested = is_null(condition)?;
        (tested, when_false.as_ref(), when_true.as_ref())
    };
    let peeled = peel_nullable(Some(context), access.clone());
    if peeled == *access {
        return None;
    }
    null_conditional_value(Some(context), tested, &peeled, fallback)
}

/// `if (c) { [if (skip) goto F;]… t = a; goto E; } [F:] t = b; E:`。
fn fold_goto_assign(context: Option<&Context>, block: &mut Vec<Stmt>, i: usize) -> bool {
    let StmtKind::If { condition, then, otherwise } = &block[i].kind else { return false };
    if !otherwise.is_empty() {
        return false;
    }
    let Some((guards, target, when_true, end)) = split_guarded_assign(then) else { return false };
    let false_label = guards.first().map(|(_, label)| *label);
    if guards.iter().any(|(_, label)| Some(*label) != false_label) {
        return false;
    }
    let Some(end_at) = (i + 1..block.len()).find(|&k| matches!(block[k].kind, StmtKind::Label(label) if label == end)) else { return false };
    let mut region = &block[i + 1..end_at];
    if let Some(label) = false_label {
        let Some(Stmt { kind: StmtKind::Label(found), .. }) = region.first() else { return false };
        if *found != label || goto_count(block, label) != guards.len() {
            return false;
        }
        region = &region[1..];
    }
    let [Stmt { kind: StmtKind::Assign(assigned, when_false), .. }] = region else { return false };
    if assigned != &target {
        return false;
    }
    let mut condition = condition.clone();
    for (guard, _) in &guards {
        condition = Expr::AndAlso(condition.boxed(), Expr::Not(guard.clone().boxed()).boxed());
    }
    let value = logic_value(context, condition, when_true, when_false.clone());
    let mut stmt = Stmt::new(StmtKind::Assign(target, value), block[i].il);
    stmt.absorb(&block[i]);
    for absorbed in &block[i + 1..end_at] {
        stmt.absorb(absorbed);
    }
    block.splice(i..end_at, [stmt]);
    true
}

/// then は `if (guard) goto F` の並び、`t = 値`、`goto E`。
fn split_guarded_assign(then: &[Stmt]) -> Option<(Vec<(Expr, Label)>, Expr, Expr, Label)> {
    let mut guards = Vec::new();
    let mut rest = then;
    while let [Stmt { kind: StmtKind::If { condition, then, otherwise }, .. }, tail @ ..] = rest {
        let [Stmt { kind: StmtKind::Goto(label), .. }] = then.as_slice() else { break };
        if !otherwise.is_empty() {
            break;
        }
        guards.push((condition.clone(), *label));
        rest = tail;
    }
    let [Stmt { kind: StmtKind::Assign(target, value), .. }, Stmt { kind: StmtKind::Goto(end), .. }] = rest else { return None };
    Some((guards, target.clone(), value.clone(), *end))
}

/// `if (x == null) return 既定; return x.M();`
fn fold_return_null(context: Option<&Context>, block: &mut Vec<Stmt>, i: usize) -> bool {
    if i + 1 >= block.len() {
        return false;
    }
    let StmtKind::If { condition, then, otherwise } = &block[i].kind else { return false };
    if !otherwise.is_empty() {
        return false;
    }
    let [Stmt { kind: StmtKind::Return(Some(first)), .. }] = then.as_slice() else { return false };
    let StmtKind::Return(Some(second)) = &block[i + 1].kind else { return false };
    let (tested, access, fallback) = if let Some(tested) = is_null(condition) {
        (tested.clone(), second.clone(), first.clone())
    } else if let Some(tested) = null_tested(condition) {
        (tested, first.clone(), second.clone())
    } else {
        return false;
    };
    let Some(value) = null_conditional_value(context, &tested, &access, &fallback) else { return false };
    let mut stmt = Stmt::new(StmtKind::Return(Some(value)), block[i].il);
    stmt.absorb(&block[i]);
    stmt.absorb(&block[i + 1]);
    block.splice(i..=i + 1, [stmt]);
    true
}

/// `if (x != null) { t = x.M(); return t; } t = 既定; return t;`
fn fold_assigned_then_return(context: Option<&Context>, block: &mut Vec<Stmt>, i: usize) -> bool {
    if i + 2 >= block.len() {
        return false;
    }
    let StmtKind::If { condition, then, otherwise } = &block[i].kind else { return false };
    if !otherwise.is_empty() || then.len() != 2 {
        return false;
    }
    let StmtKind::Assign(temp, access) = &then[0].kind else { return false };
    let StmtKind::Return(Some(returned_then)) = &then[1].kind else { return false };
    if returned_then != temp {
        return false;
    }
    let StmtKind::Assign(after, fallback) = &block[i + 1].kind else { return false };
    let StmtKind::Return(Some(returned)) = &block[i + 2].kind else { return false };
    if after != temp || returned != temp {
        return false;
    }
    let Some(tested) = null_tested(condition) else { return false };
    let (access, fallback) = (access.clone(), fallback.clone());
    let Some(value) = null_conditional_value(context, &tested, &access, &fallback) else { return false };
    let mut stmt = Stmt::new(StmtKind::Return(Some(value)), block[i].il);
    stmt.absorb(&block[i]);
    stmt.absorb(&block[i + 1]);
    stmt.absorb(&block[i + 2]);
    block.splice(i..=i + 2, [stmt]);
    true
}

/// `if (x != null) { t = x.M(); } else { t = 既定; return t; } return t;`
fn fold_assigned_return_null(context: Option<&Context>, block: &mut Vec<Stmt>, i: usize) -> bool {
    if i + 1 >= block.len() {
        return false;
    }
    let StmtKind::If { condition, then, otherwise } = &block[i].kind else { return false };
    let Some(tested) = null_tested(condition) else { return false };
    let [Stmt { kind: StmtKind::Assign(when_true, access), .. }] = then.as_slice() else { return false };
    let [Stmt { kind: StmtKind::Assign(when_false, fallback), .. }, Stmt { kind: StmtKind::Return(Some(returned_else)), .. }] = otherwise.as_slice() else { return false };
    let StmtKind::Return(Some(returned)) = &block[i + 1].kind else { return false };
    if when_true != when_false || returned_else != when_true || returned != when_true {
        return false;
    }
    let Some(value) = null_conditional_value(context, &tested, access, fallback) else {
        // `??` にまとめられないものは、`if (x != null) { return x.M(); } return 既定;`。
        if null_conditional_access(access, &tested, &tested).is_none() {
            return false;
        }
        let (access, fallback) = (access.clone(), fallback.clone());
        let mut last = Stmt::new(StmtKind::Return(Some(fallback)), None);
        otherwise.iter().for_each(|s| last.absorb(s));
        last.absorb(&block[i + 1]);
        let mut first = Stmt::new(StmtKind::Return(Some(access)), None);
        then.iter().for_each(|s| first.absorb(s));
        block[i].kind = StmtKind::If { condition: condition.clone(), then: vec![first], otherwise: Vec::new() };
        block[i + 1] = last;
        return true;
    };
    let mut stmt = Stmt::new(StmtKind::Return(Some(value)), block[i].il);
    stmt.absorb(&block[i]);
    stmt.absorb(&block[i + 1]);
    block.splice(i..=i + 1, [stmt]);
    true
}

fn null_conditional_value(context: Option<&Context>, tested: &Expr, access: &Expr, fallback: &Expr) -> Option<Expr> {
    if access == tested && *fallback != Expr::Null {
        return Some(Expr::Coalesce(tested.clone().boxed(), fallback.clone().boxed()));
    }
    let lifted = null_conditional_access(access, tested, tested)?;
    with_fallback(context, lifted, access, fallback)
}

/// `x == null ? 既定 : x.M` の値。既定が null なら `x?.M`、M が Nullable でない値型なら `x?.M ?? 既定`。M が null になりうると、
/// `??` は M が null のときにも既定になって意味が変わるので、まとめない（csc も、`x?.M ?? 既定` を `x == null` の分岐 1 つに
/// 畳むのは、M が Nullable でない値型のときだけ）。
pub(super) fn with_fallback(context: Option<&Context>, lifted: Expr, access: &Expr, fallback: &Expr) -> Option<Expr> {
    // `default(T?)` は、Nullable の M の null 側（`x?.Limit`）。
    if *fallback == Expr::Null || matches!((context, fallback), (Some(context), Expr::Default(ty)) if is_nullable_ty(context, ty)) {
        return Some(lifted);
    }
    never_null(context, access, fallback).then(|| Expr::Coalesce(lifted.boxed(), fallback.clone().boxed()))
}

/// 値が Nullable でない値型か。型の分からない式（配列の要素など）は、`?:` のもう一方の値で見る（スタックの上の型が同じなので、
/// 数値や真偽値の定数と合流する値は、同じ組み込みの値型）。どちらからも分からなければ false。
fn never_null(context: Option<&Context>, access: &Expr, fallback: &Expr) -> bool {
    let plain = |e: &Expr| {
        matches!(
            e,
            Expr::Bool(_)
                | Expr::Char(_)
                | Expr::Float(_)
                | Expr::Double(_)
                | Expr::Int(_)
                | Expr::Long(_)
                | Expr::Length(_)
                | Expr::Compare(..)
                | Expr::Not(_)
                | Expr::AndAlso(..)
                | Expr::OrElse(..)
                | Expr::Binary(..)
                | Expr::Neg(_)
                | Expr::BitNot(_)
        ) || matches!(e, Expr::Convert { to, .. } if is_plain_value(context, to))
    };
    if plain(access) || plain(fallback) {
        return true;
    }
    let Some(context) = context else { return false };
    match value_type_of(context, access) {
        Some(ty) => is_plain_value(Some(context), &ty),
        None => matches!(fallback, Expr::Default(ty) if is_plain_value(Some(context), ty)) || value_type_of(context, fallback).is_some_and(|ty| is_plain_value(Some(context), &ty)),
    }
}

/// メンバーの値の型（呼び出す側の型。分からなければ `None`）。
fn value_type_of(context: &Context, expr: &Expr) -> Option<Ty> {
    let names = context.names;
    match expr {
        Expr::Call { method, .. } | Expr::Property { method, .. } => caller_type(names, *method, names.method_sig(*method)?.ret),
        Expr::Field { token, .. } => caller_type(names, *token, field_type(names, *token)?),
        Expr::Element { array, .. } => match value_type_of(context, array)?.unmodified() {
            Ty::SzArray(element) | Ty::Array { element, .. } => Some((**element).clone()),
            _ => None,
        },
        Expr::Local(local) => context.local_types.get(*local as usize).cloned(),
        _ => None,
    }
}

fn is_plain_value(context: Option<&Context>, ty: &Ty) -> bool {
    match ty.unmodified() {
        Ty::Named { value_type, .. } => *value_type,
        Ty::Generic { value_type, token, .. } => *value_type && context.is_some_and(|c| !c.names.is_nullable_type(*token)),
        Ty::Bool | Ty::Char | Ty::I1 | Ty::U1 | Ty::I2 | Ty::U2 | Ty::I4 | Ty::U4 | Ty::I8 | Ty::U8 | Ty::R4 | Ty::R8 | Ty::IntPtr | Ty::UIntPtr => true,
        _ => false,
    }
}

/// 両側が同じ変数への代入なら、その値。null 側が `T? t = default; 変数 = t` でも、値は null。
fn branch_value(context: Option<&Context>, stmts: &[Stmt]) -> Option<(Expr, Expr)> {
    match stmts {
        [Stmt { kind: StmtKind::Assign(target, value), .. }] => Some((target.clone(), value.clone())),
        [Stmt { kind: StmtKind::Declare { local, value }, .. }, Stmt { kind: StmtKind::Assign(target, Expr::Local(assigned)), .. }] if *local == *assigned && is_nullish(value) => Some((target.clone(), nullish_value(context, value))),
        [Stmt { kind: StmtKind::Assign(Expr::Local(slot), value), .. }, Stmt { kind: StmtKind::Assign(target, Expr::Local(assigned)), .. }] if slot == assigned && is_nullish(value) => Some((target.clone(), nullish_value(context, value))),
        _ => None,
    }
}

/// null 側の値。値型（Nullable でないもの）と型引数の `default` は null と書けない（CS0403、CS1503）ので、そのまま。
fn nullish_value(context: Option<&Context>, value: &Expr) -> Expr {
    match value {
        Expr::Default(ty) if matches!(ty.unmodified(), Ty::Var(_) | Ty::MVar(_)) => value.clone(),
        Expr::Default(ty) if matches!(ty.unmodified(), Ty::Named { value_type: true, .. }) || matches!(ty.unmodified(), Ty::Generic { token, value_type: true, .. } if context.is_some_and(|c| !c.names.is_nullable_type(*token))) => value.clone(),
        _ => Expr::Null,
    }
}

fn is_nullish(expr: &Expr) -> bool {
    matches!(expr, Expr::Default(_) | Expr::Null)
}

/// `t` を読む回数。代入先（`t = …`）は読みではない。
fn local_reads(body: &[Stmt], target: &Expr) -> usize {
    let mut count = 0;
    visit(body, &mut |stmt| {
        let StmtKind::Assign(dest, value) = &stmt.kind else {
            stmt.for_each_expression(&mut |expr| expr.walk(&mut |expr| count += (expr == target) as usize));
            return;
        };
        if dest != target {
            dest.walk(&mut |expr| count += (expr == target) as usize);
        }
        value.walk(&mut |expr| count += (expr == target) as usize);
    });
    count
}

/// `t = default; dest = t` の t。宣言の形は外から使えないので、調べない。
fn materialized_slot(stmts: &[Stmt]) -> Option<Expr> {
    match stmts {
        [Stmt { kind: StmtKind::Assign(slot @ Expr::Local(_), value), .. }, Stmt { kind: StmtKind::Assign(_, Expr::Local(assigned)), .. }] if matches!(slot, Expr::Local(local) if local == assigned) && is_nullish(value) => Some(slot.clone()),
        _ => None,
    }
}

fn logic_value(context: Option<&Context>, condition: Expr, when_true: Expr, when_false: Expr) -> Expr {
    if let Some(tested) = not_null(&condition).cloned() {
        if let Some(value) = null_conditional_value(context, &tested, &when_true, &when_false) {
            return value;
        }
    }
    if let Some(tested) = is_null(&condition).cloned() {
        if let Some(value) = null_conditional_value(context, &tested, &when_false, &when_true) {
            return value;
        }
    }
    simplify_logic(context, Expr::Conditional(condition.boxed(), when_true.boxed(), when_false.boxed()))
}

fn simplify_logic(context: Option<&Context>, expr: Expr) -> Expr {
    let expr = match expr {
        Expr::Conditional(c, a, b) => Expr::Conditional(simplify_logic(context, *c).boxed(), simplify_logic(context, *a).boxed(), simplify_logic(context, *b).boxed()),
        Expr::Not(inner) => Expr::Not(simplify_logic(context, *inner).boxed()),
        Expr::AndAlso(a, b) => Expr::AndAlso(simplify_logic(context, *a).boxed(), simplify_logic(context, *b).boxed()),
        Expr::OrElse(a, b) => Expr::OrElse(simplify_logic(context, *a).boxed(), simplify_logic(context, *b).boxed()),
        Expr::Coalesce(a, b) => Expr::Coalesce(simplify_logic(context, *a).boxed(), simplify_logic(context, *b).boxed()),
        other => other,
    };
    match expr {
        Expr::Not(inner) => match *inner {
            Expr::Not(value) => simplify_logic(context, *value),
            Expr::Bool(value) => Expr::Bool(!value),
            Expr::Compare(op @ (CmpOp::Eq | CmpOp::Ne), a, b) => Expr::Compare(op.negate(), a, b),
            Expr::AndAlso(a, b) => simplify_logic(context, Expr::OrElse(Expr::Not(a).boxed(), Expr::Not(b).boxed())),
            Expr::OrElse(a, b) => simplify_logic(context, Expr::AndAlso(Expr::Not(a).boxed(), Expr::Not(b).boxed())),
            other => Expr::Not(other.boxed()),
        },
        Expr::Conditional(c, a, b) => {
            if let Some(tested) = tested_of(&c) {
                if tested.is_simple() {
                    if let Some(value) = null_conditional_of(context, &Expr::Conditional(c.clone(), a.clone(), b.clone()), &tested, &tested) {
                        return simplify_logic(context, value);
                    }
                }
            }
            match (c, a, b) {
                (c, a, b) if *a == Expr::Bool(true) && *b == Expr::Bool(false) => simplify_logic(context, *c),
                (c, a, b) if *a == Expr::Bool(false) && *b == Expr::Bool(true) => simplify_logic(context, Expr::Not(c)),
                (c, a, b) if not_null(&c).is_some_and(|tested| *a == *tested) => Expr::Coalesce(a, b),
                (c, a, b) if is_null(&c).is_some_and(|tested| *b == *tested) => Expr::Coalesce(b, a),
                (c, a, b) if *b == Expr::Bool(false) && is_bool(&a) => simplify_logic(context, Expr::AndAlso(c, a)),
                (c, a, b) if *a == Expr::Bool(true) && is_bool(&b) => simplify_logic(context, Expr::OrElse(c, b)),
                (c, a, b) if *a == Expr::Bool(false) && is_bool(&b) => simplify_logic(context, Expr::AndAlso(Expr::Not(c).boxed(), b)),
                (c, a, b) if *b == Expr::Bool(true) && is_bool(&a) => simplify_logic(context, Expr::OrElse(Expr::Not(c).boxed(), a)),
                (c, a, b) => Expr::Conditional(c, a, b),
            }
        }
        other => other,
    }
}

fn tested_of(condition: &Expr) -> Option<Expr> {
    not_null(condition).or_else(|| is_null(condition)).cloned()
}

fn is_bool(expr: &Expr) -> bool {
    match expr {
        Expr::Bool(_) | Expr::Compare(..) | Expr::Not(_) | Expr::AndAlso(..) | Expr::OrElse(..) | Expr::Local(_) | Expr::Arg(_) | Expr::Temp(_) | Expr::Field { .. } | Expr::Property { .. } => true,
        Expr::Conditional(_, a, b) => is_bool(a) && is_bool(b),
        _ => false,
    }
}

/// 受け手が `temp` だけのメンバーアクセスを、`value?.` にする。
fn null_conditional_access(access: &Expr, temp: &Expr, value: &Expr) -> Option<Expr> {
    let receiver = Expr::NullConditional(Box::new(value.clone()));
    match access {
        Expr::Call { method, target: Some(target), args, virtual_call } if args.iter().all(|arg| !mentions(arg, temp)) => {
            let target = null_conditional_receiver(target, temp, value)?;
            Some(Expr::Call { method: *method, target: Some(Box::new(target)), args: args.clone(), virtual_call: *virtual_call })
        }
        Expr::Property { method, target: Some(target), args } if args.iter().all(|arg| !mentions(arg, temp)) => {
            let target = null_conditional_receiver(target, temp, value)?;
            Some(Expr::Property { method: *method, target: Some(Box::new(target)), args: args.clone() })
        }
        Expr::Field { token, target: Some(target) } => {
            let target = null_conditional_receiver(target, temp, value)?;
            Some(Expr::Field { token: *token, target: Some(Box::new(target)) })
        }
        // `ldlen; conv.i4` は C# の `a.Length`（int）。`(int)a?.Length` と書くと、null のときに例外になる。
        Expr::Convert { to: Ty::I4, value: inner, .. } if matches!(**inner, Expr::Length(_)) => null_conditional_access(inner, temp, value),
        Expr::Length(target) if target.as_ref() == temp => Some(Expr::Length(Box::new(receiver))),
        Expr::Length(target) => Some(Expr::Length(Box::new(null_conditional_receiver(target, temp, value)?))),
        Expr::Element { array, index } if !mentions(index, temp) => {
            let array = if array.as_ref() == temp { receiver } else { null_conditional_receiver(array, temp, value)? };
            Some(Expr::Element { array: Box::new(array), index: index.clone() })
        }
        _ => None,
    }
}

/// 受け手が `temp` なら `value?.`。受け手が既に `temp` のメンバーの `?.` なら、その連鎖を `value?.` に伸ばす。受け手が
/// `temp` を根にするメンバーの連鎖（`temp.Offset.X` の `temp.Offset`）なら、根だけを `value?.` にする（C# の `?.` は、
/// 連鎖の最後までを null にする: `value?.Offset.X`）。
fn null_conditional_receiver(target: &Expr, temp: &Expr, value: &Expr) -> Option<Expr> {
    if target == temp {
        return Some(Expr::NullConditional(Box::new(value.clone())));
    }
    match target {
        Expr::NullConditional(inner) => Some(Expr::NullConditional(Box::new(null_conditional_access(inner, temp, value)?))),
        // 値型のフィールドを通る受け手（`ldflda Offset; ldfld X`）。箱の中の値（`unbox`。`&(T)o`）は、値型なので `?.` にできない。
        Expr::AddressOf(inner) if matches!(**inner, Expr::Cast { .. }) => None,
        Expr::AddressOf(inner) => Some(Expr::AddressOf(Box::new(null_conditional_receiver(inner, temp, value)?))),
        // 呼び出しの受け手にじかに付いたキャスト（`castclass` と、明示的に実装したインターフェイスへのキャスト）は参照型なので、
        // null のまま通る（`((IXLRangeBase)t)?.FirstCell()`）。
        Expr::Cast { ty, value: inner } if inner.as_ref() == temp => Some(Expr::NullConditional(Box::new(Expr::Cast { ty: *ty, value: Box::new(value.clone()) }))),
        _ => null_conditional_access(target, temp, value),
    }
}
