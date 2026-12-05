//! 受け手が `Nullable<T>` の `?.` と、C# のコンパイラが使い回す一時変数。
//!
//! `line?.Width` は IL では `!line.HasValue ? default(int?) : new int?(line.GetValueOrDefault().Width)` になる。受け手が
//! 式なら、先にローカル変数へ入れ（`tmp = X;`）、そのアドレスを写して（`ref R = ref tmp;`）から調べる。
//! `default(int?)` は、型ごとに 1 つの一時変数（`int3 = default; s = int3;`）を通る。コンパイラはこの変数を、同じ型の
//! 別の `?.` でも使い回すので、読む数で「ここでしか使わない」とは判定できない。`short_lived_locals` で、読む直前に必ず
//! 同じブロックで値を入れ直している変数を見分ける。

use super::*;

/// 読むたびに、同じブロックの少し前（間に `ref R = ref 変数;` の写しだけを挟んでよい）で値を入れ直しているローカル変数。
/// 間にラベルが無いので、読む値はいつもその代入のもの。その代入と読みを消しても、ほかの読みには効かない。
/// ループの条件（何度も評価する）や catch のフィルターで読む変数は入れない。
pub(super) fn short_lived_locals(body: &[Stmt]) -> HashSet<u16> {
    let mut candidates: HashSet<u16> = HashSet::new();
    for_each_local(body, &mut |local| {
        candidates.insert(local);
    });
    let mut rejected = HashSet::new();
    check_block(body, &mut rejected);
    candidates.retain(|local| !rejected.contains(local));
    candidates
}

/// 読みのうち、直前の代入が見つからないものの変数を `rejected` に入れる。
fn check_block(block: &[Stmt], rejected: &mut HashSet<u16>) {
    for (k, stmt) in block.iter().enumerate() {
        let repeated = matches!(stmt.kind, StmtKind::While { .. } | StmtKind::DoWhile { .. } | StmtKind::For { .. } | StmtKind::Foreach { .. } | StmtKind::Try { .. });
        for local in reads_of(stmt) {
            if repeated || !assigned_before(block, k, local) {
                rejected.insert(local);
            }
        }
        // 宣言の変数は欄に入っていて、`reads_of` は数えない。foreach / using / fixed の変数は、ここで扱わない。
        if let StmtKind::Foreach { local, .. } | StmtKind::Using { local: Some(local), .. } | StmtKind::Fixed { local, .. } = &stmt.kind {
            rejected.insert(*local);
        }
        stmt.for_each_block(&mut |inner| check_block(inner, rejected));
    }
}

/// 文そのものの式（入れ子のブロックは除く）で読むローカル変数。`変数 = …` の代入先は読みではない。
fn reads_of(stmt: &Stmt) -> Vec<u16> {
    let mut reads = Vec::new();
    let mut collect = |expr: &Expr| {
        expr.walk(&mut |e| {
            if let Expr::Local(local) = e {
                reads.push(*local);
            }
        })
    };
    match &stmt.kind {
        StmtKind::Assign(Expr::Local(_), value) => collect(value),
        _ => stmt.for_each_expression(&mut |e| collect(e)),
    }
    reads
}

/// `block[k]` より前の、同じブロックの文に `local = 値`（値は local を読まない）があり、間の文が local に触れず
/// （`ref R = ref local;` の写しは除く）、ラベルを持たないか。
fn assigned_before(block: &[Stmt], k: usize, local: u16) -> bool {
    const WINDOW: usize = 3;
    let target = Expr::Local(local);
    for back in 1..=WINDOW.min(k) {
        let stmt = &block[k - back];
        match &stmt.kind {
            StmtKind::Assign(Expr::Local(l), value) if *l == local => return !mentions(value, &target),
            StmtKind::Declare { local: l, value } if *l == local => return !mentions(value, &target),
            StmtKind::Assign(Expr::Temp(_), Expr::AddressOf(inner)) if **inner == target => continue,
            _ => {}
        }
        if any_stmt(std::slice::from_ref(stmt), |s| matches!(s.kind, StmtKind::Label(_))) || occurrences(std::slice::from_ref(stmt), &target) > 0 {
            return false;
        }
    }
    false
}

