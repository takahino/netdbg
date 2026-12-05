//! 比較の木が、値ごとにどこへ行くかを確かめて switch にする形（Release の、範囲と等しいかが混ざった比較）。

use super::*;

/// 同じ整数を比べて、どの道も return か throw で終わる if を switch にする。
/// `v == 2` と `3 <= v && v <= 10` のように範囲で書かれたものも、幅が狭いときは case を並べる。
pub(super) fn decision_switch_at(block: &[Stmt], i: usize, method: &Labels) -> Option<(Stmt, usize)> {
    let value = decision_value(&block[i])?;
    let mut end = i;
    while end < block.len() && is_decision_prefix(&block[end], &value) {
        end += 1;
    }
    // 範囲に入ったときの return が、if の直後のラベルに書いてある形。そのラベルへはこの if からしか飛ばない。
    while end + 1 < block.len() {
        let StmtKind::Label(label) = block[end].kind else { break };
        if !matches!(block[end + 1].kind, StmtKind::Return(_) | StmtKind::Throw(_)) || !label_owned_by(&block[i..end], method, label) {
            break;
        }
        end += 2;
    }
    if end == i {
        return None;
    }
    let region = &block[i..end];
    let constants = decision_constants(region);
    let (min, max) = (constants.iter().copied().min()?, constants.iter().copied().max()?);
    if min == i64::MIN || max == i64::MAX || max - min > 48 {
        return None;
    }
    let low = decide(region, method, &value, min - 1)?;
    let high = decide(region, method, &value, max + 1)?;
    if low.kind != high.kind {
        return None;
    }
    let mut arms = Vec::new();
    for n in min..=max {
        let outcome = decide(region, method, &value, n)?;
        if outcome.kind != low.kind {
            arms.push((n, outcome));
        }
    }
    if arms.len() < 2 {
        return None;
    }
    let mut sections = Vec::new();
    let mut taken = vec![false; arms.len()];
    for index in 0..arms.len() {
        if taken[index] {
            continue;
        }
        let mut cases = Vec::new();
        for other in index..arms.len() {
            if !taken[other] && arms[other].1.kind == arms[index].1.kind {
                taken[other] = true;
                cases.push(Case::Int(arms[other].0));
            }
        }
        sections.push(Section { cases, default: false, body: vec![arms[index].1.clone()] });
    }
    sections.push(Section { cases: Vec::new(), default: true, body: vec![low] });
    let mut stmt = Stmt::new(StmtKind::SwitchBlock { value, sections, ty: decision_type(region) }, block[i].il);
    for absorbed in region {
        stmt.absorb(absorbed);
    }
    Some((stmt, end))
}

pub(super) fn decision_value(stmt: &Stmt) -> Option<Expr> {
    let StmtKind::If { condition, .. } = &stmt.kind else { return None };
    integer_subject(condition).cloned()
}

/// 比較の左辺。`v == n` も、`(uint)(v - low) <= span` も、その否定も、同じ `v`。
pub(super) fn integer_subject(condition: &Expr) -> Option<&Expr> {
    match condition {
        Expr::Not(inner) => integer_subject(inner),
        Expr::Compare(_, _, _) => unsigned_range(condition).map(|(_, _, base)| base).or_else(|| compared_integer(condition).map(|(value, _)| value)),
        _ => None,
    }
}

pub(super) fn is_decision_prefix(stmt: &Stmt, value: &Expr) -> bool {
    match &stmt.kind {
        StmtKind::Return(_) | StmtKind::Throw(_) => true,
        StmtKind::If { condition, then, otherwise } => condition_is_integer(condition, value) && then.iter().chain(otherwise.iter()).all(|inner| is_decision_nested(inner, value)),
        _ => false,
    }
}

pub(super) fn is_decision_nested(stmt: &Stmt, value: &Expr) -> bool {
    match &stmt.kind {
        StmtKind::Return(_) | StmtKind::Throw(_) | StmtKind::Goto(_) | StmtKind::Label(_) => true,
        StmtKind::If { condition, then, otherwise } => condition_is_integer(condition, value) && then.iter().chain(otherwise.iter()).all(|inner| is_decision_nested(inner, value)),
        _ => false,
    }
}

pub(super) fn condition_is_integer(condition: &Expr, value: &Expr) -> bool {
    match condition {
        Expr::Not(inner) => condition_is_integer(inner, value),
        Expr::Compare(_, _, _) => compared_integer(condition).is_some_and(|(compared, _)| compared == value) || unsigned_span(condition, value).is_some(),
        _ => false,
    }
}

