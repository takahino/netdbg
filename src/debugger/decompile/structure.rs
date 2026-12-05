//! 平らな形（ラベルと goto）を、if、while、do-while、break、continue に組み直す。
//!
//! 置き換えは、外から飛び込む goto の無い範囲だけで行う（意味を変えない）。C# のコンパイラが出す決まった形を順に
//! 当て、当てられなくなるまで繰り返す。残った goto が C# の規則（外側のブロックのラベルへだけ飛べる）を満たさなければ、
//! 呼び出し側はそのメソッドを IL の形で書く。

use super::ast::{label_counts, local_reads, temp_reads, Expr, Label, Stmt, StmtKind};
use super::build::negate;
use std::collections::{HashMap, HashSet};

/// 本体を組み直す。C# の規則を満たせなければ `Err`。
pub fn structure(body: &mut Vec<Stmt>) -> Result<(), String> {
    // 条件の一時変数を先に戻しておくと、while の条件がそのまま式になる。
    inline_condition_temps(body);
    remove_constant_conditions(body);
    let mut counts = label_counts(body);
    // 当てられる形がある限り繰り返す（一つ当てると、外側に次の形ができることがある）。本体の中に continue の goto が残る
    // while は、ほかに当てられる形が無くなってから組む（先に組むと、本体の中の if を組む前に固まり、本体の中の別の
    // ラベルへの goto が残る。コーパスで見つけた）。
    for continues in [false, true] {
        for _ in 0..64 {
            if !pass(body, &mut counts, continues) {
                break;
            }
        }
    }
    remove_unused_labels(body, &counts);
    inline_condition_temps(body);
    remove_dead_temps(body);
    check_gotos(body, &mut Vec::new())
}

/// 一回り。何か置き換えたら `true`。
fn pass(body: &mut Vec<Stmt>, counts: &mut HashMap<Label, usize>, continues: bool) -> bool {
    let mut changed = false;
    for stmt in body.iter_mut() {
        for inner in stmt.blocks_mut() {
            changed |= pass(inner, counts, continues);
        }
    }
    let mut i = 0;
    while i < body.len() {
        if remove_goto_next(body, i, counts) || while_loop(body, i, counts, continues) || endless_loop(body, i, counts, continues) || do_while(body, i, counts) || if_then(body, i, counts) || if_else(body, i, counts) {
            changed = true;
            continue;
        }
        i += 1;
    }
    changed
}

/// 範囲の中で定義されたラベルが、範囲の外から飛ばれていないか。
fn closed(range: &[Stmt], counts: &HashMap<Label, usize>) -> bool {
    let inner = label_counts(range);
    !super::ast::any_stmt(range, |s| matches!(s.kind, StmtKind::Label(label) if counts.get(&label).copied().unwrap_or(0) != inner.get(&label).copied().unwrap_or(0)))
}

/// `i` の次の、ラベルでない文の位置。
fn label_position(body: &[Stmt], from: usize, label: Label) -> Option<usize> {
    (from..body.len()).find(|&j| body[j].kind == StmtKind::Label(label))
}

fn decrement(counts: &mut HashMap<Label, usize>, label: Label) {
    if let Some(count) = counts.get_mut(&label) {
        *count = count.saturating_sub(1);
    }
}

/// `goto L;` のすぐあと（ラベルだけを挟んで）に `L:` があれば、goto を消す。
fn remove_goto_next(body: &mut Vec<Stmt>, i: usize, counts: &mut HashMap<Label, usize>) -> bool {
    let StmtKind::Goto(label) = body[i].kind else { return false };
    let mut j = i + 1;
    while j < body.len() {
        match body[j].kind {
            StmtKind::Label(l) if l == label => {
                decrement(counts, label);
                body.remove(i);
                return true;
            }
            StmtKind::Label(_) => j += 1,
            _ => return false,
        }
    }
    false
}

/// `if (c) goto L; S…; L:` → `if (!c) { S… }`。
fn if_then(body: &mut Vec<Stmt>, i: usize, counts: &mut HashMap<Label, usize>) -> bool {
    let StmtKind::If { condition, then, otherwise } = &body[i].kind else { return false };
    let ([Stmt { kind: StmtKind::Goto(label), .. }], true) = (then.as_slice(), otherwise.is_empty()) else { return false };
    let label = *label;
    let Some(j) = label_position(body, i + 1, label) else { return false };
    if j == i + 1 || !closed(&body[i + 1..j], counts) {
        return false;
    }
    if defer_to_inner(&body[i + 1..j], label) {
        return false;
    }
    let condition = negate(condition.clone());
    let inner: Vec<Stmt> = body.drain(i + 1..j).collect();
    decrement(counts, label);
    body[i].kind = StmtKind::If { condition, then: inner, otherwise: Vec::new() };
    true
}

