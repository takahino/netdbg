//! async メソッドの状態機械を、`async` / `await` の書き方に戻す（D-120）。
//!
//! C# のコンパイラ（Roslyn）は、async メソッドを、状態機械の型 `<M>d__N` と、それを作って走らせるだけのメソッド
//! （kickoff）にする。本体は状態機械の `MoveNext` にあり、await ごとに次の並びになる:
//!
//! ```text
//! a = E.GetAwaiter();
//! if (a.IsCompleted) goto Lk;
//! num = K; this.<>1__state = K; this.<>u__N = a; [sm = this;]
//! this.<>t__builder.AwaitUnsafeOnCompleted(ref a, ref sm);
//! goto 終わり;                                         // 中断（呼び出し元へ戻る）
//! Lr: a = this.<>u__N; this.<>u__N = default; num = -1; this.<>1__state = -1;   // 再開の塊
//! Lk: … a.GetResult() …
//! ```
//!
//! 再開の塊（Lr）へは、本体の頭（と、await を含む try の頭）の振り分け（`if (num == K) goto Lr`）から飛ぶ。
//! ここでは、組み立て（`build`）のあと、制御構造（`structure`）の前の平らな文の並びで、次の順に書き換える:
//!
//! 1. 外側の包み（`try { 本体 } catch (Exception e) { … SetException(e); }` と、そのあとの `SetResult(r)`）を、
//!    `本体; return r;` にする。
//! 2. 待つ所を形で見分け、中断の並びと再開の塊を消し、`a.GetResult()` を `await E` にする。待つ所と `GetResult` が
//!    隣り合う（間に再開の塊しかない）ときだけ。awaiter のローカル変数は、同じ型の await で使い回されるので、
//!    隣り合わせで対応を決める。
//! 3. 状態のローカル変数 `num` に残った書き込みが無いことを確かめてから、読みを `-1` にして、振り分けの条件を畳む
//!    （再開するときのほかは、`num` は `-1`）。finally の `if (num < 0)`（中断のときは後始末を飛ばす）も同じ。届かなく
//!    なった文（振り分けの先と再開の塊）を消す。
//! 4. 状態機械のフィールドを、変数に戻す: `<>4__this` は `this`、引数と同じ名前のフィールドは引数、`<x>5__N` は
//!    ローカル変数 `x`、退避（`<>7__wrapN`、`<>s__N`）は一時変数、表示用のクラス（`<>8__N`）はローカル変数。
//!
//! 形が違うもの（C# 5 の古いコンパイラ、await を含む catch / finally の一部、dynamic の await など）は `Err` を返し、
//! 呼び出し側が今までどおり、状態機械のまま書く。

use super::ast::{label_counts, visit, visit_expressions, visit_expressions_mut, BinOp, CmpOp, Expr, Label, Stmt, StmtKind};
use super::closures::{field_of, field_type};
use super::names::{Generics, Names};
use super::sig::Ty;
use crate::debugger::metadata::{METHOD_DEF, TYPE_DEF};
use std::collections::{HashMap, HashSet};

/// async メソッドの状態機械の型と、その `MoveNext`。
#[derive(Debug, Clone, Copy)]
pub struct Machine {
    pub type_row: u32,
    pub move_next: u32,
}

/// kickoff のローカル変数の型から、状態機械（宣言している型の入れ子の `<M>d__N` で、IAsyncStateMachine を実装する
/// もの）を見つける。
pub fn machine(names: &Names, kickoff: u32, locals: &[Ty]) -> Option<Machine> {
    let md = names.md;
    let declaring = md.declaring_type(kickoff)?;
    let kickoff_name = md.string(md.cell(METHOD_DEF, kickoff, 3));
    locals.iter().find_map(|ty| {
        let token = match ty.unmodified() {
            Ty::Named { token, .. } | Ty::Generic { token, .. } => *token,
            _ => return None,
        };
        if (token >> 24) as usize != TYPE_DEF {
            return None;
        }
        let row = token & 0x00FF_FFFF;
        let name = md.string(md.cell(TYPE_DEF, row, 1));
        // `<Add>d__1`（ジェネリックなら `<Add>d__1`1`）。ローカル関数とラムダ（名前が `<M>g__F|0_0`、`<M>b__0`）の状態機械は
        // `<<M>g__F|0_0>d`（番号が無い）。名前の頭がこのメソッドの名前のものだけ。
        let head = format!("<{kickoff_name}>d");
        let rest = name.strip_prefix(&head);
        let matches = rest.is_some_and(|r| r.is_empty() || r.starts_with("__") || r.starts_with('`'));
        if md.enclosing_type(row) != Some(declaring) || !matches {
            return None;
        }
        if !md.interface_names(row).iter().any(|i| i == "System.Runtime.CompilerServices.IAsyncStateMachine") {
            return None;
        }
        let move_next = md.child_rows(TYPE_DEF, row, 5, METHOD_DEF).find(|&m| {
            let n = md.string(md.cell(METHOD_DEF, m, 3));
            n == "MoveNext" || n.ends_with(".MoveNext")
        })?;
        Some(Machine { type_row: row, move_next })
    })
}

/// 状態機械の `SetStateMachine`（書かないメソッド）。
pub fn set_state_machine(names: &Names, machine: &Machine) -> Option<u32> {
    let md = names.md;
    md.child_rows(TYPE_DEF, machine.type_row, 5, METHOD_DEF).find(|&m| md.string(md.cell(METHOD_DEF, m, 3)).ends_with("SetStateMachine"))
}

/// 呼び出し先の名前。
fn callee<'a>(names: &'a Names, token: u32) -> Option<String> {
    names.method_ref(token, &Generics::default()).map(|m| m.name)
}

/// フィールドのトークンの名前（状態機械のフィールド）。
fn name_of<'a>(names: &'a Names, token: u32) -> Option<&'a str> {
    field_of(names, token).map(|(_, name)| name)
}

