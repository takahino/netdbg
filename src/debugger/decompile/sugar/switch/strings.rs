//! 文字列の switch（ハッシュの形）。C# のコンパイラは、case の多い文字列の switch を、文字列のハッシュ
//! （`<PrivateImplementationDetails>.ComputeStringHash`）の switch と、各 case での文字列の比較にする:
//!
//! ```text
//! switch (ComputeStringHash(s)) { case 1569418667: if (s == "alpha") goto L1; goto D; … }
//! ```
//!
//! これを、比較の並び（`if (s == "alpha") goto L1; if (s == "beta") goto L2; … goto D;`）に戻す。続けて当てる
//! `comparison_switches` が、比較の並びを `switch (s) { case "alpha": … }` にする。ハッシュが同じ文字列は、同じ case に
//! 比較が並ぶ（その順に並べる）。null の文字列は、どの比較にも合わず既定へ行く（C# の switch と同じ）。
//!
//! 長さと文字で分ける形（.NET の新しいコンパイラ）は、まだ戻さない。

use super::*;

/// ブロックの中のハッシュの switch を、比較の並びにする。
pub(in crate::debugger::decompile::sugar) fn string_switches(context: &Context, body: &mut Vec<Stmt>) {
    for_each_block(body, &mut |block| {
        let mut i = 0;
        while i < block.len() {
            if let Some(mut flat) = hash_dispatch(&block[i], &|call| call_name(context, call).is_some_and(|(name, _)| name == "ComputeStringHash")) {
                let old = block.remove(i);
                flat[0].absorb(&old);
                let count = flat.len();
                block.splice(i..i, flat);
                i += count;
                continue;
            }
            i += 1;
        }
    });
}

/// 単体試験の口: どの静的な呼び出しもハッシュの計算とみなす。
#[cfg(test)]
pub(in crate::debugger::decompile::sugar) fn hash_dispatch_for_test(stmt: Stmt) -> Option<Vec<Stmt>> {
    hash_dispatch(&stmt, &|_| true)
}

/// `switch (ComputeStringHash(s)) { case h: if (s == "a") goto La; … goto D; … }` なら、比較の並び。`is_hash` は、
/// switch の値の呼び出しがハッシュの計算か。
fn hash_dispatch(stmt: &Stmt, is_hash: &dyn Fn(&Expr) -> bool) -> Option<Vec<Stmt>> {
    let StmtKind::SwitchBlock { value, sections, .. } = &stmt.kind else { return None };
    let Expr::Call { args, target: None, .. } = value else { return None };
    if !is_hash(value) {
        return None;
    }
    let [subject] = args.as_slice() else { return None };
    // 比べる文字列は、二度読んでも同じもの（変数か引数）だけ。
    if !matches!(subject, Expr::Local(_) | Expr::Arg(_) | Expr::Temp(_)) {
        return None;
    }
    let mut default: Option<Label> = None;
    let mut arms: Vec<(String, Label, Option<u32>)> = Vec::new();
    for section in sections {
        let (last, tests) = section.body.split_last()?;
        let StmtKind::Goto(fallback) = last.kind else { return None };
        if default.is_some_and(|d| d != fallback) {
            return None;
        }
        default = Some(fallback);
        if section.default {
            if !tests.is_empty() {
                return None;
            }
            continue;
        }
        for test in tests {
            let StmtKind::If { condition, then, otherwise } = &test.kind else { return None };
            let [Stmt { kind: StmtKind::Goto(label), .. }] = then.as_slice() else { return None };
            if !otherwise.is_empty() {
                return None;
            }
            let Expr::Compare(CmpOp::Eq, a, b) = condition else { return None };
            let text = match (a.as_ref(), b.as_ref()) {
                (left, Expr::Str(text)) if left == subject => text,
                (Expr::Str(text), right) if right == subject => text,
                _ => return None,
            };
            arms.push((text.clone(), *label, test.il));
        }
    }
    let default = default?;
    if arms.is_empty() || arms.iter().enumerate().any(|(k, (text, ..))| arms[..k].iter().any(|(other, ..)| other == text)) {
        return None;
    }
    let mut flat: Vec<Stmt> = arms
        .into_iter()
        .map(|(text, label, il)| {
            let condition = Expr::Compare(CmpOp::Eq, Box::new(subject.clone()), Box::new(Expr::Str(text)));
            Stmt::new(StmtKind::If { condition, then: vec![Stmt::new(StmtKind::Goto(label), None)], otherwise: Vec::new() }, il)
        })
        .collect();
    flat.push(Stmt::new(StmtKind::Goto(default), None));
    Some(flat)
}

