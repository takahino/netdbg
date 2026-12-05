//! 流れの形: 共有の return、届かない文、流れ落ちる先への goto、switch の節と値、使われないラベル、Debug ビルドの return。

use super::*;

/// 飛ばれていないラベルを消す。
pub(super) fn remove_unused_labels(body: &mut Vec<Stmt>) {
    let counts = label_counts(body);
    super::super::structure::remove_unused_labels(body, &counts);
}

/// `goto L; … L: return x;` の goto を `return x;` にする（x は定数か変数）。ただし、x が finally の中で書き換えられる
/// 変数なら、finally のあとで読んだ値と変わるので置き換えない。
pub(super) fn shared_returns(body: &mut [Stmt]) {
    let mut returns: HashMap<Label, Stmt> = HashMap::new();
    let mut in_finally: Vec<Expr> = Vec::new();
    visit(body, &mut |s| {
        if let StmtKind::Try { finally: Some(finally), .. } = &s.kind {
            visit(finally, &mut |inner| {
                if let StmtKind::Assign(target, _) = &inner.kind {
                    in_finally.push(target.clone());
                }
            });
        }
    });
    collect_returns(body, &mut returns);
    returns.retain(|_, stmt| match &stmt.kind {
        StmtKind::Return(Some(value)) => value.is_simple() && !in_finally.contains(value),
        _ => true,
    });
    if !returns.is_empty() {
        replace_returns(body, &returns);
    }
}

/// goto を return にする。catch の無い try（foreach、using、lock の形）と finally のある try の中は置き換えない。
/// finally が無い catch 付きの try では、中の return は catch を通らないので、外の return へ出る goto と同じ。
/// 置き換えた return は、飛び先の return の系列点も持つ（飛び先の文が届かなくなって消えても、その IL の位置で止まれる）。
pub(super) fn replace_returns(block: &mut [Stmt], returns: &HashMap<Label, Stmt>) {
    for stmt in block.iter_mut() {
        if let StmtKind::Goto(label) = stmt.kind {
            if let Some(target) = returns.get(&label) {
                stmt.kind = target.kind.clone();
                stmt.absorb(target);
            }
        }
        // catch の無い try（using、foreach、lock の形）と finally のある try は、中の goto を return にしない。
        if let StmtKind::Try { catches, finally, fault, .. } = &stmt.kind {
            if catches.is_empty() || finally.is_some() || fault.is_some() {
                continue;
            }
        }
        for inner in stmt.blocks_mut() {
            replace_returns(inner, returns);
        }
    }
}

pub(super) fn collect_returns(body: &[Stmt], returns: &mut HashMap<Label, Stmt>) {
    for (i, stmt) in body.iter().enumerate() {
        if let StmtKind::Label(label) = stmt.kind {
            if let Some(next) = body[i + 1..].iter().find(|s| !matches!(s.kind, StmtKind::Label(_))) {
                if matches!(next.kind, StmtKind::Return(_)) {
                    returns.insert(label, next.clone());
                }
            }
        }
        for inner in stmt.blocks() {
            collect_returns(inner, returns);
        }
    }
}

/// 流れが進まない文（return、throw、goto、break、continue）のあと、次のラベルまでの文は届かないので消す。
pub(super) fn remove_dead_code(body: &mut Vec<Stmt>) {
    for_each_block(body, &mut |block| {
        let mut i = 0;
        while i < block.len() {
            if block[i].ends_flow() {
                let end = (i + 1..block.len()).find(|&j| matches!(block[j].kind, StmtKind::Label(_))).unwrap_or(block.len());
                block.drain(i + 1..end);
            }
            i += 1;
        }
    });
}