/// kickoff の本体（組み立てたあとの平らな文）が、状態機械を作って走らせるだけの決まった形か。そうなら、状態機械の
/// フィールドの名前から、kickoff の引数（と `this`）への対応を返す。`arguments` は kickoff の引数の名前（インスタンス
/// メソッドは `this` から）。フィールドへの代入の順番は問わない（古いコンパイラは順番が違う）。builder は名前でなく、
/// `Create` / `Start` / `Task` の形で見る（自作の builder も同じ形）。
pub fn kickoff_fields(names: &Names, machine: &Machine, statements: &[Stmt], arguments: &[String]) -> Option<HashMap<String, Expr>> {
    let mut holder: Option<Expr> = None;
    let mut builder_copy: Option<Expr> = None;
    let mut fields: HashMap<String, Expr> = HashMap::new();
    let mut started = false;
    let is_holder = |e: &Expr, holder: &Option<Expr>| match e {
        Expr::AddressOf(inner) => Some(inner.as_ref()) == holder.as_ref(),
        other => Some(other) == holder.as_ref(),
    };
    for stmt in statements {
        match &stmt.kind {
            StmtKind::Label(_) => {}
            // 状態機械を作る（class は `new`、struct は `initobj` か、既定の値）。
            StmtKind::Assign(local @ Expr::Local(_), Expr::New { args, .. }) if holder.is_none() && args.is_empty() => holder = Some(local.clone()),
            StmtKind::Assign(local @ Expr::Local(_), Expr::Default(_)) if holder.is_none() => holder = Some(local.clone()),
            // Release の構造体の状態機械は、ローカル変数が 0 で始まるので作る文が無い。最初のフィールドへの代入で決める。
            StmtKind::Assign(Expr::Field { target: Some(target), .. }, _)
                if holder.is_none() && matches!(strip_address(target), Expr::Local(_)) && {
                    holder = Some(strip_address(target).clone());
                    false
                } => {}
            StmtKind::Assign(Expr::Field { target: Some(target), token }, value) if is_holder(target, &holder) => {
                let name = name_of(names, *token)?;
                match value {
                    Expr::Arg(index) => {
                        let expected = arguments.get(*index as usize)?;
                        let same = if expected == "this" { name == "<>4__this" } else { *expected == super::names::ident(name) };
                        if !same {
                            return None;
                        }
                        fields.insert(name.to_string(), Expr::Arg(*index));
                    }
                    Expr::Int(-1) if name == "<>1__state" => {}
                    Expr::Call { method, target: None, args, .. } if args.is_empty() && callee(names, *method).as_deref() == Some("Create") => {}
                    _ => return None,
                }
            }
            // 古いコンパイラは builder を写してから Start を呼ぶ。
            StmtKind::Assign(local @ Expr::Local(_), Expr::Field { target: Some(target), token }) if is_holder(target, &holder) && name_of(names, *token) == Some("<>t__builder") => {
                builder_copy = Some(local.clone());
            }
            StmtKind::Expr(Expr::Call { method, args, .. }) if callee(names, *method).as_deref() == Some("Start") && args.len() == 1 && is_holder(&args[0], &holder) => started = true,
            StmtKind::Return(None) => {}
            StmtKind::Return(Some(Expr::Property { method, .. })) if callee(names, *method).as_deref() == Some("get_Task") => {}
            _ => return None,
        }
    }
    let _ = builder_copy;
    // 状態機械の型が、見つけたものと同じか（ローカル変数の型で見つけたので、作る文の型は確かめない）。
    let _ = machine;
    (started && holder.is_some()).then_some(fields)
}

/// 書き換えの結果。
pub struct Rewritten {
    /// 巻き上げたローカル変数（`<x>5__N`）にした、新しいローカル変数の番号と名前。
    pub hoisted: Vec<(u16, String)>,
    /// 待つ所の「中断の IL オフセット、再開の IL オフセット」（合成した PDB の AsyncMethodSteppingInformation）。
    pub awaits: Vec<(u32, u32)>,
    /// 状態機械のフィールドから戻したローカル変数（巻き上げた変数、表示用のクラス `<>8__N`、退避）。スコープの終わりの
    /// 片付け（`x = null;`）を、制御構造を組んだあとに `remove_scope_clears` が消す。
    pub clearable: Vec<u16>,
}

/// 書き換えの間に使う、状態機械の決まったフィールドの名前。
const STATE: &str = "<>1__state";
const BUILDER: &str = "<>t__builder";

/// フィールドの種類。
#[derive(Debug, Clone, PartialEq)]
enum Kind {
    State,
    Builder,
    Awaiter,
    /// 引数か `this`。
    Mapped(Expr),
    /// 巻き上げたローカル変数 `<x>5__N`（名前は x）。
    Hoisted(String),
    /// 式の途中の退避（`<>s__N`）。一時変数にする。
    Spill,
    /// 表示用のクラス（`<>8__N`。`closures::lift` が戻す）と、await をまたいで持つ値（`<>7__wrapN`）。ローカル変数にする。
    Closure,
}

fn kind_of(name: &str, mapped: &HashMap<String, Expr>) -> Option<Kind> {
    if name == STATE {
        return Some(Kind::State);
    }
    if name == BUILDER {
        return Some(Kind::Builder);
    }
    if name.starts_with("<>u__") {
        return Some(Kind::Awaiter);
    }
    if let Some(e) = mapped.get(name) {
        return Some(Kind::Mapped(e.clone()));
    }
    if name.starts_with("<>s__") {
        return Some(Kind::Spill);
    }
    // `<>7__wrapN` は、await をまたいで持つ using / foreach / lock の相手や、式の左の項。ローカル変数にする（foreach と using の
    // 形は、ローカル変数で見分ける）。表示用のクラス（`<>8__N`）も。
    if name.starts_with("<>8__") || name.starts_with("<>7__wrap") {
        return Some(Kind::Closure);
    }
    // `<x>5__2`。
    if let Some(rest) = name.strip_prefix('<') {
        if let Some((local, tail)) = rest.split_once('>') {
            if tail.starts_with("5__") && !local.is_empty() {
                return Some(Kind::Hoisted(local.to_string()));
            }
        }
    }
    None
}

/// 状態機械のフィールド（`this.<…>`）なら、その種類。
fn machine_field(names: &Names, e: &Expr, mapped: &HashMap<String, Expr>) -> Option<Kind> {
    let Expr::Field { target: Some(t), token } = e else { return None };
    if **t != Expr::Arg(0) && !matches!(**t, Expr::Temp(_)) {
        return None;
    }
    kind_of(name_of(names, *token)?, mapped)
}

fn is_field_kind(names: &Names, e: &Expr, mapped: &HashMap<String, Expr>, kind: &Kind) -> bool {
    machine_field(names, e, mapped).as_ref() == Some(kind)
}

/// `MoveNext` の本体（組み立てたあとの平らな文）を書き換える。`mapped` は kickoff の引数への対応（`kickoff_fields`）、
/// `locals` と `temps` は MoveNext のもので、巻き上げた変数と退避の分を足す。
pub fn rewrite(names: &Names, body: &mut Vec<Stmt>, mapped: &HashMap<String, Expr>, locals: &mut Vec<Ty>, temps: &mut Vec<(u32, Option<Ty>)>) -> Result<Rewritten, String> {
    let refuse = |why: &str| Err(format!("async: {why}"));
    let (state_local, mut statements) = match unwrap(names, std::mem::take(body), mapped) {
        Ok(v) => v,
        Err(why) => return refuse(&why),
    };
    let mut awaits = Vec::new();
    if let Err(why) = rewrite_awaits(names, &mut statements, mapped, &mut awaits) {
        return refuse(&why);
    }
    if let Some(local) = state_local {
        if let Err(why) = fold_state(&mut statements, local) {
            return refuse(&why);
        }
    }
    remove_unreachable(&mut statements);
    let real_locals = locals.len();
    let hoisted = match map_fields(names, &mut statements, mapped, locals, temps) {
        Ok(v) => v,
        Err(why) => return refuse(&why),
    };
    // map_fields が足したローカル変数（巻き上げた変数、表示用のクラス、退避）。
    let clearable: Vec<u16> = (real_locals..locals.len()).map(|i| i as u16).collect();
    let user: HashSet<u16> = hoisted.iter().map(|(index, _)| *index).collect();
    let candidates: Vec<(u16, Ty)> = locals.iter().enumerate().map(|(i, ty)| (i as u16, ty.clone())).filter(|(i, _)| !user.contains(i)).collect();
    single_use_locals(&mut statements, &candidates, temps);
    *body = statements;
    // 状態の番号の順（0, 1, …）。番号が飛んでいれば、並びが番号と合わないので、待つ所を PDB に入れない。
    awaits.sort_by_key(|(k, _, _)| *k);
    let dense = awaits.iter().enumerate().all(|(i, (k, _, _))| *k == i as i64);
    let awaits = if dense { awaits.into_iter().map(|(_, y, r)| (y, r)).collect() } else { Vec::new() };
    Ok(Rewritten { hoisted, awaits, clearable })
}