/// `if (c) { S1…; goto L; } S2…; L:` → `if (c) { S1… } else { S2… }`。
fn if_else(body: &mut Vec<Stmt>, i: usize, counts: &mut HashMap<Label, usize>) -> bool {
    let StmtKind::If { then, otherwise, .. } = &body[i].kind else { return false };
    let Some(Stmt { kind: StmtKind::Goto(label), .. }) = then.last() else { return false };
    if !otherwise.is_empty() {
        return false;
    }
    let label = *label;
    let Some(j) = label_position(body, i + 1, label) else { return false };
    if j == i + 1 || !closed(&body[i + 1..j], counts) {
        return false;
    }
    // `if_then` と同じく内側を先に組む（then が goto だけの if を、空の then の if-else にしない）。
    if defer_to_inner(&body[i + 1..j], label) {
        return false;
    }
    let inner: Vec<Stmt> = body.drain(i + 1..j).collect();
    decrement(counts, label);
    if let StmtKind::If { then, otherwise, .. } = &mut body[i].kind {
        then.pop();
        *otherwise = inner;
    }
    true
}

/// C# のコンパイラの while / for の形: `goto C; B: 本体…; C: 条件の文…; if (c) goto B;` →
/// `while (true) { 条件の文…; if (!c) break; 本体… }`（条件の文が無ければ `while (c) { 本体… }`）。
///
/// Roslyn の Release は、前の文が流れを終える（return など）とき、ループの前の `goto C` を書かず、前の分岐が C へ直に
/// 飛ぶ（`if (a) goto C; …; return; B: 本体…; C: …`）。その形（`entered` が偽）も、ラベル C を while の前に残して戻す
/// （C へ飛ぶのは「条件を調べる」ことで、while の頭と同じ）。
fn while_loop(body: &mut Vec<Stmt>, i: usize, counts: &mut HashMap<Label, usize>, continues: bool) -> bool {
    let count = |label: &Label| counts.get(label).copied().unwrap_or(0);
    let (condition_label, body_label, entered, c, back) = match (&body[i].kind, body.get(i + 1).map(|s| &s.kind)) {
        (StmtKind::Goto(condition_label), Some(StmtKind::Label(body_label))) => {
            let (condition_label, body_label) = (*condition_label, *body_label);
            let Some(c) = label_position(body, i + 2, condition_label) else { return false };
            // 条件の分岐（本体の頭へ戻る if）を、C のあとで探す。
            let Some(back) = (c + 1..body.len()).find(|&k| is_branch_to(&body[k], body_label)) else { return false };
            // C へ飛ぶのは、頭の goto と、本体の中の continue にできる goto だけ（ほかから飛ぶなら別の形）。
            // `if (a) continue; if (b) continue; …` の 2 つ目は、`if_then` が 1 つ目を包んだあと入れ子の中に残る。
            let inner = if continues { continues_to(&body[i + 2..c], condition_label) } else { 0 };
            if count(&condition_label) != 1 + inner {
                return false;
            }
            (condition_label, body_label, true, c, back)
        }
        (StmtKind::Label(body_label), _) if i > 0 && body[i - 1].ends_flow() => {
            let body_label = *body_label;
            let Some(back) = (i + 1..body.len()).find(|&k| is_branch_to(&body[k], body_label)) else { return false };
            // C は、戻る分岐の前の、いちばん近いラベル。C へは、ループより前の分岐だけが飛ぶ（本体の中からは飛ばない）。
            let Some(c) = (i + 1..back).rev().find(|&k| matches!(body[k].kind, StmtKind::Label(_))) else { return false };
            let StmtKind::Label(condition_label) = body[c].kind else { return false };
            let before = label_counts(&body[..i]).get(&condition_label).copied().unwrap_or(0);
            let inner = if continues { continues_to(&body[i + 1..c], condition_label) } else { 0 };
            if before == 0 || before + inner != count(&condition_label) {
                return false;
            }
            (condition_label, body_label, false, c, back)
        }
        _ => return false,
    };
    // 戻る分岐の数は 1 つだけ（ほかから B へ飛ぶものがあれば、continue ではない別の形）。
    if count(&body_label) != 1 {
        return false;
    }
    let first = if entered { i + 2 } else { i + 1 };
    let loop_body = &body[first..c];
    let condition_stmts = &body[c + 1..back];
    if !closed(loop_body, counts) || !closed(condition_stmts, counts) || condition_stmts.iter().any(Stmt::ends_flow) {
        return false;
    }
    let StmtKind::If { condition, .. } = body[back].kind.clone() else { return false };
    let il = body[back].il;
    let exit = body.get(back + 1).and_then(|s| if let StmtKind::Label(l) = s.kind { Some(l) } else { None });
    let mut loop_body: Vec<Stmt> = body[first..c].to_vec();
    let condition_stmts: Vec<Stmt> = body[c + 1..back].to_vec();
    decrement(counts, body_label);
    if entered {
        decrement(counts, condition_label);
    }
    let looped = if condition_stmts.is_empty() {
        let mut stmt = Stmt::new(StmtKind::While { condition, body: Vec::new() }, il);
        to_break_continue(&mut loop_body, exit, Some(condition_label), counts);
        remove_trailing_continue(&mut loop_body);
        if let StmtKind::While { body, .. } = &mut stmt.kind {
            *body = loop_body;
        }
        stmt
    } else {
        let mut inner = condition_stmts;
        inner.push(Stmt::new(StmtKind::If { condition: negate(condition), then: vec![Stmt::new(StmtKind::Break, None)], otherwise: Vec::new() }, il));
        inner.extend(loop_body);
        to_break_continue(&mut inner, exit, Some(condition_label), counts);
        remove_trailing_continue(&mut inner);
        Stmt::new(StmtKind::While { condition: Expr::Bool(true), body: inner }, None)
    };
    if entered {
        body.splice(i..=back, [looped]);
    } else {
        let label = Stmt::new(StmtKind::Label(condition_label), None);
        body.splice(i..=back, [label, looped]);
    }
    true
}

