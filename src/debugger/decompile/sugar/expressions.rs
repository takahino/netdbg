//! 式の形: `?.`、`??`、三項演算子、デリゲートの使い回し、初期化子、配列の要素、文字列の連結、複合代入。

use super::*;

/// `t = F; s = t; if (t == null) { u = Y; F = u; s = u; } … s …` → `… F ?? (F = Y) …`（デリゲートを使い回すための、
/// コンパイラの形）。s はここでしか使わない。
pub(super) fn coalesce_assign(context: &Context, block: &mut Vec<Stmt>) {
    let mut i = 0;
    while i + 3 < block.len() {
        let rewritten = (|| {
            let StmtKind::Assign(t @ Expr::Temp(_), field) = &block[i].kind else { return None };
            let StmtKind::Assign(s @ Expr::Temp(_), copied) = &block[i + 1].kind else { return None };
            let StmtKind::If { condition, then, otherwise } = &block[i + 2].kind else { return None };
            if copied != t || is_null(condition) != Some(t) || !otherwise.is_empty() || !matches!(field, Expr::Field { target: None, .. }) {
                return None;
            }
            let [Stmt { kind: StmtKind::Assign(u @ Expr::Temp(_), created), .. }, Stmt { kind: StmtKind::Assign(stored, from_u), .. }, Stmt { kind: StmtKind::Assign(s2, from_u2), .. }] = then.as_slice() else { return None };
            if stored != field || from_u != u || s2 != s || from_u2 != u {
                return None;
            }
            if occurrences(block, s) != 3 || occurrences(&block[i + 3..i + 4], s) != 1 || occurrences(block, t) != 3 {
                return None;
            }
            // コンパイラが作った使い回し用のフィールド（`<>O`、`<>9__`）なら、作る式だけを書く（使い回しはコンパイラの都合）。
            let value = if is_cache_field(context, field) { created.clone() } else { Expr::Coalesce(field.clone().boxed(), Expr::Assign(field.clone().boxed(), created.clone().boxed()).boxed()) };
            let mut next = block[i + 3].clone();
            for e in next.expressions_mut() {
                substitute(e, s, &value);
            }
            let mut stmt = Stmt::new(next.kind.clone(), block[i].il);
            for absorbed in &block[i..=i + 3] {
                stmt.absorb(absorbed);
            }
            Some(stmt)
        })();
        if let Some(stmt) = rewritten {
            block.splice(i..=i + 3, [stmt]);
        }
        i += 1;
    }
}

/// `if (v == null) { t = <>9__0_0; …; if (t != null) goto L; 作る } L:`（`v ?? (既定のラムダ)`）の goto を外して、
/// `if (t == null) { 作る }` にする。L へ飛ぶのがそれだけなら、ラベルも消す。
pub(super) fn cached_guards(context: &Context, body: &mut Vec<Stmt>) {
    let counts = label_counts(body);
    for_each_block(body, &mut |block| {
        let mut k = 0;
        while k + 1 < block.len() {
            let (head, tail) = block.split_at_mut(k + 1);
            let StmtKind::Label(label) = tail[0].kind else {
                k += 1;
                continue;
            };
            let opened = match &mut head[k].kind {
                StmtKind::If { then, otherwise, .. } if otherwise.is_empty() => open_guard(context, then, label),
                _ => false,
            };
            if opened && counts.get(&label) == Some(&1) {
                let removed = block.remove(k + 1);
                if let Some(next) = block.get_mut(k + 1) {
                    next.absorb(&removed);
                }
            }
            k += 1;
        }
    });
}

/// ブロックの終わりの `if (t != null) goto L; 残り` を `if (t == null) { 残り }` にする（t はデリゲートの使い回しのフィールド）。
fn open_guard(context: &Context, block: &mut Vec<Stmt>, label: Label) -> bool {
    let Some(at) = block.iter().position(|s| matches!(&s.kind, StmtKind::If { then, otherwise, .. } if otherwise.is_empty() && matches!(then.as_slice(), [Stmt { kind: StmtKind::Goto(l), .. }] if *l == label))) else { return false };
    let StmtKind::If { condition, .. } = &block[at].kind else { return false };
    let Some(tested) = not_null(condition).cloned() else { return false };
    let cached = block[..at].iter().any(|s| matches!(&s.kind, StmtKind::Assign(t, field) if *t == tested && is_cache_field(context, field)));
    if !cached || at + 1 == block.len() || block[at + 1..].iter().any(|s| matches!(s.kind, StmtKind::Label(_))) {
        return false;
    }
    let rest: Vec<Stmt> = block.drain(at + 1..).collect();
    block[at].kind = StmtKind::If { condition: Expr::Compare(CmpOp::Eq, tested.boxed(), Expr::Null.boxed()), then: rest, otherwise: Vec::new() };
    true
}