/// 外側の包みを外す。`num = this.<>1__state;`（状態のローカル変数。await の無い async では無い）、
/// `try { 本体 } catch (Exception e) { … SetException(e); }`、`this.<>1__state = -2; [片付け] SetResult(r); 終わり: return;`
/// を、`本体; L: return r;` にする（L は本体から完了へ飛ぶラベル）。
fn unwrap(names: &Names, statements: Vec<Stmt>, mapped: &HashMap<String, Expr>) -> Result<(Option<u16>, Vec<Stmt>), String> {
    let mut state_local = None;
    let mut aliases: Vec<(u16, Expr)> = Vec::new();
    let mut try_body: Option<Vec<Stmt>> = None;
    let mut done_labels: Vec<Label> = Vec::new();
    let mut result: Option<Option<Expr>> = None;
    let mut exit_labels: Vec<Label> = Vec::new();
    for stmt in statements {
        match stmt.kind {
            StmtKind::Label(l) => {
                if try_body.is_none() {
                    continue;
                }
                if result.is_none() {
                    done_labels.push(l);
                } else {
                    exit_labels.push(l);
                }
            }
            StmtKind::Assign(Expr::Local(local), ref value) if try_body.is_none() && state_local.is_none() && is_field_kind(names, value, mapped, &Kind::State) => state_local = Some(local),
            // Release は、`this`（と引数）を本体の頭でローカル変数に写す（`program = this.<>4__this;`）。そのローカル変数が本体で
            // 書き換えられなければ、読む所をフィールドに戻す（あとで `this` と引数になる）。
            StmtKind::Assign(Expr::Local(local), ref value) if try_body.is_none() && matches!(machine_field(names, value, mapped), Some(Kind::Mapped(_))) => aliases.push((local, value.clone())),
            StmtKind::Try { body, catches, finally: None, fault: None } if try_body.is_none() && catches.len() == 1 => {
                let catch = &catches[0];
                let mut sets_exception = false;
                visit_expressions(&catch.body, &mut |e| {
                    if let Expr::Call { method, .. } = e {
                        sets_exception |= callee(names, *method).as_deref() == Some("SetException");
                    }
                });
                if !sets_exception || catch.filter.is_some() {
                    return Err("the outer catch does not call SetException".into());
                }
                try_body = Some(body);
            }
            // 完了: 状態を -2 にし、巻き上げた参照型の変数を片付けてから SetResult。
            StmtKind::Assign(ref target, ref value) if try_body.is_some() && result.is_none() => {
                let cleanup = matches!(value, Expr::Null | Expr::Default(_)) && machine_field(names, target, mapped).is_some();
                let state = is_field_kind(names, target, mapped, &Kind::State) && *value == Expr::Int(-2);
                if !cleanup && !state {
                    return Err("an unexpected statement after the body".into());
                }
            }
            StmtKind::Expr(Expr::Call { method, args, .. }) if try_body.is_some() && result.is_none() && callee(names, method).as_deref() == Some("SetResult") => {
                result = Some(args.into_iter().next());
            }
            StmtKind::Return(None) if result.is_some() => {}
            other => return Err(format!("an unexpected statement around the body ({other:?})")),
        }
    }
    let (Some(mut body), Some(result)) = (try_body, result) else { return Err("no try body or SetResult".into()) };
    for (local, field) in aliases {
        let alias = Expr::Local(local);
        let mut written = false;
        visit(&body, &mut |s| {
            if let StmtKind::Assign(target, _) = &s.kind {
                written |= *target == alias;
            }
            s.for_each_expression(&mut |e| e.walk(&mut |x| written |= matches!(x, Expr::Assign(t, _) | Expr::AddressOf(t) if **t == alias)));
        });
        if written {
            return Err("a copy of this or an argument is written".into());
        }
        visit_expressions_mut(&mut body, &mut |e| {
            if *e == alias {
                *e = field.clone();
            }
        });
    }
    // 完了へ飛ぶ所（`r = v; goto 完了;`、Task なら `goto 完了;`）は、その場の `return v;` にする（try / finally の中の
    // return も、C# では finally を通るので同じ動き）。
    if let Some(done) = done_labels.first().copied() {
        returns_in_place(&mut body, done, result.as_ref());
    }
    // 本体から外へ出る goto は、完了のラベル（SetResult の前）か、終わり（中断。待つ所と一緒に消える）だけ。
    let done = done_labels.first().copied();
    for label in &done_labels {
        body.push(Stmt::new(StmtKind::Label(*label), None));
    }
    body.push(Stmt::new(StmtKind::Return(result), None));
    let _ = done;
    // 終わりのラベルへの goto が待つ所のほかに残れば、あとで `remove_unreachable` のあとに見つかる（ラベルが無い）。
    let _ = exit_labels;
    Ok((state_local, body))
}

/// 完了のラベル `done` へ飛ぶ所を、その場の return にする。`result` は SetResult に渡す値（結果のローカル変数）。
fn returns_in_place(block: &mut Vec<Stmt>, done: Label, result: Option<&Expr>) {
    let mut i = 0;
    while i < block.len() {
        if matches!(block[i].kind, StmtKind::Goto(l) if l == done) {
            match (result, i.checked_sub(1).map(|p| &block[p].kind)) {
                (None, _) => {
                    block[i].kind = StmtKind::Return(None);
                }
                (Some(r), Some(StmtKind::Assign(target, value))) if target == r => {
                    let value = value.clone();
                    let assign = block.remove(i - 1);
                    i -= 1;
                    block[i].kind = StmtKind::Return(Some(value));
                    block[i].absorb(&assign);
                }
                _ => {}
            }
        }
        block[i].for_each_block_mut(&mut |inner| returns_in_place(inner, done, result));
        i += 1;
    }
}

/// 本体（入れ子の try の中も）の待つ所を、`await` にする。
fn rewrite_awaits(names: &Names, body: &mut Vec<Stmt>, mapped: &HashMap<String, Expr>, awaits: &mut Vec<(i64, u32, u32)>) -> Result<(), String> {
    // 待つ所の続きのラベル（`if (a.IsCompleted) goto Lk`）へ飛ぶ数は、本体全体で数える（ほかから飛び込む Lk は戻さない）。
    let counts = label_counts(body);
    rewrite_block(names, body, mapped, &counts, awaits)?;
    // 書き換えたあと、状態機械の awaiter のフィールドと builder は残らない。
    let mut left = None;
    visit_expressions(body, &mut |e| {
        if let Some(kind @ (Kind::Awaiter | Kind::Builder)) = machine_field(names, e, mapped) {
            left = Some(kind);
        }
    });
    match left {
        Some(kind) => Err(format!("a {kind:?} field is left after the awaits")),
        None => Ok(()),
    }
}

