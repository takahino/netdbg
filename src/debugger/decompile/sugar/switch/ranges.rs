//! 範囲で分ける switch（`x switch { <= 90 => …, <= 180 => …, 255 => … }`、`case >= 'A' and <= 'F':`）。
//!
//! C# のコンパイラは、関係パターンの switch を、同じ値を定数と比べる if の木にする（`if (v > 90) { if (v <= 180) goto A;
//! if (v == 255) goto B; goto D; } 中身1; A: …`）。木をたどって、葉（goto の行き先か、木のうしろへ落ちる所）ごとに、そこへ
//! 着く値の範囲を求める。葉の範囲は互いに重ならないので、どの順に case を並べても同じ動きになる。最後の else の行き先を
//! default にする。

use super::*;

/// 値の集まり（両端を含む区間の、重ならない並び）。
type Set = Vec<(i64, i64)>;

fn full() -> Set {
    vec![(i64::MIN, i64::MAX)]
}

fn intersect(a: &Set, b: &Set) -> Set {
    let mut out = Vec::new();
    for &(a0, a1) in a {
        for &(b0, b1) in b {
            let (lo, hi) = (a0.max(b0), a1.min(b1));
            if lo <= hi {
                out.push((lo, hi));
            }
        }
    }
    out.sort_unstable();
    out
}

fn union(a: &Set, b: &Set) -> Set {
    let mut all: Set = a.iter().chain(b).copied().collect();
    all.sort_unstable();
    let mut out: Set = Vec::new();
    for (lo, hi) in all {
        match out.last_mut() {
            Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
            _ => out.push((lo, hi)),
        }
    }
    out
}

/// `v op k` を満たす値。
fn satisfying(op: CmpOp, k: i64) -> Option<Set> {
    Some(match op {
        CmpOp::Eq => vec![(k, k)],
        CmpOp::Ne => {
            let mut set = Vec::new();
            if k > i64::MIN {
                set.push((i64::MIN, k - 1));
            }
            if k < i64::MAX {
                set.push((k + 1, i64::MAX));
            }
            set
        }
        CmpOp::Lt => vec![(i64::MIN, k.checked_sub(1)?)],
        CmpOp::Le => vec![(i64::MIN, k)],
        CmpOp::Gt => vec![(k.checked_add(1)?, i64::MAX)],
        CmpOp::Ge => vec![(k, i64::MAX)],
    })
}

/// 比べる向きを入れ替える（`k < v` は `v > k`）。
fn flipped(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
        other => other,
    }
}

/// 条件が `value` と整数（か文字）の定数の比較なら、満たす値と満たさない値。比べた定数の型も。
fn split(condition: &Expr, value: &Expr) -> Option<(Set, Set, Option<Ty>, bool)> {
    let (condition, negated) = match condition {
        Expr::Not(inner) => (inner.as_ref(), true),
        other => (other, false),
    };
    let Expr::Compare(op, left, right) = condition else { return None };
    let (op, constant) = if **left == *value {
        (*op, right.as_ref())
    } else if **right == *value {
        (flipped(*op), left.as_ref())
    } else {
        return None;
    };
    let (case, ty) = case_value(constant)?;
    let k = match case {
        Case::Int(k) => k,
        Case::Char(c) => c as i64,
        _ => return None,
    };
    let yes = satisfying(op, k)?;
    let no = complement(&yes);
    let relational = !matches!(op, CmpOp::Eq | CmpOp::Ne);
    Some(if negated { (no, yes, ty, relational) } else { (yes, no, ty, relational) })
}

fn complement(set: &Set) -> Set {
    let mut out = Vec::new();
    let mut next = i64::MIN;
    let mut open = true;
    for &(lo, hi) in set {
        if lo > next {
            out.push((next, lo - 1));
        }
        if hi == i64::MAX {
            open = false;
            break;
        }
        next = hi + 1;
    }
    if open {
        out.push((next, i64::MAX));
    }
    out
}

/// 葉の行き先: ラベルへの goto か、木のうしろへ落ちる所か、その場の return / throw（`exits` の添字）。
#[derive(Clone, Copy, PartialEq)]
enum Leaf {
    Goto(Label),
    Fall,
    Exit(usize),
}

