//! 捕まえた変数の宣言を、その寿命（`closures::Scope`）に合う所に置く。
//!
//! ループの中で作る表示用のクラスの変数は、回るたびに別のもの。最初の代入がブロックの直下に無いもの（`out`、try や if の中）も、
//! そのループの本体の中で宣言する（外で宣言すると、すべての回のラムダが 1 つの変数を共有する）。逆に、ループの外で作るものは、
//! 使う所がループの中だけでも、その中では宣言しない（回ごとに別の変数になる）。

use super::*;
use crate::debugger::decompile::ast::offsets;

/// 使うのが、寿命より内側のループの中だけの変数。最初の代入にまとめると寿命が縮むので、`declare_at_first_assignment` から外す。
pub(super) fn narrower_than_scope(context: &Context, body: &[Stmt]) -> HashSet<u16> {
    let mut found = HashSet::new();
    for scope in context.scopes {
        let Some(home) = home_of(body, &scope.loop_body) else { continue };
        for &local in &scope.locals {
            let total = plain_uses(body, local);
            let in_inner_loop = |block: &[Stmt]| {
                let mut inner = false;
                visit(block, &mut |s| inner |= s.is_loop() && s.blocks().iter().any(|b| total > 0 && plain_uses(b, local) == total));
                inner
            };
            if in_inner_loop(home) {
                found.insert(local);
            }
        }
    }
    found
}

/// ループの中の変数で、まだ宣言していないものを、そのループの本体の中で宣言する。
pub fn declare_in_loops(context: &Context, body: &mut [Stmt], applied: &mut Applied) {
    for scope in context.scopes.iter().filter(|s| !s.loop_body.is_empty()) {
        for &local in &scope.locals {
            if applied.declared.contains(&local) {
                continue;
            }
            let total = plain_uses(body, local);
            condition_into_body(body, &scope.loop_body, local);
            let Some(home) = home_mut(body, &scope.loop_body) else { continue };
            // ループの外でも使う変数は、本体の中では宣言できない。
            let uses = all_uses(context, home, local);
            if plain_uses(home, local) != total || uses == 0 {
                continue;
            }
            let block = innermost(home, &|b| all_uses(context, b, local) == uses);
            let first = (0..block.len()).find(|&i| all_uses(context, &block[i..=i], local) > 0).unwrap_or(0);
            let variable = Expr::Local(local);
            let labels = any_stmt(block, |s| matches!(s.kind, StmtKind::Label(_)));
            match &block[first].kind {
                StmtKind::Assign(target, value) if *target == variable && (!labels || first == 0) && !mentions(value, &variable) => block[first].kind = StmtKind::Declare { local, value: value.clone() },
                // ラベルのあるブロックでは、頭で宣言する（goto が宣言を飛び越さないように。ラベルのすぐあとには宣言を書けない）。
                _ => block.insert(if labels { 0 } else { first }, Stmt::new(StmtKind::Declare { local, value: Expr::Default(context.local_types[local as usize].clone()) }, None)),
            }
            applied.declared.insert(local);
        }
    }
}

/// ループの条件でも使う変数（`while (F(out var x))`、`do { … } while (x != null);`）は、条件を本体の中へ移す
/// （`while (true) { T x; if (!条件) break; … }`）。
fn condition_into_body(body: &mut [Stmt], loop_body: &[u32], local: u16) {
    let Some(path) = path_to_loop(body, &loop_body.iter().copied().collect()) else { return };
    let Some((&(last, _), outer)) = path.split_last() else { return };
    let Some(stmt) = stmt_at(body, outer, last) else { return };
    let uses = |e: &Expr| {
        let mut found = false;
        e.walk(&mut |x| found |= *x == Expr::Local(local));
        found
    };
    let leave = |condition: &Expr, il: Option<u32>| Stmt::new(StmtKind::If { condition: negate(condition.clone()), then: vec![Stmt::new(StmtKind::Break, None)], otherwise: Vec::new() }, il);
    match &mut stmt.kind {
        StmtKind::While { condition, body: inner } | StmtKind::For { condition, body: inner, .. } if uses(condition) => {
            inner.insert(0, leave(condition, None));
            *condition = Expr::Bool(true);
        }
        // continue は条件へ進むので、あるときは移せない。
        StmtKind::DoWhile { condition, body: inner } if uses(condition) && !has_continue(inner) => {
            let mut inner = std::mem::take(inner);
            inner.push(leave(condition, stmt.il));
            stmt.kind = StmtKind::While { condition: Expr::Bool(true), body: inner };
        }
        _ => {}
    }
}