fn rewrite_block(names: &Names, block: &mut Vec<Stmt>, mapped: &HashMap<String, Expr>, counts: &HashMap<Label, usize>, awaits: &mut Vec<(i64, u32, u32)>) -> Result<(), String> {
    let mut i = 0;
    while i < block.len() {
        if let Some(found) = await_at(names, block, i, mapped, counts) {
            let found_get_awaiter = found.get_awaiter;
            let Found { start, continue_at, awaiter, awaited, get_result, yield_at, resume_at, state, .. } = found;
            // `a.GetResult()` を `await E` にする（その文で、ほかの副作用より先に評価される所）。
            let mut replaced = false;
            block[continue_at + 1].for_each_expression_mut(&mut |e| {
                e.walk_mut(&mut |x| {
                    if !replaced && is_get_result(names, x, &awaiter) {
                        *x = Expr::Await { value: Box::new(awaited.clone()), get_result };
                        replaced = true;
                    }
                })
            });
            if !replaced {
                return Err("GetResult was not found after the await".into());
            }
            // E を評価する文（`a = E.GetAwaiter()` と、その前の `t = E`）の IL は、await の文の系列点にまとめる（その行の
            // ブレークポイントが、待つ前に当たる）。中断の並び、再開の塊、続きのラベルの IL は付けない（本物の PDB でも隠れた所）。
            let evaluation: Vec<Stmt> = block[start..=found_get_awaiter].to_vec();
            for stmt in &evaluation {
                block[continue_at + 1].absorb(stmt);
            }
            block.drain(start..=continue_at);
            if let (Some(y), Some(r), Some(k)) = (yield_at, resume_at, state) {
                awaits.push((k, y, r));
            }
            i = start;
            continue;
        }
        let mut failed = None;
        block[i].for_each_block_mut(&mut |inner| {
            if let Err(why) = rewrite_block(names, inner, mapped, counts, awaits) {
                failed = Some(why);
            }
        });
        if let Some(why) = failed {
            return Err(why);
        }
        i += 1;
    }
    Ok(())
}

/// 見つけた待つ所。`start..=continue_at` を消す（`continue_at` は続きのラベル Lk。その次の文に GetResult がある）。
struct Found {
    start: usize,
    /// `a = E.GetAwaiter();` の文の位置（`start` から、ここまでが E の評価）。
    get_awaiter: usize,
    continue_at: usize,
    awaiter: Expr,
    awaited: Expr,
    get_result: u32,
    yield_at: Option<u32>,
    resume_at: Option<u32>,
    /// 中断のときの状態の番号 K（再開の振り分けの番号。合成した PDB の待つ所は、この順に並べる）。
    state: Option<i64>,
}

fn is_get_result(names: &Names, e: &Expr, awaiter: &Expr) -> bool {
    match e {
        Expr::Call { method, target: Some(t), args, .. } if args.is_empty() && callee(names, *method).as_deref() == Some("GetResult") => {
            let receiver = match t.as_ref() {
                Expr::AddressOf(inner) => inner.as_ref(),
                other => other,
            };
            receiver == awaiter
        }
        _ => false,
    }
}

fn await_at(names: &Names, block: &[Stmt], i: usize, mapped: &HashMap<String, Expr>, counts: &HashMap<Label, usize>) -> Option<Found> {
    // a = E.GetAwaiter();（拡張メソッドは `T.GetAwaiter(E)`）
    let StmtKind::Assign(awaiter @ Expr::Local(_), Expr::Call { method, target, args, .. }) = &block.get(i)?.kind else { return None };
    if callee(names, *method).as_deref() != Some("GetAwaiter") {
        return None;
    }
    let mut awaited = match (target, args.as_slice()) {
        (Some(t), []) => (**t).clone(),
        (None, [e]) => e.clone(),
        _ => return None,
    };
    let mut start = i;
    // 値型の awaitable（`ConfigureAwait` の戻り値、`ValueTask`）は、ローカル変数に入れてから GetAwaiter を呼ぶ:
    // `t = E; a = t.GetAwaiter();`。t がその 2 か所にしか出てこなければ、E にする。
    if let Expr::AddressOf(inner) = &awaited {
        let inner = (**inner).clone();
        awaited = inner.clone();
        if let (Expr::Local(_), Some(StmtKind::Assign(prev_target, value))) = (&inner, i.checked_sub(1).and_then(|p| block.get(p)).map(|s| &s.kind)) {
            if *prev_target == inner && mentions_count(block, &inner) == 2 {
                awaited = value.clone();
                start = i - 1;
            }
        }
    }
    // if (a.IsCompleted) goto Lk;
    let StmtKind::If { condition: Expr::Property { method: completed, target: Some(t), args: completed_args }, then, otherwise } = &block.get(i + 1)?.kind else { return None };
    if !completed_args.is_empty() || !otherwise.is_empty() || callee(names, *completed).as_deref() != Some("get_IsCompleted") || strip_address(t) != awaiter {
        return None;
    }
    let [Stmt { kind: StmtKind::Goto(continue_label), .. }] = then.as_slice() else { return None };
    if counts.get(continue_label).copied() != Some(1) {
        return None;
    }
    // 中断の並び。
    let mut j = i + 2;
    let mut suspended = false;
    let mut state = None;
    let yield_at;
    loop {
        let stmt = block.get(j)?;
        match &stmt.kind {
            StmtKind::Label(_) => {}
            StmtKind::Assign(Expr::Local(_), Expr::Int(k)) => state = Some(*k),
            StmtKind::Assign(Expr::Local(_) | Expr::Temp(_), Expr::Arg(0)) => {}
            StmtKind::Assign(target, value) if is_field_kind(names, target, mapped, &Kind::State) && state_value(value) => {
                if let Some(k) = state_number(value) {
                    state = Some(k);
                }
            }
            StmtKind::Assign(target, value) if is_field_kind(names, target, mapped, &Kind::Awaiter) && strip_address(value) == awaiter => {}
            StmtKind::Assign(target, Expr::Null | Expr::Default(_)) if target == awaiter => {}
            StmtKind::Expr(Expr::Call { method, .. }) if matches!(callee(names, *method).as_deref(), Some("AwaitUnsafeOnCompleted" | "AwaitOnCompleted")) => suspended = true,
            StmtKind::Goto(_) | StmtKind::Return(None) if suspended => {
                yield_at = stmt.il;
                break;
            }
            _ => return None,
        }
        j += 1;
    }
    // 再開の塊（Lr: a = this.<>u__N; this.<>u__N = default; num = -1; this.<>1__state = -1;）と、続きのラベル Lk。
    j += 1;
    let mut resume_at = None;
    loop {
        let stmt = block.get(j)?;
        match &stmt.kind {
            StmtKind::Label(l) if l == continue_label => break,
            StmtKind::Label(l) => {
                if resume_at.is_none() {
                    resume_at = Some(*l);
                }
            }
            StmtKind::Assign(target, value) if target == awaiter && is_field_kind(names, value, mapped, &Kind::Awaiter) => {}
            StmtKind::Assign(target, Expr::Null | Expr::Default(_)) if is_field_kind(names, target, mapped, &Kind::Awaiter) => {}
            StmtKind::Assign(Expr::Local(_) | Expr::Temp(_), Expr::Arg(0)) => {}
            StmtKind::Assign(Expr::Local(_), Expr::Int(-1)) => {}
            StmtKind::Assign(target, value) if is_field_kind(names, target, mapped, &Kind::State) && state_value(value) => {}
            _ => return None,
        }
        j += 1;
    }
    let continue_at = j;
    // 続きの文に、a.GetResult() がちょうど 1 つ（a のほかの読みは無い）。
    let next = block.get(continue_at + 1)?;
    let mut uses = 0;
    let mut get_result = None;
    next.for_each_expression(&mut |e| {
        e.walk(&mut |x| {
            if x == awaiter {
                uses += 1;
            }
            if is_get_result(names, x, awaiter) {
                if let Expr::Call { method, .. } = x {
                    get_result = Some(*method);
                }
            }
        })
    });
    let get_result = get_result?;
    if uses != 1 || !first_effect_is_get_result(names, next, awaiter) {
        return None;
    }
    Some(Found { start, get_awaiter: i, continue_at, awaiter: awaiter.clone(), awaited, get_result, yield_at, resume_at, state })
}

