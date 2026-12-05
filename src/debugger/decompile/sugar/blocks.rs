//! 文の形: foreach、using、lock、for。

use super::*;

/// `while (true) { if (c) break; 本体… }` → `while (!c) { 本体… }`。条件に `||` や `&&` がある while は、構造を戻す時点
/// （`structure.rs`）では条件が if の並びに分かれているので `while (true)` の形になる。`short_circuit` が並びを 1 つの
/// 条件にまとめたあとで、ここで頭で調べるループに戻す（continue はどちらの形でも条件を調べ直すので、意味は同じ）。
pub(super) fn top_tested_loops(block: &mut [Stmt]) {
    for stmt in block.iter_mut() {
        let StmtKind::While { condition, body } = &mut stmt.kind else { continue };
        let exits = matches!(body.first(), Some(Stmt { kind: StmtKind::If { then, otherwise, .. }, .. }) if otherwise.is_empty() && matches!(then.as_slice(), [Stmt { kind: StmtKind::Break, .. }]));
        if *condition != Expr::Bool(true) || !exits {
            continue;
        }
        let first = body.remove(0);
        let StmtKind::If { condition: exit, .. } = &first.kind else { continue };
        *condition = negate(exit.clone());
        // 条件の系列点（if の文の分）は while の文が持つ。
        stmt.absorb(&first);
    }
}

/// `int i = 0; while (i < n) { 本体; i++; }` → `for (int i = 0; i < n; i++) { 本体 }`。変数は条件で使い、ループの外では
/// 使わない（宣言つきの初期化のとき）。本体に continue があれば、増分を飛ばす意味になるので行わない。
pub(super) fn for_loops(block: &mut Vec<Stmt>) {
    let mut i = 0;
    while i + 1 < block.len() {
        let rewritten = (|| {
            let variable = match &block[i].kind {
                StmtKind::Declare { local, .. } => Expr::Local(*local),
                StmtKind::Assign(variable @ Expr::Local(_), _) => variable.clone(),
                _ => return None,
            };
            let StmtKind::While { condition, body } = &block[i + 1].kind else { return None };
            let step = body.last()?;
            let steps = matches!(&step.kind, StmtKind::Increment { target, .. } | StmtKind::Compound { target, .. } | StmtKind::Assign(target, _) if *target == variable);
            if !steps || !mentions(condition, &variable) || has_continue(&body[..body.len() - 1]) {
                return None;
            }
            if matches!(block[i].kind, StmtKind::Declare { .. }) && occurrences(&block[i + 2..], &variable) != 0 {
                return None;
            }
            let mut stmt = Stmt::new(StmtKind::For { init: Some(Box::new(block[i].clone())), condition: condition.clone(), step: Some(Box::new(step.clone())), body: body[..body.len() - 1].to_vec() }, block[i].il);
            stmt.absorb(&block[i]);
            stmt.absorb(&block[i + 1]);
            stmt.absorb(step);
            Some(stmt)
        })();
        if let Some(stmt) = rewritten {
            block.splice(i..=i + 1, [stmt]);
        }
        i += 1;
    }
}

/// このループの continue があるか（内側のループの中のものは数えない）。
pub(super) fn has_continue(body: &[Stmt]) -> bool {
    body.iter().any(|s| match &s.kind {
        StmtKind::Continue => true,
        StmtKind::While { .. } | StmtKind::DoWhile { .. } | StmtKind::Foreach { .. } | StmtKind::For { .. } => false,
        _ => s.blocks().iter().any(|inner| has_continue(inner)),
    })
}