/// 文の並びを、`set` の値が通る振り分けとして読む。葉を `leaves` に足し、並びの終わりへ落ちる値を返す。振り分けでない文が
/// あれば `None`。
fn chain(stmts: &[Stmt], value: &Expr, mut set: Set, leaves: &mut Vec<(Set, Leaf)>, exits: &mut Vec<Stmt>, ty: &mut Option<Ty>, relational: &mut bool) -> Option<Set> {
    for (k, stmt) in stmts.iter().enumerate() {
        match &stmt.kind {
            StmtKind::If { condition, then, otherwise } => {
                let (yes, no, found, is_relational) = split(condition, value)?;
                *relational |= is_relational;
                if ty.is_none() {
                    *ty = found;
                }
                let through_then = chain(then, value, intersect(&set, &yes), leaves, exits, ty, relational)?;
                let through_else = chain(otherwise, value, intersect(&set, &no), leaves, exits, ty, relational)?;
                set = union(&through_then, &through_else);
            }
            StmtKind::Goto(label) if k + 1 == stmts.len() => {
                if !set.is_empty() {
                    leaves.push((set, Leaf::Goto(*label)));
                }
                return Some(Vec::new());
            }
            // その場で抜ける葉（Release の `if (c < '0') return -1;`）。中身ごとに 1 つの葉。
            StmtKind::Return(_) | StmtKind::Throw(_) if k + 1 == stmts.len() => {
                if !set.is_empty() {
                    let index = match exits.iter().position(|e| e.kind == stmt.kind) {
                        Some(index) => {
                            exits[index].absorb(stmt);
                            index
                        }
                        None => {
                            exits.push(stmt.clone());
                            exits.len() - 1
                        }
                    };
                    leaves.push((set, Leaf::Exit(index)));
                }
                return Some(Vec::new());
            }
            _ => return None,
        }
    }
    Some(set)
}

/// 区間を case にする。1 つの値は定数、端の無い所は片側だけの関係パターン。
fn range_case(lo: i64, hi: i64) -> Case {
    match (lo, hi) {
        (lo, hi) if lo == hi => Case::Int(lo),
        (i64::MIN, hi) => Case::Range { low: None, high: Some(hi) },
        (lo, i64::MAX) => Case::Range { low: Some(lo), high: None },
        (lo, hi) => Case::Range { low: Some(lo), high: Some(hi) },
    }
}