/// 頭へ必ず戻るループ: `L: 本体…; goto L;` と、Debug の `goto C; B: 本体…; C: 条件の文…; goto B;` → `while (true) { … }`。
/// 条件で変数を宣言する `while (F(out var x))` も、Roslyn は前の形にする（条件は本体の頭の、出口への分岐）。頭へ戻る goto が
/// ほかにもあるとき（continue）は、最後が `if (c) goto L;` の形も組む（`… if (!c) break;`）。
fn endless_loop(body: &mut Vec<Stmt>, i: usize, counts: &mut HashMap<Label, usize>, continues: bool) -> bool {
    let count = |label: Label| counts.get(&label).copied().unwrap_or(0);
    let after = |back: usize| body.get(back + 1).and_then(|s| if let StmtKind::Label(l) = s.kind { Some(l) } else { None });
    let (mut inner, next, back, outside) = match (&body[i].kind, body.get(i + 1).map(|s| &s.kind)) {
        (StmtKind::Goto(condition), Some(StmtKind::Label(top))) if count(*top) == 1 => {
            let (condition, top) = (*condition, *top);
            let Some(c) = label_position(body, i + 2, condition) else { return false };
            let Some(back) = (c + 1..body.len()).find(|&k| body[k].kind == StmtKind::Goto(top)) else { return false };
            let (looped, tested) = (&body[i + 2..c], &body[c + 1..back]);
            let repeats = if continues { continues_to(looped, condition) } else { 0 };
            if count(condition) != 1 + repeats || !closed(looped, counts) || !closed(tested, counts) || tested.iter().any(Stmt::ends_flow) {
                return false;
            }
            let inner: Vec<Stmt> = tested.iter().chain(looped).cloned().collect();
            decrement(counts, top);
            decrement(counts, condition);
            (inner, condition, back, 0)
        }
        (StmtKind::Label(top), _) => {
            let top = *top;
            let Some(back) = (i + 1..body.len()).rev().find(|&k| body[k].kind == StmtKind::Goto(top) || is_branch_to(&body[k], top)) else { return false };
            let looped = &body[i + 1..back];
            let inside = label_counts(looped).get(&top).copied().unwrap_or(0);
            // 頭へ戻る goto は if にまとめられないので、待たずに continue と数える。
            let repeats = continues_to(looped, top);
            let outside = count(top).saturating_sub(1 + inside);
            let branch = is_branch_to(&body[back], top);
            // 戻る分岐が条件つき 1 つだけなら、do-while にする。
            if repeats != inside || (outside > 0 && !continues) || (branch && (repeats == 0 || outside > 0)) || !closed(looped, counts) {
                return false;
            }
            let mut inner = looped.to_vec();
            if let StmtKind::If { condition, .. } = &body[back].kind {
                let mut leave = Stmt::new(StmtKind::If { condition: negate(condition.clone()), then: vec![Stmt::new(StmtKind::Break, None)], otherwise: Vec::new() }, body[back].il);
                leave.absorb(&body[back]);
                inner.push(leave);
            }
            decrement(counts, top);
            (inner, top, back, outside)
        }
        _ => return false,
    };
    to_break_continue(&mut inner, after(back), Some(next), counts);
    remove_trailing_continue(&mut inner);
    let mut looped = Stmt::new(StmtKind::While { condition: Expr::Bool(true), body: inner }, body[back].il);
    if !matches!(body[back].kind, StmtKind::If { .. }) {
        looped.absorb(&body[back]);
    } else {
        looped.il = None;
    }
    // ループの外からも飛ばれるラベルは、while の前に残す（頭へ飛ぶのと同じ）。
    let label = (outside > 0).then(|| Stmt::new(StmtKind::Label(next), None));
    body.splice(i..=back, label.into_iter().chain([looped]));
    true
}