/// 文字列の switch（長さと文字で分ける形。新しいコンパイラの Release）。`if (s != null) { n = s.Length; switch (n - 3) { … }
/// … L: if (s == "alpha") return 1; return 0; … }` を `switch (s) { case "alpha": return 1; … default: return 0; }` にする。
/// 形だけでは、手で書いた同じ形（その長さでは届かない葉）と見分けられないので、case の文字列ごとに長さと文字の判定を
/// たどり、その文字列の葉に届くことを確かめる（`Probe`）。届かないものが 1 つでもあれば戻さない。
pub(in crate::debugger::decompile::sugar) fn length_switches(context: &Context, body: &mut Vec<Stmt>) {
    for_each_block(body, &mut |block| {
        for i in 0..block.len() {
            let StmtKind::If { condition, then, otherwise } = &block[i].kind else { continue };
            let Some(subject) = not_null(condition).filter(|s| matches!(s, Expr::Local(_) | Expr::Arg(_))).cloned() else { continue };
            if !otherwise.is_empty() {
                continue;
            }
            // if のうしろに、飛び先の葉が続くことがある（`L: if (s == "eta") return 7;`）。既定の return / throw までを含める。
            let mut end = i + 1;
            while end < block.len() && (matches!(block[end].kind, StmtKind::Label(_)) || leaf(&subject, &block[end]).is_some()) {
                end += 1;
            }
            let Some(after) = block.get(end).map(|s| s.kind.clone()) else { continue };
            let mut region = then.clone();
            region.extend(block[i + 1..end].iter().cloned());
            // うしろの葉のラベルへ、この範囲の外から飛ぶ goto があれば戻さない。
            let outside = label_counts(&block[..i]).into_iter().chain(label_counts(&block[end..])).map(|(l, _)| l).collect::<HashSet<_>>();
            if block[i + 1..end].iter().any(|s| matches!(s.kind, StmtKind::Label(l) if outside.contains(&l))) {
                continue;
            }
            if let Some(mut stmt) = length_dispatch(context, &subject, &region, Some(&after)) {
                // 消した判定（長さ、文字、葉の比較）の系列点は、switch の行にまとめる（葉の本体は、その節に残る）。
                stmt.absorb(&block[i]);
                // 文そのものの系列点だけを取る（葉の本体は、入れ子の文として節に残る）。
                for s in &region {
                    stmt.absorb(s);
                }
                for removed in block.drain(i + 1..end).collect::<Vec<_>>() {
                    stmt.absorb(&removed);
                }
                block[i] = stmt;
                return;
            }
        }
    });
}

/// 判定の中の値: 整数（長さ、文字、定数）。
fn probe_value(context: &Context, subject: &Expr, text: &[u16], env: &HashMap<u16, i64>, expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Int(n) | Expr::Long(n) => Some(*n),
        Expr::Char(c) => Some(*c as i64),
        Expr::Local(l) => env.get(l).copied(),
        Expr::Convert { value, .. } => probe_value(context, subject, text, env, value),
        Expr::Binary(BinOp::Sub, a, b) => Some(probe_value(context, subject, text, env, a)? - probe_value(context, subject, text, env, b)?),
        Expr::Binary(BinOp::Add, a, b) => Some(probe_value(context, subject, text, env, a)? + probe_value(context, subject, text, env, b)?),
        Expr::Property { target: Some(t), args, .. } | Expr::Call { target: Some(t), args, .. } if **t == *subject => match (call_name(context, expr)?.0.as_str(), args.as_slice()) {
            ("get_Length", []) => Some(text.len() as i64),
            ("get_Chars", [index]) => text.get(usize::try_from(probe_value(context, subject, text, env, index)?).ok()?).map(|c| *c as i64),
            _ => None,
        },
        _ => None,
    }
}

fn probe_condition(context: &Context, subject: &Expr, text: &[u16], env: &HashMap<u16, i64>, condition: &Expr) -> Option<bool> {
    match condition {
        Expr::Not(inner) => Some(!probe_condition(context, subject, text, env, inner)?),
        Expr::Compare(op, a, b) => {
            // 符号なしに直した比較（`(uint)(n - 3) <= 4`）は、負の値を大きな値として比べる。
            let unsigned = matches!(**a, Expr::Convert { to: Ty::U4 | Ty::U8, .. });
            let (mut x, mut y) = (probe_value(context, subject, text, env, a)?, probe_value(context, subject, text, env, b)?);
            if unsigned {
                x = x as u32 as i64;
                y = y as u32 as i64;
            }
            Some(match op {
                CmpOp::Eq => x == y,
                CmpOp::Ne => x != y,
                CmpOp::Lt => x < y,
                CmpOp::Le => x <= y,
                CmpOp::Gt => x > y,
                CmpOp::Ge => x >= y,
            })
        }
        _ => None,
    }
}