/// `local.Dispose();`、`local?.Dispose();`、`if (local != null) local.Dispose();` だけの finally か。
/// `?.` は using を戻す前に付くので、ここで受け手をほどかないと using も foreach も残らない。
/// 型がこのアセンブリから `IDisposable` だと分からなくても using にする。別アセンブリの型は実装が読めない。
/// 列挙子は例外にする。`MoveNext` だけの while と、`GetEnumerator` の結果は、値型の列挙子（`List<T>.Enumerator`）かもしれない。
/// using の変数は読み取り専用なので、値型だと `MoveNext()` が写しに効いて、ループが進まない。
/// 型が `IDisposable` だと分かるときと、列挙子の変数が参照型（`IEnumerator<T>`、クラス）のときは using にする
/// （`using var e = x.GetEnumerator(); while (e.MoveNext()) …`。foreach に戻せる形は、先に `foreach_loops` が戻している）。
pub(super) fn disposes(context: &Context, finally: &[Stmt], local: &Expr, protected: &[Stmt], value: &Expr) -> bool {
    let Expr::Local(index) = local else { return false };
    if !dispose_shape(context, finally, local) {
        return false;
    }
    let ty = context.local_types.get(*index as usize);
    let known = ty.is_some_and(|ty| context.names.is_disposable(ty));
    // このモジュールの、IDisposable でないクラスの `Dispose()`（try / finally で呼んでいる）は、using に書けない（CS1674）。
    let own_class = ty.is_some_and(|ty| matches!(ty.unmodified(), Ty::Named { token, value_type: false } | Ty::Generic { token, value_type: false, .. } if token >> 24 == 0x02));
    // `IDisposable.Dispose` を呼んでいれば、基底が別アセンブリで実装が読めなくても IDisposable。
    let mut through_interface = false;
    visit_expressions(finally, &mut |e| {
        if let Expr::Call { method, target: Some(_), .. } = e {
            through_interface |= context.names.method_owner(*method).is_some_and(|owner| context.names.is_disposable(&Ty::Named { token: owner, value_type: false }));
        }
    });
    if own_class && !known && !through_interface {
        return false;
    }
    let reference = ty.is_some_and(|ty| matches!(ty.unmodified(), Ty::Named { value_type: false, .. } | Ty::Generic { value_type: false, .. }));
    known || reference || (!enumerator_loop(context, protected, local) && !is_get_enumerator(context, value))
}

/// try の本体が、その変数の `MoveNext` だけの while か。
fn enumerator_loop(context: &Context, protected: &[Stmt], local: &Expr) -> bool {
    let [Stmt { kind: StmtKind::While { condition, .. }, .. }] = protected else { return false };
    matches!(condition, Expr::Call { target: Some(t), .. } if refers_to(t, local)) && call_name(context, condition).is_some_and(|(name, _)| name == "MoveNext")
}

/// 代入の右辺が `GetEnumerator` か（キャストは通り抜ける）。
fn is_get_enumerator(context: &Context, value: &Expr) -> bool {
    match value {
        Expr::Cast { value, .. } => is_get_enumerator(context, value),
        Expr::Call { .. } => call_name(context, value).is_some_and(|(name, _)| name == "GetEnumerator"),
        _ => false,
    }
}

/// foreach の finally。Roslyn は、列挙子の型で 3 つの形を出す:
/// - 構造体: `e.Dispose();`（必ず走る）
/// - 参照型（`IEnumerator<T>`、クラスの列挙子）: `if (e != null) e.Dispose();`（`e?.Dispose()` に戻っていることもある）
/// - 非ジェネリックな `IEnumerator`: `t = e as IDisposable; t?.Dispose();`
fn foreach_disposes(context: &Context, finally: &[Stmt], local: &Expr) -> bool {
    if dispose_shape(context, finally, local) {
        return true;
    }
    let [Stmt { kind: StmtKind::Assign(slot @ Expr::Local(_), Expr::As { value, .. }), .. }, tail @ ..] = finally else { return false };
    refers_to(value, local) && dispose_shape(context, tail, slot)
}

fn dispose_shape(context: &Context, finally: &[Stmt], local: &Expr) -> bool {
    let call = match finally {
        [Stmt { kind: StmtKind::Expr(call), .. }] => call,
        [Stmt { kind: StmtKind::If { condition, then, otherwise }, .. }] if otherwise.is_empty() && not_null(condition).is_some_and(|x| refers_to(x, local)) => match then.as_slice() {
            [Stmt { kind: StmtKind::Expr(call), .. }] => call,
            _ => return false,
        },
        _ => return false,
    };
    matches!(call, Expr::Call { target: Some(t), args, .. } if args.is_empty() && dispose_receiver(t, local)) && call_name(context, call).is_some_and(|(name, _)| name == "Dispose")
}