/// 状態への代入の値の番号（`K`、`num = K` の連なり）。
fn state_number(value: &Expr) -> Option<i64> {
    match value {
        Expr::Int(k) => Some(*k),
        Expr::Assign(_, inner) => state_number(inner),
        _ => None,
    }
}

/// 状態への代入の値（`K`、`num = K` の連なり）。
fn state_value(value: &Expr) -> bool {
    match value {
        Expr::Int(_) | Expr::Local(_) => true,
        Expr::Assign(_, inner) => state_value(inner),
        _ => false,
    }
}

fn strip_address(e: &Expr) -> &Expr {
    match e {
        Expr::AddressOf(inner) => inner,
        other => other,
    }
}

fn mentions_count(block: &[Stmt], target: &Expr) -> usize {
    let mut count = 0;
    visit(block, &mut |s| {
        s.for_each_expression(&mut |e| e.walk(&mut |x| count += (x == target) as usize));
    });
    count
}

/// 文の中で、評価の順（被演算子が先）に最初に起きる副作用（呼び出し、`new`、プロパティ、代入、await）が、
/// `a.GetResult()` か。`await E` に置き換えたとき、E の評価（待つ所）とその副作用の順番が変わらないことの確かめ。
fn first_effect_is_get_result(names: &Names, stmt: &Stmt, awaiter: &Expr) -> bool {
    fn first<'a>(e: &'a Expr, out: &mut Option<&'a Expr>) {
        if out.is_some() {
            return;
        }
        e.for_each_child(&mut |c| first(c, out));
        if out.is_none() && matches!(e, Expr::Call { .. } | Expr::New { .. } | Expr::Property { .. } | Expr::Assign(..) | Expr::Await { .. } | Expr::NewDelegate { .. }) {
            *out = Some(e);
        }
    }
    let mut found: Option<&Expr> = None;
    stmt.for_each_expression(&mut |e| first(e, &mut found));
    found.is_some_and(|e| is_get_result(names, e, awaiter))
}

/// 状態のローカル変数の読みを `-1` にして、振り分けの条件を畳む。書き込みが残っていれば断る。
fn fold_state(body: &mut Vec<Stmt>, local: u16) -> Result<(), String> {
    let state = Expr::Local(local);
    let mut written = false;
    visit(body, &mut |s| {
        if let StmtKind::Assign(target, _) = &s.kind {
            written |= *target == state;
        }
        s.for_each_expression(&mut |e| e.walk(&mut |x| written |= matches!(x, Expr::Assign(t, _) if **t == state)));
    });
    if written {
        return Err("the state is still written after the awaits".into());
    }
    visit_expressions_mut(body, &mut |e| {
        if *e == state {
            *e = Expr::Int(-1);
        }
    });
    fold_block(body);
    Ok(())
}

fn fold_block(block: &mut Vec<Stmt>) {
    let mut i = 0;
    while i < block.len() {
        let replacement: Option<Vec<Stmt>> = match &block[i].kind {
            StmtKind::If { condition, then, otherwise } => constant(condition).map(|v| if v != 0 { then.clone() } else { otherwise.clone() }),
            StmtKind::Switch { value, targets, .. } => constant(value).map(|v| match usize::try_from(v).ok().and_then(|v| targets.get(v)) {
                Some(target) => vec![Stmt::new(StmtKind::Goto(*target), None)],
                None => Vec::new(),
            }),
            _ => None,
        };
        if let Some(stmts) = replacement {
            block.splice(i..=i, stmts);
            continue;
        }
        block[i].for_each_block_mut(&mut |inner| fold_block(inner));
        i += 1;
    }
}

/// 定数の整数の式の値（比べる式は 1 か 0）。
fn constant(e: &Expr) -> Option<i64> {
    Some(match e {
        Expr::Int(v) | Expr::Long(v) => *v,
        Expr::Bool(b) => *b as i64,
        Expr::Not(x) => (constant(x)? == 0) as i64,
        Expr::Convert { to, value, .. } => {
            let v = constant(value)?;
            match to {
                Ty::U4 => v as u32 as i64,
                Ty::I4 => v as i32 as i64,
                _ => v,
            }
        }
        Expr::Binary(op, a, b) => {
            let (a, b) = (constant(a)?, constant(b)?);
            match op {
                super::ast::BinOp::Add => a.wrapping_add(b),
                super::ast::BinOp::Sub => a.wrapping_sub(b),
                _ => return None,
            }
        }
        Expr::Compare(op, a, b) => {
            let (a, b) = (constant(a)?, constant(b)?);
            (match op {
                CmpOp::Eq => a == b,
                CmpOp::Ne => a != b,
                CmpOp::Lt => a < b,
                CmpOp::Le => a <= b,
                CmpOp::Gt => a > b,
                CmpOp::Ge => a >= b,
            }) as i64
        }
        _ => return None,
    })
}

/// 届かなくなった文を消す: goto / return / throw のあと、飛び込まれるラベルまで。消すと goto が減るので、変わらなく
/// なるまで繰り返す。
fn remove_unreachable(body: &mut Vec<Stmt>) {
    loop {
        let counts = label_counts(body);
        let mut changed = false;
        fn sweep(block: &mut Vec<Stmt>, counts: &HashMap<Label, usize>, changed: &mut bool) {
            let mut dead = false;
            let mut i = 0;
            while i < block.len() {
                match &block[i].kind {
                    StmtKind::Label(l) if counts.get(l).copied().unwrap_or(0) > 0 => dead = false,
                    _ if dead => {
                        // try はまるごと届かないときだけ消す（中のラベルへ外から飛ばない）。
                        block.remove(i);
                        *changed = true;
                        continue;
                    }
                    _ => {}
                }
                block[i].for_each_block_mut(&mut |inner| sweep(inner, counts, changed));
                if matches!(block[i].kind, StmtKind::Goto(_) | StmtKind::Return(_) | StmtKind::Throw(_)) {
                    dead = true;
                }
                i += 1;
            }
        }
        sweep(body, &counts, &mut changed);
        // 飛ぶ先の無くなったラベルも消す（`structure` は、使われないラベルを区切りにしない）。
        let counts = label_counts(body);
        remove_unused_labels(body, &counts, &mut changed);
        if !changed {
            break;
        }
    }
}