/// `B: 本体…; if (c) goto B;` → `do { 本体… } while (c);`。
fn do_while(body: &mut Vec<Stmt>, i: usize, counts: &mut HashMap<Label, usize>) -> bool {
    let StmtKind::Label(label) = body[i].kind else { return false };
    if counts.get(&label).copied().unwrap_or(0) != 1 {
        return false;
    }
    let Some(back) = (i + 1..body.len()).find(|&k| is_branch_to(&body[k], label)) else { return false };
    if !closed(&body[i + 1..back], counts) {
        return false;
    }
    let StmtKind::If { condition, .. } = body[back].kind.clone() else { return false };
    let il = body[back].il;
    let exit = body.get(back + 1).and_then(|s| if let StmtKind::Label(l) = s.kind { Some(l) } else { None });
    let mut inner: Vec<Stmt> = body[i + 1..back].to_vec();
    decrement(counts, label);
    to_break_continue(&mut inner, exit, None, counts);
    body.splice(i..=back, [Stmt::new(StmtKind::DoWhile { body: inner, condition }, il)]);
    true
}

/// `if (a) goto L; [range] L:` の range に同じラベルへの `if (b) goto L;` があり、range が return か throw で終わるなら、
/// 内側を先に組む（`if (a) goto L; if (b) goto L; S…; return; L:` は、Roslyn の Release の `if (a && b) { S…; return; }`。
/// 外側を先に組むと、内側の goto が外のラベルへ飛ぶ形で残る）。ほかの形は今までどおり外側から組む。分岐とラベルだけの
/// 並び（文字の switch の二分探索）や、値にする `&&`（`… s = c; goto E; F: s = false;`）は、外側から組んだ形を `sugar`
/// が switch や `&&` に戻すので、崩さない。
fn defer_to_inner(range: &[Stmt], label: Label) -> bool {
    let returns = range.last().is_some_and(|s| matches!(s.kind, StmtKind::Return(_) | StmtKind::Throw(_)));
    returns && range.iter().any(|s| is_branch_to(s, label))
}

/// `if (c) goto label;` か。
fn is_branch_to(stmt: &Stmt, label: Label) -> bool {
    matches!(&stmt.kind, StmtKind::If { then, otherwise, .. } if otherwise.is_empty() && matches!(then.as_slice(), [Stmt { kind: StmtKind::Goto(l), .. }] if *l == label))
}

/// ループの本体の終わりの `continue;`（何もしない）を消す。終わりの文が try か if なら、その中の終わりも（内側の try を
/// 抜ける `leave` が、外のループの条件へ直に飛ぶ形。残すと、内側の foreach が戻らない。コーパスで見つけた）。try を
/// 抜けると finally が動くのは、continue でも、落ちて抜けても同じ。
fn remove_trailing_continue(body: &mut Vec<Stmt>) {
    match body.last_mut().map(|s| &mut s.kind) {
        Some(StmtKind::Continue) => {
            body.pop();
        }
        Some(StmtKind::Try { body: inner, catches, .. }) => {
            remove_trailing_continue(inner);
            catches.iter_mut().for_each(|c| remove_trailing_continue(&mut c.body));
        }
        Some(StmtKind::If { then, otherwise, .. }) => {
            remove_trailing_continue(then);
            remove_trailing_continue(otherwise);
        }
        _ => {}
    }
}