/// `Dispose` の受け手が、そのローカルか `local?.` か（キャストは通り抜ける）。
pub(super) fn dispose_receiver(target: &Expr, local: &Expr) -> bool {
    match target {
        Expr::NullConditional(inner) | Expr::AddressOf(inner) | Expr::Deref(inner) | Expr::Cast { value: inner, .. } | Expr::Convert { value: inner, .. } | Expr::Box { value: inner, .. } => dispose_receiver(inner, local),
        other => other == local,
    }
}

/// `i = 0; while (i < a.Length) { v = a[i]; 本体; i++; }` → `foreach (T v in a) { 本体 }`。
/// 配列の foreach は GetEnumerator ではなく、この形になる。i も v も、ループの外では使わない。
pub(super) fn array_foreach(context: Option<&Context>, body: &mut Vec<Stmt>, declared: &mut HashSet<u16>) {
    let counts = local_occurrences(body);
    for_each_block(body, &mut |block| {
        let mut i = 0;
        while i + 1 < block.len() {
            if let Some(stmt) = array_foreach_at(context, &counts, block, i, declared) {
                block.splice(i..=i + 1, [stmt]);
            }
            i += 1;
        }
    });
    collection_copies(body);
}

/// Debug ビルドが配列と文字列の foreach の前に置く写し（`string text2 = text; foreach (char c in text2)`）を、foreach の式に
/// 入れる（`foreach (char c in text)`）。foreach は式を 1 度だけ評価するので、写しがほかで使われていなければ同じ動き。
fn collection_copies(body: &mut Vec<Stmt>) {
    let counts = local_occurrences(body);
    for_each_block(body, &mut |block| {
        let mut i = 0;
        while i + 1 < block.len() {
            let copy = match (&block[i].kind, &block[i + 1].kind) {
                (StmtKind::Assign(Expr::Local(copy), value), StmtKind::Foreach { collection: Expr::Local(used), .. }) if copy == used && value.is_simple() && counts.get(copy) == Some(&2) => Some((*copy, value.clone())),
                _ => None,
            };
            if let Some((_, value)) = copy {
                let removed = block.remove(i);
                if let StmtKind::Foreach { collection, .. } = &mut block[i].kind {
                    *collection = value;
                }
                block[i].absorb(&removed);
                continue;
            }
            i += 1;
        }
    });
}

fn array_foreach_at(context: Option<&Context>, method: &HashMap<u16, usize>, block: &[Stmt], i: usize, declared: &mut HashSet<u16>) -> Option<Stmt> {
    let index = match &block[i].kind {
        StmtKind::Assign(index @ Expr::Local(_), Expr::Int(0)) => index.clone(),
        StmtKind::Declare { local, value } if value == &Expr::Int(0) => Expr::Local(*local),
        _ => return None,
    };
    let StmtKind::While { condition, body } = &block[i + 1].kind else { return None };
    let array = length_bound(context, condition, &index)?;
    if !array.is_simple() {
        return None;
    }
    let first = body.first()?;
    let StmtKind::Assign(item @ Expr::Local(local), value) = &first.kind else { return None };
    let element = match value {
        Expr::Cast { value, .. } => value.as_ref(),
        other => other,
    };
    // 文字列の foreach は、`s[i]`（`get_Chars`）で読む。
    let (element_array, element_index) = match element {
        Expr::Element { array, index } => (array.as_ref(), index.as_ref()),
        Expr::Property { target: Some(target), args, .. } if args.len() == 1 && is_string_member(context, element, "get_Chars") => (target.as_ref(), &args[0]),
        _ => return None,
    };
    if element_array != array || element_index != &index || body.len() < 2 {
        return None;
    }
    let last = body.last()?;
    if !steps_index(&last.kind, &index) || has_continue(body) {
        return None;
    }
    let rest = &body[1..body.len() - 1];
    if occurrences(rest, &index) != 0 || assignments(rest, item) != 0 {
        return None;
    }
    if occurrences_in(method, &index) != occurrences(&block[i..=i + 1], &index) || occurrences_in(method, item) != occurrences(&block[i..=i + 1], item) {
        return None;
    }
    let mut stmt = Stmt::new(StmtKind::Foreach { local: *local, collection: array.clone(), body: rest.to_vec(), parts: Vec::new() }, block[i].il);
    stmt.absorb(&block[i]);
    stmt.absorb(&block[i + 1]);
    stmt.absorb(first);
    stmt.absorb(last);
    declared.insert(*local);
    Some(stmt)
}