fn remove_unused_labels(block: &mut Vec<Stmt>, counts: &HashMap<Label, usize>, changed: &mut bool) {
    let before = block.len();
    block.retain(|s| !matches!(&s.kind, StmtKind::Label(l) if counts.get(l).copied().unwrap_or(0) == 0));
    *changed |= block.len() != before;
    for stmt in block.iter_mut() {
        stmt.for_each_block_mut(&mut |inner| remove_unused_labels(inner, counts, changed));
    }
}

/// 状態機械のフィールドを変数に戻す。戻せないフィールドと、状態機械そのもの（`this`）が残れば断る。
fn map_fields(names: &Names, body: &mut Vec<Stmt>, mapped: &HashMap<String, Expr>, locals: &mut Vec<Ty>, _temps: &mut Vec<(u32, Option<Ty>)>) -> Result<Vec<(u16, String)>, String> {
    // 分かれ道をまたいで積んだ `this`（`t = this; … t.<x>5__1 = …`。評価スタックの値の一時変数）は、`this` に戻す。
    // 代入がすべて `this` の一時変数だけ。
    this_temps(body);
    // 状態機械の `this` は、フィールドの相手のほかに出てこない（kickoff の `this` は `<>4__this` から作る）。
    let mut bare_this = 0usize;
    let mut field_targets = 0usize;
    let mut unknown: Option<String> = None;
    visit_expressions(body, &mut |e| match e {
        Expr::Arg(0) => bare_this += 1,
        Expr::Field { target: Some(t), token } if **t == Expr::Arg(0) => {
            field_targets += 1;
            match name_of(names, *token).map(|n| (n, kind_of(n, mapped))) {
                Some((_, Some(Kind::State | Kind::Builder | Kind::Awaiter))) => unknown = Some("state machine field".into()),
                Some((_, Some(_))) => {}
                Some((n, None)) => unknown = Some(n.to_string()),
                None => unknown = Some("?".into()),
            }
        }
        _ => {}
    });
    if let Some(name) = unknown {
        return Err(format!("the field {name} cannot be turned into a variable"));
    }
    if bare_this != field_targets {
        let mut example = String::new();
        visit(body, &mut |s| {
            if example.is_empty() {
                let mut bare = 0usize;
                let mut fields = 0usize;
                s.for_each_expression(&mut |e| {
                    e.walk(&mut |x| match x {
                        Expr::Arg(0) => bare += 1,
                        Expr::Field { target: Some(t), .. } if **t == Expr::Arg(0) => fields += 1,
                        _ => {}
                    })
                });
                if bare != fields && !matches!(s.kind, StmtKind::Try { .. } | StmtKind::If { .. }) {
                    example = format!("{:?}", s.kind);
                }
            }
        });
        return Err(format!("the state machine itself is used ({example})"));
    }
    // 退避への null / default の代入（参照を早く放すための片付け）は消す。
    remove_spill_clears(names, body, mapped);
    let mut by_token: HashMap<u32, Expr> = HashMap::new();
    let mut hoisted: Vec<(u16, String)> = Vec::new();
    let mut used_names: HashSet<String> = HashSet::new();
    let mut tokens: Vec<u32> = Vec::new();
    visit_expressions(body, &mut |e| {
        if let Expr::Field { target: Some(t), token } = e {
            if **t == Expr::Arg(0) && !tokens.contains(token) {
                tokens.push(*token);
            }
        }
    });
    tokens.sort_unstable();
    for token in tokens {
        let Some(name) = name_of(names, token) else { continue };
        let replacement = match kind_of(name, mapped) {
            Some(Kind::Mapped(e)) => e,
            Some(Kind::Hoisted(local)) => {
                let index = locals.len() as u16;
                locals.push(field_type(names, token));
                // 同じ名前の別の範囲の変数（`<i>5__1` と `<i>5__2`）は、デバッガと同じに番号を付ける（`x2`）。
                let mut chosen = super::names::ident(&local);
                let mut counter = 2;
                while used_names.contains(&chosen) {
                    chosen = format!("{}{counter}", super::names::ident(&local));
                    counter += 1;
                }
                used_names.insert(chosen.clone());
                hoisted.push((index, chosen));
                Expr::Local(index)
            }
            Some(Kind::Closure) => {
                let index = locals.len() as u16;
                locals.push(field_type(names, token));
                Expr::Local(index)
            }
            // 式の途中の退避も、ローカル変数にする（Debug の foreach の列挙子は `<>s__1` という名前で、名前では見分けられない）。
            // 代入 1 回・読み 1 回のものは、あとで `single_use_locals` が一時変数にする。
            Some(Kind::Spill) => {
                let index = locals.len() as u16;
                locals.push(field_type(names, token));
                Expr::Local(index)
            }
            _ => return Err(format!("the field {name} cannot be turned into a variable")),
        };
        by_token.insert(token, replacement);
    }
    visit_expressions_mut(body, &mut |e| {
        if let Expr::Field { target: Some(t), token } = e {
            if **t == Expr::Arg(0) {
                if let Some(r) = by_token.get(token) {
                    *e = r.clone();
                }
            }
        }
    });
    Ok(hoisted)
}