/// `slot = default; t = slot;`（slot は使い回しの一時変数）を `t = null` にする。`default(T)` の型引数は null と書けないので、
/// そのまま `t = default(T)`。
pub(super) fn materialized_defaults(context: &Context, body: &mut Vec<Stmt>) {
    let short_lived = short_lived_locals(body);
    for_each_block(body, &mut |block| {
        let mut i = 0;
        while i + 1 < block.len() {
            let folded = (|| {
                let StmtKind::Assign(Expr::Local(slot), value @ (Expr::Default(_) | Expr::Null)) = &block[i].kind else { return None };
                let StmtKind::Assign(target, Expr::Local(read)) = &block[i + 1].kind else { return None };
                if read != slot || !short_lived.contains(slot) || mentions(target, &Expr::Local(*slot)) {
                    return None;
                }
                let value = match value {
                    // Nullable と参照型だけが null（`default(ValueTask)` は null と書けない）。
                    Expr::Default(ty)
                        if matches!(ty.unmodified(), Ty::Generic { token, .. } | Ty::Named { token, .. } if context.names.is_nullable_type(*token))
                            || matches!(ty.unmodified(), Ty::Named { value_type: false, .. } | Ty::Generic { value_type: false, .. } | Ty::String | Ty::Object) =>
                    {
                        Expr::Null
                    }
                    Expr::Default(_) => value.clone(),
                    _ => Expr::Null,
                };
                let mut stmt = Stmt::new(StmtKind::Assign(target.clone(), value), block[i].il);
                stmt.absorb(&block[i]);
                stmt.absorb(&block[i + 1]);
                Some(stmt)
            })();
            if let Some(stmt) = folded {
                block.splice(i..=i + 1, [stmt]);
            }
            i += 1;
        }
    });
}

/// 受け手が `Nullable<T>` の `?.` を戻す。受け手が変数なら式の中だけで、`tmp = X; [ref R = ref tmp;] … tmp …` の形なら
/// 一時変数を消して X を入れる。
pub(super) fn nullable_conditionals(context: &Context, body: &mut Vec<Stmt>) {
    for_each_block(body, &mut |block| nullable_returns(context, block));
    let short_lived = short_lived_locals(body);
    let counts = local_occurrences(body);
    for_each_block(body, &mut |block| nullable_temps(context, block, &short_lived, &counts));
    visit_expressions_mut(body, &mut |expr| {
        let Some(root) = tested_root(context, expr) else { return };
        if !matches!(root, Expr::Arg(_) | Expr::Local(_)) {
            return;
        }
        if let Some(lifted) = lift_nullable(context, expr, &root, None, &root) {
            *expr = lifted;
        }
    });
}

/// Release の `if (!t.HasValue) return 既定; return t.GetValueOrDefault().M;` を `return !t.HasValue ? 既定 : …;` にする
/// （このあとで `?.` にする）。あとの return が、Nullable<T> の `GetValueOrDefault()` を呼ぶときだけ。
fn nullable_returns(context: &Context, block: &mut Vec<Stmt>) {
    let mut i = 0;
    while i + 1 < block.len() {
        let folded = (|| {
            let StmtKind::If { condition, then, otherwise } = &block[i].kind else { return None };
            let [Stmt { kind: StmtKind::Return(Some(first)), .. }] = then.as_slice() else { return None };
            let StmtKind::Return(Some(second)) = &block[i + 1].kind else { return None };
            let conditional = Expr::Conditional(condition.clone().boxed(), first.clone().boxed(), second.clone().boxed());
            if !otherwise.is_empty() || tested_root(context, &conditional).is_none() {
                return None;
            }
            let mut unwraps = false;
            second.walk(&mut |e| unwraps |= matches!(e, Expr::Call { method, .. } if is_nullable_member(context, *method, "GetValueOrDefault")));
            if !unwraps {
                return None;
            }
            let mut stmt = Stmt::new(StmtKind::Return(Some(conditional)), block[i].il);
            stmt.absorb(&block[i]);
            stmt.absorb(&then[0]);
            stmt.absorb(&block[i + 1]);
            Some(stmt)
        })();
        if let Some(stmt) = folded {
            block.splice(i..=i + 1, [stmt]);
        }
        i += 1;
    }
}