fn steps_index(kind: &StmtKind, index: &Expr) -> bool {
    match kind {
        StmtKind::Increment { target, decrement: false } if target == index => true,
        StmtKind::Assign(target, Expr::Binary(BinOp::Add, left, right)) if target == index && ((left.as_ref() == index && **right == Expr::Int(1)) || (right.as_ref() == index && **left == Expr::Int(1))) => true,
        _ => false,
    }
}

/// `i < a.Length` か `i < (int)a.Length` の、配列。文字列の `s.Length`（`get_Length`）も。
fn length_bound<'a>(context: Option<&Context>, condition: &'a Expr, index: &Expr) -> Option<&'a Expr> {
    let Expr::Compare(CmpOp::Lt, left, right) = condition else { return None };
    if left.as_ref() != index {
        return None;
    }
    let mut bound = right.as_ref();
    while let Expr::Convert { value, .. } = bound {
        bound = value;
    }
    match bound {
        Expr::Length(array) => Some(array),
        Expr::Property { target: Some(text), args, .. } if args.is_empty() && is_string_member(context, bound, "get_Length") => Some(text),
        _ => None,
    }
}

/// `e = X.GetEnumerator(); try { while (e.MoveNext()) { v = e.Current; 本体 } } finally { e.Dispose(); }` →
/// `foreach (T v in X) { 本体 }`。e は、ほかで使わないこと。v は、ループの外で使わず、本体で代入しないこと。
pub(super) fn foreach_loops(context: &Context, body: &mut Vec<Stmt>, declared: &mut HashSet<u16>) {
    let counts = local_occurrences(body);
    let regions = region_enumerators(context, body, &counts);
    let outs = deconstruct_temps(context, body, &counts);
    for_each_block(body, &mut |block| {
        let mut i = 0;
        while i + 1 < block.len() {
            if let Some(stmt) = foreach_at(context, &counts, &regions, &outs, block, i, declared) {
                block.splice(i..=i + 1, [stmt]);
            }
            i += 1;
        }
    });
}

