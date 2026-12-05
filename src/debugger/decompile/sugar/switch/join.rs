//! 節の終わりが一つのラベルに合流する比較の並び。

use super::*;

/// `if (v == a) { … } else { if (v == b) { …; goto L; } … throw; }` のあとが `L:`。
/// 各節は L の手前で終わり、届かない節は default。
pub(super) fn join_switch_at(block: &[Stmt], i: usize) -> Option<(Stmt, usize)> {
    let StmtKind::If { condition, then, otherwise } = &block[i].kind else { return None };
    if otherwise.is_empty() {
        return None;
    }
    let (value, first) = equality_case(condition)?;
    let StmtKind::Label(label) = block.get(i + 1)?.kind else { return None };
    let (mut cases, mut default_body) = join_cases(otherwise, &value, label)?;
    let first_body = strip_join(then, label)?;
    if first_body.iter().any(|stmt| stmt.ends_flow()) {
        return None;
    }
    cases.insert(0, (first, first_body));
    if default_body.is_empty() {
        default_body.push(Stmt::new(StmtKind::Break, None));
    }
    if cases.len() < 2 || cases.iter().any(|(case, _)| cases.iter().filter(|(other, _)| other == case).count() != 1) {
        return None;
    }
    let mut sections = Vec::new();
    for (case, mut body) in cases {
        if !body.last().is_some_and(|stmt| stmt.ends_flow()) {
            body.push(Stmt::new(StmtKind::Break, None));
        }
        sections.push(Section { cases: vec![Case::Int(case)], default: false, body });
    }
    sections.push(Section { cases: Vec::new(), default: true, body: default_body });
    let mut stmt = Stmt::new(StmtKind::SwitchBlock { value: value.clone(), sections, ty: None }, block[i].il);
    stmt.absorb(&block[i]);
    Some((stmt, i + 1))
}

pub(super) fn join_cases(stmts: &[Stmt], value: &Expr, label: Label) -> Option<(Vec<(i64, Vec<Stmt>)>, Vec<Stmt>)> {
    let mut cases = Vec::new();
    let mut index = 0;
    while let Some(StmtKind::If { condition, then, otherwise }) = stmts.get(index).map(|stmt| &stmt.kind) {
        if !otherwise.is_empty() {
            return None;
        }
        let (compared, case) = equality_case(condition)?;
        if compared != value {
            return None;
        }
        cases.push((case, strip_join(then, label)?));
        index += 1;
    }
    let default_body = match stmts.get(index).map(|stmt| &stmt.kind) {
        Some(StmtKind::Throw(_)) => vec![stmts[index].clone()],
        Some(StmtKind::Goto(target)) if *target == label => Vec::new(),
        _ => return None,
    };
    if index + 1 != stmts.len() || cases.is_empty() {
        return None;
    }
    Some((cases, default_body))
}

/// L へ飛ぶ goto を外した節。ほかの飛び方や、L 以外で終わる流れは戻さない。
pub(super) fn strip_join(body: &[Stmt], label: Label) -> Option<Vec<Stmt>> {
    let mut body = body.to_vec();
    if let Some(StmtKind::Goto(target)) = body.last().map(|stmt| &stmt.kind) {
        if *target != label {
            return None;
        }
        body.pop();
    }
    if body.iter().any(|stmt| matches!(stmt.kind, StmtKind::Goto(_))) {
        return None;
    }
    Some(body)
}

pub(super) fn equality_case(condition: &Expr) -> Option<(&Expr, i64)> {
    let (value, op, case, _) = compared(condition)?;
    let Case::Int(case) = case else { return None };
    (op == CmpOp::Eq).then_some((value, case))
}