/// コンパイラがデリゲートを使い回す形（`t = <>9__0_0; …写し…; if (t == null) { u = new D(…); <>9__0_0 = u; …写し… }`）
/// から、使い回しを外して作る式だけにする。評価スタックの下に別の値（`list.Where(…)` の `list`）があると、分かれ道の
/// 両側で写す文が入るので、`coalesce_assign` の形にならない。写す文のうち、`t` を写すものは作る式に、ほかは一度だけに。
pub(super) fn delegate_caches(context: &Context, block: &mut Vec<Stmt>) {
    let mut i = 0;
    while i < block.len() {
        if let Some((end, replacement)) = delegate_cache_at(context, block, i) {
            let mut replacement = replacement;
            if let Some(first) = replacement.first_mut() {
                for absorbed in &block[i..=end] {
                    first.absorb(absorbed);
                }
            }
            block.splice(i..=end, replacement);
        }
        i += 1;
    }
}

/// `block[i]` から始まる使い回しの形の、終わりの添字（`if` の文）と、置き換える文。
pub(super) fn delegate_cache_at(context: &Context, block: &[Stmt], i: usize) -> Option<(usize, Vec<Stmt>)> {
    let StmtKind::Assign(t @ Expr::Temp(_), field) = &block[i].kind else { return None };
    if !is_cache_field(context, field) {
        return None;
    }
    // 一時変数への代入（写す文と、評価スタックで先に積んだ値を受ける文）が続き、そのあとに `if (t == null)`。
    let mut j = i + 1;
    while j < block.len() && matches!(&block[j].kind, StmtKind::Assign(Expr::Temp(_), v) if v == t || !mentions(v, t)) {
        j += 1;
    }
    let StmtKind::If { condition, then, otherwise } = &block.get(j)?.kind else { return None };
    if is_null(condition) != Some(t) || !otherwise.is_empty() {
        return None;
    }
    let [Stmt { kind: StmtKind::Assign(u @ Expr::Temp(_), created @ Expr::NewDelegate { .. }), .. }, Stmt { kind: StmtKind::Assign(stored, from_u), .. }, copies @ ..] = then.as_slice() else { return None };
    if stored != field || from_u != u {
        return None;
    }
    // 中の写しは、どれも外にも同じ先への写しがあり、値が同じもの（`t` の所は `u`）。外で写した一時変数を通しても同じ
    // （分かれ道の両側へ、別の一時変数で渡した形: 外 `s53 = s4b; s6a = s4b;`、中 `s6a = s53;`）。
    let outside = &block[i + 1..j];
    let copied: Vec<(&Expr, &Expr)> = outside.iter().filter_map(|s| if let StmtKind::Assign(a, v) = &s.kind { v.is_simple().then_some((a, v)) } else { None }).collect();
    fn copy_of<'s>(copied: &[(&'s Expr, &'s Expr)], e: &Expr) -> Option<&'s Expr> {
        copied.iter().find(|(a, _)| *a == e).map(|(_, v)| *v)
    }
    fn resolve<'s>(copied: &[(&'s Expr, &'s Expr)], e: &'s Expr) -> &'s Expr {
        let mut current = e;
        // 写しの写しは、たかだか写しの数だけたどる。
        for _ in 0..copied.len() {
            match copy_of(copied, current) {
                Some(next) if matches!(current, Expr::Temp(_)) => current = next,
                _ => break,
            }
        }
        current
    }
    for inner in copies {
        let StmtKind::Assign(a, x) = &inner.kind else { return None };
        let y = copy_of(&copied, a)?;
        if !(resolve(&copied, x) == resolve(&copied, y) || (x == u && y == t)) {
            return None;
        }
    }
    // t と u は、ここでしか使わない。
    if occurrences(&block[j + 1..], t) != 0 || occurrences(&block[j + 1..], u) != 0 {
        return None;
    }
    let replacement = outside
        .iter()
        .map(|s| {
            let StmtKind::Assign(target, value) = &s.kind else { unreachable!() };
            let value = if value == t { created.clone() } else { value.clone() };
            Stmt::new(StmtKind::Assign(target.clone(), value), s.il)
        })
        .collect();
    Some((j, replacement))
}

