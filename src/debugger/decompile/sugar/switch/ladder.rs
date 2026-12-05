//! 等しくない比較の入れ子（`if (v != a) { if (v != b) … }`）と、値の二分（`v < k`）で分かれる比較の並び。

use super::*;

/// `if (v != a) { if (v != b) { goto D; } b の中身 } a の中身` を switch にする。
/// 等しいときの中身は、その if のうしろにあって、そこで流れが終わる。一番奥が `goto D` なら D が既定。
pub(super) fn inequality_ladder(block: &[Stmt], i: usize, method: &Labels) -> Option<(Stmt, usize)> {
    let StmtKind::If { condition, then, otherwise } = &block[i].kind else { return None };
    if !otherwise.is_empty() {
        return None;
    }
    let (value, first, ty) = inequality(condition)?;
    let (mut arms, default_label, inline_default, arms_ty) = ladder_arms(then, value)?;
    if arms.is_empty() || arms.iter().any(|(case, _)| case == &first) {
        return None;
    }
    let mut labels = HashSet::new();
    if let Some(label) = default_label {
        labels.insert(label);
    }
    let (body, mut end) = take_arm(block, i + 1, &labels, default_label, false)?;
    if !body.last().is_some_and(|stmt| stmt.ends_flow()) {
        return None;
    }
    if let Some(label) = default_label {
        if !label_owned_by(&block[i..end], method, label) {
            return None;
        }
    }
    arms.push((first, body));
    // 既定のラベルへ飛ぶ case があれば、その先は switch のうしろ（既定の節に入れると、break がそれを飛ばす）。
    let joins = default_label.is_some_and(|label| arms.iter().any(|(_, body)| any_stmt(body, |s| matches!(s.kind, StmtKind::Goto(target) if target == label))));
    let mut sections = Vec::new();
    for (case, mut body) in arms {
        if let Some(label) = default_label {
            exit_to_break(&mut body, label);
        }
        if !body.last().is_some_and(|stmt| stmt.ends_flow()) {
            body.push(Stmt::new(StmtKind::Break, None));
        }
        sections.push(Section { cases: vec![case], default: false, body });
    }
    if let Some(label) = default_label {
        let StmtKind::Label(found) = block.get(end)?.kind else { return None };
        if found != label {
            return None;
        }
        if joins {
            sections.push(Section { cases: Vec::new(), default: true, body: vec![Stmt::new(StmtKind::Break, None)] });
        } else {
            let (body, next) = take_arm(block, end + 1, &HashSet::new(), None, true)?;
            sections.push(Section { cases: Vec::new(), default: true, body: finish_body(body) });
            end = next;
        }
    } else if let Some(body) = inline_default {
        sections.push(Section { cases: Vec::new(), default: true, body: finish_body(body) });
    }
    if !sections.iter().any(|section| section.default) {
        return None;
    }
    let mut stmt = Stmt::new(StmtKind::SwitchBlock { value: value.clone(), sections, ty: ty.or(arms_ty) }, block[i].il);
    for absorbed in &block[i..end] {
        stmt.absorb(absorbed);
    }
    Some((stmt, end))
}

/// `if (v != c) { 奥 } c の中身` を外側からほどく。奥が `goto D` だけなら、それが既定。
pub(super) fn ladder_arms(then: &[Stmt], value: &Expr) -> Option<(Vec<(Case, Vec<Stmt>)>, Option<Label>, Option<Vec<Stmt>>, Option<Ty>)> {
    if let [Stmt { kind: StmtKind::Goto(label), .. }] = then {
        return Some((Vec::new(), Some(*label), None, None));
    }
    let StmtKind::If { condition, then: inner, otherwise } = &then.first()?.kind else {
        return then.last()?.ends_flow().then_some((Vec::new(), None, Some(then.to_vec()), None));
    };
    if !otherwise.is_empty() {
        return None;
    }
    let (compared, case, ty) = inequality(condition)?;
    if compared != value {
        return None;
    }
    let (mut arms, default_label, inline_default, inner_ty) = ladder_arms(inner, value)?;
    let body = then[1..].to_vec();
    if body.is_empty() || !body.last()?.ends_flow() || arms.iter().any(|(existing, _)| existing == &case) {
        return None;
    }
    arms.push((case, body));
    Some((arms, default_label, inline_default, ty.or(inner_ty)))
}