/// `tmp = X; [ref R = ref tmp;] stmt`（stmt の中に `!tmp.HasValue ? … : R.GetValueOrDefault().M`）。
fn nullable_temps(context: &Context, block: &mut Vec<Stmt>, short_lived: &HashSet<u16>, counts: &HashMap<u16, usize>) {
    let mut i = 0;
    while i + 1 < block.len() {
        let rewritten = (|| {
            let StmtKind::Assign(Expr::Local(tmp), value) = &block[i].kind else { return None };
            let root = Expr::Local(*tmp);
            if mentions(value, &root) {
                return None;
            }
            let (alias, at) = match &block[i + 1].kind {
                StmtKind::Assign(alias @ Expr::Temp(_), Expr::AddressOf(inner)) if **inner == root => (Some(alias.clone()), i + 2),
                _ => (None, i + 1),
            };
            let stmt = block.get(at)?;
            let mut next = stmt.clone();
            let mut found = 0;
            next.for_each_expression_mut(&mut |expr| found += lift_in(context, expr, &root, alias.as_ref(), value));
            if found != 1 || occurrences(std::slice::from_ref(&next), &root) > 0 || alias.as_ref().is_some_and(|alias| occurrences(std::slice::from_ref(&next), alias) > 0) {
                return None;
            }
            // tmp を読むのはこの式だけか（使い回しの一時変数なら、読む直前に入れ直している）。
            let used = occurrences(&block[i..=at], &root);
            if counts.get(tmp).copied() != Some(used) && !short_lived.contains(tmp) {
                return None;
            }
            if let Some(alias) = &alias {
                if occurrences(block, alias) != occurrences(&block[i + 1..=at], alias) {
                    return None;
                }
            }
            let mut rewritten = Stmt::new(next.kind.clone(), block[i].il);
            for absorbed in &block[i..=at] {
                rewritten.absorb(absorbed);
            }
            Some((rewritten, at))
        })();
        if let Some((stmt, at)) = rewritten {
            block.splice(i..=at, [stmt]);
        }
        i += 1;
    }
}

/// 式の中の、`root` を調べる `?:` を `value?.…` にする。置き換えた数。
fn lift_in(context: &Context, expr: &mut Expr, root: &Expr, alias: Option<&Expr>, value: &Expr) -> usize {
    if let Some(lifted) = lift_nullable(context, expr, root, alias, value) {
        *expr = lifted;
        return 1;
    }
    let mut found = 0;
    expr.for_each_child_mut(&mut |child| found += lift_in(context, child, root, alias, value));
    found
}

/// `?:` の条件が `x.HasValue`（否定も）なら、x。
fn tested_root(context: &Context, expr: &Expr) -> Option<Expr> {
    let Expr::Conditional(condition, _, _) = expr else { return None };
    let tested = match condition.as_ref() {
        Expr::Not(inner) => inner.as_ref(),
        other => other,
    };
    let Expr::Property { method, target: Some(target), args } = tested else { return None };
    if !args.is_empty() || !is_nullable_member(context, *method, "get_HasValue") {
        return None;
    }
    Some(match target.as_ref() {
        Expr::AddressOf(inner) => inner.as_ref().clone(),
        other => other.clone(),
    })
}

/// `!root.HasValue ? 既定 : root.GetValueOrDefault().M` → `value?.M`（既定が null でなければ `value?.M ?? 既定`）。
/// `alias` は root のアドレスを写した一時変数（`ref R = ref tmp;`）。
fn lift_nullable(context: &Context, expr: &Expr, root: &Expr, alias: Option<&Expr>, value: &Expr) -> Option<Expr> {
    let Expr::Conditional(condition, a, b) = expr else { return None };
    if tested_root(context, expr).as_ref() != Some(root) {
        return None;
    }
    let (access, fallback) = if matches!(condition.as_ref(), Expr::Not(_)) { (b.as_ref(), a.as_ref()) } else { (a.as_ref(), b.as_ref()) };
    let is_root = |e: &Expr| e == root || matches!(e, Expr::AddressOf(inner) if **inner == *root) || alias.is_some_and(|alias| e == alias);
    // 値そのもの（`!x.HasValue ? b : x.GetValueOrDefault()`）は `x ?? b`。
    if let Expr::Call { method, target: Some(target), args, .. } = access {
        if args.is_empty() && is_root(target) && is_nullable_member(context, *method, "GetValueOrDefault") {
            return (!mentions_root(fallback, &is_root)).then(|| Some(Expr::Coalesce(value.clone().boxed(), coalesce_fallback(context, *method, fallback)?.boxed()))).flatten();
        }
    }
    let access = peel_nullable_new(context, access);
    // 根は目印に置き換えてから、受け手がほかに残っていないかを見る（value が root そのものの形もあるので）。
    let marker = Expr::Temp(u32::MAX);
    let mut lifted = replace_value_root(context, &access, &is_root, &marker)?;
    let mut leftover = false;
    lifted.walk(&mut |e| leftover |= is_root(e));
    if leftover {
        return None;
    }
    substitute(&mut lifted, &marker, value);
    match fallback {
        Expr::Null => Some(lifted),
        Expr::Default(ty) if is_nullable_ty(context, ty) => Some(lifted),
        // M が null になりうるなら、`value?.M ?? 既定` は意味が変わる（`with_fallback`）。
        other => with_fallback(Some(context), lifted, &access, other),
    }
}