/// `t = new T[n]; t[0] = a; t[1] = b; …`（要素を順に、間に別の文を挟まず）→ `t = new T[] { a, b, … }`。
pub(super) fn array_elements(block: &mut Vec<Stmt>) {
    let mut i = 0;
    while i < block.len() {
        let rewritten = (|| {
            let StmtKind::Assign(array @ Expr::Temp(_), Expr::NewArray { element, size }) = &block[i].kind else { return None };
            let Expr::Int(count) = **size else { return None };
            let count = usize::try_from(count).ok().filter(|&c| c > 0 && i + c < block.len())?;
            let mut values = Vec::with_capacity(count);
            for k in 0..count {
                let StmtKind::Assign(Expr::Element { array: a, index }, value) = &block[i + 1 + k].kind else { return None };
                if **a != *array || **index != Expr::Int(k as i64) || mentions(value, array) {
                    return None;
                }
                values.push(value.clone());
            }
            let mut stmt = Stmt::new(StmtKind::Assign(array.clone(), Expr::ArrayInit { element: *element, values }), block[i].il);
            for absorbed in &block[i..=i + count] {
                stmt.absorb(absorbed);
            }
            Some((stmt, i + count))
        })();
        if let Some((stmt, end)) = rewritten {
            block.splice(i..=end, [stmt]);
        }
        i += 1;
    }
}

/// `t = new C(…); t.Add(a); t.Add(b); … t …` → `… new C(…) { a, b } …`、`t = new C(…); t.X = 1; … t …` →
/// `… new C(…) { X = 1 } …`（t は一時変数で、ここでしか使わない）。系列点は、まとめた先の文に残す。
///
/// t がローカル変数のこともある。値型（`initobj` か `new` のあと、アドレスを通して setter を呼ぶ）と、Debug の Roslyn が
/// 初期化子を作るのに使い回すローカル変数（.NET 10 の `required` / `init` のメンバーを持つ型など。`m = new T(); m.X = 1;
/// a = m; m = new T(); …`）。`method` はメソッド全体のローカル変数ごとの出てくる数（まとめたら減らす）。
///
/// 入れ子の初期化子（`F(k, new C { A = 1, Parent = F(k2, new C { … }) })`）は、評価の順で外側の代入の並びの間に内側の作成が
/// 挟まるので、内側からまとめ、変わらなくなるまで繰り返す。
///
/// `temps_only` なら、一時変数だけをまとめる（一時変数をしまったあとの 2 回目。利用者のローカル変数を取り込まない）。
pub(super) fn initializers(context: &Context, method: &mut HashMap<u16, usize>, block: &mut Vec<Stmt>, temps_only: bool) {
    while initializers_once(context, method, block, temps_only) {}
}

/// `initializers` の 1 回分。まとめたものがあれば true。
fn initializers_once(context: &Context, method: &mut HashMap<u16, usize>, block: &mut Vec<Stmt>, temps_only: bool) -> bool {
    let mut changed = false;
    let mut i = 0;
    while i + 2 < block.len() {
        let rewritten = (|| {
            // 参照型は `t = new T(…)` の一時変数。値型は、ローカル変数に `initobj`（`V = default(T)`）か `V = new T(…)` で作り、
            // setter とフィールドへの代入はそのアドレス（`&V`）を通す（`: this(new Key { ColorType = 0 })`）。
            let (temp, created) = match &block[i].kind {
                StmtKind::Assign(temp @ Expr::Temp(_), created @ Expr::New { .. }) => (temp, created),
                // record の写し（`x with { X = 1 }`）。
                StmtKind::Assign(temp @ Expr::Temp(_), created) if context.names.is_record_clone(created) => (temp, created),
                // 構造体の写しは、init のプロパティへの代入だけのとき（下で確かめる）。
                StmtKind::Assign(temp @ Expr::Local(_), created) => (temp, created),
                _ => return None,
            };
            let local = matches!(temp, Expr::Local(_));
            if local && temps_only {
                return None;
            }
            let copied = local && !matches!(created, Expr::New { .. } | Expr::Default(_)) && !context.names.is_record_clone(created);
            let is_target = |target: &Expr| target == temp || (local && matches!(target, Expr::AddressOf(inner) if **inner == *temp));
            // `Add` を呼んでいても、IEnumerable でない型には、コレクション初期化子を書けない（CS1922）。
            let collection_type = !local && matches!(created, Expr::New { method, .. } if context.names.method_owner(*method).is_some_and(|owner| context.names.is_collection_type(owner)));
            let (mut collection, mut members) = (Vec::new(), Vec::new());
            let mut j = i + 1;
            while j < block.len() {
                match &block[j].kind {
                    StmtKind::Expr(call @ Expr::Call { target: Some(target), args, .. }) if **target == *temp && members.is_empty() && collection_type && call_name(context, call).is_some_and(|(n, _)| n == "Add") => {
                        if args.iter().any(|a| mentions(a, temp)) {
                            break;
                        }
                        collection.push(args.clone());
                    }
                    StmtKind::Assign(member @ (Expr::Field { target: Some(target), .. } | Expr::Property { target: Some(target), .. }), value) if is_target(target) && collection.is_empty() => {
                        if mentions(value, temp) {
                            break;
                        }
                        // 構造体の写しの `with` と言い切れるのは、アドレスを通した init のプロパティへの代入だけ（C# では、初期化子と
                        // with の外で代入できない）。
                        if copied && !matches!(member, Expr::Property { method, target: Some(t), .. } if matches!(**t, Expr::AddressOf(_)) && context.names.is_init_only(*method)) {
                            break;
                        }
                        let name = match member {
                            Expr::Field { token, .. } => context.names.field_parts(*token, &Default::default()).1,
                            Expr::Property { method, args, .. } if args.is_empty() => super::super::names::ident(context.names.method_ref(*method, &Default::default())?.name.get(4..)?),
                            _ => break,
                        };
                        members.push((name, value.clone()));
                    }
                    _ => break,
                }
                j += 1;
            }
            if (collection.is_empty() && members.is_empty()) || j >= block.len() {
                return None;
            }
            let used = j - i - 1;
            // 一時変数はこの 2 + used か所だけ。ローカル変数は、作ってから読むまでの間がそれだけ（ほかの所は下で確かめる）。
            let span = if local { occurrences(&block[i..=j], temp) } else { occurrences(block, temp) };
            if span != used + 2 || occurrences(&block[j..=j], temp) != 1 {
                return None;
            }
            // 値型のローカル変数は、メソッドのほかのブロックで使わず、続く文では値として読む（アドレスでない）。値を作る式が
            // `default(T)` なら、初期化子が無ければ戻さない。
            if local {
                let address = Expr::AddressOf(temp.clone().boxed());
                if occurrences(&block[j..=j], &address) != 0 || members.is_empty() {
                    return None;
                }
                if occurrences_in(method, temp) != used + 2 && !reused_dead_after(block, i, j, temp, occurrences_in(method, temp)) {
                    return None;
                }
            }
            let value = match created {
                Expr::Call { target: Some(source), .. } if context.names.is_record_clone(created) => Expr::With { source: source.clone(), members },
                source if copied => Expr::With { source: source.clone().boxed(), members },
                _ => Expr::Initializer { new: created.clone().boxed(), collection, members },
            };
            let mut next = block[j].clone();
            for e in next.expressions_mut() {
                substitute(e, temp, &value);
            }
            let mut stmt = Stmt::new(next.kind.clone(), block[i].il);
            for absorbed in &block[i..=j] {
                stmt.absorb(absorbed);
            }
            Some((stmt, j, if let Expr::Local(l) = temp { Some((*l, used + 2)) } else { None }))
        })();
        if let Some((stmt, j, folded)) = rewritten {
            block.splice(i..=j, [stmt]);
            changed = true;
            if let Some((local, count)) = folded {
                if let Some(c) = method.get_mut(&local) {
                    *c = c.saturating_sub(count);
                }
            }
        }
        i += 1;
    }
    changed
}