/// Roslyn は（Debug も Release も）、状態機械のフィールドにしたローカル変数を、宣言したスコープを素通りで出る所で既定値にする
/// （`x = null;`。参照を早く放すため。ループの本体なら本体の最後、`using` と foreach の退避ならその文の直後）。残すと using と
/// foreach の形に当たらず、表示用のクラス（`<>8__N`）なら変数に戻せない。制御構造を組んだあと（`closures::lift` の前）に、
/// 次のものだけを消す（D-124 の段 1。読まれる代入は消さない）:
/// - x は `clearable`（状態機械のフィールドから戻した変数）で、メソッドの中で x が最初に出てくるのが、ブロック B の直下の
///   代入（値は x を読まない）。
/// - 消す文 S は同じ B の直下の `x = null` / `x = default(T)` で、S よりうしろ（文書の順。外のブロック、catch / finally を
///   含む）に x が出てこない。最初の代入から S までの範囲の外から、範囲の中のラベルへ飛ぶ goto / switch が無い（それがあると、
///   文書の順が実行の順を表さない。範囲の中だけのループと、範囲から外へ出る goto はよい）。
/// - S の位置は、B の末尾の片付けの並び（ほかの片付けと、ループの添字の `i = i + 1` などだけが続く）か、try かループの直後
///   （間にほかの片付けだけ）。途中の `x = null; await …;` は、消すと参照を持ち続けるので消さない。
/// Release はフィールドを使い回すので、最初の出番の条件で当たらないことが多い（消えなくても壊れない）。
pub fn remove_scope_clears(body: &mut Vec<Stmt>, clearable: &[u16]) {
    if clearable.is_empty() {
        return;
    }
    let clearable: HashSet<u16> = clearable.iter().copied().collect();
    let mut entries = Vec::new();
    scope_entries(body, &mut Vec::new(), &mut entries);
    // goto と switch の飛び先（文書の順の番号。`scope_entries` と同じ順）。最初の代入から消す文までの範囲の外から、範囲の中の
    // ラベルへ飛ぶもの（片付けのあとで範囲の中へ戻って読む、最初の代入を飛ばして入る）があれば、その変数は消さない。
    let mut labels: HashMap<Label, usize> = HashMap::new();
    let mut jumps: Vec<(usize, Label)> = Vec::new();
    let mut at = 0usize;
    visit(body, &mut |s| {
        match &s.kind {
            StmtKind::Label(l) => {
                labels.insert(*l, at);
            }
            StmtKind::Goto(l) => jumps.push((at, *l)),
            StmtKind::Switch { targets, .. } => jumps.extend(targets.iter().map(|l| (at, *l))),
            _ => {}
        }
        at += 1;
    });
    let crosses = |first: usize, last: usize| jumps.iter().any(|(from, label)| labels.get(label).is_some_and(|&to| to > first && to <= last && !(*from > first && *from <= last)) || !labels.contains_key(label));
    let is_clear = |stmt: &Stmt, filter: &dyn Fn(u16) -> bool| matches!(&stmt.kind, StmtKind::Assign(Expr::Local(l), Expr::Null | Expr::Default(_)) if filter(*l));
    // ループの添字の更新（Debug の `for` は `t = i; i = t + 1;`）と、ループの終わりの印。
    let is_step = |stmt: &Stmt| match &stmt.kind {
        StmtKind::Assign(Expr::Local(_), Expr::Local(_)) => true,
        StmtKind::Assign(Expr::Local(_), Expr::Binary(BinOp::Add | BinOp::Sub, l, r)) => matches!(**l, Expr::Local(_)) && matches!(**r, Expr::Int(_)),
        StmtKind::Increment { .. } | StmtKind::Continue | StmtKind::Break | StmtKind::Label(_) => true,
        _ => false,
    };
    let mut removals: Vec<Vec<usize>> = Vec::new();
    for &x in &clearable {
        let seen: Vec<usize> = entries.iter().enumerate().filter(|(_, (_, locals))| locals.contains(&x)).map(|(i, _)| i).collect();
        let (Some(&first), Some(&last)) = (seen.first(), seen.last()) else { continue };
        if first == last {
            continue;
        }
        if crosses(first, last) {
            continue;
        }
        let (first_path, last_path) = (&entries[first].0, &entries[last].0);
        // 最初の代入はブロック B の直下。消す文は B の直下か、B の末尾の if の中の末尾（`continue` で抜ける本体を、Roslyn の
        // 片付けを含めて `if (!c) { …; x = null; }` に組んだもの）。間には if だけ（ループを挟むと、次の回で片付けより前の
        // 読みが変わる）で、それぞれの段の if のあとには片付けしか続かない。
        let depth = first_path.len() - 1;
        if last_path.len() <= depth || first_path[..depth] != last_path[..depth] || (last_path.len() - depth) % 2 != 1 {
            continue;
        }
        let Some(block) = block_at(body, &first_path[..depth]) else { continue };
        let mut nested_ok = true;
        let mut level = depth;
        while level + 1 < last_path.len() {
            let Some(here) = block_at(body, &last_path[..level]) else {
                nested_ok = false;
                break;
            };
            let at = last_path[level];
            let containing_is_if = matches!(here.get(at).map(|s| &s.kind), Some(StmtKind::If { .. }));
            let rest_trailing = here.get(at + 1..).is_some_and(|rest| rest.iter().all(|stmt| is_clear(stmt, &|l| clearable.contains(&l)) || is_step(stmt)));
            if !containing_is_if || !rest_trailing {
                nested_ok = false;
                break;
            }
            level += 2;
        }
        if !nested_ok {
            continue;
        }
        let f = first_path[depth];
        let nested = last_path.len() > first_path.len();
        let Some(inner) = block_at(body, &last_path[..last_path.len() - 1]) else { continue };
        let s = last_path[last_path.len() - 1];
        let mut reads_itself = false;
        if let StmtKind::Assign(_, value) = &block[f].kind {
            value.walk(&mut |e| reads_itself |= *e == Expr::Local(x));
        }
        let first_is_write = matches!(&block[f].kind, StmtKind::Assign(Expr::Local(l), _) if *l == x) && !reads_itself;
        if !first_is_write || !is_clear(&inner[s], &|l| l == x) {
            continue;
        }
        // 位置: 末尾の片付けの並びか、（B の直下なら）try かループの直後。
        let trailing = inner[s + 1..].iter().all(|stmt| is_clear(stmt, &|l| clearable.contains(&l)) || is_step(stmt));
        let mut before = s;
        while before > 0 && (is_clear(&inner[before - 1], &|l| clearable.contains(&l)) || matches!(inner[before - 1].kind, StmtKind::Label(_))) {
            before -= 1;
        }
        let after_construct = !nested && before > 0 && matches!(inner[before - 1].kind, StmtKind::Try { .. } | StmtKind::While { .. } | StmtKind::DoWhile { .. } | StmtKind::For { .. } | StmtKind::Foreach { .. } | StmtKind::Using { .. });
        if trailing || after_construct {
            removals.push(last_path.clone());
        }
    }
    // うしろの文から消す（前の文の位置がずれないように）。
    removals.sort();
    for path in removals.iter().rev() {
        remove_at(body, path);
    }
}

/// 文書の順の文ごとに、その文のある所（`[ブロックの中の位置, 子のブロックの番号, ブロックの中の位置, …]`）と、その文そのものの
/// 式（入れ子のブロックは含まない）と文の欄に出てくるローカル変数。
fn scope_entries(block: &[Stmt], path: &mut Vec<usize>, out: &mut Vec<(Vec<usize>, Vec<u16>)>) {
    for (index, stmt) in block.iter().enumerate() {
        path.push(index);
        let mut locals = Vec::new();
        stmt.for_each_expression(&mut |e| {
            e.walk(&mut |x| {
                if let Expr::Local(l) = x {
                    locals.push(*l);
                }
            })
        });
        if let StmtKind::Foreach { local, .. } | StmtKind::Declare { local, .. } | StmtKind::Using { local: Some(local), .. } | StmtKind::Fixed { local, .. } = &stmt.kind {
            locals.push(*local);
        }
        out.push((path.clone(), locals));
        let mut child = 0usize;
        stmt.for_each_block(&mut |inner| {
            path.push(child);
            scope_entries(inner, path, out);
            path.pop();
            child += 1;
        });
        path.pop();
    }
}

/// `scope_entries` の道の、ブロック（道の最後の位置を除いたもの）。
fn block_at<'a>(body: &'a [Stmt], path: &[usize]) -> Option<&'a [Stmt]> {
    let mut block = body;
    let mut rest = path;
    while rest.len() >= 2 {
        let stmt = block.get(rest[0])?;
        let mut found = None;
        let mut child = 0usize;
        stmt.for_each_block(&mut |inner| {
            if child == rest[1] {
                found = Some(inner.as_slice());
            }
            child += 1;
        });
        block = found?;
        rest = &rest[2..];
    }
    Some(block)
}