/// ループの本体の中で、`to_break_continue` が continue にする `goto label` の数（たどる所も同じ）。
fn continues_to(body: &[Stmt], label: Label) -> usize {
    let looping = unformed_loops(body);
    body.iter()
        .zip(looping)
        .filter(|(_, looping)| !looping)
        .map(|(stmt, _)| match &stmt.kind {
            StmtKind::Goto(l) if *l == label => 1,
            StmtKind::Try { body, catches, .. } => continues_to(body, label) + catches.iter().map(|c| continues_to(&c.body, label)).sum::<usize>(),
            StmtKind::If { then, otherwise, .. } => continues_to(then, label) + continues_to(otherwise, label),
            _ => 0,
        })
        .sum()
}

/// まだ平らなままの内側のループ（後ろの文から戻るラベルと、その文の間）に入る文。ここの goto を外のループの break や
/// continue にすると、あとで内側のループを組んだときに、内側のものになる（流れが変わる）。
fn unformed_loops(body: &[Stmt]) -> Vec<bool> {
    let mut looping = vec![false; body.len()];
    for (start, stmt) in body.iter().enumerate() {
        let StmtKind::Label(label) = stmt.kind else { continue };
        if let Some(end) = (start + 1..body.len()).rev().find(|&k| label_counts(std::slice::from_ref(&body[k])).contains_key(&label)) {
            looping[start..=end].fill(true);
        }
    }
    looping
}

/// ループの本体の、出口への goto を break に、条件への goto を continue にする（内側のループの中は除く）。
fn to_break_continue(body: &mut [Stmt], exit: Option<Label>, next: Option<Label>, counts: &mut HashMap<Label, usize>) {
    let looping = unformed_loops(body);
    for (stmt, _) in body.iter_mut().zip(looping).filter(|(_, looping)| !looping) {
        match stmt.kind {
            StmtKind::Goto(label) if Some(label) == exit => {
                decrement(counts, label);
                stmt.kind = StmtKind::Break;
            }
            StmtKind::Goto(label) if Some(label) == next => {
                decrement(counts, label);
                stmt.kind = StmtKind::Continue;
            }
            StmtKind::While { .. } | StmtKind::DoWhile { .. } => {}
            // try の中からの break / continue は C# で書けるが、finally の中からは書けない。
            StmtKind::Try { ref mut body, ref mut catches, .. } => {
                to_break_continue(body, exit, next, counts);
                for catch in catches {
                    to_break_continue(&mut catch.body, exit, next, counts);
                }
            }
            StmtKind::If { ref mut then, ref mut otherwise, .. } => {
                to_break_continue(then, exit, next, counts);
                to_break_continue(otherwise, exit, next, counts);
            }
            _ => {}
        }
    }
}

/// 飛ばれていないラベル（`counts` が 0 か、無いもの）を消す。
pub(super) fn remove_unused_labels(body: &mut Vec<Stmt>, counts: &HashMap<Label, usize>) {
    body.retain(|s| !matches!(s.kind, StmtKind::Label(l) if counts.get(&l).copied().unwrap_or(0) == 0));
    for stmt in body.iter_mut() {
        for inner in stmt.blocks_mut() {
            remove_unused_labels(inner, counts);
        }
    }
}

/// Debug ビルドの `while (true)` の条件（`V = true; goto B;`。V は読まれない）の、代入を消す。
fn remove_constant_conditions(body: &mut Vec<Stmt>) {
    let reads = local_reads(body);
    fn walk(block: &mut Vec<Stmt>, reads: &HashMap<u16, usize>) {
        for stmt in block.iter_mut() {
            for inner in stmt.blocks_mut() {
                walk(inner, reads);
            }
        }
        for i in (0..block.len().saturating_sub(1)).rev() {
            let constant = matches!(&block[i].kind, StmtKind::Assign(Expr::Local(l), Expr::Bool(true) | Expr::Int(1)) if !reads.contains_key(l));
            let back = matches!(block[i + 1].kind, StmtKind::Goto(label) if block[..i].iter().any(|s| s.kind == StmtKind::Label(label)));
            if constant && back {
                let removed = block.remove(i);
                let mut merged = Stmt::new(block[i].kind.clone(), removed.il);
                merged.absorb(&removed);
                merged.absorb(&block[i]);
                block[i] = merged;
            }
        }
    }
    walk(body, &reads);
}

