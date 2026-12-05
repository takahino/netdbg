//! `fixed` 文の本体。組み立て（`build::fixed`）は `fixed` の頭だけを、本体の空の `StmtKind::Fixed` にする。制御構造を
//! 組んだあとで、同じブロックの中の、頭から後片付けの代入（`pinned = null`）までの文を本体にする。
//!
//! - 本体から return や break で抜ける道には、後片付けが無い（C# のコンパイラが書かない）。後片付けが同じブロックに
//!   無ければ、ブロックの終わりまでを本体にする（固定する間が長くなるだけで、意味は同じ）。
//! - try の中の `fixed` は、後片付けが finally になる（`try { 頭; 本体 } finally { pinned = null; }`）。この try は
//!   `fixed` そのものに戻す。
//! - 一つの `fixed` に宣言が二つあると、後片付けが入れ子にならない（`a, b, a の片付け, b の片付け`）。前から本体を
//!   取るので、`fixed (a) { fixed (b) { … } }` になる。残った後片付けは消す。
//!
//! pinned のローカル変数が文の中に残れば（知らない形の `fixed`）、C# に戻さない。

use super::ast::{visit, visit_expressions, Expr, Stmt, StmtKind};
use super::sig::Ty;

pub(super) fn form(body: &mut Vec<Stmt>, locals: &[Ty]) -> Result<(), String> {
    let pinned = |local: u16| matches!(locals.get(local as usize), Some(Ty::Pinned(_)));
    let mut any = false;
    visit(body, &mut |s| any |= matches!(s.kind, StmtKind::Fixed { .. }));
    if any {
        take_bodies(body);
        collapse_finally(body, &pinned);
        remove_unpins(body, &pinned);
    }
    let mut left = false;
    visit_expressions(body, &mut |e| left |= matches!(e, Expr::Local(l) if pinned(*l)));
    if left {
        return Err(tr!("{name} cannot be turned back into C# yet", name = "fixed"));
    }
    if any {
        // 本体にしたブロックの中のラベルへ、外から飛ぶ goto があれば、C# では書けない。
        super::structure::check_written(body)?;
    }
    Ok(())
}

fn is_unpin(stmt: &Stmt, pinned: u16) -> bool {
    matches!(&stmt.kind, StmtKind::Assign(Expr::Local(l), Expr::Null) if *l == pinned)
}

/// ブロックごとに、`fixed` の頭へ、後片付けまでの文を本体として入れる。
fn take_bodies(block: &mut Vec<Stmt>) {
    for stmt in block.iter_mut() {
        stmt.for_each_block_mut(&mut |inner| take_bodies(inner));
    }
    take_bodies_here(block);
}

/// 同じ階層の頭に、本体を入れる（入れ子のブロックはもう済んでいる。取った本体の中の頭は、その本体で続ける）。
fn take_bodies_here(block: &mut Vec<Stmt>) {
    let mut i = 0;
    while i < block.len() {
        if let StmtKind::Fixed { pinned, body, .. } = &block[i].kind {
            if body.is_empty() {
                let pinned = *pinned;
                let end = block[i + 1..].iter().position(|s| is_unpin(s, pinned)).map_or(block.len(), |p| i + 1 + p);
                let mut taken: Vec<Stmt> = block.drain(i + 1..end).collect();
                // 後片付けの系列点は、fixed の頭にまとめる。
                if i + 1 < block.len() && is_unpin(&block[i + 1], pinned) {
                    let unpin = block.remove(i + 1);
                    block[i].absorb(&unpin);
                }
                take_bodies_here(&mut taken);
                if let StmtKind::Fixed { body, .. } = &mut block[i].kind {
                    *body = taken;
                }
            }
        }
        i += 1;
    }
}

/// `try { fixed … } finally { pinned = null; }`（catch の無いもの）は、`fixed` そのもの。
fn collapse_finally(block: &mut [Stmt], pinned: &impl Fn(u16) -> bool) {
    for stmt in block.iter_mut() {
        stmt.for_each_block_mut(&mut |inner| collapse_finally(inner, pinned));
        let StmtKind::Try { body, catches, finally: Some(finally), fault: None } = &stmt.kind else { continue };
        let only_unpins = !finally.is_empty() && finally.iter().all(|s| matches!(&s.kind, StmtKind::Assign(Expr::Local(l), Expr::Null) if pinned(*l)));
        let fixed = matches!(body.as_slice(), [Stmt { kind: StmtKind::Fixed { pinned: p, .. }, .. }] if finally.iter().any(|s| is_unpin(s, *p)));
        if catches.is_empty() && only_unpins && fixed {
            let StmtKind::Try { body, finally: Some(finally), .. } = std::mem::replace(&mut stmt.kind, StmtKind::Break) else { continue };
            let mut inner = body.into_iter().next().unwrap_or_else(|| Stmt::new(StmtKind::Break, None));
            inner.absorb(stmt);
            for unpin in &finally {
                inner.absorb(unpin);
            }
            *stmt = inner;
        }
    }
}