/// `x ?? b` の b。`?:` の枝の整数の定数は、T が bool なら true / false に、列挙型と char ならキャストにする。
fn coalesce_fallback(context: &Context, method: u32, fallback: &Expr) -> Option<Expr> {
    let Expr::Int(number) = fallback else { return Some(fallback.clone()) };
    let (arguments, _) = context.names.instantiation(method)?;
    Some(match arguments.first()? {
        Ty::Bool => Expr::Bool(*number != 0),
        to @ (Ty::Named { .. } | Ty::Char) => Expr::Convert { to: to.clone(), checked: false, value: fallback.clone().boxed() },
        _ => fallback.clone(),
    })
}

/// メンバーの連鎖（受け手の側だけをたどる）の根の `root.GetValueOrDefault()` を、`value?.` にする。
fn replace_value_root(context: &Context, expr: &Expr, is_root: &impl Fn(&Expr) -> bool, value: &Expr) -> Option<Expr> {
    let unwrapped = |target: &Expr| -> bool {
        let Expr::Call { method, target: Some(inner), args, .. } = target else { return false };
        args.is_empty() && is_root(inner) && is_nullable_member(context, *method, "GetValueOrDefault")
    };
    let receiver = |target: &Expr| -> Option<Expr> {
        if unwrapped(target) || matches!(target, Expr::AddressOf(inner) if unwrapped(inner)) {
            return Some(Expr::NullConditional(value.clone().boxed()));
        }
        match target {
            Expr::NullConditional(inner) => Some(Expr::NullConditional(replace_value_root(context, inner, is_root, value)?.boxed())),
            // 値型のフィールドを通る受け手（`ldflda Start; ldfld X`）。
            Expr::AddressOf(inner) => Some(Expr::AddressOf(replace_value_root(context, inner, is_root, value)?.boxed())),
            other => replace_value_root(context, other, is_root, value),
        }
    };
    match expr {
        Expr::Call { method, target: Some(target), args, virtual_call } if !args.iter().any(|arg| mentions_root(arg, is_root)) => {
            Some(Expr::Call { method: *method, target: Some(receiver(target)?.boxed()), args: args.clone(), virtual_call: *virtual_call })
        }
        Expr::Property { method, target: Some(target), args } if !args.iter().any(|arg| mentions_root(arg, is_root)) => Some(Expr::Property { method: *method, target: Some(receiver(target)?.boxed()), args: args.clone() }),
        Expr::Field { token, target: Some(target) } => Some(Expr::Field { token: *token, target: Some(receiver(target)?.boxed()) }),
        Expr::Convert { to: Ty::I4, value: inner, .. } if matches!(**inner, Expr::Length(_)) => replace_value_root(context, inner, is_root, value),
        Expr::Length(target) => Some(Expr::Length(receiver(target)?.boxed())),
        _ => None,
    }
}

fn mentions_root(expr: &Expr, is_root: &impl Fn(&Expr) -> bool) -> bool {
    let mut found = false;
    expr.walk(&mut |e| found |= is_root(e));
    found
}

/// `new Nullable<T>(x)` の x。
fn peel_nullable_new(context: &Context, expr: &Expr) -> Expr {
    if let Expr::New { method, args } = expr {
        if args.len() == 1 && context.names.method_owner(*method).is_some_and(|owner| context.names.is_nullable_type(owner)) {
            return args[0].clone();
        }
    }
    expr.clone()
}

/// `Nullable<T>` のメソッドで、名前が `name` か。
fn is_nullable_member(context: &Context, method: u32, name: &str) -> bool {
    context.names.method_owner(method).is_some_and(|owner| context.names.is_nullable_type(owner)) && call_name_of(context, method).is_some_and(|found| found == name)
}

fn call_name_of(context: &Context, method: u32) -> Option<String> {
    context.names.method_ref(method, &Default::default()).map(|m| m.name)
}

pub(super) fn is_nullable_ty(context: &Context, ty: &Ty) -> bool {
    match ty.unmodified() {
        // `initobj` の型は TypeSpec のままのことがある。
        Ty::Generic { token, .. } | Ty::Named { token, .. } => context.names.is_nullable_type(*token),
        _ => false,
    }
}
