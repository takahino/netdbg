//! switch の復元。IL の比較の並び（等しいか、等しくないか、範囲、二分）と、Roslyn の switch の命令を、C# の switch の節にする。
//!
//! 話題ごとの部分: 等しくない比較の入れ子と、二分の分岐（`ladder`）、どの値でどこへ行くかを確かめる形（`decision`）、
//! 節の合流（`join`）、IL の switch の節（`sections`）。ここには共通の読み取りと、節の組み立てを置く。

mod decision;
mod join;
mod ladder;
mod ranges;
mod sections;
mod strings;

use super::*;
use decision::*;
use join::*;
use ladder::*;
use ranges::*;
pub(super) use sections::{switch_sections, switch_values};
#[cfg(test)]
pub(super) use strings::hash_dispatch_for_test;
pub(super) use strings::{length_switches, string_switches};

/// 同じ値への比較が並んで各 case へ飛ぶ形を、switch にする。
/// `if (v != 1) { if (v == 2) goto L2; goto D; } 中身1; L2: 中身2; D: 既定` と、
/// `if (v == 1) goto L1; if (v == 2) goto L2; goto D; L1: …`。
/// case は 2 つ以上。各節は次の節へ流れ落ちない。
pub(super) fn comparison_switches(body: &mut Vec<Stmt>) {
    // 本体全体のラベルの表は、変換を当てる前に一度だけ作る（ブロックごとに本体全体をたどらない）。
    let snapshot = Labels::of(body);
    for_each_block(body, &mut |block| {
        let mut i = 0;
        while i < block.len() {
            if let Some((stmt, tail, end)) = split_switch_at(block, i) {
                let mut replacement = vec![stmt];
                replacement.extend(tail);
                block.splice(i..end, replacement);
            } else if let Some((stmt, end)) = comparison_switch_at(block, i, &snapshot).or_else(|| decision_switch_at(block, i, &snapshot)).or_else(|| join_switch_at(block, i)).or_else(|| range_switch_at(block, i, &snapshot)) {
                block.splice(i..end, [stmt]);
            }
            i += 1;
        }
    });
}

/// Roslyn の Debug が switch 式の前とうしろに置く `if (1 == 0) { }`（中身の無い、定数の条件の if）を消す。系列点は次の文へ移す。
/// 残すと、振り分けと節の間に文が挟まり、switch に戻せない。
pub(super) fn remove_switch_markers(body: &mut Vec<Stmt>) {
    for_each_block(body, &mut |block| {
        let mut i = 0;
        while i < block.len() {
            let marker = matches!(&block[i].kind, StmtKind::If { condition: Expr::Compare(_, a, b), then, otherwise } if then.is_empty() && otherwise.is_empty() && matches!(**a, Expr::Int(_)) && matches!(**b, Expr::Int(_)));
            // ブロックの最後のものと、ラベルの前のものは、系列点を移す先が無いので残す。
            if marker && i + 1 < block.len() && !matches!(block[i + 1].kind, StmtKind::Label(_)) {
                let removed = block.remove(i);
                block[i].absorb(&removed);
                continue;
            }
            i += 1;
        }
    });
}

fn comparison_switch_at(block: &[Stmt], i: usize, method: &Labels) -> Option<(Stmt, usize)> {
    if let Some(found) = nested_comparison_switch(block, i) {
        return Some(found);
    }
    if let Some(found) = flat_comparison_switch(block, i) {
        return Some(found);
    }
    inequality_ladder(block, i, method)
}

fn inequality_case(condition: &Expr) -> Option<(&Expr, Case)> {
    let (value, op, case, _) = compared(condition)?;
    (op == CmpOp::Ne).then_some((value, case))
}

/// `if (v != n)` または `if (v == n)` の否定側が空でない形は、呼び出し側が空の else を確かめる。ここは `!=`。
fn inequality(condition: &Expr) -> Option<(&Expr, Case, Option<Ty>)> {
    let (value, op, case, ty) = compared(condition)?;
    (op == CmpOp::Ne).then_some((value, case, ty))
}