/// 対にならなかった後片付け（宣言が二つの `fixed` の外側に残ったもの）を消す。
fn remove_unpins(block: &mut Vec<Stmt>, pinned: &impl Fn(u16) -> bool) {
    block.retain(|s| !matches!(&s.kind, StmtKind::Assign(Expr::Local(l), Expr::Null) if pinned(*l)));
    for stmt in block.iter_mut() {
        stmt.for_each_block_mut(&mut |inner| remove_unpins(inner, pinned));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(kind: StmtKind) -> Stmt {
        Stmt::new(kind, None)
    }

    fn header(local: u16, pinned: u16) -> Stmt {
        s(StmtKind::Fixed { local, pinned, init: Expr::Arg(0), body: Vec::new() })
    }

    fn unpin(pinned: u16) -> Stmt {
        s(StmtKind::Assign(Expr::Local(pinned), Expr::Null))
    }

    fn work(n: i64) -> Stmt {
        s(StmtKind::Expr(Expr::Int(n)))
    }

    fn locals() -> Vec<Ty> {
        vec![Ty::Pointer(Box::new(Ty::I4)), Ty::Pinned(Box::new(Ty::SzArray(Box::new(Ty::I4)))), Ty::Pointer(Box::new(Ty::I4)), Ty::Pinned(Box::new(Ty::ByRef(Box::new(Ty::I4))))]
    }

    #[test]
    fn body_runs_to_the_unpin() {
        let mut body = vec![work(1), header(0, 1), work(2), work(3), unpin(1), work(4)];
        form(&mut body, &locals()).unwrap();
        assert_eq!(body.len(), 3);
        let StmtKind::Fixed { body: inner, .. } = &body[1].kind else { panic!("{body:?}") };
        assert_eq!(inner, &vec![work(2), work(3)]);
        assert_eq!(body[2], work(4));
    }

    #[test]
    fn missing_unpin_takes_the_rest_of_the_block() {
        // 本体が return で終わると、後片付けが無い。
        let mut body = vec![header(0, 1), work(2), s(StmtKind::Return(None))];
        form(&mut body, &locals()).unwrap();
        let [Stmt { kind: StmtKind::Fixed { body: inner, .. }, .. }] = body.as_slice() else { panic!("{body:?}") };
        assert_eq!(inner.len(), 2);
    }

    #[test]
    fn overlapping_unpins_nest() {
        // fixed (int* a = x, b = y) { 2 }: 頭 a、頭 b、本体、a の片付け、b の片付け。
        let mut body = vec![header(0, 1), header(2, 3), work(2), unpin(1), unpin(3), work(5)];
        form(&mut body, &locals()).unwrap();
        assert_eq!(body.len(), 2);
        let StmtKind::Fixed { body: outer, .. } = &body[0].kind else { panic!("{body:?}") };
        let [Stmt { kind: StmtKind::Fixed { body: inner, .. }, .. }] = outer.as_slice() else { panic!("{outer:?}") };
        assert_eq!(inner, &vec![work(2)]);
    }

    #[test]
    fn finally_cleanup_becomes_the_fixed() {
        let try_ = s(StmtKind::Try { body: vec![header(0, 1), work(2)], catches: Vec::new(), finally: Some(vec![unpin(1)]), fault: None });
        let mut body = vec![try_];
        form(&mut body, &locals()).unwrap();
        let [Stmt { kind: StmtKind::Fixed { body: inner, .. }, .. }] = body.as_slice() else { panic!("{body:?}") };
        assert_eq!(inner, &vec![work(2)]);
    }

    #[test]
    fn unknown_shapes_are_refused() {
        // 頭にならなかった pinned のローカル変数が残る。
        let mut body = vec![s(StmtKind::Assign(Expr::Local(1), Expr::Arg(0))), work(2), unpin(1)];
        assert!(form(&mut body, &locals()).is_err());
    }
}