/// `scope_entries` の道の文を消す。
fn remove_at(body: &mut Vec<Stmt>, path: &[usize]) {
    if path.len() == 1 {
        if path[0] < body.len() {
            body.remove(path[0]);
        }
        return;
    }
    let Some(stmt) = body.get_mut(path[0]) else { return };
    let mut child = 0usize;
    stmt.for_each_block_mut(&mut |inner| {
        if child == path[1] {
            remove_at(inner, &path[2..]);
        }
        child += 1;
    });
}

/// MoveNext の IL のローカル変数のうち、代入が 1 回で読みが 1 回のもの（await の結果を受ける `num3 = await b();` など）を、
/// 一時変数にする。Roslyn は、式の途中の await の結果をローカル変数に入れるので、一時変数の畳み込み（評価の順を変えない
/// もの）に任せて `await a() + await b()` に戻す。Debug はユーザーのローカル変数をすべてフィールドに巻き上げるので、
/// ここに残るのはコンパイラの作った変数。Release でも、名前の無い変数を式に入れるだけで、動きは変わらない。
fn single_use_locals(body: &mut [Stmt], locals: &[(u16, Ty)], temps: &mut Vec<(u32, Option<Ty>)>) {
    let mut writes: HashMap<u16, usize> = HashMap::new();
    let mut reads: HashMap<u16, usize> = HashMap::new();
    visit(body, &mut |s| {
        let target = match &s.kind {
            StmtKind::Assign(Expr::Local(l), _) => Some(*l),
            _ => None,
        };
        if let Some(l) = target {
            *writes.entry(l).or_insert(0) += 1;
        }
        s.for_each_expression(&mut |e| {
            e.walk(&mut |x| {
                if let Expr::Local(l) = x {
                    *reads.entry(*l).or_insert(0) += 1;
                }
                // アドレスを取る所と、式の中の代入は、一時変数にしない。
                if let Expr::AddressOf(inner) | Expr::Assign(inner, _) = x {
                    if let Expr::Local(l) = inner.as_ref() {
                        *writes.entry(*l).or_insert(0) += 2;
                    }
                }
            })
        });
    });
    let mut next = 0xE100_0000u32 + temps.len() as u32;
    let mut renamed: HashMap<u16, u32> = HashMap::new();
    for (l, ty) in locals.iter() {
        let l = *l;
        // 読みの数には、代入先の `Local(l)` も 1 つ入っている。
        if writes.get(&l).copied() == Some(1) && reads.get(&l).copied() == Some(2) {
            renamed.insert(l, next);
            temps.push((next, Some(ty.clone())));
            next += 1;
        }
    }
    if renamed.is_empty() {
        return;
    }
    visit_expressions_mut(body, &mut |e| {
        if let Expr::Local(l) = e {
            if let Some(t) = renamed.get(l) {
                *e = Expr::Temp(*t);
            }
        }
    });
}

/// 代入がすべて `this`（か、そういう一時変数の写し）の一時変数を `this` にして、その代入を消す。
fn this_temps(body: &mut Vec<Stmt>) {
    let mut sources: HashMap<u32, Vec<Expr>> = HashMap::new();
    visit(body, &mut |s| {
        if let StmtKind::Assign(Expr::Temp(t), value) = &s.kind {
            sources.entry(*t).or_default().push(value.clone());
        }
    });
    // 写しの鎖（`t2 = t1; t1 = this`）は、もとが `this` でない写しを含むものを外していき、変わらなくなるまで。
    let mut temps: HashSet<u32> = sources.iter().filter(|(_, values)| values.iter().all(|v| matches!(v, Expr::Arg(0) | Expr::Temp(_)))).map(|(t, _)| *t).collect();
    loop {
        let before = temps.len();
        let current = temps.clone();
        temps.retain(|t| {
            sources[t].iter().all(|v| match v {
                Expr::Temp(u) => current.contains(u),
                _ => true,
            })
        });
        if temps.len() == before {
            break;
        }
    }
    // 写しだけで、もとに `this` の無いもの（循環）は外す。
    temps.retain(|t| sources[t].iter().any(|v| *v == Expr::Arg(0)) || sources[t].iter().any(|v| matches!(v, Expr::Temp(u) if u != t)));
    if temps.is_empty() {
        return;
    }
    fn remove(block: &mut Vec<Stmt>, temps: &HashSet<u32>) {
        block.retain(|s| !matches!(&s.kind, StmtKind::Assign(Expr::Temp(t), _) if temps.contains(t)));
        for stmt in block.iter_mut() {
            stmt.for_each_block_mut(&mut |inner| remove(inner, temps));
        }
    }
    remove(body, &temps);
    visit_expressions_mut(body, &mut |e| {
        if matches!(e, Expr::Temp(t) if temps.contains(t)) {
            *e = Expr::Arg(0);
        }
    });
}

fn remove_spill_clears(names: &Names, block: &mut Vec<Stmt>, mapped: &HashMap<String, Expr>) {
    let clears = |target: &Expr| is_field_kind(names, target, mapped, &Kind::Spill) || matches!(target, Expr::Field { target: Some(t), token } if **t == Expr::Arg(0) && name_of(names, *token).is_some_and(|n| n.starts_with("<>7__wrap")));
    block.retain(|s| !matches!(&s.kind, StmtKind::Assign(target, Expr::Null | Expr::Default(_)) if clears(target)));
    for stmt in block.iter_mut() {
        stmt.for_each_block_mut(&mut |inner| remove_spill_clears(names, inner, mapped));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_conditions_fold_with_the_initial_state() {
        let num = || Box::new(Expr::Int(-1));
        assert_eq!(constant(&Expr::Compare(CmpOp::Eq, num(), Box::new(Expr::Int(0)))), Some(0));
        assert_eq!(constant(&Expr::Compare(CmpOp::Ne, num(), Box::new(Expr::Int(0)))), Some(1));
        assert_eq!(constant(&Expr::Compare(CmpOp::Ge, num(), Box::new(Expr::Int(0)))), Some(0));
        // `(uint)num <= 1u` は、-1 なら偽（符号なしで大きな値）。
        assert_eq!(constant(&Expr::Compare(CmpOp::Le, Box::new(Expr::Convert { to: Ty::U4, checked: false, value: num() }), Box::new(Expr::Int(1)))), Some(0));
    }

    #[test]
    fn hoisted_fields_keep_the_local_name() {
        let mapped = HashMap::new();
        assert_eq!(kind_of("<text>5__2", &mapped), Some(Kind::Hoisted("text".into())));
        assert_eq!(kind_of("<>7__wrap1", &mapped), Some(Kind::Closure));
        assert_eq!(kind_of("<>s__1", &mapped), Some(Kind::Spill));
        assert_eq!(kind_of("<>u__1", &mapped), Some(Kind::Awaiter));
        assert_eq!(kind_of("<>8__1", &mapped), Some(Kind::Closure));
        assert_eq!(kind_of("<>x__1", &mapped), None);
    }
}
