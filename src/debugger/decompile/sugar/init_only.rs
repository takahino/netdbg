//! init だけのプロパティへの代入を、初期化子（`new T { … }`、`x with { … }`）の中へ移す。
//!
//! C# では、init のプロパティへの代入は初期化子と `with` の中にしか書けない（CS8852）ので、`t = new T(…); t.P = v;` は
//! いつも初期化子。値が三項やコレクション式などで文に分かれていると、`expressions::initializers` ではまとまらない。ここでは、
//! 作ってから最後の init の代入までに t を読む文が無ければ、途中の値を一時変数に受け、最後の代入の所で作る。
//! 作る時機だけが後ろへ動く（コンストラクターの引数は、元の所で一時変数に受ける）。

use super::super::build::caller_type;
use super::*;

/// `temps` に、足した一時変数を入れる。
pub fn init_only_members(context: &Context, body: &mut Vec<Stmt>, temps: &mut Vec<(u32, Option<Ty>)>) {
    let mut gotos = HashMap::new();
    count_gotos(body, &mut gotos);
    let counts = local_occurrences(body);
    let mut changed = false;
    for_each_block(body, &mut |block| {
        let mut i = 0;
        while i + 1 < block.len() {
            clone_alias(context, block, i, &counts);
            changed |= fold(context, block, i, temps, &gotos);
            i += 1;
        }
    });
    if changed {
        inline_temps(body, context.captured);
    }
}

fn count_gotos(body: &[Stmt], gotos: &mut HashMap<u32, usize>) {
    visit(body, &mut |s| {
        if let StmtKind::Goto(label) = s.kind {
            *gotos.entry(label).or_insert(0) += 1;
        }
    });
}

/// `a = x.<Clone>$(); b = a; … b.P = v; … a …`（b は P の代入にだけ使う）→ `a = x.<Clone>$(); … a.P = v; … a …`。
/// 参照型の写しなので、どちらを通しても同じもの。
fn clone_alias(context: &Context, block: &mut Vec<Stmt>, i: usize, counts: &HashMap<u16, usize>) {
    let [first, second, ..] = &block[i..] else { return };
    let (StmtKind::Assign(variable @ Expr::Local(_), created), StmtKind::Assign(alias @ Expr::Local(a), value)) = (&first.kind, &second.kind) else { return };
    if value != variable || alias == variable || !context.names.is_record_clone(created) || context.captured.contains(a) {
        return;
    }
    let (variable, alias) = (variable.clone(), alias.clone());
    let sets = block[i + 2..].iter().filter(|s| matches!(&s.kind, StmtKind::Assign(Expr::Property { target: Some(t), .. }, v) if **t == alias && !mentions(v, &alias))).count();
    if sets == 0 || occurrences(block, &alias) != sets + 1 || occurrences_in(counts, &alias) != sets + 1 {
        return;
    }
    let removed = block.remove(i + 1);
    block[i].absorb(&removed);
    for stmt in &mut block[i + 1..] {
        if let StmtKind::Assign(Expr::Property { target: Some(t), .. }, _) = &mut stmt.kind {
            if **t == alias {
                **t = variable.clone();
            }
        }
    }
}