/// 葉: `if (s == "lit") 本体;`（本体は流れが終わる文 1 つ）。
fn leaf<'a>(subject: &Expr, stmt: &'a Stmt) -> Option<(&'a str, &'a Stmt)> {
    let StmtKind::If { condition: Expr::Compare(CmpOp::Eq, a, b), then, otherwise } = &stmt.kind else { return None };
    let text = match (a.as_ref(), b.as_ref()) {
        (left, Expr::Str(text)) if left == subject => text,
        _ => return None,
    };
    let [body] = then.as_slice() else { return None };
    (otherwise.is_empty() && body.ends_flow()).then_some((text.as_str(), body))
}

/// 文字列 `text` で、判定をたどる。届いた葉の文字列を返す（既定へ行けば `None`）。たどれない文があれば `Err`。
fn probe(context: &Context, subject: &Expr, region: &[Stmt], default: &StmtKind, text: &str) -> Result<Option<String>, ()> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut env: HashMap<u16, i64> = HashMap::new();
    let labels: HashMap<Label, usize> = region.iter().enumerate().filter_map(|(k, s)| if let StmtKind::Label(l) = s.kind { Some((l, k)) } else { None }).collect();
    let mut at = 0;
    for _ in 0..region.len() * 4 + 16 {
        let Some(stmt) = region.get(at) else { return Err(()) };
        let jump = |label: &Label| labels.get(label).copied().ok_or(());
        match &stmt.kind {
            StmtKind::Label(_) => at += 1,
            kind if kind == default => return Ok(None),
            StmtKind::Assign(Expr::Local(l), value) => {
                env.insert(*l, probe_value(context, subject, &units, &env, value).ok_or(())?);
                at += 1;
            }
            StmtKind::Goto(label) => at = jump(label)?,
            _ if leaf(subject, stmt).is_some() => {
                let (lit, _) = leaf(subject, stmt).ok_or(())?;
                return Ok((lit == text).then(|| lit.to_string()));
            }
            StmtKind::If { condition, then, otherwise } if otherwise.is_empty() => {
                if probe_condition(context, subject, &units, &env, condition).ok_or(())? {
                    match then.as_slice() {
                        [Stmt { kind: StmtKind::Goto(label), .. }] => at = jump(label)?,
                        [Stmt { kind, .. }] if kind == default => return Ok(None),
                        _ => return Err(()),
                    }
                } else {
                    at += 1;
                }
            }
            StmtKind::Switch { value, targets, .. } => {
                let n = probe_value(context, subject, &units, &env, value).ok_or(())?;
                match usize::try_from(n).ok().and_then(|k| targets.get(k)) {
                    Some(label) => at = jump(label)?,
                    None => at += 1,
                }
            }
            StmtKind::SwitchBlock { value, sections, .. } => {
                let n = probe_value(context, subject, &units, &env, value).ok_or(())?;
                let section = sections.iter().find(|s| s.cases.contains(&Case::Int(n))).or_else(|| sections.iter().find(|s| s.default));
                match section.map(|s| s.body.as_slice()) {
                    None => at += 1,
                    Some([Stmt { kind: StmtKind::Goto(label), .. }]) => at = jump(label)?,
                    Some([Stmt { kind, .. }]) if kind == default => return Ok(None),
                    _ => return Err(()),
                }
            }
            _ => return Err(()),
        }
    }
    Err(())
}

fn length_dispatch(context: &Context, subject: &Expr, region: &[Stmt], after: Option<&StmtKind>) -> Option<Stmt> {
    // 既定は、null のときに通るうしろの文と同じ return / throw。
    let default = after.filter(|k| matches!(k, StmtKind::Return(_) | StmtKind::Throw(_)))?.clone();
    // 長さか文字で分ける形だけ（ほかの if の中を switch にしない）。
    if !region.iter().any(|s| matches!(&s.kind, StmtKind::Assign(Expr::Local(_), v) if probe_value(context, subject, &[], &HashMap::new(), v).is_some() || matches!(v, Expr::Property { .. } | Expr::Call { .. }))) {
        return None;
    }
    let mut leaves: Vec<(String, Stmt)> = Vec::new();
    for stmt in region {
        if let Some((text, body)) = leaf(subject, stmt) {
            if leaves.iter().any(|(t, _)| t == text) {
                return None;
            }
            leaves.push((text.to_string(), body.clone()));
        }
    }
    if leaves.len() < 2 {
        return None;
    }
    for (text, _) in &leaves {
        if probe(context, subject, region, &default, text).ok()?.as_deref() != Some(text.as_str()) {
            return None;
        }
    }
    let mut sections: Vec<Section> = leaves.into_iter().map(|(text, body)| Section { cases: vec![Case::Str(text)], default: false, body: vec![body] }).collect();
    sections.push(Section { cases: Vec::new(), default: true, body: vec![Stmt::new(default, None)] });
    Some(Stmt::new(StmtKind::SwitchBlock { value: subject.clone(), sections, ty: Some(Ty::String) }, None))
}