/// Debug ビルドの形 `V = 条件; if (V) …`（V はここでしか読まない）を、`if (条件) …` にする。
fn inline_condition_temps(body: &mut Vec<Stmt>) {
    let reads = local_reads(body);
    inline_in(body, &reads);
}

fn inline_in(body: &mut Vec<Stmt>, reads: &HashMap<u16, usize>) {
    for stmt in body.iter_mut() {
        for inner in stmt.blocks_mut() {
            inline_in(inner, reads);
        }
    }
    let mut removed = Vec::new();
    for i in 0..body.len().saturating_sub(1) {
        let StmtKind::Assign(Expr::Local(local), value) = &body[i].kind else { continue };
        if reads.get(local).copied().unwrap_or(0) != 1 {
            continue;
        }
        let (local, value) = (*local, value.clone());
        let replaced = match &mut body[i + 1].kind {
            StmtKind::If { condition, .. } | StmtKind::While { condition, .. } => replace_local(condition, local, &value),
            // Debug ビルドの `V = 式; return V;`。
            StmtKind::Return(Some(returned)) if *returned == Expr::Local(local) => {
                *returned = value.clone();
                true
            }
            _ => false,
        };
        if replaced {
            // 系列点は、条件の評価が始まる代入の側の位置にし、if の側の点もまとめて残す。
            let assignment = body[i].clone();
            let mut merged = Stmt::new(body[i + 1].kind.clone(), assignment.il);
            merged.absorb(&assignment);
            merged.absorb(&body[i + 1]);
            body[i + 1] = merged;
            removed.push(i);
        }
    }
    for i in removed.into_iter().rev() {
        body.remove(i);
    }
}
/// 条件の中の `Local(local)` を `value` に置き換える（1 つだけ）。
fn replace_local(condition: &mut Expr, local: u16, value: &Expr) -> bool {
    match condition {
        Expr::Local(l) if *l == local => {
            *condition = value.clone();
            true
        }
        Expr::Not(inner) => {
            if replace_local(inner, local, value) {
                *condition = negate((**inner).clone());
                true
            } else {
                false
            }
        }
        Expr::Compare(_, a, b) => replace_local(a, local, value) || replace_local(b, local, value),
        _ => false,
    }
}

/// 書き方を戻したあとの本体が、C# の規則を満たすか: goto は外側（か同じ）のブロックのラベルへだけ飛び、switch の節は
/// 次の節へ流れ落ちない（CS0159、CS8070、CS0163）。
/// `L: try { L: … goto L; }`（try の前と、try の頭の両方に付いたラベル）の、前のほうを消す（CS0158）。前のほうへ飛ぶ goto が
/// try の外に無いとき。
pub fn remove_shadowed_labels(body: &mut Vec<Stmt>) {
    let counts = super::ast::label_counts(body);
    remove_shadowed_in(body, &counts);
}

fn remove_shadowed_in(block: &mut Vec<Stmt>, counts: &std::collections::HashMap<super::ast::Label, usize>) {
    for i in (0..block.len().saturating_sub(1)).rev() {
        let StmtKind::Label(label) = block[i].kind else { continue };
        let StmtKind::Try { body, .. } = &block[i + 1].kind else { continue };
        let inside = matches!(body.first().map(|s| &s.kind), Some(StmtKind::Label(l)) if *l == label);
        if inside && counts.get(&label).copied().unwrap_or(0) == super::ast::goto_count(std::slice::from_ref(&block[i + 1]), label) {
            let removed = block.remove(i);
            block[i].absorb(&removed);
        }
    }
    for stmt in block {
        for inner in stmt.blocks_mut() {
            remove_shadowed_in(inner, counts);
        }
    }
}