pub(super) fn foreach_at(context: &Context, method: &HashMap<u16, usize>, regions: &HashSet<u16>, outs: &HashSet<u16>, block: &[Stmt], i: usize, declared: &mut HashSet<u16>) -> Option<Stmt> {
    let StmtKind::Assign(enumerator @ Expr::Local(_), call @ Expr::Call { target: Some(collection), args, .. }) = &block[i].kind else { return None };
    if !args.is_empty() || call_name(context, call)?.0 != "GetEnumerator" {
        return None;
    }
    let StmtKind::Try { body: protected, catches, finally: Some(finally), fault: None } = &block[i + 1].kind else { return None };
    if !catches.is_empty() || !foreach_disposes(context, finally, enumerator) {
        return None;
    }
    let [loop_stmt @ Stmt { kind: StmtKind::While { condition, body: loop_body }, .. }] = protected.as_slice() else { return None };
    if !matches!(condition, Expr::Call { target: Some(t), .. } if refers_to(t, enumerator)) || call_name(context, condition)?.0 != "MoveNext" {
        return None;
    }
    let is_current = |e: &Expr| {
        let call = match e {
            Expr::Cast { value, .. } => &**value,
            other => other,
        };
        matches!(call, Expr::Property { target: Some(t), .. } if refers_to(t, enumerator)) && call_name(context, call).is_some_and(|(name, _)| name == "get_Current")
    };
    // ループの変数（`v = e.Current;`）か、タプルの分解（`t = e.Current; a = t.Item1; b = t.Item2;`、`b = e.Current.Item2;`）。
    // 列挙子は、この形の中だけ（GetEnumerator、MoveNext、Current、Dispose）。
    let alone = occurrences_in(method, enumerator) == occurrences(&block[i..=i + 1], enumerator);
    let own = alone || matches!(enumerator, Expr::Local(e) if regions.contains(e));
    if !own {
        return None;
    }
    // ループの変数（`v = e.Current;`）か、タプルの分解（`t = e.Current; a = t.Item1; b = t.Item2;`、`b = e.Current.Item2;`）。
    // ループの変数は本体の中だけで、代入しない。分解の変数がこれに合わなければ、`v = e.Current;` の形で戻す。
    let fits = |variables: &[u16], taken: usize| {
        let rest = &loop_body[taken..];
        occurrences(rest, enumerator) == 0 && variables.iter().map(|&l| Expr::Local(l)).all(|v| occurrences_in(method, &v) == occurrences(&block[i..=i + 1], &v) && assignments(rest, &v) == 0)
    };
    let deconstructed = deconstruction(context, method, outs, loop_body, &is_current).filter(|(parts, taken)| {
        let variables: Vec<u16> = parts.iter().flatten().copied().collect();
        !variables.is_empty() && fits(&variables, *taken)
    });
    let (local, parts, taken) = match deconstructed {
        Some((parts, taken)) => (parts.iter().flatten().copied().next()?, parts, taken),
        None => {
            let StmtKind::Assign(Expr::Local(local), current) = &loop_body.first()?.kind else { return None };
            if !is_current(current) || !fits(&[*local], 1) {
                return None;
            }
            (*local, Vec::new(), 1)
        }
    };
    let rest = &loop_body[taken..];
    let variables: Vec<u16> = if parts.is_empty() { vec![local] } else { parts.iter().flatten().copied().collect() };
    // 値型の列挙できるもの（`JsonElement.ObjectEnumerator`）は、`GetEnumerator()` をアドレスを通して呼ぶ。foreach の対象は、
    // その先の変数（`foreach (… in ref x)` は C# に無い。`foreach (… in x)` も変数のアドレスで呼ぶので、IL は同じ）。
    let collection = match &**collection {
        Expr::AddressOf(inner) => (**inner).clone(),
        other => other.clone(),
    };
    let mut stmt = Stmt::new(StmtKind::Foreach { local, collection, body: rest.to_vec(), parts }, block[i].il);
    stmt.absorb(&block[i]);
    stmt.absorb(loop_stmt);
    for taken in &loop_body[..taken] {
        stmt.absorb(taken);
    }
    for s in finally {
        stmt.absorb(s);
    }
    declared.extend(variables);
    // 使い回しの列挙子（ほかの組でも使う）は、ほかの組が foreach にならなければ、本体の頭で宣言する。
    if let (Expr::Local(e), true) = (enumerator, alone) {
        declared.insert(*e);
    }
    Some(stmt)
}