/// 流れ落ちる先への goto を消す。ブロックの終わりから流れ落ちる先は、入れ子をまたいで求める（`if (…) { try { …; goto L; } }
/// L:` の goto は、try と if を抜けて L へ流れ落ちるのと同じ）。ループの本体の終わりは条件へ戻るので、流れ落ちる先は無い。
pub(super) fn fallthrough_gotos(block: &mut Vec<Stmt>, following: &[Label]) {
    for i in 0..block.len() {
        let after = labels_after(block, i, following);
        // 流れ落ちて文の外へ出るブロック（if の両側、try の本体と catch、using、lock、fixed）は、文のあとの先へ着く。finally と
        // fault の終わりからは流れ落ちない（例外のときは、投げ直しへ戻る）。
        let (falls_out, handlers) = match &block[i].kind {
            StmtKind::Try { catches, .. } => (true, 1 + catches.len()),
            StmtKind::If { .. } | StmtKind::Using { .. } | StmtKind::Lock { .. } | StmtKind::Fixed { .. } => (true, usize::MAX),
            _ => (false, 0),
        };
        for (k, inner) in block[i].blocks_mut().into_iter().enumerate() {
            let target: &[Label] = if falls_out && k < handlers { &after } else { &[] };
            fallthrough_gotos(inner, target);
        }
    }
    let mut i = 0;
    while i < block.len() {
        if matches!(block[i].kind, StmtKind::Goto(l) if labels_after(block, i, following).contains(&l)) {
            let removed = block.remove(i);
            if let Some(next) = block.get_mut(i) {
                next.absorb(&removed);
            }
            continue;
        }
        i += 1;
    }
}
/// 文 `i` から流れ落ちたときに着くラベル（すぐあとに並ぶラベル。ブロックの終わりなら、外の流れ落ちる先）。
pub(super) fn labels_after(block: &[Stmt], i: usize, following: &[Label]) -> Vec<Label> {
    let mut labels = Vec::new();
    for stmt in &block[i + 1..] {
        match stmt.kind {
            StmtKind::Label(l) => labels.push(l),
            _ => return labels,
        }
    }
    labels.extend_from_slice(following);
    labels
}
/// 節の中の、出口への goto を break にする（ループの中のものは、ループを抜けることになるので除く）。
pub(super) fn exit_to_break(region: &mut [Stmt], exit: Label) {
    for stmt in region.iter_mut() {
        match &mut stmt.kind {
            StmtKind::Goto(l) if *l == exit => stmt.kind = StmtKind::Break,
            StmtKind::While { .. } | StmtKind::DoWhile { .. } | StmtKind::For { .. } | StmtKind::Foreach { .. } | StmtKind::SwitchBlock { .. } => {}
            _ => {
                for inner in stmt.blocks_mut() {
                    exit_to_break(inner, exit);
                }
            }
        }
    }
}

/// switch に戻す変換の間だけ、ループの break を、ループのうしろのラベルへの goto にする（そのまま switch の節に入れると、switch を
/// 抜けるだけの break になり、流れが変わる）。頭の `if (c) break;`（条件）は、節に入らないのでそのまま。足したラベルを返す。
pub(super) fn loop_breaks_to_gotos(body: &mut Vec<Stmt>) -> HashSet<Label> {
    let last = super::super::ast::offsets(body).into_iter().max().unwrap_or(0);
    let mut labels: HashSet<Label> = HashSet::new();
    visit(body, &mut |s| {
        if let StmtKind::Label(l) = s.kind {
            labels.insert(l);
        }
    });
    let mut exits = HashSet::new();
    for_each_block(body, &mut |block| {
        for i in (0..block.len()).rev() {
            if !block[i].is_loop() || !block[i].blocks().iter().any(|inner| may_hold_switch(inner)) {
                continue;
            }
            let from =
                block[i].blocks().first().map_or(0, |inner| inner.first().is_some_and(|s| matches!(&s.kind, StmtKind::If { then, otherwise, .. } if otherwise.is_empty() && matches!(then.as_slice(), [Stmt { kind: StmtKind::Break, .. }]))) as usize);
            let label = match block.get(i + 1).map(|s| &s.kind) {
                Some(StmtKind::Label(l)) => *l,
                _ => {
                    let mut label = block.get(i + 1).and_then(|s| s.il).unwrap_or(last + 1);
                    while labels.contains(&label) {
                        label += 1;
                    }
                    label
                }
            };
            let replaced = block[i].blocks_mut().into_iter().fold(0, |n, inner| n + replace_breaks(&mut inner[from.min(1)..], label));
            if replaced > 0 && !matches!(block.get(i + 1).map(|s| &s.kind), Some(StmtKind::Label(_))) {
                exits.insert(label);
                labels.insert(label);
                block.insert(i + 1, Stmt::new(StmtKind::Label(label), None));
            }
        }
    });
    exits
}