/// `if (v != c0) { if (v == c) goto L; … goto D; }` のあとが c0 の中身。
/// 既定が `goto D` ではなく `return` で終わるときも、同じ switch にする。
pub(super) fn nested_comparison_switch(block: &[Stmt], i: usize) -> Option<(Stmt, usize)> {
    let StmtKind::If { condition, then, otherwise } = &block[i].kind else { return None };
    if !otherwise.is_empty() {
        return None;
    }
    let (value, first, ty) = inequality(condition)?;
    if let Some((arms, default_label, arms_ty)) = equality_gotos(then, value) {
        if arms.iter().any(|(case, _)| case == &first) {
            return None;
        }
        let mut cases = vec![(first, None)];
        cases.extend(arms.into_iter().map(|(case, label)| (case, Some(label))));
        return finish_switch(block, i, i + 1, Dispatch { value: value.clone(), ty: ty.or(arms_ty), cases, default: DefaultArm::Goto(default_label) });
    }
    let (arms, default_body, arms_ty) = inline_default_arms(then, value)?;
    if arms.iter().any(|(case, _)| case == &first) {
        return None;
    }
    let mut cases = vec![(first, None)];
    cases.extend(arms.into_iter().map(|(case, label)| (case, Some(label))));
    finish_switch(block, i, i + 1, Dispatch { value: value.clone(), ty: ty.or(arms_ty), cases, default: DefaultArm::Inline(default_body) })
}

/// `if (v == c) goto L` が 2 つ以上並び、最後が default への goto。
pub(super) fn flat_comparison_switch(block: &[Stmt], i: usize) -> Option<(Stmt, usize)> {
    let (value, _, _, _) = equality_goto(block.get(i)?)?;
    let (arms, default_label, ty) = equality_gotos(&block[i..], value)?;
    if arms.len() < 2 {
        return None;
    }
    let start = i + arms.len() + 1;
    let cases = arms.into_iter().map(|(case, label)| (case, Some(label))).collect();
    finish_switch(block, i, start, Dispatch { value: value.clone(), ty, cases, default: DefaultArm::Goto(default_label) })
}

/// `if (!(v > 中間)) { if (v == a) goto La; goto D; } if (v == b) goto Lb; goto D;` を switch にする。
/// 最後が `if (v != c) { … goto D; }` のときは、c は直後のラベルへ落ちる。
pub(super) fn split_switch_at(block: &[Stmt], i: usize) -> Option<(Stmt, Vec<Stmt>, usize)> {
    let (value, arms, default_label, consumed) = gather_dispatch(&block[i..])?;
    if arms.len() < 2 {
        return None;
    }
    let cases = arms;
    let (mut stmt, end) = finish_switch(block, i, i + consumed, Dispatch { value, ty: None, cases, default: DefaultArm::Goto(default_label) })?;
    let mut tail = Vec::new();
    if let StmtKind::SwitchBlock { sections, .. } = &mut stmt.kind {
        // default が switch の外（文字列の照合の本体より後ろ）なら、そこへの goto は break にしない。
        let default_outside = sections.iter().any(|section| section.default && matches!(section.body.first().map(|stmt| &stmt.kind), Some(StmtKind::Goto(label)) if *label == default_label));
        if !default_outside {
            for section in sections.iter_mut() {
                exit_to_break(&mut section.body, default_label);
            }
        }
        // どの case も既定のラベルへ飛ぶときは、その先は switch のあと（ループの増分など）で、default の中身ではない。
        let shared_tail = sections
            .iter()
            .filter(|section| !section.default)
            .all(|section| section.body.last().is_some_and(|stmt| matches!(stmt.kind, StmtKind::Break)) && section.body.iter().all(|stmt| !matches!(stmt.kind, StmtKind::Return(_) | StmtKind::Throw(_))));
        if shared_tail {
            if let Some(default_section) = sections.iter_mut().find(|section| section.default) {
                tail = std::mem::take(&mut default_section.body);
                tail.retain(|stmt| !matches!(stmt.kind, StmtKind::Break));
                default_section.body = vec![Stmt::new(StmtKind::Break, None)];
            }
        }
    }
    Some((stmt, tail, end))
}