pub(super) fn compared_integer(condition: &Expr) -> Option<(&Expr, i64)> {
    let Expr::Compare(_, left, right) = condition else { return None };
    if let Some(case) = integer_literal(right) {
        return Some((left, case));
    }
    integer_literal(left).map(|case| (right.as_ref(), case))
}

pub(super) fn decision_constants(stmts: &[Stmt]) -> Vec<i64> {
    let mut constants = Vec::new();
    for stmt in stmts {
        if let StmtKind::If { condition, then, otherwise } = &stmt.kind {
            collect_constants(condition, &mut constants);
            constants.extend(decision_constants(then));
            constants.extend(decision_constants(otherwise));
        }
    }
    constants
}

pub(super) fn collect_constants(condition: &Expr, constants: &mut Vec<i64>) {
    match condition {
        Expr::Not(inner) => collect_constants(inner, constants),
        Expr::Compare(_, _, _) => {
            if let Some((_, case)) = compared_integer(condition) {
                constants.push(case);
            }
            if let Some((low, high)) = unsigned_span_any(condition) {
                constants.push(low);
                constants.push(high);
            }
        }
        _ => {}
    }
}

pub(super) fn decision_type(stmts: &[Stmt]) -> Option<Ty> {
    for stmt in stmts {
        if let StmtKind::If { condition, then, otherwise } = &stmt.kind {
            if let Some(ty) = convert_type(condition).or_else(|| decision_type(then)).or_else(|| decision_type(otherwise)) {
                return Some(ty);
            }
        }
    }
    None
}

pub(super) fn convert_type(condition: &Expr) -> Option<Ty> {
    let Expr::Compare(_, left, right) = condition else { return None };
    match (left.as_ref(), right.as_ref()) {
        (_, Expr::Convert { to, value, .. }) | (Expr::Convert { to, value, .. }, _) if matches!(value.as_ref(), Expr::Int(_)) => Some(to.clone()),
        _ => None,
    }
}

pub(super) enum Step {
    Done(Stmt),
    Fall,
    Fail,
}

pub(super) fn decide(region: &[Stmt], method: &Labels, value: &Expr, n: i64) -> Option<Stmt> {
    match decide_list(region, method, value, n) {
        Step::Done(stmt) => Some(stmt),
        Step::Fall | Step::Fail => None,
    }
}

pub(super) fn decide_list(stmts: &[Stmt], method: &Labels, value: &Expr, n: i64) -> Step {
    for stmt in stmts {
        match decide_one(stmt, method, value, n) {
            Step::Done(done) => return Step::Done(done),
            Step::Fall => {}
            Step::Fail => return Step::Fail,
        }
    }
    Step::Fall
}

pub(super) fn decide_one(stmt: &Stmt, method: &Labels, value: &Expr, n: i64) -> Step {
    match &stmt.kind {
        StmtKind::Return(_) | StmtKind::Throw(_) => Step::Done(stmt.clone()),
        StmtKind::Label(_) => Step::Fall,
        StmtKind::Goto(label) => labeled_exit(method, *label).map(Step::Done).unwrap_or(Step::Fail),
        StmtKind::If { condition, then, otherwise } => {
            let Some(taken_true) = eval_condition(condition, value, n) else { return Step::Fail };
            let taken = if taken_true { then } else { otherwise };
            match decide_list(taken, method, value, n) {
                Step::Fall => Step::Fall,
                other => other,
            }
        }
        _ => Step::Fail,
    }
}

pub(super) fn labeled_exit(method: &Labels, label: Label) -> Option<Stmt> {
    method.exits.get(&label).cloned().flatten()
}

pub(super) fn eval_condition(condition: &Expr, value: &Expr, n: i64) -> Option<bool> {
    match condition {
        Expr::Not(inner) => Some(!eval_condition(inner, value, n)?),
        Expr::Compare(op, left, right) => {
            if let Some((low, high)) = unsigned_span(condition, value) {
                let inside = n >= low && n <= high;
                return Some(match op {
                    CmpOp::Le => inside,
                    CmpOp::Gt => !inside,
                    _ => return None,
                });
            }
            let value_on_left = left.as_ref() == value;
            let literal = if value_on_left {
                right
            } else if right.as_ref() == value {
                left
            } else {
                return None;
            };
            let case = integer_literal(literal)?;
            Some(cmp_int(*op, n, case, value_on_left))
        }
        _ => None,
    }
}