/// 本体（内側のループの中は除く）に、switch に戻りうる分岐があるか。無ければ、足すラベルが外の switch の復元を妨げるだけ。
fn may_hold_switch(body: &[Stmt]) -> bool {
    fn count(block: &[Stmt], ifs: &mut usize, switches: &mut usize) {
        for stmt in block.iter().filter(|s| !s.is_loop()) {
            *ifs += matches!(stmt.kind, StmtKind::If { .. }) as usize;
            *switches += matches!(stmt.kind, StmtKind::Switch { .. }) as usize;
            stmt.blocks().into_iter().for_each(|inner| count(inner, ifs, switches));
        }
    }
    let (mut ifs, mut switches) = (0, 0);
    count(body, &mut ifs, &mut switches);
    ifs >= 2 || switches > 0
}

fn replace_breaks(block: &mut [Stmt], label: Label) -> usize {
    let mut replaced = 0;
    for stmt in block {
        match &stmt.kind {
            StmtKind::Break => {
                stmt.kind = StmtKind::Goto(label);
                replaced += 1;
            }
            StmtKind::SwitchBlock { .. } => {}
            _ if stmt.is_loop() => {}
            _ => replaced += stmt.blocks_mut().into_iter().fold(0, |n, inner| n + replace_breaks(inner, label)),
        }
    }
    replaced
}

/// `loop_breaks_to_gotos` の逆。switch の節に入ったものは goto のまま残す。使われなくなった、足したラベルを消す。
pub(super) fn gotos_to_loop_breaks(body: &mut Vec<Stmt>, exits: &HashSet<Label>) {
    for_each_block(body, &mut |block| {
        for i in 0..block.len().saturating_sub(1) {
            let StmtKind::Label(label) = block[i + 1].kind else { continue };
            if block[i].is_loop() {
                block[i].blocks_mut().into_iter().for_each(|inner| exit_to_break(inner, label));
            }
        }
    });
    let counts = label_counts(body);
    for_each_block(body, &mut |block| block.retain(|s| !matches!(s.kind, StmtKind::Label(l) if exits.contains(&l) && !counts.contains_key(&l))));
}

/// Debug ビルドの `v = 式; return v;`: v を読むのがすべてこの形の return なら、`return 式;` にする。
pub(super) fn return_values(body: &mut Vec<Stmt>) {
    let reads = super::super::ast::local_reads(body);
    let mut pairs: HashMap<u16, usize> = HashMap::new();
    count_return_pairs(body, &mut pairs);
    let inline: HashSet<u16> = pairs.into_iter().filter(|(l, n)| reads.get(l) == Some(n)).map(|(l, _)| l).collect();
    if inline.is_empty() {
        return;
    }
    for_each_block(body, &mut |block| {
        let mut i = 0;
        while i + 1 < block.len() {
            if let Some((_, value)) = return_pair(block, i).filter(|(l, _)| inline.contains(l)) {
                let removed = block.remove(i);
                let mut merged = Stmt::new(StmtKind::Return(Some(value)), removed.il);
                merged.absorb(&removed);
                merged.absorb(&block[i]);
                block[i] = merged;
            }
            i += 1;
        }
    });
}

/// `block[i]` と次の文が `v = 式; return v;` なら、v と式。
pub(super) fn return_pair(block: &[Stmt], i: usize) -> Option<(u16, Expr)> {
    let (StmtKind::Assign(Expr::Local(local), value), Some(StmtKind::Return(Some(Expr::Local(returned))))) = (&block[i].kind, block.get(i + 1).map(|s| &s.kind)) else { return None };
    (local == returned).then(|| (*local, value.clone()))
}

pub(super) fn count_return_pairs(block: &[Stmt], pairs: &mut HashMap<u16, usize>) {
    for i in 0..block.len() {
        if let Some((local, _)) = return_pair(block, i) {
            *pairs.entry(local).or_insert(0) += 1;
        }
        for inner in block[i].blocks() {
            count_return_pairs(inner, pairs);
        }
    }
}
