//! IL の switch の命令を、C# の switch の節にする。Debug ビルドの受け渡しの変数を switch の式に入れる。

use super::*;

/// `switch (v) { case 0: goto L0; … } goto D; L0: 中身 … E:` → case の中身のある switch。case の入り口のラベルへは、
/// switch と default の goto 以外から飛ばれていないこと。出口への goto は break にする（中のループの中は除く）。
pub(in crate::debugger::decompile::sugar) fn switch_sections(body: &mut Vec<Stmt>) {
    let counts = label_counts(body);
    for_each_block(body, &mut |block| {
        let mut i = 0;
        while i < block.len() {
            if let Some((stmt, end)) = sections_at(block, i, &counts) {
                block.splice(i..end, [stmt]);
            }
            i += 1;
        }
    });
}

pub(super) fn sections_at(block: &[Stmt], i: usize, counts: &HashMap<Label, usize>) -> Option<(Stmt, usize)> {
    let StmtKind::Switch { value, targets, ty } = &block[i].kind else { return None };
    let (default, start) = match block.get(i + 1).map(|s| &s.kind) {
        Some(StmtKind::Goto(d)) => (Some(*d), i + 2),
        _ => (None, i + 1),
    };
    let entries: HashSet<Label> = targets.iter().copied().chain(default).collect();
    // 入り口のラベルの位置（このブロックの直下）。
    let positions: Vec<(usize, Label)> = (start..block.len()).filter_map(|j| if let StmtKind::Label(l) = block[j].kind { entries.contains(&l).then_some((j, l)) } else { None }).collect();
    let last_entry = positions.last()?.0;
    // 出口: 最後の入り口より後ろで、それより前の節から飛ばれているラベル（か default の行き先）。
    let before = label_counts(&block[start..last_entry]);
    let exit = (last_entry + 1..block.len()).find_map(|j| match block[j].kind {
        StmtKind::Label(l) if before.contains_key(&l) || Some(l) == default => Some((j, l)),
        _ => None,
    });
    let end = exit.map_or(block.len(), |(j, _)| j);
    let exit_label = exit.map(|(_, l)| l);
    // 入り口へは、switch と default からだけ。
    for &l in &entries {
        if Some(l) == exit_label {
            continue;
        }
        let expected = targets.iter().filter(|&&t| t == l).count() + (Some(l) == default) as usize;
        if counts.get(&l).copied().unwrap_or(0) != expected || !positions.iter().any(|&(_, p)| p == l) {
            return None;
        }
    }
    // default が無く（goto も無い）、switch のすぐあとが入り口のラベルでなければ、そこからが default の節。
    let mut regions: Vec<(Option<Label>, Vec<Stmt>)> = Vec::new();
    if default.is_none() && start < positions[0].0 {
        regions.push((None, block[start..positions[0].0].to_vec()));
    }
    for (k, &(position, label)) in positions.iter().enumerate() {
        let region_end = positions.get(k + 1).map_or(end, |&(p, _)| p);
        regions.push((Some(label), block[position + 1..region_end].to_vec()));
    }
    // 節の中のラベルへは、その節の中からだけ。
    for (_, region) in &regions {
        let inner = label_counts(region);
        let mut closed = true;
        visit(region, &mut |s| {
            if let StmtKind::Label(l) = s.kind {
                closed &= counts.get(&l).copied().unwrap_or(0) == inner.get(&l).copied().unwrap_or(0);
            }
        });
        if !closed {
            return None;
        }
    }
    // case の値: C# のコンパイラは、いちばん小さい case の値を引いて 0 から数える（`switch (x - 1)`）。
    // 引いた定数は、列挙型へのキャストに包まれていることがある（`t.Type - (BsonType)1`）。
    let constant_of = |e: &Expr| match e {
        Expr::Int(c) => Some(*c),
        Expr::Convert { value, .. } => {
            if let Expr::Int(c) = **value {
                Some(c)
            } else {
                None
            }
        }
        _ => None,
    };
    let (value, offset) = match value {
        Expr::Binary(BinOp::Sub, inner, constant) if constant_of(constant).is_some() => ((**inner).clone(), constant_of(constant).unwrap_or(0)),
        Expr::Binary(BinOp::Add, inner, constant) if constant_of(constant).is_some() => ((**inner).clone(), -constant_of(constant).unwrap_or(0)),
        other => (other.clone(), 0),
    };
    let last = regions.len() - 1;
    let mut sections = Vec::new();
    for (k, (label, mut region)) in regions.into_iter().enumerate() {
        let is_default = label.is_none() || label == default;
        // default の節に向く case（表の隙間）は、default が受けるので書かない。
        let cases: Vec<Case> = if is_default { Vec::new() } else { targets.iter().enumerate().filter(|(_, &t)| Some(t) == label).map(|(index, _)| Case::Int(index as i64 + offset)).collect() };
        if let Some(exit) = exit_label {
            exit_to_break(&mut region, exit);
        }
        // 節の終わりで次の節へ流れてはいけない。最後の節は出口へ流れるので break を足す。
        if !region.last().is_some_and(Stmt::ends_flow) {
            if k != last {
                return None;
            }
            region.push(Stmt::new(StmtKind::Break, None));
        }
        sections.push(Section { cases, default: is_default, body: region });
    }
    let mut stmt = Stmt::new(StmtKind::SwitchBlock { value, sections, ty: ty.clone() }, block[i].il);
    stmt.absorb(&block[i]);
    Some((stmt, end))
}

/// 列挙子の `Current`。foreach の変数（`v = e.Current;`）なので、switch の値へ入れない（入れると foreach に戻せない）。
fn is_current(context: &Context, value: &Expr) -> bool {
    matches!(value, Expr::Property { args, .. } if args.is_empty()) && call_name(context, value).is_some_and(|(name, _)| name == "get_Current")
}

/// Debug ビルドの `b = a; c = b; switch (c - 1)`: 受け渡しの変数がほかで使われていなければ、値を switch の式に入れる。
pub(in crate::debugger::decompile::sugar) fn switch_values(context: &Context, body: &mut Vec<Stmt>) {
    let mut counts: HashMap<u16, usize> = HashMap::new();
    visit_expressions(body, &mut |e| {
        if let Expr::Local(l) = e {
            *counts.entry(*l).or_insert(0) += 1;
        }
    });
    for_each_block(body, &mut |block| {
        let mut i = 1;
        while i < block.len() {
            let candidate = match (&block[i - 1].kind, &block[i].kind) {
                (StmtKind::Assign(variable @ Expr::Local(l), value), StmtKind::SwitchBlock { value: switched, .. })
                    if counts.get(l) == Some(&2) && !is_current(context, value) && {
                        let mut found = 0;
                        switched.walk(&mut |e| found += (e == variable) as usize);
                        found == 1
                    } =>
                {
                    Some((variable.clone(), value.clone()))
                }
                _ => None,
            };
            if let Some((variable, value)) = candidate {
                let removed = block.remove(i - 1);
                for e in block[i - 1].expressions_mut() {
                    substitute(e, &variable, &value);
                }
                let mut merged = Stmt::new(block[i - 1].kind.clone(), removed.il);
                merged.absorb(&removed);
                merged.absorb(&block[i - 1]);
                block[i - 1] = merged;
                i = i.max(2) - 1;
                continue;
            }
            i += 1;
        }
    });
}