/// foreach の本体の頭の、タプルの分解。`t = e.Current; a = t.Item1; …`（t はここでしか使わない）か、`a = e.Current.ItemN;` の並び。
/// Item1 から順の変数（使わないものは `None`）と、頭の文の数。
fn deconstruction(context: &Context, method: &HashMap<u16, usize>, temps: &HashSet<u16>, body: &[Stmt], is_current: &impl Fn(&Expr) -> bool) -> Option<(Vec<Option<u16>>, usize)> {
    let (holder, start) = match &body.first()?.kind {
        StmtKind::Assign(holder @ (Expr::Local(_) | Expr::Temp(_)), current) if is_current(current) => (Some(holder.clone()), 1),
        _ => (None, 0),
    };
    // `Deconstruct` を持つ型（record struct など）: `e.Current.Deconstruct(out a, out b);`（写しなら `t.Deconstruct(…)`）。
    if let Some(StmtKind::Expr(call @ Expr::Call { target: Some(target), args, .. })) = body.get(start).map(|s| &s.kind) {
        let on_holder = holder.as_ref().is_some_and(|h| refers_to(target, h));
        if (on_holder || (holder.is_none() && is_current(strip_address(target)))) && call_name(context, call).is_some_and(|(name, _)| name == "Deconstruct") {
            let outs: Option<Vec<Option<u16>>> = args
                .iter()
                .map(|arg| match arg {
                    Expr::AddressOf(inner) => match **inner {
                        Expr::Local(l) => Some(Some(l)),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            let mut outs = outs.filter(|outs| !outs.is_empty())?;
            let mut taken = start + 1;
            // Debug は `out` で一時の変数に受け、利用者の変数へ写す（`Deconstruct(out t1, out t2); string a = t1; Area b = t2;`）。
            // 一時の変数（ほかの foreach でも使い回す）は、`out` と写しのほかに出てこないもの。
            // 値型の要素は、評価スタックの一時変数を通ることがある（`s = t2; a = t1; b = s;`）。
            if outs.iter().flatten().all(|o| temps.contains(o)) {
                let mut mapped: HashMap<u16, u16> = HashMap::new();
                let mut pending: HashMap<u32, u16> = HashMap::new();
                let mut k = taken;
                while let Some(stmt) = body.get(k) {
                    match &stmt.kind {
                        StmtKind::Assign(Expr::Local(user), Expr::Local(read)) if outs.contains(&Some(*read)) && !mapped.contains_key(read) => {
                            mapped.insert(*read, *user);
                        }
                        StmtKind::Assign(spill @ Expr::Temp(t), Expr::Local(read)) if outs.contains(&Some(*read)) && occurrences(body, spill) == 2 => {
                            pending.insert(*t, *read);
                        }
                        StmtKind::Assign(Expr::Local(user), Expr::Temp(t)) if pending.contains_key(t) => {
                            let read = pending.remove(t).unwrap_or_default();
                            mapped.insert(read, *user);
                        }
                        _ => break,
                    }
                    k += 1;
                    if mapped.len() == outs.len() {
                        break;
                    }
                }
                if mapped.len() == outs.len() && pending.is_empty() {
                    taken = k;
                    outs = outs.iter().map(|o| o.and_then(|o| mapped.get(&o).copied())).collect();
                }
            }
            if let Some(holder) = &holder {
                let total = match holder {
                    Expr::Local(_) => occurrences_in(method, holder),
                    _ => occurrences(body, holder),
                };
                if occurrences(&body[..taken], holder) != total {
                    return None;
                }
            }
            return Some((outs, taken));
        }
    }
    let mut parts: Vec<Option<u16>> = Vec::new();
    let mut taken = start;
    while let Some(StmtKind::Assign(Expr::Local(part), Expr::Field { target: Some(target), token })) = body.get(taken).map(|s| &s.kind) {
        let from_holder = holder.as_ref().is_some_and(|h| refers_to(target, h));
        if !from_holder && !(holder.is_none() && is_current(target)) {
            break;
        }
        let (index, arity) = tuple_item(context, *token)?;
        if parts.is_empty() {
            parts = vec![None; arity];
        }
        if parts.len() != arity || parts[index].is_some() || parts.contains(&Some(*part)) {
            return None;
        }
        parts[index] = Some(*part);
        taken += 1;
    }
    if parts.is_empty() {
        return None;
    }
    // 写しの t は、この並びの中だけで使う。
    if let Some(holder) = &holder {
        let used = occurrences(&body[..taken], holder);
        let total = match holder {
            Expr::Local(_) => occurrences_in(method, holder),
            _ => occurrences(body, holder),
        };
        if used != total || occurrences(&body[taken..], holder) != 0 {
            return None;
        }
    }
    Some((parts, taken))
}

/// `ValueTuple<…>` の `ItemN` のフィールドなら、0 始まりの番号と、タプルの要素の数（7 まで。それより大きいものは `Rest` を通る）。
fn tuple_item(context: &Context, token: u32) -> Option<(usize, usize)> {
    let (_, name) = context.names.field_parts(token, &Default::default());
    let index: usize = name.strip_prefix("Item")?.parse().ok()?;
    let owner = context.names.method_owner(token)?;
    let arity = (1..=7).find(|n| context.names.is_system_generic(owner, &format!("ValueTuple`{n}")))?;
    (1..=arity).contains(&index).then_some((index - 1, arity))
}

/// `r = X; try { 本体 } finally { r.Dispose(); }` または `r?.Dispose()` → `using (T r = X) { 本体 }`。
/// r は、ほかで使わず、本体で代入しないこと。型が別アセンブリでも戻す。
/// `GetEnumerator` の結果と、その `MoveNext` だけの while は戻さない。
pub(super) fn using_blocks(context: &Context, body: &mut Vec<Stmt>, declared: &mut HashSet<u16>) {
    let counts = local_occurrences(body);
    for_each_block(body, &mut |block| {
        let mut i = 0;
        while i + 1 < block.len() {
            let rewritten = (|| {
                let StmtKind::Assign(resource @ Expr::Local(local), value) = &block[i].kind else { return None };
                let StmtKind::Try { body: protected, catches, finally: Some(finally), fault: None } = &block[i + 1].kind else { return None };
                if !catches.is_empty() || !disposes(context, finally, resource, protected, value) || assignments(protected, resource) != 0 {
                    return None;
                }
                if occurrences_in(&counts, resource) != occurrences(&block[i..=i + 1], resource) {
                    return None;
                }
                let mut stmt = Stmt::new(StmtKind::Using { local: Some(*local), resource: value.clone(), body: protected.clone() }, block[i].il);
                stmt.absorb(&block[i]);
                for s in finally {
                    stmt.absorb(s);
                }
                declared.insert(*local);
                Some(stmt)
            })();
            if let Some(stmt) = rewritten {
                block.splice(i..=i + 1, [stmt]);
            }
            i += 1;
        }
    });
}

/// `o = X; f = false; try { Monitor.Enter(o, ref f); 本体 } finally { if (f) Monitor.Exit(o); }` → `lock (X) { 本体 }`。
pub(super) fn lock_blocks(context: &Context, body: &mut Vec<Stmt>, declared: &mut HashSet<u16>) {
    let counts = local_occurrences(body);
    for_each_block(body, &mut |block| {
        let mut i = 0;
        while i + 2 < block.len() {
            let rewritten = (|| {
                let StmtKind::Assign(object @ Expr::Local(o), target) = &block[i].kind else { return None };
                let StmtKind::Assign(taken @ Expr::Local(f), Expr::Bool(false)) = &block[i + 1].kind else { return None };
                let StmtKind::Try { body: protected, catches, finally: Some(finally), fault: None } = &block[i + 2].kind else { return None };
                let enter = protected.first()?;
                let StmtKind::Expr(enter_call @ Expr::Call { args, .. }) = &enter.kind else { return None };
                if !catches.is_empty() || call_name(context, enter_call)? != ("Enter".into(), "Monitor".into()) || args.len() != 2 || args[0] != *object || !refers_to(&args[1], taken) {
                    return None;
                }
                let [Stmt { kind: StmtKind::If { condition, then, otherwise }, .. }] = finally.as_slice() else { return None };
                let [Stmt { kind: StmtKind::Expr(exit_call @ Expr::Call { args: exit_args, .. }), .. }] = then.as_slice() else { return None };
                if condition != taken || !otherwise.is_empty() || call_name(context, exit_call)? != ("Exit".into(), "Monitor".into()) || exit_args.first() != Some(object) {
                    return None;
                }
                let inside = &block[i..=i + 2];
                if occurrences_in(&counts, object) != occurrences(inside, object) || occurrences_in(&counts, taken) != occurrences(inside, taken) || occurrences(&protected[1..], object) != 0 {
                    return None;
                }
                let mut stmt = Stmt::new(StmtKind::Lock { target: target.clone(), body: protected[1..].to_vec() }, block[i].il);
                for s in inside.iter().chain(std::iter::once(enter)).chain(finally.iter()) {
                    stmt.absorb(s);
                }
                declared.insert(*o);
                declared.insert(*f);
                Some(stmt)
            })();
            if let Some(stmt) = rewritten {
                block.splice(i..=i + 2, [stmt]);
            }
            i += 1;
        }
    });
}

/// `System.String` のメソッド（`get_Length`、`get_Chars`）を呼ぶ式か。文脈が無ければ（単体試験）見分けない。
fn is_string_member(context: Option<&Context>, expr: &Expr, name: &str) -> bool {
    let Some(context) = context else { return false };
    call_name(context, expr).is_some_and(|(found, declaring)| found == name && (declaring == "string" || declaring == "System.String"))
}

/// どの出番も foreach の組（`e = X.GetEnumerator();` と、それに続く try）の中にある列挙子のローカル変数。Release は同じ型の
/// 列挙子の変数を、続く foreach でも使い回す。それぞれの組の値は、その組の頭で入れ直したものなので、組ごとに foreach にできる。
fn region_enumerators(context: &Context, body: &[Stmt], counts: &HashMap<u16, usize>) -> HashSet<u16> {
    let mut inside: HashMap<u16, usize> = HashMap::new();
    visit_blocks(body, &mut |block| {
        for k in 0..block.len().saturating_sub(1) {
            let StmtKind::Assign(target @ Expr::Local(local), call) = &block[k].kind else { continue };
            if !matches!(call, Expr::Call { .. }) {
                continue;
            }
            if !call_name(context, call).is_some_and(|(name, _)| name == "GetEnumerator") || !matches!(block[k + 1].kind, StmtKind::Try { .. }) {
                continue;
            }
            *inside.entry(*local).or_insert(0) += occurrences(&block[k..=k + 1], target);
        }
    });
    inside.into_iter().filter(|(local, n)| counts.get(local) == Some(n)).map(|(local, _)| local).collect()
}

/// アドレス（`&x`）なら中身。
fn strip_address(expr: &Expr) -> &Expr {
    match expr {
        Expr::AddressOf(inner) => inner,
        other => other,
    }
}

/// どの出番も、`Deconstruct` の `out` の引数か、別のローカル変数へのそのままの写し（`a = t;`）の右辺のローカル変数（Debug が
/// 分解の foreach で使う一時の変数。続く foreach でも使い回す）。
fn deconstruct_temps(context: &Context, body: &[Stmt], counts: &HashMap<u16, usize>) -> HashSet<u16> {
    let mut seen: HashMap<u16, usize> = HashMap::new();
    visit(body, &mut |s| match &s.kind {
        StmtKind::Expr(call @ Expr::Call { args, .. }) if call_name(context, call).is_some_and(|(name, _)| name == "Deconstruct") => {
            for arg in args {
                if let Expr::AddressOf(inner) = arg {
                    if let Expr::Local(l) = **inner {
                        *seen.entry(l).or_insert(0) += 1;
                    }
                }
            }
        }
        StmtKind::Assign(Expr::Local(_) | Expr::Temp(_), Expr::Local(read)) => *seen.entry(*read).or_insert(0) += 1,
        // 値型の `out` の変数を、既定値で消す文（`out` で必ず上書きされる）。
        StmtKind::Assign(Expr::Local(cleared), Expr::Default(_) | Expr::Null) => *seen.entry(*cleared).or_insert(0) += 1,
        _ => {}
    });
    seen.into_iter().filter(|(local, n)| counts.get(local) == Some(n)).map(|(local, _)| local).collect()
}