pub(super) fn gather_dispatch(stmts: &[Stmt]) -> Option<(Expr, Vec<(Case, Option<Label>)>, Label, usize)> {
    let value = dispatch_value(stmts.first()?)?;
    let (arms, default_label, consumed) = gather_on(stmts, &value)?;
    (arms.len() >= 2).then_some((value, arms, default_label, consumed))
}

pub(super) fn dispatch_value(stmt: &Stmt) -> Option<Expr> {
    if let Some((value, _, _, _)) = equality_goto(stmt) {
        return Some(value.clone());
    }
    let StmtKind::If { condition, .. } = &stmt.kind else { return None };
    split_subject(condition).cloned()
}

pub(super) fn gather_on(stmts: &[Stmt], value: &Expr) -> Option<(Vec<(Case, Option<Label>)>, Label, usize)> {
    let mut arms = Vec::new();
    let mut j = 0;
    while j < stmts.len() {
        if let Some((compared, case, label, _)) = stmts.get(j).and_then(equality_goto) {
            if compared != value || arms.iter().any(|(existing, _)| existing == &case) {
                return None;
            }
            arms.push((case, Some(label)));
            j += 1;
            continue;
        }
        if let Some(StmtKind::Goto(label)) = stmts.get(j).map(|stmt| &stmt.kind) {
            if arms.is_empty() {
                return None;
            }
            return Some((arms, *label, j + 1));
        }
        let StmtKind::If { condition, then, otherwise } = &stmts[j].kind else { return None };
        if !otherwise.is_empty() {
            return None;
        }
        if is_split(condition, value) {
            let (low, default_low, _) = gather_on(then, value)?;
            let (high, default_high, consumed) = gather_on(&stmts[j + 1..], value)?;
            if default_low != default_high {
                return None;
            }
            for arm in low.into_iter().chain(high) {
                if arms.iter().any(|(existing, _)| existing == &arm.0) {
                    return None;
                }
                arms.push(arm);
            }
            return Some((arms, default_low, j + 1 + consumed));
        }
        let (value_ne, case) = inequality_case(condition)?;
        if value_ne != value {
            return None;
        }
        let (inner, default_label, _) = gather_on(then, value)?;
        for arm in &inner {
            if arms.iter().any(|(existing, _)| existing == &arm.0) || arm.0 == case {
                return None;
            }
        }
        // `if (v != c) { … goto D; } Label:` は c がそのラベルへ落ちる。ラベルが無いときは、if のうしろが c の中身。
        let fall = match stmts.get(j + 1).map(|stmt| &stmt.kind) {
            Some(StmtKind::Label(fall)) => Some(*fall),
            Some(_) if stmts.get(j + 1).is_some_and(|stmt| same_dispatch(stmt, value)) => return None,
            _ => None,
        };
        arms.extend(inner);
        arms.push((case, fall));
        return Some((arms, default_label, j + 1));
    }
    None
}

pub(super) fn split_subject(condition: &Expr) -> Option<&Expr> {
    match condition {
        Expr::Not(inner) => split_subject(inner),
        Expr::Compare(op, left, right) if matches!(op, CmpOp::Gt | CmpOp::Ge | CmpOp::Lt | CmpOp::Le) => {
            if case_value(right).is_some() {
                Some(left)
            } else {
                case_value(left).is_some().then_some(right.as_ref())
            }
        }
        _ => None,
    }
}

pub(super) fn is_split(condition: &Expr, value: &Expr) -> bool {
    split_subject(condition) == Some(value)
}

/// 同じ値の次の比較。`!=` のうしろが case の中身ではなく、まだ振り分けなら、ここは閉じない。
pub(super) fn same_dispatch(stmt: &Stmt, value: &Expr) -> bool {
    if equality_goto(stmt).is_some_and(|(compared, _, _, _)| compared == value) {
        return true;
    }
    let StmtKind::If { condition, .. } = &stmt.kind else { return false };
    is_split(condition, value) || inequality_case(condition).is_some_and(|(compared, _)| compared == value)
}