pub(super) fn check_written(body: &[Stmt]) -> Result<(), String> {
    check_gotos(body, &mut Vec::new())?;
    let mut falls = false;
    super::ast::visit(body, &mut |s| {
        if let StmtKind::SwitchBlock { sections, .. } = &s.kind {
            falls |= sections.iter().any(|section| !section.body.last().is_some_and(|last| matches!(last.kind, StmtKind::Return(_) | StmtKind::Throw(_) | StmtKind::Goto(_) | StmtKind::Break | StmtKind::Continue) || last.ends_flow()));
        }
    });
    if falls {
        return Err(tr!("A switch section falls through to the next one"));
    }
    Ok(())
}

/// 残った goto が、外側（か同じ）のブロックのラベルへ飛んでいるか。`scopes` は外側から順の、見えるラベル。
fn check_gotos(body: &[Stmt], scopes: &mut Vec<HashSet<Label>>) -> Result<(), String> {
    let here: HashSet<Label> = body.iter().filter_map(|s| if let StmtKind::Label(l) = s.kind { Some(l) } else { None }).collect();
    scopes.push(here);
    let visible = |label: &Label, scopes: &Vec<HashSet<Label>>| scopes.iter().any(|s| s.contains(label));
    for stmt in body {
        match &stmt.kind {
            StmtKind::Goto(label) if !visible(label, scopes) => {
                scopes.pop();
                return Err(tr!("The goto to {label} cannot be written under C# rules", label = format!("IL_{label:04x}")));
            }
            StmtKind::Switch { targets, .. } if targets.iter().any(|l| !visible(l, scopes)) => {
                scopes.pop();
                return Err(tr!("The switch targets cannot be written under C# rules"));
            }
            _ => {}
        }
        for inner in stmt.blocks() {
            if let Err(e) = check_gotos(inner, scopes) {
                scopes.pop();
                return Err(e);
            }
        }
    }
    scopes.pop();
    Ok(())
}