fn stmt_at<'a>(body: &'a mut [Stmt], path: &[(usize, usize)], last: usize) -> Option<&'a mut Stmt> {
    match path.split_first() {
        None => body.get_mut(last),
        Some((&(i, k), rest)) => stmt_at(body[i].blocks_mut().swap_remove(k), rest, last),
    }
}

/// 本体に出てくる数（ラムダの中は数えない）。
fn plain_uses(body: &[Stmt], local: u16) -> usize {
    let mut uses = 0;
    for_each_local(body, &mut |l| uses += (l == local) as usize);
    uses
}

/// 本体に出てくる数と、それを使うラムダやローカル関数を作る・呼ぶ数。
fn all_uses(context: &Context, body: &[Stmt], local: u16) -> usize {
    let mut uses = plain_uses(body, local);
    for (_, methods) in context.readers.iter().filter(|(captured, _)| captured.contains(&local)) {
        visit_expressions(body, &mut |e| {
            if let Expr::Call { method, .. } | Expr::NewDelegate { method, .. } = e {
                uses += context.names.method_definition(*method).is_some_and(|row| methods.contains(&row)) as usize;
            }
        });
    }
    uses
}

/// IL オフセットの並び `wanted` といちばんよく合うループの本体（同じなら内側）までの道（文の添字とブロックの添字）。内側の for の
/// 増分は本体の外（for の文）へ移っているので、含む数だけで選ぶと外側のループになる。
fn path_to_loop(body: &[Stmt], wanted: &HashSet<u32>) -> Option<Vec<(usize, usize)>> {
    fn walk(block: &[Stmt], wanted: &HashSet<u32>, path: &mut Vec<(usize, usize)>, best: &mut (Option<i64>, Vec<(usize, usize)>)) {
        for (i, stmt) in block.iter().enumerate() {
            for (k, inner) in stmt.blocks().into_iter().enumerate() {
                path.push((i, k));
                if stmt.is_loop() {
                    let found: HashSet<u32> = offsets(inner).into_iter().collect();
                    let hits = found.intersection(wanted).count() as i64;
                    let score = 2 * hits - found.len() as i64;
                    if hits > 0 && best.0.is_none_or(|b| score >= b) {
                        *best = (Some(score), path.clone());
                    }
                }
                walk(inner, wanted, path, best);
                path.pop();
            }
        }
    }
    let mut best = (None, Vec::new());
    walk(body, wanted, &mut Vec::new(), &mut best);
    best.0.map(|_| best.1)
}

/// 寿命のブロック: ループの本体。ループの外で作るなら、本体の全体。
fn home_of<'a>(body: &'a [Stmt], loop_body: &[u32]) -> Option<&'a [Stmt]> {
    if loop_body.is_empty() {
        return Some(body);
    }
    let path = path_to_loop(body, &loop_body.iter().copied().collect())?;
    Some(path.into_iter().fold(body, |block, (i, k)| block[i].blocks()[k]))
}

fn home_mut<'a>(body: &'a mut [Stmt], loop_body: &[u32]) -> Option<&'a mut Vec<Stmt>> {
    let path = path_to_loop(body, &loop_body.iter().copied().collect())?;
    let mut path = path.into_iter();
    let (i, k) = path.next()?;
    let first = body[i].blocks_mut().swap_remove(k);
    Some(path.fold(first, |block, (i, k)| block[i].blocks_mut().swap_remove(k)))
}

/// 条件に合う、いちばん内側のブロック（ループの中へは入らない）。
fn innermost<'a>(block: &'a mut Vec<Stmt>, holds: &dyn Fn(&[Stmt]) -> bool) -> &'a mut Vec<Stmt> {
    let mut at = None;
    for (i, stmt) in block.iter().enumerate().filter(|(_, s)| !s.is_loop()) {
        if let Some(k) = stmt.blocks().iter().position(|b| holds(b)) {
            at = Some((i, k));
        }
    }
    match at {
        Some((i, k)) => innermost(block[i].blocks_mut().swap_remove(k), holds),
        None => block,
    }
}