fn equality_goto(stmt: &Stmt) -> Option<(&Expr, Case, Label, Option<Ty>)> {
    let StmtKind::If { condition, then, otherwise } = &stmt.kind else { return None };
    if !otherwise.is_empty() {
        return None;
    }
    let [Stmt { kind: StmtKind::Goto(label), .. }] = then.as_slice() else { return None };
    let (value, op, case, ty) = compared(condition)?;
    (op == CmpOp::Eq).then_some((value, case, *label, ty))
}

/// 先頭から `if (v == c) goto L` を読み、そのあとの `goto D` まで。1 つも無ければ None。
fn equality_gotos(stmts: &[Stmt], value: &Expr) -> Option<(Vec<(Case, Label)>, Label, Option<Ty>)> {
    let (arms, j, ty) = read_arms(stmts, value)?;
    let StmtKind::Goto(default_label) = stmts.get(j)?.kind else { return None };
    Some((arms, default_label, ty))
}

/// `if (v == c) goto L` のあとが、ラベルではなく return や throw で終わる既定。
fn inline_default_arms(stmts: &[Stmt], value: &Expr) -> Option<(Vec<(Case, Label)>, Vec<Stmt>, Option<Ty>)> {
    let (arms, j, ty) = read_arms(stmts, value)?;
    if j >= stmts.len() {
        return None;
    }
    let default_body = stmts[j..].to_vec();
    default_body.last()?.ends_flow().then_some((arms, default_body, ty))
}

fn read_arms(stmts: &[Stmt], value: &Expr) -> Option<(Vec<(Case, Label)>, usize, Option<Ty>)> {
    let mut arms = Vec::new();
    let mut ty = None;
    let mut j = 0;
    while j < stmts.len() {
        if let Some((compared, case, label, case_ty)) = stmts.get(j).and_then(equality_goto) {
            if compared != value {
                break;
            }
            if let Some(case_ty) = case_ty {
                ty = Some(case_ty);
            }
            if arms.iter().any(|(existing, _)| existing == &case) {
                return None;
            }
            arms.push((case, label));
            j += 1;
            continue;
        }
        // `(uint)(v - low) <= (uint)span` の goto は、low から low+span までの case が同じ節。
        if let Some((compared, low, high, label)) = stmts.get(j).and_then(span_goto) {
            if compared != value {
                break;
            }
            for case in low..=high {
                let case = Case::Int(case);
                if arms.iter().any(|(existing, _)| existing == &case) {
                    return None;
                }
                arms.push((case, label));
            }
            j += 1;
            continue;
        }
        break;
    }
    if arms.is_empty() {
        return None;
    }
    Some((arms, j, ty))
}

/// `if ((uint)(v - low) <= (uint)span) goto L`。中に入ったときだけ L へ飛ぶ。
fn span_goto(stmt: &Stmt) -> Option<(&Expr, i64, i64, Label)> {
    let StmtKind::If { condition, then, otherwise } = &stmt.kind else { return None };
    if !otherwise.is_empty() {
        return None;
    }
    let [Stmt { kind: StmtKind::Goto(label), .. }] = then.as_slice() else { return None };
    let Expr::Compare(CmpOp::Le, _, _) = condition else { return None };
    let (low, high, base) = unsigned_range(condition)?;
    Some((base, low, high, *label))
}

fn compared(condition: &Expr) -> Option<(&Expr, CmpOp, Case, Option<Ty>)> {
    let Expr::Compare(op, left, right) = condition else { return None };
    if !matches!(op, CmpOp::Eq | CmpOp::Ne) {
        return None;
    }
    if let Some((case, ty)) = case_value(right) {
        return Some((left, *op, case, ty));
    }
    if let Some((case, ty)) = case_value(left) {
        return Some((right, *op, case, ty));
    }
    None
}

/// このラベルへの goto が、`region` の中にしか無い。
fn label_owned_by(region: &[Stmt], method: &Labels, label: Label) -> bool {
    let inside = goto_count(region, label);
    inside > 0 && inside == method.gotos.get(&label).copied().unwrap_or(0)
}

/// 本体全体の、ラベルについての表（`comparison_switches` を当てる前の形で作る）。
pub(super) struct Labels {
    /// ラベルごとの goto の数（switch の飛び先は数えない）。
    gotos: HashMap<Label, usize>,
    /// ラベルのすぐあとの文が return か throw なら、その文（同じラベルが二度あれば、先に出てくる方）。
    exits: HashMap<Label, Option<Stmt>>,
}