/// 一度も読まれない一時変数への代入（値に副作用が無いもの）を消す。
fn remove_dead_temps(body: &mut Vec<Stmt>) {
    remove_dead_in(body, &temp_reads(body));
}
fn remove_dead_in(body: &mut Vec<Stmt>, reads: &HashSet<u32>) {
    body.retain(|s| !matches!(&s.kind, StmtKind::Assign(Expr::Temp(t), value) if !reads.contains(t) && value.is_simple()));
    for stmt in body.iter_mut() {
        for inner in stmt.blocks_mut() {
            remove_dead_in(inner, reads);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(kind: StmtKind) -> Stmt {
        Stmt::new(kind, None)
    }

    #[test]
    fn written_bodies_must_follow_the_csharp_rules() {
        use super::super::ast::{Case, Section};
        let section = |body: Vec<Stmt>| Section { cases: vec![Case::Int(1)], default: false, body };
        let switch = |body: Vec<Stmt>| vec![s(StmtKind::SwitchBlock { value: Expr::Local(0), sections: vec![section(body)], ty: None })];
        assert!(check_written(&switch(vec![s(StmtKind::Break)])).is_ok());
        assert!(check_written(&switch(vec![s(StmtKind::Expr(Expr::Local(1)))])).is_err(), "次の節へ流れ落ちる");
        let inner_label = vec![s(StmtKind::Goto(7)), s(StmtKind::If { condition: Expr::Local(0), then: vec![s(StmtKind::Label(7))], otherwise: Vec::new() })];
        assert!(check_written(&inner_label).is_err(), "内側のブロックのラベルへは飛べない");
    }
    fn call(name: &str) -> Stmt {
        s(StmtKind::Assign(Expr::Literal(name.into()), Expr::Int(1)))
    }

    fn branch(condition: Expr, label: Label) -> Stmt {
        s(StmtKind::If { condition, then: vec![s(StmtKind::Goto(label))], otherwise: Vec::new() })
    }

    #[test]
    fn a_forward_branch_over_statements_becomes_if() {
        // if (x) goto 10; a; 10: b
        let mut body = vec![branch(Expr::Local(0), 10), call("a"), s(StmtKind::Label(10)), call("b")];
        structure(&mut body).unwrap();
        assert_eq!(body.len(), 2);
        let StmtKind::If { condition, then, otherwise } = &body[0].kind else { panic!("{body:?}") };
        assert_eq!(*condition, Expr::Not(Box::new(Expr::Local(0))));
        assert_eq!(then.len(), 1);
        assert!(otherwise.is_empty());
    }

    /// Roslyn の Release の形: `if (a) goto C; if (b) goto C; s; return; B: 本体; C: if (c) goto B; 後`。
    /// → `if (!a) { if (!b) { s; return; } } C: while (c) { 本体 } 後`（`&&` にまとめるのは書き方の段）。
    #[test]
    fn the_release_shape_without_a_goto_into_the_loop_becomes_while() {
        let ret = s(StmtKind::Return(None));
        let mut body = vec![branch(Expr::Local(0), 20), branch(Expr::Local(1), 20), call("s"), ret, s(StmtKind::Label(10)), call("body"), s(StmtKind::Label(20)), branch(Expr::Local(2), 10), call("after")];
        structure(&mut body).unwrap();
        let kinds: Vec<&StmtKind> = body.iter().map(|s| &s.kind).collect();
        let [StmtKind::If { condition, then, otherwise }, StmtKind::While { condition: looped, .. }, StmtKind::Assign(..)] = kinds[..] else { panic!("{body:?}") };
        assert_eq!(*condition, Expr::Not(Box::new(Expr::Local(0))));
        assert_eq!(*looped, Expr::Local(2));
        assert!(otherwise.is_empty());
        let [Stmt { kind: StmtKind::If { condition: inner, then: inner_then, .. }, .. }] = then.as_slice() else { panic!("{then:?}") };
        assert_eq!(*inner, Expr::Not(Box::new(Expr::Local(1))));
        assert_eq!(inner_then.len(), 2, "goto が残らない");
    }

    #[test]
    fn the_compilers_while_shape_becomes_while() {
        // goto 20; 10: a; 20: if (x) goto 10; b
        let mut body = vec![s(StmtKind::Goto(20)), s(StmtKind::Label(10)), call("a"), s(StmtKind::Label(20)), branch(Expr::Local(0), 10), call("b")];
        structure(&mut body).unwrap();
        let StmtKind::While { condition, body: inner } = &body[0].kind else { panic!("{body:?}") };
        assert_eq!(*condition, Expr::Local(0));
        assert_eq!(inner.len(), 1);
        assert_eq!(body.len(), 2);
    }

    #[test]
    fn a_backward_branch_becomes_do_while_and_its_exit_becomes_break() {
        // 10: if (y) goto 30; a; if (x) goto 10; 30: b
        let mut body = vec![s(StmtKind::Label(10)), branch(Expr::Local(1), 30), call("a"), branch(Expr::Local(0), 10), s(StmtKind::Label(30)), call("b")];
        structure(&mut body).unwrap();
        let StmtKind::DoWhile { body: inner, .. } = &body[0].kind else { panic!("{body:?}") };
        let StmtKind::If { then, .. } = &inner[0].kind else { panic!("{inner:?}") };
        assert_eq!(then[0].kind, StmtKind::Break);
    }

    #[test]
    fn a_jump_into_a_block_from_outside_stays_a_goto() {
        // if (x) goto 20; a; 10: b; 20: c; goto 10;（10 へは外から飛ぶので、if にまとめない）
        let mut body = vec![branch(Expr::Local(0), 20), call("a"), s(StmtKind::Label(10)), call("b"), s(StmtKind::Label(20)), call("c"), s(StmtKind::Goto(10))];
        structure(&mut body).unwrap();
        assert!(matches!(body[0].kind, StmtKind::If { ref then, .. } if matches!(then[0].kind, StmtKind::Goto(20))));
    }

    #[test]
    fn a_goto_into_a_nested_block_is_rejected() {
        // { 10: a } の外から goto 10
        let inner = vec![s(StmtKind::Label(10)), call("a")];
        let mut body = vec![s(StmtKind::Goto(10)), s(StmtKind::Try { body: inner, catches: Vec::new(), finally: Some(Vec::new()), fault: None })];
        assert!(structure(&mut body).is_err());
    }

    #[test]
    fn debug_condition_temps_are_inlined() {
        // V0 = x < 3; if (V0) goto 10; a; 10:
        let condition = Expr::Compare(super::super::ast::CmpOp::Lt, Box::new(Expr::Local(1)), Box::new(Expr::Int(3)));
        let mut body = vec![s(StmtKind::Assign(Expr::Local(0), condition.clone())), branch(Expr::Local(0), 10), call("a"), s(StmtKind::Label(10))];
        structure(&mut body).unwrap();
        let StmtKind::If { condition: inlined, .. } = &body[0].kind else { panic!("{body:?}") };
        assert_eq!(*inlined, Expr::Not(Box::new(condition)));
    }
}