/// 使い回すローカル変数 `temp` を、`block[i]` で作り `block[j]` で一度だけ読むとき、その値をほかで読まないか: メソッドの中で
/// `temp` が出てくるのはこのブロックの中だけ（`total` 回）で、`block[i]` より前には出ず、`block[j]` のあとに次に出てくるのは
/// 新しい値の代入（値は `temp` を読まない）か、もう出てこない。ループの本体でも、最初に出てくるのが代入なので、前の回の値は
/// 読まれない。
fn reused_dead_after(block: &[Stmt], i: usize, j: usize, temp: &Expr, total: usize) -> bool {
    if occurrences(block, temp) != total || occurrences(&block[..i], temp) != 0 {
        return false;
    }
    match block[j + 1..].iter().find(|s| occurrences(std::slice::from_ref(*s), temp) > 0) {
        None => true,
        Some(next) => matches!(&next.kind, StmtKind::Assign(target, value) if target == temp && !mentions(value, temp)) && occurrences(std::slice::from_ref(next), temp) == 1,
    }
}

/// `if (c) { } else { S }` → `if (!c) { S }`。
pub(super) fn empty_then(block: &mut [Stmt]) {
    for stmt in block.iter_mut() {
        if let StmtKind::If { condition, then, otherwise } = &mut stmt.kind {
            if then.is_empty() && !otherwise.is_empty() {
                *condition = negate(condition.clone());
                std::mem::swap(then, otherwise);
            }
        }
    }
}

/// `x = x + v` → `x += v`、`x = x + 1` → `x++`。
pub(super) fn compound(context: &Context, block: &mut [Stmt]) {
    for stmt in block.iter_mut() {
        let StmtKind::Assign(target, Expr::Binary(op, left, right)) = &stmt.kind else { continue };
        if !same_target(context, left, target) || !stable_target(target) {
            continue;
        }
        let one = matches!(**right, Expr::Int(1) | Expr::Long(1));
        stmt.kind = match op {
            BinOp::Add | BinOp::Sub if one => StmtKind::Increment { target: target.clone(), decrement: *op == BinOp::Sub },
            _ => StmtKind::Compound { target: target.clone(), op: *op, value: (**right).clone() },
        };
    }
}