/// `block[i]` が作る文なら、続く init の代入をまとめる。
fn fold(context: &Context, block: &mut Vec<Stmt>, i: usize, temps: &mut Vec<(u32, Option<Ty>)>, gotos: &HashMap<u32, usize>) -> bool {
    let StmtKind::Assign(variable @ (Expr::Temp(_) | Expr::Local(_)), created) = &block[i].kind else { return false };
    let (variable, created) = (variable.clone(), created.clone());
    // ラムダが捕まえた変数は、ラムダの本体の読みがここから見えない。
    if mentions(&created, &variable) || matches!(variable, Expr::Local(l) if context.captured.contains(&l)) {
        return false;
    }
    let clone = context.names.is_record_clone(&created);
    let made = matches!(created, Expr::New { .. } | Expr::Default(_));
    let is_target = |target: &Expr| *target == variable || matches!(target, Expr::AddressOf(inner) if **inner == variable);
    // メンバーへの代入の位置と、最後の init の代入。
    let mut sets: Vec<(usize, String, Expr, Ty)> = Vec::new();
    let mut last = None;
    for (k, stmt) in block.iter().enumerate().skip(i + 1) {
        match &stmt.kind {
            StmtKind::Assign(Expr::Property { method, target: Some(target), args }, value) if args.is_empty() && is_target(target) && !mentions(value, &variable) => {
                let init = context.names.is_init_only(*method);
                // 構造体の写しは、init の代入だけを `with` と見る（ほかは利用者の文かもしれない）。
                if !init && !clone && !made {
                    break;
                }
                let Some(name) = context.names.method_ref(*method, &Default::default()).and_then(|m| m.name.get(4..).map(super::super::names::ident)) else { break };
                let Some(ty) = context.names.method_sig(*method).and_then(|s| s.params.last().cloned()).and_then(|t| caller_type(context.names, *method, t)) else { break };
                if sets.iter().any(|(_, n, _, _)| *n == name) {
                    break;
                }
                sets.push((k, name, value.clone(), ty));
                if init {
                    last = Some(k);
                }
            }
            _ if occurrences(std::slice::from_ref(stmt), &variable) == 0 => {}
            _ => break,
        }
    }
    let Some(last) = last else { return false };
    sets.retain(|(k, ..)| *k <= last);
    // 途中のラベルへ、範囲の外から飛んで来るなら動かさない。
    let mut inside = HashMap::new();
    count_gotos(&block[i..=last], &mut inside);
    let mut entered = false;
    visit(&block[i..=last], &mut |s| {
        if let StmtKind::Label(label) = s.kind {
            entered |= gotos.get(&label).copied().unwrap_or(0) != inside.get(&label).copied().unwrap_or(0);
        }
    });
    if entered {
        return false;
    }
    // 間に挟まる最後の文。これより後ろの値は、そのまま初期化子に書ける。
    let barrier = (i + 1..=last).rev().find(|k| !sets.iter().any(|(at, ..)| at == k)).unwrap_or(i);
    let mut fresh = |ty: Ty| {
        let temp = 0xE800_0000 | temps.len() as u32;
        temps.push((temp, Some(ty)));
        Expr::Temp(temp)
    };
    let constant = |e: &Expr| matches!(e, Expr::Int(_) | Expr::Long(_) | Expr::Float(_) | Expr::Double(_) | Expr::Str(_) | Expr::Null | Expr::Bool(_) | Expr::Char(_) | Expr::Literal(_) | Expr::Default(_));
    let mut head = Vec::new();
    let source = if barrier == i {
        created.clone()
    } else {
        match &created {
            Expr::Default(_) => created.clone(),
            Expr::New { method, args } => {
                let Some(sig) = context.names.method_sig(*method) else { return false };
                let mut kept = Vec::with_capacity(args.len());
                for (arg, param) in args.iter().zip(&sig.params) {
                    if constant(arg) {
                        kept.push(arg.clone());
                        continue;
                    }
                    // 参照渡しの引数は、一時変数に受けられない。
                    let Some(ty) = caller_type(context.names, *method, param.clone()).filter(|t| !matches!(t.unmodified(), Ty::ByRef(_))) else { return false };
                    let temp = fresh(ty);
                    head.push(StmtKind::Assign(temp.clone(), arg.clone()));
                    kept.push(temp);
                }
                Expr::New { method: *method, args: kept }
            }
            // record の元の値。間で書き換わらない変数なら、そのまま書く。
            Expr::Call { target: Some(target), .. } if clone && matches!(**target, Expr::Local(_) | Expr::Arg(_) | Expr::Temp(_)) && occurrences_assigned(&block[i + 1..=last], target) == 0 => created.clone(),
            Expr::Call { method, target: Some(target), args, virtual_call } if clone => {
                let Some(ty) = context.names.method_sig(*method).map(|s| s.ret).and_then(|t| caller_type(context.names, *method, t)) else { return false };
                let temp = fresh(ty);
                head.push(StmtKind::Assign(temp.clone(), (**target).clone()));
                Expr::Call { method: *method, target: Some(temp.boxed()), args: args.clone(), virtual_call: *virtual_call }
            }
            _ => return false,
        }
    };
    let mut members = Vec::with_capacity(sets.len());
    let mut held: HashMap<usize, Option<StmtKind>> = HashMap::new();
    for (k, name, value, ty) in sets {
        if k > barrier || constant(&value) {
            members.push((name, value));
            held.insert(k, None);
        } else {
            let temp = fresh(ty);
            held.insert(k, Some(StmtKind::Assign(temp.clone(), value)));
            members.push((name, temp));
        }
    }
    let value = match source {
        Expr::Call { target: Some(source), .. } if clone => Expr::With { source, members },
        source if made => Expr::Initializer { new: source.boxed(), collection: Vec::new(), members },
        source => Expr::With { source: source.boxed(), members },
    };
    let mut out: Vec<Stmt> = head.into_iter().map(|kind| Stmt::new(kind, block[i].il)).collect();
    let mut made_at = Stmt::new(StmtKind::Assign(variable, value), block[i].il);
    if out.is_empty() {
        made_at.absorb(&block[i]);
    }
    for (k, stmt) in block.iter().enumerate().take(last + 1).skip(i + 1) {
        match held.remove(&k) {
            None => out.push(stmt.clone()),
            Some(None) => made_at.absorb(stmt),
            Some(Some(kind)) => {
                let mut kept = Stmt::new(kind, stmt.il);
                kept.absorb(stmt);
                out.push(kept);
            }
        }
    }
    out.push(made_at);
    block.splice(i..=last, out);
    true
}

/// 文の中で `target` に代入する（か、アドレスを取る）数。
fn occurrences_assigned(body: &[Stmt], target: &Expr) -> usize {
    let mut count = 0;
    visit(body, &mut |s| {
        if let StmtKind::Assign(t, _) | StmtKind::Compound { target: t, .. } | StmtKind::Increment { target: t, .. } = &s.kind {
            count += (t == target) as usize;
        }
        s.for_each_expression(&mut |e| e.walk(&mut |e| count += matches!(e, Expr::AddressOf(inner) if **inner == *target) as usize + matches!(e, Expr::Assign(t, _) if **t == *target) as usize));
    });
    count
}