impl Labels {
    fn of(body: &[Stmt]) -> Labels {
        let mut gotos = HashMap::new();
        visit(body, &mut |s| {
            if let StmtKind::Goto(label) = s.kind {
                *gotos.entry(label).or_insert(0) += 1;
            }
        });
        let mut exits = HashMap::new();
        collect_exits(body, &mut exits);
        Labels { gotos, exits }
    }
}

/// ラベルのすぐあとの文を、文の順に（ラベルを見てから中へ）集める。同じラベルが二度あれば、先に出てくる方。
fn collect_exits(stmts: &[Stmt], exits: &mut HashMap<Label, Option<Stmt>>) {
    for (index, stmt) in stmts.iter().enumerate() {
        if let StmtKind::Label(label) = stmt.kind {
            exits.entry(label).or_insert_with(|| stmts.get(index + 1).filter(|next| matches!(next.kind, StmtKind::Return(_) | StmtKind::Throw(_))).cloned());
        }
        stmt.for_each_block(&mut |inner| collect_exits(inner, exits));
    }
}

/// `(uint)(v - low) <= (uint)span` は `low` から `low + span` まで。並んだ case を、コンパイラがこう比べる。
fn unsigned_span(condition: &Expr, value: &Expr) -> Option<(i64, i64)> {
    let (low, high, base) = unsigned_range(condition)?;
    (base == value).then_some((low, high))
}

fn unsigned_span_any(condition: &Expr) -> Option<(i64, i64)> {
    unsigned_range(condition).map(|(low, high, _)| (low, high))
}

fn unsigned_range(condition: &Expr) -> Option<(i64, i64, &Expr)> {
    let Expr::Compare(op, left, right) = condition else { return None };
    if !matches!(op, CmpOp::Le | CmpOp::Gt) {
        return None;
    }
    let Expr::Convert { to: Ty::U4 | Ty::U8, value: shifted, .. } = left.as_ref() else { return None };
    let span = unsigned_literal(right)?;
    if !(0..=48).contains(&span) {
        return None;
    }
    let Expr::Binary(BinOp::Sub, base, low_expr) = shifted.as_ref() else { return None };
    let low = integer_literal(low_expr)?;
    let high = low.checked_add(span)?;
    Some((low, high, peel_cast(base)))
}

fn unsigned_literal(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Convert { to: Ty::U4 | Ty::U8, value, .. } => integer_literal(value),
        other => integer_literal(other),
    }
}

fn peel_cast(expr: &Expr) -> &Expr {
    match expr {
        Expr::Convert { value, .. } => peel_cast(value),
        other => other,
    }
}

/// `2223801888u` や `10L` のように、符号なしへ直した定数。
fn integer_literal_text(text: &str) -> Option<i64> {
    let text = text.trim();
    let (digits, unsigned) = if let Some(rest) = text.strip_suffix("UL").or_else(|| text.strip_suffix("ul")) {
        (rest, true)
    } else if let Some(rest) = text.strip_suffix('u').or_else(|| text.strip_suffix('U')) {
        (rest, true)
    } else if let Some(rest) = text.strip_suffix('L').or_else(|| text.strip_suffix('l')) {
        (rest, false)
    } else {
        (text, false)
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if unsigned {
        digits.parse::<u64>().ok().map(|n| n as i64)
    } else {
        digits.parse::<i64>().ok()
    }
}

fn integer_literal(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Int(value) => Some(*value),
        Expr::Long(value) => Some(*value),
        Expr::Convert { value, .. } => match value.as_ref() {
            Expr::Int(value) | Expr::Long(value) => Some(*value),
            _ => None,
        },
        _ => None,
    }
}

fn cmp_int(op: CmpOp, n: i64, case: i64, value_on_left: bool) -> bool {
    let (left, right) = if value_on_left { (n, case) } else { (case, n) };
    match op {
        CmpOp::Eq => left == right,
        CmpOp::Ne => left != right,
        CmpOp::Lt => left < right,
        CmpOp::Le => left <= right,
        CmpOp::Gt => left > right,
        CmpOp::Ge => left >= right,
    }
}