/// `block[i]` が、同じ値を定数と比べる if の木で、関係の比較（`<`、`<=`、`>`、`>=`）を含むなら、switch にする。
pub(super) fn range_switch_at(block: &[Stmt], i: usize, method: &Labels) -> Option<(Stmt, usize)> {
    let StmtKind::If { condition, .. } = &block[i].kind else { return None };
    let value = match condition {
        Expr::Not(inner) => match inner.as_ref() {
            Expr::Compare(_, left, right) => {
                if case_value(right).is_some() {
                    left.as_ref()
                } else {
                    right.as_ref()
                }
            }
            _ => return None,
        },
        Expr::Compare(_, left, right) => {
            if case_value(right).is_some() {
                left.as_ref()
            } else {
                right.as_ref()
            }
        }
        _ => return None,
    };
    if !value.is_simple() {
        return None;
    }
    let mut leaves: Vec<(Set, Leaf)> = Vec::new();
    let mut exits: Vec<Stmt> = Vec::new();
    let mut ty = None;
    let mut relational = false;
    // 木は、続く比較の if と goto の並びにまたがることがある（`if (v >= 0) { … } if (v >= -90) goto B; goto C;`）。
    let mut falls = full();
    let mut j = i;
    while j < block.len() && !falls.is_empty() {
        match &block[j].kind {
            StmtKind::If { .. } => match chain(&block[j..=j], value, falls.clone(), &mut leaves, &mut exits, &mut ty, &mut relational) {
                Some(rest) => falls = rest,
                None if j > i => break,
                None => return None,
            },
            StmtKind::Goto(label) => {
                leaves.push((std::mem::take(&mut falls), Leaf::Goto(*label)));
            }
            _ => break,
        }
        j += 1;
    }
    if !falls.is_empty() {
        leaves.push((falls, Leaf::Fall));
    }
    // 同じ行き先の葉はまとめる。
    let mut merged: Vec<(Set, Leaf)> = Vec::new();
    for (set, leaf) in leaves {
        match merged.iter_mut().find(|(_, l)| *l == leaf) {
            Some((existing, _)) => *existing = union(existing, &set),
            None => merged.push((set, leaf)),
        }
    }
    // 行き先が 2 つだけの木は、範囲の確かめ（`if (v < a || v > b) throw …;`）で、switch ではない。
    if !relational || merged.len() < 3 {
        return None;
    }
    // 行き先のラベルへは、この木からしか飛ばない（ほかから節の中へ飛び込む goto は書けない）。
    let region = &block[i..j];
    if merged.iter().any(|(_, leaf)| matches!(leaf, Leaf::Goto(label) if !label_owned_by(region, method, *label))) {
        return None;
    }
    // 既定は、その場で抜ける葉（中身は 1 通りだけ）。無ければ、区間のいちばん多い goto の行き先（同じなら最後のもの）。
    if exits.len() > 1 {
        return None;
    }
    let default = match merged.iter().position(|(_, leaf)| matches!(leaf, Leaf::Exit(_))) {
        Some(k) => k,
        None => merged.iter().enumerate().filter(|(_, (_, leaf))| matches!(leaf, Leaf::Goto(_))).max_by_key(|(k, (set, _))| (set.len(), *k)).map(|(k, _)| k)?,
    };
    let default_arm = match merged[default].1 {
        Leaf::Goto(label) => DefaultArm::Goto(label),
        Leaf::Exit(index) => DefaultArm::Inline(vec![exits[index].clone()]),
        Leaf::Fall => return None,
    };
    let mut cases: Vec<(Case, Option<Label>)> = Vec::new();
    for (k, (set, leaf)) in merged.iter().enumerate() {
        if k == default {
            continue;
        }
        if set.iter().any(|&(lo, hi)| lo == i64::MIN && hi == i64::MAX) {
            return None;
        }
        let label = match leaf {
            Leaf::Goto(label) => Some(*label),
            Leaf::Fall => None,
            Leaf::Exit(_) => return None,
        };
        cases.extend(set.iter().map(|&(lo, hi)| (range_case(lo, hi), label)));
    }
    let (stmt, end) = finish_switch(block, i, j, Dispatch { value: value.clone(), ty, cases, default: default_arm })?;
    // 節の中に入ったラベルへ、switch の外から飛ぶ goto が残れば書けない（CS0159）。そのときは switch にしない。
    let mut inner: Vec<Label> = Vec::new();
    visit(std::slice::from_ref(&stmt), &mut |s| {
        if let StmtKind::Label(label) = s.kind {
            inner.push(label);
        }
    });
    // 置き換える前の範囲（比較の木と節）の中の goto だけが、そのラベルへ飛ぶこと。
    let replaced = &block[i..end];
    if inner.iter().any(|&label| goto_count(replaced, label) != method.gotos.get(&label).copied().unwrap_or(0)) {
        return None;
    }
    // switch の中の goto が、C# の規則で書けること（別の節や入れ子のブロックのラベルへは飛べない）。switch の外のラベルは、
    // 確かめのために switch のうしろに置く。
    let mut outside: Vec<Label> = Vec::new();
    visit(std::slice::from_ref(&stmt), &mut |s| {
        if let StmtKind::Goto(label) = s.kind {
            if !inner.contains(&label) && !outside.contains(&label) {
                outside.push(label);
            }
        }
    });
    let mut trial = vec![stmt.clone()];
    trial.extend(outside.into_iter().map(|label| Stmt::new(StmtKind::Label(label), None)));
    if crate::debugger::decompile::structure::check_written(&trial).is_err() {
        return None;
    }
    Some((stmt, end))
}