fn case_value(expr: &Expr) -> Option<(Case, Option<Ty>)> {
    match expr {
        Expr::Int(case) => Some((Case::Int(*case), None)),
        Expr::Long(case) => Some((Case::Int(*case), None)),
        Expr::Literal(text) => integer_literal_text(text).map(|case| (Case::Int(case), None)),
        Expr::Char(case) => Some((Case::Char(*case), None)),
        Expr::Str(case) => Some((Case::Str(case.clone()), None)),
        Expr::Convert { to, value, .. } => {
            let n = integer_literal(value)?;
            // `(uint)負の定数` は、ビットを符号なしの値にして case にする（`2223801888u`）。
            let case = match to {
                Ty::U1 => (n as u8) as i64,
                Ty::U2 => (n as u16) as i64,
                Ty::U4 => (n as u32) as i64,
                Ty::U8 => n as u64 as i64,
                _ => n,
            };
            Some((Case::Int(case), Some(to.clone())))
        }
        _ => None,
    }
}

/// 比較の並びから読んだ振り分け: 比べる値とその型、case ごとの飛び先（`None` は振り分けの直後に中身がある）、既定の節。
struct Dispatch {
    value: Expr,
    ty: Option<Ty>,
    cases: Vec<(Case, Option<Label>)>,
    default: DefaultArm,
}

/// 既定の節: ラベルへ飛ぶか、振り分けの中にそのまま書いてあるか。
enum DefaultArm {
    Goto(Label),
    Inline(Vec<Stmt>),
}

/// `start` 以降の節を集めて switch にする。`head` は置き換える範囲の先頭（節の前の if）。
fn finish_switch(block: &[Stmt], head: usize, start: usize, dispatch: Dispatch) -> Option<(Stmt, usize)> {
    let Dispatch { value, ty, cases, default } = dispatch;
    let (default_label, inline_default) = match default {
        DefaultArm::Goto(label) => (Some(label), None),
        DefaultArm::Inline(body) => (None, Some(body)),
    };
    let mut pending: Vec<(Case, Option<Label>)> = cases;
    let mut labels = HashSet::new();
    for (_, label) in &pending {
        if let Some(label) = label {
            labels.insert(*label);
        }
    }
    if let Some(label) = default_label {
        labels.insert(label);
    }
    if labels.is_empty() || pending.iter().any(|(case, _)| pending.iter().filter(|(other, _)| other == case).count() != 1) {
        return None;
    }
    // ラベルの無い case は 1 つまで。その中身は、振り分けの直後（最後の `!=` のうしろ、または最初の `!=` のうしろ）。
    let mut sections = Vec::new();
    let mut cursor = start;
    // 既定のラベルの位置と、そこへ流れ落ちる節（break で閉じる）があるか、ほかの所へ流れ落ちる節があるか。
    let mut default_at = None;
    let (mut falls_to_default, mut falls_elsewhere) = (false, false);
    let mut note_fall = |body: &[Stmt], next: usize| {
        if !body.last().is_some_and(Stmt::ends_flow) {
            match block.get(next).map(|s| &s.kind) {
                Some(StmtKind::Label(label)) if Some(*label) == default_label => falls_to_default = true,
                _ => falls_elsewhere = true,
            }
        }
    };
    // 範囲の switch では、うしろへ落ちる道が範囲を 2 つ以上持つことがある（`case <= 5: case >= 10:`）。同じ節にまとめる。
    let inline: Vec<Case> = pending.iter().filter(|(_, label)| label.is_none()).map(|(case, _)| case.clone()).collect();
    if inline.len() > 1 && !inline.iter().any(|case| matches!(case, Case::Range { .. })) {
        return None;
    }
    if !inline.is_empty() {
        pending.retain(|(_, label)| label.is_some());
        let mut inline = inline.into_iter();
        let case = inline.next().unwrap_or(Case::Int(0));
        let rest: Vec<Case> = inline.collect();
        // 中身の無い case が、次の case のラベルに落ちる。同じ節にまとめる。
        let falls_into = match block.get(cursor).map(|stmt| &stmt.kind) {
            Some(StmtKind::Label(label)) if labels.contains(label) => Some(*label),
            _ => None,
        };
        if let Some(label) = falls_into {
            pending.push((case, Some(label)));
            pending.extend(rest.iter().map(|case| (case.clone(), Some(label))));
        } else {
            let (body, next) = take_arm(block, cursor, &labels, default_label, false)?;
            note_fall(&body, next);
            let mut cases = vec![case];
            cases.extend(rest);
            sections.push(Section { cases, default: false, body: finish_body(body) });
            cursor = next;
        }
    }
    while cursor < block.len() {
        let StmtKind::Label(label) = block[cursor].kind else { break };
        if !labels.contains(&label) {
            // case の本体が別ラベルに分かれて、default がその先にある（文字列ハッシュの照合）。ここまでを switch にする。
            if !sections.is_empty() {
                if let Some(default_label) = default_label {
                    if block[cursor..].iter().any(|stmt| matches!(stmt.kind, StmtKind::Label(found) if found == default_label)) {
                        sections.push(Section { cases: Vec::new(), default: true, body: vec![Stmt::new(StmtKind::Goto(default_label), None)] });
                        labels.clear();
                        pending.clear();
                        break;
                    }
                }
            }
            return None;
        }
        let (body, next) = take_arm(block, cursor + 1, &labels, default_label, Some(label) == default_label)?;
        if Some(label) == default_label {
            default_at = Some(cursor);
        } else {
            note_fall(&body, next);
        }
        let shared: Vec<Case> = pending.iter().filter(|(_, arm)| *arm == Some(label)).map(|(case, _)| case.clone()).collect();
        if !shared.is_empty() {
            pending.retain(|(_, arm)| *arm != Some(label));
            sections.push(Section { cases: shared, default: Some(label) == default_label, body: finish_body(body) });
        } else if Some(label) == default_label {
            sections.push(Section { cases: Vec::new(), default: true, body: finish_body(body) });
        } else {
            return None;
        }
        labels.remove(&label);
        cursor = next;
        if labels.is_empty() {
            break;
        }
    }
    if !labels.is_empty() || !pending.is_empty() {
        return None;
    }
    if let Some(body) = inline_default {
        sections.push(Section { cases: Vec::new(), default: true, body: finish_body(body) });
    }
    if !sections.iter().any(|section| section.default) {
        return None;
    }
    // どの case も既定のラベルへ落ちるなら、そこは switch のうしろ（break）。
    // return や throw で抜ける case があるときは、既定のラベルは既定の中身なので goto のまま残す。
    let default_outside = default_label.is_some_and(|label| sections.iter().any(|section| section.default && matches!(section.body.first().map(|stmt| &stmt.kind), Some(StmtKind::Goto(target)) if *target == label)));
    let some_case_leaves = sections.iter().any(|section| !section.default && leaves_switch(&section.body));
    // 既定のラベルへ流れ落ちる節があるとき、その先は switch のうしろの文（既定の節に入れると、break がそれを飛ばす）。
    if let (true, Some(at), Some(label)) = (falls_to_default, default_at, default_label) {
        let last = sections.len() - 1;
        if sections[last].default && sections[last].cases.is_empty() && !matches!(sections[last].body.as_slice(), [Stmt { kind: StmtKind::Break, .. }]) {
            if falls_elsewhere {
                return None;
            }
            for section in &mut sections {
                exit_to_break(&mut section.body, label);
            }
            sections[last].body = vec![Stmt::new(StmtKind::Break, None)];
            let mut stmt = Stmt::new(StmtKind::SwitchBlock { value, sections, ty }, block[head].il);
            for absorbed in &block[head..at] {
                stmt.absorb(absorbed);
            }
            return Some((stmt, at));
        }
    }
    if !default_outside {
        if let Some(label) = default_label {
            if some_case_leaves {
                if let Some(section) = sections.iter_mut().find(|section| section.default) {
                    section.body.insert(0, Stmt::new(StmtKind::Label(label), None));
                }
            } else {
                for section in &mut sections {
                    exit_to_break(&mut section.body, label);
                }
            }
        }
    }
    // 節の最後の、switch のすぐうしろのラベルへの goto は break（switch 式の節の、合流への goto）。入れ子の中の goto は
    // そのまま: break にすると、どの節も goto で終わる switch が「先へ落ちない」ことになり、うしろの文が消される。
    if let Some(StmtKind::Label(after)) = block.get(cursor).map(|stmt| &stmt.kind) {
        for section in &mut sections {
            if let Some(last) = section.body.last_mut() {
                if matches!(last.kind, StmtKind::Goto(target) if target == *after) {
                    last.kind = StmtKind::Break;
                }
            }
        }
    }
    let mut stmt = Stmt::new(StmtKind::SwitchBlock { value, sections, ty }, block[head].il);
    for absorbed in &block[head..cursor] {
        stmt.absorb(absorbed);
    }
    Some((stmt, cursor))
}

/// 節の中身。次の case のラベルの手前まで。流れ落ちていたら switch にしない。
/// 節のラベルではないもの（各 case が共有している return の入り口）は、節の中に含める。
fn take_arm(block: &[Stmt], start: usize, labels: &HashSet<Label>, default_label: Option<Label>, allow_empty: bool) -> Option<(Vec<Stmt>, usize)> {
    if start >= block.len() {
        return allow_empty.then_some((Vec::new(), start));
    }
    let mut j = start;
    let mut joined = false;
    while j < block.len() {
        if let StmtKind::Label(label) = block[j].kind {
            // 前の節から飛んでくる合流のラベル（switch 式の節が値を入れて飛ぶ先）は、switch のうしろ。ここで節を閉じる。
            if j > start && !labels.contains(&label) && any_stmt(&block[..start], |s| matches!(s.kind, StmtKind::Goto(target) if target == label)) {
                joined = true;
                break;
            }
            if labels.contains(&label) {
                if j == start {
                    return ((Some(label) == default_label) && allow_empty).then_some((Vec::new(), j));
                }
                // 既定のラベルへ流れ落ちる節は、break で閉じる。ほかの case へ落ちるものは switch にしない。
                if !block[j - 1].ends_flow() && Some(label) != default_label {
                    return None;
                }
                break;
            }
        }
        j += 1;
        if block[j - 1].ends_flow() {
            break;
        }
    }
    // ブロックの終わりまで流れ落ちる節は、switch のうしろがメソッドの終わりなので break で閉じる。
    if j == start || (!joined && j < block.len() && !block[j - 1].ends_flow() && !matches!(block[j].kind, StmtKind::Label(label) if Some(label) == default_label)) {
        return None;
    }
    Some((block[start..j].to_vec(), j))
}

/// case の中に、switch の外へ出る return か throw がある。
fn leaves_switch(stmts: &[Stmt]) -> bool {
    stmts.iter().any(|stmt| match &stmt.kind {
        StmtKind::Return(_) | StmtKind::Throw(_) => true,
        _ => stmt.blocks().iter().any(|inner| leaves_switch(inner)),
    })
}

/// 値を返すメソッドの最後の switch で、`break` する節があるのに既定の節が return するもの: 既定の節の中身を switch のあとへ出す
/// （`break` の行き先も、もとは既定と同じ return。そのままでは、値を返さずに終わる道ができる。CS0161）。
pub(in crate::debugger::decompile::sugar) fn final_default(body: &mut Vec<Stmt>) {
    fn breaks(stmts: &[Stmt]) -> bool {
        stmts.iter().any(|stmt| match &stmt.kind {
            StmtKind::Break => true,
            StmtKind::While { .. } | StmtKind::DoWhile { .. } | StmtKind::For { .. } | StmtKind::Foreach { .. } | StmtKind::SwitchBlock { .. } => false,
            _ => stmt.blocks().iter().any(|inner| breaks(inner)),
        })
    }
    let Some(Stmt { kind: StmtKind::SwitchBlock { sections, .. }, .. }) = body.last_mut() else { return };
    let Some(index) = sections.iter().position(|s| s.default && s.cases.is_empty()) else { return };
    let returns = matches!(sections[index].body.last(), Some(Stmt { kind: StmtKind::Return(Some(_)), .. })) && !breaks(&sections[index].body);
    if !returns || !sections.iter().any(|s| breaks(&s.body)) {
        return;
    }
    let after = sections.remove(index).body;
    body.extend(after);
}

/// 節が次へ落ちるなら break を足す。既定への goto は、switch が完成してから break にする。
fn finish_body(mut body: Vec<Stmt>) -> Vec<Stmt> {
    if !body.last().is_some_and(|stmt| stmt.ends_flow()) {
        body.push(Stmt::new(StmtKind::Break, None));
    }
    body
}
