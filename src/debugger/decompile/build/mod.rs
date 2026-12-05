//! IL から、文の木の「平らな形」（ラベルと goto）を作る。
//!
//! 命令を順にたどり、評価スタックを式の木で模擬する。ブロックの境（分岐先、分岐のあと）でスタックに値が残るときは、
//! 受け取る側のブロックの一時変数（`Temp`）に代入して渡す。try / catch / finally は IL の節の入れ子のとおりに組む。
//! C# で書けない命令に出会ったら `Err` を返し、呼び出し側はそのメソッドを IL の形で書く。

use super::ast::{BinOp, Catch, CmpOp, Expr, Stmt, StmtKind};
use super::body::{Clause, ClauseKind};
use super::names::{MethodRef, Names};
use super::sig::{MethodSig, Ty};
use crate::debugger::il::{Instruction, Value};
use std::collections::BTreeSet;
pub(super) use typing::{field_type, in_caller as caller_type};
use typing::{in_caller, is_boolean};

mod fixed;
mod pointers;
mod typing;

/// 一時変数の番号: 受け取るブロックの IL オフセットと、スタックの位置から作る（`dup` のものは別の範囲）。
fn block_temp(offset: u32, slot: usize) -> u32 {
    offset << 8 | slot.min(255) as u32
}

/// メソッド 1 つ分の材料。
pub struct Method<'a> {
    pub names: &'a Names<'a>,
    pub signature: &'a MethodSig,
    pub locals: &'a [Ty],
    pub code: &'a [Instruction],
    pub clauses: &'a [Clause],
    /// 命令ごとの、実行前のスタックの深さ（`flow::stack_depths`）。
    pub depths: &'a [Option<u32>],
    /// PE の像（配列の初期化子のデータを読む）。
    pub image: &'a [u8],
    /// インスタンスメソッドの `this` の型（宣言している型）。静的メソッドは `None`。
    pub this_type: Option<Ty>,
    /// インスタンスのコンストラクターか（`this` で呼ぶコンストラクターは、初期化子 `: base(…)` になる）。
    pub constructor: bool,
    /// 本体のメソッドの行（型引数の制約を見る。状態機械の本体では見ない）。
    pub row: Option<u32>,
}

/// 作った本体と、一時変数の型（宣言に使う）。
pub struct Built {
    pub body: Vec<Stmt>,
    pub temps: Vec<(u32, Option<Ty>)>,
}

/// try とその節のまとまり（同じ try の範囲の節をまとめたもの）。
struct Protected {
    try_range: std::ops::Range<u32>,
    clauses: Vec<Clause>,
    /// まとまり全体の範囲（try の頭から、最後の節の終わりまで）。
    span: std::ops::Range<u32>,
}

pub fn build(method: &Method) -> Result<Built, String> {
    let mut groups: Vec<Protected> = Vec::new();
    for clause in method.clauses {
        let entry_start = if clause.kind == ClauseKind::Filter { clause.filter_start } else { clause.handler.start };
        match groups.iter_mut().find(|g| g.try_range == clause.try_range) {
            Some(group) => {
                group.span.end = group.span.end.max(clause.handler.end);
                group.span.start = group.span.start.min(entry_start);
                group.clauses.push(clause.clone());
            }
            None => groups.push(Protected { try_range: clause.try_range.clone(), clauses: vec![clause.clone()], span: clause.try_range.start..clause.handler.end.max(clause.try_range.end) }),
        }
    }
    let leaders = leaders(method);
    let mut builder = Builder { method, groups, leaders, temps: Vec::new(), next_dup: 0, operators: Vec::new(), constrained: None };
    let end = method.code.last().map_or(0, Instruction::end);
    let mut body = builder.range(0..end, Vec::new())?;
    builder.coerce_temps(&mut body);
    pointers::inline_stackalloc_locals(&mut body);
    // 受け取る側から要素の型の分からなかった `localloc`（`void*` に入れる、要素の数の形が違う）は、C# に戻せない。
    let mut raw_localloc = false;
    super::ast::visit_expressions(&body, &mut |e| raw_localloc |= matches!(e, Expr::StackAlloc { element: None, .. }));
    if raw_localloc {
        return Err(tr!("{name} cannot be turned back into C# yet", name = "localloc"));
    }
    // `unbox` のアドレスを、フィールドの読み出し（`((T)o).F`）のほかに使ったもの。
    let mut raw_unbox = false;
    super::ast::visit_expressions(&body, &mut |e| raw_unbox |= matches!(e, Expr::AddressOf(inner) if matches!(**inner, Expr::Cast { .. })));
    if raw_unbox {
        return Err(tr!("{name} cannot be turned back into C# yet", name = "unbox"));
    }
    let temps = builder.temps;
    Ok(Built { body, temps })
}

/// ブロックの頭: 分岐先、分岐・戻り・投げのあと、try と節の頭と終わり。
fn leaders(method: &Method) -> BTreeSet<u32> {
    let mut set = BTreeSet::new();
    set.insert(0);
    for instruction in method.code {
        set.extend(instruction.targets().iter().copied());
        use crate::debugger::il::Flow::*;
        if matches!(instruction.op.flow, Branch | Conditional | Switch | Leave | Return | Throw | EndHandler) {
            set.insert(instruction.end());
        }
    }
    for clause in method.clauses {
        set.extend([clause.try_range.start, clause.try_range.end, clause.handler.start, clause.handler.end]);
        if clause.kind == ClauseKind::Filter {
            set.insert(clause.filter_start);
        }
    }
    set
}

struct Builder<'a> {
    method: &'a Method<'a>,
    groups: Vec<Protected>,
    leaders: BTreeSet<u32>,
    temps: Vec<(u32, Option<Ty>)>,
    next_dup: u32,
    /// 前置の `constrained.` の型のトークン（次の呼び出しが使う）。
    constrained: Option<u32>,
    /// 演算子のメソッドを呼んだ式（`ns + "a"`）と、その戻り値の型。項の型からは分からないもの（XNamespace + string は XName）だけ。
    operators: Vec<(Expr, Ty)>,
}

/// 文を足す先と、いまの IL の文の頭（系列点）。
struct Out {
    stmts: Vec<Stmt>,
    group: Option<u32>,
}

impl Out {
    fn push(&mut self, kind: StmtKind) {
        self.stmts.push(Stmt::new(kind, self.group));
    }
}

impl<'a> Builder<'a> {
    fn names(&self) -> &'a Names<'a> {
        self.method.names
    }

    /// TypeSpec のトークンの型（ほかの表のトークンは `None`）。
    fn type_spec(&self, token: u32) -> Option<Ty> {
        use crate::debugger::metadata::TYPE_SPEC;
        let md = self.names().md;
        ((token >> 24) as usize == TYPE_SPEC).then(|| md.blob(md.cell(TYPE_SPEC, token & 0x00FF_FFFF, 0)).ok().and_then(|blob| super::sig::type_spec(blob).ok())).flatten()
    }

    fn index_of(&self, offset: u32) -> Option<usize> {
        self.method.code.binary_search_by_key(&offset, |i| i.offset).ok()
    }

    /// 範囲 `range` の文。`entry` は、範囲の頭で積まれている値（catch の例外）。
    fn range(&mut self, range: std::ops::Range<u32>, entry: Vec<Expr>) -> Result<Vec<Stmt>, String> {
        let mut out = Out { stmts: Vec::new(), group: None };
        let mut stack = entry;
        let mut offset = range.start;
        let mut falls_through = true;
        while offset < range.end {
            // この範囲の直下の try のまとまり（入れ子の外側のもの）。
            if let Some(index) = self.child_group(&range, offset) {
                self.spill_for(offset, &mut stack, &mut out);
                let span = self.groups[index].span.clone();
                let stmt = self.protected(index)?;
                out.stmts.push(Stmt::new(StmtKind::Label(offset), None));
                out.stmts.push(stmt);
                offset = span.end;
                falls_through = true;
                continue;
            }
            let index = self.index_of(offset).ok_or_else(|| tr!("There is no instruction at {label}", label = format!("IL_{offset:04x}")))?;
            let instruction = &self.method.code[index];
            if self.leaders.contains(&offset) {
                // 範囲の頭では、渡された値（catch の例外）をそのまま使う。
                if offset != range.start {
                    if falls_through {
                        self.spill_for(offset, &mut stack, &mut out);
                    }
                    stack = self.entry_stack(offset, index);
                }
                out.stmts.push(Stmt::new(StmtKind::Label(offset), None));
            }
            if self.method.depths[index] == Some(0) {
                out.group = Some(offset);
            }
            // fixed 文の頭（分岐を含む命令の並び）は、まとめて 1 つの文にする。
            if let Some((kind, next)) = self.fixed_header(index, &stack) {
                stack.clear();
                out.push(kind);
                falls_through = true;
                offset = next;
                continue;
            }
            // 初期化子つきの stackalloc（`localloc` のあとの `dup; 値; stind` の並び）は、まとめて 1 つの式にする。
            if instruction.op.name == "localloc" {
                if let Some((values, next)) = stack.last().and_then(|bytes| self.stackalloc_initializer(index, bytes, range.end)) {
                    let bytes = stack.pop().unwrap_or(Expr::Int(0));
                    stack.push(Expr::StackAlloc { element: None, count: bytes.boxed(), span: false, init: values });
                    offset = next;
                    continue;
                }
            }
            falls_through = self.instruction(instruction, &mut stack, &mut out)?;
            offset = instruction.end();
        }
        Ok(out.stmts)
    }

    /// ブロックの頭で、前のブロックから受け取る値（一時変数）。たどり着かない命令は空。
    fn entry_stack(&mut self, offset: u32, index: usize) -> Vec<Expr> {
        let depth = self.method.depths[index].unwrap_or(0) as usize;
        (0..depth).map(|slot| Expr::Temp(block_temp(offset, slot))).collect()
    }

    /// ブロック `target` へ進む前に、残っている値をその一時変数に入れる。
    fn spill_for(&mut self, target: u32, stack: &mut Vec<Expr>, out: &mut Out) {
        for (slot, value) in std::mem::take(stack).into_iter().enumerate() {
            let temp = block_temp(target, slot);
            if value == Expr::Temp(temp) {
                continue;
            }
            self.note_temp(temp, &value);
            out.push(StmtKind::Assign(Expr::Temp(temp), value));
        }
    }

    /// 分岐する前に、分岐先へ渡す値を入れる。値は一度だけ評価するよう、単純でなければ先に一時変数にする。
    fn spill_for_branch(&mut self, targets: &[u32], stack: &mut [Expr], out: &mut Out) {
        if let [target] = targets {
            // 飛び先が一つなら、値は一度しか使わないので、そのまま渡す。
            let mut values = stack.to_vec();
            self.spill_for(*target, &mut values, out);
            return;
        }
        for value in stack.iter_mut() {
            if !value.is_simple() {
                let temp = self.dup_temp(value, out);
                *value = Expr::Temp(temp);
            }
        }
        for &target in targets {
            for (slot, value) in stack.iter().enumerate() {
                let temp = block_temp(target, slot);
                if *value != Expr::Temp(temp) {
                    self.note_temp(temp, value);
                    out.push(StmtKind::Assign(Expr::Temp(temp), value.clone()));
                }
            }
        }
    }

    /// 値を新しい一時変数に入れる（`dup`、分岐の前）。
    fn dup_temp(&mut self, value: &Expr, out: &mut Out) -> u32 {
        // ブロックの一時変数（offset << 8）と重ならないよう、上の範囲を使う。
        let temp = 0xF000_0000 | self.next_dup;
        self.next_dup += 1;
        self.note_temp(temp, value);
        out.push(StmtKind::Assign(Expr::Temp(temp), value.clone()));
        temp
    }

    fn note_temp(&mut self, temp: u32, value: &Expr) {
        if !self.temps.iter().any(|(t, _)| *t == temp) {
            let ty = self.type_of(value);
            self.temps.push((temp, ty));
        }
    }

    /// 範囲の中で `offset` から始まる、直下の try のまとまり。
    fn child_group(&self, range: &std::ops::Range<u32>, offset: u32) -> Option<usize> {
        // まとまりの範囲は、いまの範囲と同じでもよい（`try { try … catch … } finally` の内側は、外側の try の本体と同じ範囲）。
        // いま組んでいる try の本体そのもの（try の範囲が同じもの）は除く。
        let inside = |span: &std::ops::Range<u32>| span.start >= range.start && span.end <= range.end;
        let candidates = (0..self.groups.len()).filter(|&i| self.groups[i].span.start == offset && inside(&self.groups[i].span) && self.groups[i].try_range != *range);
        // 同じ位置から始まるものがいくつもあれば、いちばん外側（広いもの）。
        candidates.max_by_key(|&i| self.groups[i].span.end)
    }

    /// try のまとまり 1 つを、`Try` の文にする。
    fn protected(&mut self, index: usize) -> Result<Stmt, String> {
        let try_range = self.groups[index].try_range.clone();
        let clauses = self.groups[index].clauses.clone();
        let body = self.range(try_range.clone(), Vec::new())?;
        let (mut catches, mut finally, mut fault) = (Vec::new(), None, None);
        for clause in &clauses {
            match clause.kind {
                ClauseKind::Catch => {
                    let handler = self.range(clause.handler.clone(), vec![Expr::Exception])?;
                    let (variable, handler) = catch_variable(handler);
                    catches.push(Catch { ty: clause.class_token, variable, filter: None, body: handler });
                }
                ClauseKind::Filter => {
                    let (ty, stored, condition) = self.filter(clause).ok_or_else(|| tr!("catch when (a filter) cannot be turned back into C# yet"))?;
                    let handler = self.range(clause.handler.clone(), vec![Expr::Exception])?;
                    let (_, mut handler) = catch_variable(handler);
                    // フィルターで例外を入れた変数（Debug）は、ハンドラーの頭で `e = ex;` にする（フィルターの中では `ex`）。
                    if let Some(local) = stored {
                        handler.insert(0, Stmt::new(StmtKind::Assign(Expr::Local(local), Expr::Exception), None));
                    }
                    let mut uses = stored.is_some();
                    condition.walk(&mut |e| uses |= *e == Expr::Exception);
                    // 型の無い `catch when (…)` の条件は、例外を読めない。
                    if ty == 0 && uses {
                        return Err(tr!("catch when (a filter) cannot be turned back into C# yet"));
                    }
                    catches.push(Catch { ty, variable: uses.then(|| "ex".into()), filter: Some(condition), body: handler });
                }
                ClauseKind::Finally => finally = Some(self.range(clause.handler.clone(), Vec::new())?),
                ClauseKind::Fault => fault = Some(self.range(clause.handler.clone(), Vec::new())?),
            }
        }
        Ok(Stmt::new(StmtKind::Try { body, catches, finally, fault }, None))
    }

    /// フィルターの節（`filter_start` からハンドラーの頭まで）を、捕まえる型、例外を入れた変数、条件にする。Roslyn の形だけ:
    ///
    /// ```text
    /// isinst T; dup; brtrue L1; pop; ldc.i4.0; br End   （型の無い `catch when` には無い。そのときは pop から）
    /// L1: stloc e | pop | （Release は例外を積んだまま条件へ）
    ///     <条件>; ldc.i4.0; cgt.un
    /// End: endfilter
    /// ```
    ///
    /// 条件の中の分岐（`&&`、`||`、`?:`）は、分かれた両方の道を終わりまでたどって `?:` に組む（`filter_value`）。
    /// Debug の `stloc t; ldloc t`（条件をローカル変数に入れて読む）は、値をそのまま渡す。条件の中の例外は
    /// `Expr::Exception`（書くときは `ex`）。ほかの形は `None`（呼び出し側は IL で示す）。
    fn filter(&mut self, clause: &Clause) -> Option<(u32, Option<u16>, Expr)> {
        let code = self.method.code;
        let first = self.index_of(clause.filter_start)?;
        let last = self.index_of(clause.handler.start)?.checked_sub(1)?;
        if code[last].op.name != "endfilter" || last < first + 2 {
            return None;
        }
        let end = code[last].offset;
        let name = |i: usize| code.get(i).map_or("", |c: &Instruction| c.op.name);
        let token = |i: usize| match code[i].value {
            Value::Token(token) => token,
            _ => 0,
        };
        let (ty, start) = if name(first) == "isinst"
            && name(first + 1) == "dup"
            && matches!(name(first + 2), "brtrue" | "brtrue.s")
            && code[first + 2].targets() == [code.get(first + 6)?.offset]
            && name(first + 3) == "pop"
            && name(first + 4) == "ldc.i4.0"
            && matches!(name(first + 5), "br" | "br.s")
            && code[first + 5].targets() == [end]
        {
            (token(first), first + 6)
        } else {
            (0, first)
        };
        // 条件の終わりの `ldc.i4.0; cgt.un`（値を 0 か 1 にする）。
        let condition_end = last.checked_sub(2).filter(|&i| i >= start && name(i) == "ldc.i4.0" && name(i + 1) == "cgt.un")?;
        // 分かれた道を別々にたどるので、分岐が重なると道の数が増える。命令を数えて打ち切る。
        // フィルターの中で代入するローカル変数のうち、外（try の本体、ハンドラー）でも読むもの（`is T t` の t など）は、
        // 式の中にたたみ込めない。
        let outside: BTreeSet<u16> = code.iter().enumerate().filter(|(i, _)| !(first..=last).contains(i)).filter_map(|(_, c)| local_read(c)).collect();
        let mut reads = std::collections::BTreeMap::new();
        for local in code[first..=last].iter().filter_map(local_read) {
            *reads.entry(local).or_insert(0usize) += 1;
        }
        let mut walk = FilterWalk { end: condition_end, outside, reads, budget: 512 };
        let (stored, mut value) = self.filter_value(start, vec![Expr::Exception], true, Vec::new(), &mut walk)?;
        if let Some(local) = stored {
            value.walk_mut(&mut |e| {
                if *e == Expr::Local(local) {
                    *e = Expr::Exception;
                }
            });
        }
        Some((ty, stored, value))
    }

    /// フィルターの条件の、`index` から `end`（条件の終わり）までの値と、例外を入れた変数（`top` の道の頭の `e = ex;`）。
    /// 条件つきの分岐では、飛ぶ道と進む道を別々に終わりまでたどり、`条件 ? 飛ぶ道の値 : 進む道の値` にする（合流した
    /// あとの命令は両方の道で読むが、実行されるのはどちらか一方なので、評価の回数と順番は IL と同じ）。道の途中に文が
    /// 残る文は、フィルターの中だけで使うローカル変数への代入（Debug の `t = 条件;`、パターンの `t = 1;`）だけを
    /// `known` に覚えて、あとで読むところにたたみ込む（`fold_filter_locals`）。ほかの文（`dup` の一時変数など）は `None`。
    fn filter_value(&mut self, mut index: usize, mut stack: Vec<Expr>, top: bool, mut known: Vec<(u16, Expr)>, walk: &mut FilterWalk) -> Option<(Option<u16>, Expr)> {
        let code = self.method.code;
        let mut out = Out { stmts: Vec::new(), group: None };
        loop {
            walk.budget = walk.budget.checked_sub(1)?;
            if index == walk.end {
                let [value] = stack.as_slice() else { return None };
                let (stored, rest) = filter_stored(out.stmts, top);
                let mut value = value.clone();
                let pending = fold_filter_locals(rest, &mut known, walk)?;
                substitute_locals(&mut value, &known);
                consume_pending(&mut value, &[], pending)?;
                // 値は 0 か 0 でないか（`cgt.un`）。定数は bool に、ほかは条件の形にする。
                let value = match value {
                    Expr::Int(n) => Expr::Bool(n != 0),
                    other => self.truthy(other),
                };
                return Some((stored, value));
            }
            let instruction = code.get(index)?;
            let name = instruction.op.name;
            let mut condition = match name {
                "br" | "br.s" => {
                    index = self.index_of(instruction.targets()[0])?;
                    continue;
                }
                "brtrue" | "brtrue.s" | "brfalse" | "brfalse.s" => {
                    let value = stack.pop()?;
                    if name.starts_with("brtrue") {
                        self.truthy(value)
                    } else {
                        self.negate(self.truthy(value))
                    }
                }
                _ if is_compare_branch(name) => {
                    let (b, a) = (stack.pop()?, stack.pop()?);
                    self.branch_condition(name, a, b)
                }
                _ => {
                    if !self.instruction(instruction, &mut stack, &mut out).ok()? {
                        return None;
                    }
                    index += 1;
                    continue;
                }
            };
            // 分岐より前の文は、頭の `e = ex;` と、たたみ込めるローカル変数への代入だけ。
            let (stored, rest) = filter_stored(out.stmts, top);
            let pending = fold_filter_locals(rest, &mut known, walk)?;
            substitute_locals(&mut condition, &known);
            stack.iter_mut().for_each(|value| substitute_locals(value, &known));
            consume_pending(&mut condition, &stack, pending)?;
            let target = self.index_of(instruction.targets()[0])?;
            let (_, taken) = self.filter_value(target, stack.clone(), false, known.clone(), walk)?;
            let (_, next) = self.filter_value(index + 1, stack, false, known, walk)?;
            return Some((stored, self.logical(condition, taken, next)));
        }
    }

    /// `c ? a : b` を、bool の値なら `&&` / `||` にする（`a && b` は `a ? b : false` の形で IL になる）。
    fn logical(&self, condition: Expr, when_true: Expr, when_false: Expr) -> Expr {
        let boolean = |e: &Expr| is_boolean(e) || self.type_of(e) == Some(Ty::Bool);
        // 分かれた先では、条件に使った値は真か偽に決まっている（`x && y` を `dup; brfalse` で組むと、偽の道の値は x）。
        let decided = |value: Expr, holds: bool| match &condition {
            c if *c == value && boolean(&value) => Expr::Bool(holds),
            Expr::Not(inner) if **inner == value && boolean(&value) => Expr::Bool(!holds),
            _ => value,
        };
        let (when_true, when_false) = (decided(when_true, true), decided(when_false, false));
        match (when_true, when_false) {
            (Expr::Bool(true), Expr::Bool(false)) => condition,
            (Expr::Bool(false), Expr::Bool(true)) => self.negate(condition),
            (a, Expr::Bool(false)) if boolean(&a) => and_also(condition, a),
            (Expr::Bool(true), b) if boolean(&b) => or_else(condition, b),
            (Expr::Bool(false), b) if boolean(&b) => and_also(self.negate(condition), b),
            (a, Expr::Bool(true)) if boolean(&a) => or_else(self.negate(condition), a),
            // 合流したあとの条件は両方の道で読むので、`(c || d) && x` は `c ? x : d && x` になる。くくり直す。
            (a, Expr::AndAlso(d, x)) if *x == a && boolean(&a) => and_also(or_else(condition, *d), *x),
            (Expr::AndAlso(d, x), b) if *x == b && boolean(&b) => and_also(or_else(self.negate(condition), *d), *x),
            (Expr::OrElse(d, x), b) if *x == b && boolean(&b) => or_else(and_also(condition, *d), *x),
            (a, Expr::OrElse(d, x)) if *x == a && boolean(&a) => or_else(and_also(self.negate(condition), *d), *x),
            (a, b) => Expr::Conditional(condition.boxed(), a.boxed(), b.boxed()),
        }
    }

    /// 命令 1 つ。次の命令へ流れるなら `true`。
    fn instruction(&mut self, instruction: &Instruction, stack: &mut Vec<Expr>, out: &mut Out) -> Result<bool, String> {
        let name = instruction.op.name;
        let pop = |stack: &mut Vec<Expr>| stack.pop().ok_or_else(|| tr!("The stack is empty at {label} ({name})", label = format!("IL_{:04x}", instruction.offset), name = name));
        let token = match instruction.value {
            Value::Token(token) => token,
            _ => 0,
        };
        let var = match instruction.value {
            Value::Var(index) => index,
            _ => 0,
        };
        // ldarg.0 などの番号つきの形。
        let numbered = |prefix: &str| name.strip_prefix(prefix).and_then(|n| n.parse::<u16>().ok());
        match name {
            "nop" | "break" | "volatile." | "readonly." | "tail." | "unaligned." | "no." => {}
            "constrained." => self.constrained = Some(token),
            _ if numbered("ldarg.").is_some() => stack.push(Expr::Arg(numbered("ldarg.").unwrap_or(0))),
            _ if numbered("ldloc.").is_some() => stack.push(Expr::Local(numbered("ldloc.").unwrap_or(0))),
            _ if numbered("stloc.").is_some() => {
                let value = pop(stack)?;
                self.assign(Expr::Local(numbered("stloc.").unwrap_or(0)), value, stack, out);
            }
            "ldarg.s" | "ldarg" => stack.push(Expr::Arg(var)),
            "ldloc.s" | "ldloc" => stack.push(Expr::Local(var)),
            "ldarga.s" | "ldarga" => stack.push(Expr::AddressOf(Expr::Arg(var).boxed())),
            "ldloca.s" | "ldloca" => stack.push(Expr::AddressOf(Expr::Local(var).boxed())),
            "starg.s" | "starg" => {
                let value = pop(stack)?;
                self.assign(Expr::Arg(var), value, stack, out);
            }
            "stloc.s" | "stloc" => {
                let value = pop(stack)?;
                self.assign(Expr::Local(var), value, stack, out);
            }
            "ldnull" => stack.push(Expr::Null),
            "ldc.i4.m1" => stack.push(Expr::Int(-1)),
            _ if numbered("ldc.i4.").is_some() => stack.push(Expr::Int(numbered("ldc.i4.").unwrap_or(0) as i64)),
            "ldc.i4.s" | "ldc.i4" => stack.push(Expr::Int(int(&instruction.value))),
            "ldc.i8" => stack.push(Expr::Long(int(&instruction.value))),
            "ldc.r4" => stack.push(Expr::Float(float(&instruction.value))),
            "ldc.r8" => stack.push(Expr::Double(float(&instruction.value))),
            "ldstr" => stack.push(Expr::Str(self.names().md.user_string(token).unwrap_or_default())),
            "dup" => {
                let value = Self::byte_stackalloc(pop(stack)?);
                // ポインターの指す先のフィールドのアドレス（`&p->X`。p は変数）は、二度書いても同じ所（`p->X += v`）。
                let pointer_field = matches!(&value, Expr::AddressOf(field) if matches!(&**field, Expr::Field { target: Some(t), .. } if matches!(&**t, Expr::Indirect(p) if p.is_simple())));
                if value.is_simple() || pointer_field {
                    stack.push(value.clone());
                    stack.push(value);
                } else {
                    // 作ったもの（と record の写し）には、続けて初期化子の代入が来る。下に積んだ引数は先に評価されたもの
                    // なので、ここで先に出す（あとで出すと、評価の順が入れ替わり、初期化子の代入とも離れる）。
                    let creates = match &value {
                        Expr::New { .. } => true,
                        Expr::Call { method, .. } => self.names().method_ref(*method, &Default::default()).is_some_and(|m| m.name == "<Clone>$"),
                        _ => false,
                    };
                    if creates {
                        self.spill_stack(stack, out);
                    }
                    let temp = self.dup_temp(&value, out);
                    stack.push(Expr::Temp(temp));
                    stack.push(Expr::Temp(temp));
                }
            }
            "pop" => {
                let value = pop(stack)?;
                if value.is_statement() {
                    self.statement(StmtKind::Expr(value), stack, out);
                } else if has_call(&value) {
                    self.statement(StmtKind::Assign(Expr::Literal("_".into()), value), stack, out);
                }
            }
            "add" | "sub" | "mul" | "div" | "rem" | "and" | "or" | "xor" | "shl" | "shr" => {
                let (b, a) = (pop(stack)?, pop(stack)?);
                let op = binop(name);
                if let Some(offset) = self.pointer_offset(op, &a, &b)? {
                    stack.push(offset);
                    return Ok(true);
                }
                // 列挙型と整数の定数のビット演算（`color & 4`）は、定数を列挙型にする。足し引き（範囲の判定の`x - 13`）は、
                // 列挙型を整数にして計算する（C# では、列挙型どうしの引き算は整数になり、比べる相手と型が合わない）。
                let (a, b) = if matches!(op, BinOp::And | BinOp::Or | BinOp::Xor) && (self.is_value_type(&a) || self.is_value_type(&b)) {
                    self.matched(a, b)
                } else if !matches!(op, BinOp::And | BinOp::Or | BinOp::Xor) {
                    // 右の列挙型も同じ（`n + (int)days[1]`。整数 + 列挙型は列挙型になり、次の演算や代入で型が合わない）。
                    // 掛け算などは、C# では列挙型に書けない。
                    (self.enum_as_integer(a), self.enum_as_integer(b))
                } else {
                    (a, b)
                };
                // C# の int から ulong への変換は `conv.i8`（符号を広げる）になる。ulong との演算の相手の `(long)x` は、C# では
                // ulong と long の演算があいまい（CS0034）なので、`(ulong)x` と書く（IL では同じ値）。
                let (a, b) = if self.type_of(&a) == Some(Ty::U8) {
                    (a, to_unsigned_long(b))
                } else if self.type_of(&b) == Some(Ty::U8) {
                    (to_unsigned_long(a), b)
                } else {
                    // ポインターの幅の整数（nint と nuint）の演算はあいまい（CS0034）なので、nuint にそろえる。
                    match (self.type_of(&a), self.type_of(&b)) {
                        (Some(Ty::UIntPtr), Some(Ty::IntPtr)) => (a, self.coerce(b, &Ty::UIntPtr)),
                        (Some(Ty::IntPtr), Some(Ty::UIntPtr)) => (self.coerce(a, &Ty::UIntPtr), b),
                        _ => (a, b),
                    }
                };
                stack.push(Expr::Binary(op, a.boxed(), b.boxed()));
            }
            "div.un" | "rem.un" | "shr.un" => {
                let (b, a) = (pop(stack)?, pop(stack)?);
                let op = binop(name.trim_end_matches(".un"));
                stack.push(Expr::Binary(op, self.unsigned(a).boxed(), if op == BinOp::Shr { b.boxed() } else { self.unsigned(b).boxed() }));
            }
            "add.ovf" | "sub.ovf" | "mul.ovf" | "add.ovf.un" | "sub.ovf.un" | "mul.ovf.un" => {
                let (b, a) = (pop(stack)?, pop(stack)?);
                stack.push(Expr::Checked(binop(name.split('.').next().unwrap_or("add")), a.boxed(), b.boxed()));
            }
            "neg" => {
                let value = pop(stack)?;
                // C# の単項の `-` は、ulong には無く（CS0023）、uint では long になる。符号つきにして、戻す。
                let signed = match self.type_of(&value).map(|ty| ty.unmodified().clone()) {
                    Some(Ty::U8) => Some((Ty::I8, Ty::U8)),
                    Some(Ty::U4) => Some((Ty::I4, Ty::U4)),
                    _ => None,
                };
                stack.push(match signed {
                    Some((to, back)) => Expr::Convert { to: back, checked: false, value: Expr::Neg(Expr::Convert { to, checked: false, value: value.boxed() }.boxed()).boxed() },
                    None => Expr::Neg(value.boxed()),
                });
            }
            "not" => {
                let value = pop(stack)?;
                stack.push(Expr::BitNot(value.boxed()));
            }
            "ceq" | "cgt" | "clt" | "cgt.un" | "clt.un" => {
                let (b, a) = (pop(stack)?, pop(stack)?);
                stack.push(self.compare(name, a, b));
            }
            // 動かない場所（ローカル変数、ポインターの先のフィールド）のアドレスをポインターにする所: `&x`。
            "conv.u" | "conv.i" if matches!(stack.last(), Some(Expr::AddressOf(_))) => {
                let Some(Expr::AddressOf(inner)) = stack.pop() else { unreachable!() };
                stack.push(Expr::PointerTo(inner));
            }
            _ if name.starts_with("conv.") => {
                let value = pop(stack)?;
                // 符号を広げるかどうかは、IL では命令で、C# では元の型で決まる。int に `conv.u8`（ゼロ拡張）は `(ulong)(uint)x`、
                // uint に `conv.i8`（符号拡張）は `(long)(int)x`。
                let through = match (name, self.type_of(&value).map(|ty| ty.unmodified().clone())) {
                    ("conv.u8", Some(Ty::I1 | Ty::I2 | Ty::I4)) if !typing::is_literal(&value) => Some(Ty::U4),
                    ("conv.i8", Some(Ty::U4)) if !typing::is_literal(&value) => Some(Ty::I4),
                    _ => None,
                };
                let value = match through {
                    Some(to) => Expr::Convert { to, checked: false, value: value.boxed() },
                    None => value,
                };
                let converted = convert(name, value).ok_or_else(|| tr!("{name} cannot be turned back into C#", name = name))?;
                stack.push(fold_constant(converted));
            }
            "br" | "br.s" => {
                let target = instruction.targets()[0];
                self.spill_for_branch(&[target], stack, out);
                stack.clear();
                out.push(StmtKind::Goto(target));
                return Ok(false);
            }
            "leave" | "leave.s" => {
                stack.clear();
                out.push(StmtKind::Goto(instruction.targets()[0]));
                return Ok(false);
            }
            "brtrue" | "brtrue.s" | "brfalse" | "brfalse.s" => {
                let value = pop(stack)?;
                let condition = if name.starts_with("brtrue") { self.truthy(value) } else { self.negate(self.truthy(value)) };
                self.branch(instruction, condition, stack, out);
            }
            _ if is_compare_branch(name) => {
                let (b, a) = (pop(stack)?, pop(stack)?);
                let condition = self.branch_condition(name, a, b);
                self.branch(instruction, condition, stack, out);
            }
            "switch" => {
                let value = pop(stack)?;
                let targets = instruction.targets().to_vec();
                let mut all = targets.clone();
                all.push(instruction.end());
                self.spill_for_branch(&all, stack, out);
                stack.clear();
                let ty = self.type_of(&value);
                out.push(StmtKind::Switch { value, targets, ty });
            }
            "ret" => {
                let value = if self.method.signature.ret.is_void() { None } else { Some(pop(stack)?) };
                let value = value.map(|v| self.coerce(v, &self.method.signature.ret.clone()));
                out.push(StmtKind::Return(value));
                return Ok(false);
            }
            "throw" => {
                let value = pop(stack)?;
                out.push(StmtKind::Throw(Some(value)));
                return Ok(false);
            }
            "rethrow" => {
                out.push(StmtKind::Throw(None));
                return Ok(false);
            }
            "endfinally" => return Ok(false),
            "call" | "callvirt" => self.call(token, name == "callvirt", stack, out)?,
            "newobj" => self.new_object(token, stack)?,
            "ldfld" => {
                let target = match pop(stack)? {
                    // `unbox T; ldfld F` は `((T)o).F`。
                    Expr::AddressOf(inner) if matches!(*inner, Expr::Cast { .. }) => *inner,
                    other => self.through_pointer(other),
                };
                stack.push(Expr::Field { target: Some(target.boxed()), token });
            }
            "ldflda" => {
                let target = self.through_pointer(pop(stack)?);
                stack.push(Expr::AddressOf(Expr::Field { target: Some(target.boxed()), token }.boxed()));
            }
            "stfld" => {
                let (value, target) = (pop(stack)?, pop(stack)?);
                let target = self.through_pointer(target);
                self.assign(Expr::Field { target: Some(target.boxed()), token }, value, stack, out);
            }
            "ldsfld" => stack.push(Expr::Field { target: None, token }),
            "ldsflda" => stack.push(Expr::AddressOf(Expr::Field { target: None, token }.boxed())),
            "stsfld" => {
                let value = pop(stack)?;
                self.assign(Expr::Field { target: None, token }, value, stack, out);
            }
            _ if name.starts_with("ldelem") && name != "ldelema" => {
                let (index, array) = (self.array_index(pop(stack)?), pop(stack)?);
                stack.push(Expr::Element { array: array.boxed(), index: index.boxed() });
            }
            "ldelema" => {
                let (index, array) = (self.array_index(pop(stack)?), pop(stack)?);
                stack.push(Expr::AddressOf(Expr::Element { array: array.boxed(), index: index.boxed() }.boxed()));
            }
            _ if name.starts_with("stelem") => {
                let (value, index, array) = (pop(stack)?, self.array_index(pop(stack)?), pop(stack)?);
                self.assign(Expr::Element { array: array.boxed(), index: index.boxed() }, value, stack, out);
            }
            "ldlen" => {
                let array = pop(stack)?;
                stack.push(Expr::Length(array.boxed()));
            }
            "newarr" => {
                let size = pop(stack)?;
                stack.push(Expr::NewArray { element: token, size: size.boxed() });
            }
            "castclass" | "unbox.any" => {
                let value = pop(stack)?;
                stack.push(Expr::Cast { ty: token, value: value.boxed() });
            }
            // `unbox T` は箱の中の値のアドレス。C# のコンパイラは `((T)o).F` の読み出しにだけ使う（`unbox; ldfld`）。
            // ほかの使い道（書き込み、メソッドの呼び出し）は C# では書けないので、組み立ての終わりで断る。
            "unbox" => {
                let value = pop(stack)?;
                stack.push(Expr::AddressOf(Expr::Cast { ty: token, value: value.boxed() }.boxed()));
            }
            "isinst" => {
                let value = pop(stack)?;
                stack.push(Expr::As { ty: token, value: value.boxed() });
            }
            "box" => {
                let value = pop(stack)?;
                stack.push(Expr::Box { ty: token, value: value.boxed() });
            }
            _ if name.starts_with("ldind.") || name == "ldobj" => {
                let address = pop(stack)?;
                let target = self.pointer_element(&address, name, token)?.unwrap_or_else(|| deref(address));
                stack.push(target);
            }
            _ if name.starts_with("stind.") || name == "stobj" => {
                let (value, address) = (pop(stack)?, pop(stack)?);
                let target = self.pointer_element(&address, name, token)?.unwrap_or_else(|| deref(address));
                self.assign(target, value, stack, out);
            }
            "localloc" => {
                let bytes = pop(stack)?;
                stack.push(Expr::StackAlloc { element: None, count: bytes.boxed(), span: false, init: Vec::new() });
            }
            "initobj" => {
                let address = pop(stack)?;
                // 型引数（`initobj !!T`）は、その型引数の型にする（null と書けないことを、あとの段が型で見分ける）。
                let ty = match self.type_spec(token) {
                    Some(ty @ (Ty::Var(_) | Ty::MVar(_))) => ty,
                    _ => Ty::Named { token, value_type: true },
                };
                self.statement(StmtKind::Assign(deref(address), Expr::Default(ty)), stack, out);
            }
            "ldtoken" => stack.push(Expr::Token(token)),
            "sizeof" => stack.push(Expr::SizeOf(token)),
            "ldftn" => stack.push(Expr::FunctionPointer(token)),
            "ldvirtftn" => {
                pop(stack)?;
                stack.push(Expr::FunctionPointer(token));
            }
            other => return Err(tr!("{name} cannot be turned back into C# yet", name = other)),
        }
        // 前置の命令（constrained. など）は、次の命令とまとめて扱う。
        Ok(true)
    }

    /// 条件つきの分岐: 分岐先と次の命令へ渡す値を入れてから `if (条件) goto 先;`。渡し終えたので、スタックは空にする
    /// （次の命令のブロックは、渡した一時変数から始まる）。
    fn branch(&mut self, instruction: &Instruction, condition: Expr, stack: &mut Vec<Expr>, out: &mut Out) {
        let target = instruction.targets()[0];
        self.spill_for_branch(&[target, instruction.end()], stack, out);
        stack.clear();
        out.push(StmtKind::If { condition, then: vec![Stmt::new(StmtKind::Goto(target), None)], otherwise: Vec::new() });
    }

    /// 代入。代入先の型に合わせて、定数を直す（`1` を `true` に、など）。
    fn assign(&mut self, target: Expr, value: Expr, stack: &mut [Expr], out: &mut Out) {
        if let Some(kind) = self.unpin(&target, &value) {
            self.statement(kind, stack, out);
            return;
        }
        let value = self.pointer_stackalloc(&target, value);
        let value = match self.type_of(&target) {
            Some(ty) => self.coerce(value, &ty),
            None => value,
        };
        self.statement(StmtKind::Assign(target, value), stack, out);
    }

    /// 文を出す。スタックに残っている式は、文より前に評価されるはずのもの（`f(x) + (x = 1)` の左側など）なので、先に
    /// 一時変数に入れて順番を保つ。定数と、ローカル変数のアドレス（IL でも同じ場所を指したまま）は、そのままでよい。
    fn statement(&mut self, kind: StmtKind, stack: &mut [Expr], out: &mut Out) {
        self.spill_stack(stack, out);
        out.push(kind);
    }

    /// スタックに残っている式を、順に一時変数に入れる。
    fn spill_stack(&mut self, stack: &mut [Expr], out: &mut Out) {
        for value in stack.iter_mut() {
            // クラスの `this` は書き換えられないので、そのまま残す（一時変数に入れると、読み取り専用のフィールドへの
            // 代入がコンストラクターの外の形になる）。
            let class_this = *value == Expr::Arg(0) && matches!(self.method.this_type, Some(Ty::Named { value_type: false, .. } | Ty::Generic { value_type: false, .. }));
            let stable = class_this
                || matches!(value, Expr::Int(_) | Expr::Long(_) | Expr::Float(_) | Expr::Double(_) | Expr::Str(_) | Expr::Null | Expr::Bool(_) | Expr::Char(_) | Expr::Literal(_) | Expr::Temp(_))
                || matches!(value, Expr::AddressOf(inner) if matches!(**inner, Expr::Local(_) | Expr::Arg(_)));
            if !stable {
                let temp = self.dup_temp(value, out);
                *value = Expr::Temp(temp);
            }
        }
    }

    /// `this` に仮想でなく呼ぶメソッドが、基底の型のもので、`this.X()` と書くと別のもの（override か `new` で隠したもの）に
    /// 結び付きうるか。仮想でなければ `this` のままでよいが、参照先を読めないときは、自分の型の同じ形のメソッドの有無で決める。
    fn calls_base(&self, token: u32) -> bool {
        let names = self.names();
        let Some(Ty::Named { token: own, value_type: false } | Ty::Generic { token: own, value_type: false, .. }) = &self.method.this_type else { return false };
        if (own >> 24) as usize != crate::debugger::metadata::TYPE_DEF {
            return false;
        }
        let own = own & 0x00FF_FFFF;
        if names.owner_type_row(names.generic_method(token)) == Some(own) {
            return false;
        }
        names.is_virtual_method(token) == Some(true) || names.declares_same_shape(own, token)
    }

    /// 呼び出し（`call` / `callvirt`）。プロパティのアクセサーと演算子は、C# の書き方にする。
    fn call(&mut self, token: u32, virtual_call: bool, stack: &mut Vec<Expr>, out: &mut Out) -> Result<(), String> {
        let names = self.names();
        let constrained = self.constrained.take();
        let method = names.method_ref(token, &Default::default()).ok_or_else(|| tr!("Cannot read the callee {token}", token = format!("0x{token:08X}")))?;
        let mut args = Vec::with_capacity(method.sig.params.len());
        for _ in 0..method.sig.params.len() {
            args.push(stack.pop().ok_or_else(|| tr!("The call has too few arguments"))?);
        }
        args.reverse();
        let args: Vec<Expr> = args
            .into_iter()
            .zip(method.sig.params.clone())
            .map(|(a, ty)| match in_caller(names, token, ty) {
                Some(ty) => self.coerce(a, &ty),
                None => a,
            })
            .collect();
        let mut target = if method.sig.has_this && !method.sig.explicit_this { Some(self.through_pointer(stack.pop().ok_or_else(|| tr!("The call has no this"))?)) } else { None };
        // 多次元の配列の要素（`int[,]::Get(i, j)` は `a[i, j]`。`Set` は最後の引数が値、`Address` は要素の参照）。
        if let Some(array) = target.as_ref().filter(|_| names.method_owner(token).and_then(|owner| names.multidimensional_array(owner)).is_some()) {
            let mut indices = args;
            let element = |indices: Vec<Expr>| Expr::Elements { array: array.clone().boxed(), indices };
            match method.name.as_str() {
                "Get" => stack.push(element(indices)),
                "Address" => stack.push(Expr::AddressOf(element(indices).boxed())),
                "Set" => {
                    let value = indices.pop().ok_or_else(|| tr!("The call has too few arguments"))?;
                    self.assign(element(indices), value, stack, out);
                }
                _ => return Err(tr!("{name} cannot be turned back into C# yet", name = method.name.as_str())),
            }
            return Ok(());
        }
        // 配列に対するインターフェイスのメソッド（`IEnumerable<T>.GetEnumerator` など）は、配列が明示的に実装しているので、
        // 受け手をインターフェイスにキャストして呼ぶ（そのままでは、配列の非ジェネリックのメソッドに結び付く）。
        // 型が自分で実装しているインターフェイスのメソッドを、型の値で呼ぶ所（明示的な実装を呼ぶため、元のコードでキャスト
        // していた所）も同じ。
        if let (Some(receiver), Some(owner)) = (&target, names.method_owner(token)) {
            let cast = match self.type_of(receiver) {
                Some(Ty::SzArray(_)) => !matches!(method.declaring_simple(), "Array" | "object"),
                Some(Ty::Named { token: own, .. } | Ty::Generic { token: own, .. }) if own >> 24 == 0x02 && own != owner => names.implements_directly(own & 0x00FF_FFFF, owner),
                _ => false,
            };
            if cast {
                target = Some(Expr::Cast { ty: owner, value: receiver.clone().boxed() });
            }
        }
        if !virtual_call && method.name != ".ctor" && target == Some(Expr::Arg(0)) && self.calls_base(token) {
            target = Some(Expr::Base);
        }
        // イベントの add / remove: `x.Changed += h;`（`add_Changed(h)` は C# で直接呼べない）。
        if args.len() == 1 && names.is_event_accessor(token) {
            let op = if method.name.starts_with("add_") { BinOp::Add } else { BinOp::Sub };
            let event = Expr::Property { target: target.map(Box::new), method: token, args: Vec::new() };
            let value = args.into_iter().next().unwrap_or(Expr::Null);
            self.statement(StmtKind::Compound { target: event, op, value }, stack, out);
            return Ok(());
        }
        // 配列の初期化子: `new int[4]; RuntimeHelpers.InitializeArray(a, <データのフィールド>)` → `new int[] { … }`。
        if method.name == "InitializeArray" && method.declaring_simple() == "RuntimeHelpers" {
            // 戻せなければ、正しくない C# を書かずに IL に落とす（データのフィールドは C# で書けない）。
            return if self.array_initializer(&args, out) { Ok(()) } else { Err(tr!("Cannot read the data of the array initializer")) };
        }
        // 定数の並びのスパン: `ReadOnlySpan<int> s = new int[] { … }` は、.NET では `RuntimeHelpers.CreateSpan<int>(<データのフィールド>)`。
        // 配列を受けるオーバーロードへ移らないように、スパンへのキャストを書く。
        if method.name == "CreateSpan" && method.declaring_simple() == "RuntimeHelpers" {
            if let [Expr::Token(field)] = args.as_slice() {
                let span = in_caller(self.names(), token, method.sig.ret.clone());
                let element = self.names().instantiation(token).and_then(|(_, methods)| methods.into_iter().next());
                let values = element.as_ref().and_then(|e| super::data::span_values(self.names(), self.method.image, e, *field));
                let (Some(span), Some(element), Some(values)) = (span, element, values) else { return Err(tr!("Cannot read the data of the array initializer")) };
                stack.push(Expr::Convert { to: span, checked: false, value: Expr::TypedArrayInit { element, values }.boxed() });
                return Ok(());
            }
        }
        // 値型のコンストラクターの呼び出し（`call instance void S::.ctor` の this がアドレス）は、`x = new S(…)`。
        if method.name == ".ctor" {
            if let Some(target) = target {
                // コンストラクターの中で `this` に呼ぶもの（基底か、同じ型のほかのコンストラクター）は、呼び出しの文に
                // しておき、本体を書くときに初期化子 `: base(…)` へ移す（`csharp::take_initializer`）。
                if matches!(target, Expr::Arg(0)) && self.method.constructor {
                    self.statement(StmtKind::Expr(Expr::Call { method: token, target: Some(Box::new(target)), args, virtual_call: false }), stack, out);
                    return Ok(());
                }
                self.statement(StmtKind::Assign(deref(target), Expr::New { method: token, args }), stack, out);
                return Ok(());
            }
        }
        // インターフェイスの静的な抽象メンバーは、型引数を通して呼ぶ（`T.TryParse(…)`。CS8926）。
        if target.is_none() {
            if let Some(name) = constrained.filter(|_| !method.name.starts_with("op_")).and_then(|ty| self.type_parameter_name(ty)) {
                target = Some(Expr::Literal(name));
            }
        }
        // 変換演算子の引数: 引数の型と違う整数は、その型にしてから変換する（`(BsonValue)(int)b`。別の変換演算子とあいまい。CS0457）。
        let mut args = args;
        if matches!(method.name.as_str(), "op_Implicit" | "op_Explicit") {
            if let ([value], Some(param)) = (args.as_mut_slice(), method.sig.params.first()) {
                // null は、引数の参照型にしてから（`(XLCellValue)(string)null`。CS0037）。
                let given = in_caller(names, token, param.clone());
                if let Some(given) = given.filter(|given| *value == Expr::Null && typing::is_reference(given)) {
                    *value = Expr::Convert { to: given.unmodified().clone(), checked: false, value: Expr::Null.boxed() };
                }
                if typing::is_numeric(param) && !typing::is_literal(value) && self.type_of(value).is_some_and(|from| typing::is_numeric(&from) && from.unmodified() != param.unmodified()) {
                    let inner = std::mem::replace(value, Expr::Null);
                    *value = Expr::Convert { to: param.unmodified().clone(), checked: false, value: inner.boxed() };
                }
            }
        }
        let expr = match special_call(&method, token, target.clone(), args.clone()) {
            // ジェネリック型の変換演算子（`Span<T>.op_Implicit(T[])`）の戻り値の型は、型引数を呼ぶ側のものにする
            // （`(Span<!0>)x` と書かない）。
            Some(Expr::Convert { to, checked, value }) => Expr::Convert { to: in_caller(names, token, to.clone()).unwrap_or(to), checked, value },
            Some(other) => other,
            None => Expr::Call { method: token, target: target.map(Box::new), args, virtual_call },
        };
        if matches!(expr, Expr::Binary(..)) {
            if let Some(ty) = in_caller(names, token, method.sig.ret.clone()).filter(|ty| self.type_of(&expr).as_ref() != Some(ty)) {
                self.operators.push((expr.clone(), ty));
            }
        }
        if method.sig.ret.is_void() {
            match expr {
                Expr::Assign(target, value) => self.statement(StmtKind::Assign(*target, *value), stack, out),
                other => self.statement(StmtKind::Expr(other), stack, out),
            }
        } else {
            stack.push(expr);
        }
        Ok(())
    }

    /// 型引数（`!0`、`!!0`）のトークンの名前。
    fn type_parameter_name(&self, token: u32) -> Option<String> {
        let names = self.names();
        match (self.type_spec(token)?, &self.method.this_type) {
            (Ty::MVar(i), _) => names.method_generics(self.method.row?).get(i as usize).cloned(),
            (Ty::Var(i), _) => names.type_generics(names.md.declaring_type(self.method.row?)?).get(i as usize).cloned(),
            _ => None,
        }
    }

    /// 配列の添字。列挙型の値で引く所（IL では整数）は、C# では `(int)` が要る。
    fn array_index(&self, index: Expr) -> Expr {
        if self.is_value_type(&index) {
            Expr::Convert { to: Ty::I4, checked: false, value: index.boxed() }
        } else {
            index
        }
    }

    /// `InitializeArray(a, field)` の `a` が、直前に作った `new T[n]` の一時変数なら、データを読んで初期化子にする。
    fn array_initializer(&self, args: &[Expr], out: &mut Out) -> bool {
        let [Expr::Temp(temp), Expr::Token(field)] = args else { return false };
        let Some(stmt) = out.stmts.iter_mut().rev().find(|s| matches!(&s.kind, StmtKind::Assign(Expr::Temp(t), _) if t == temp)) else { return false };
        let value = match &stmt.kind {
            StmtKind::Assign(_, Expr::NewArray { element, size }) => {
                let Expr::Int(count) = **size else { return false };
                let Some(values) = super::data::array_values(self.names(), self.method.image, *element, *field, count as usize) else { return false };
                Expr::ArrayInit { element: *element, values }
            }
            // 多次元の配列（`newobj int[,]::.ctor(int, int)`）。大きさがすべて定数のときだけ（C# の初期化子もそう書く）。
            StmtKind::Assign(_, Expr::New { method, args }) => {
                let Some((element, rank)) = self.names().method_owner(*method).and_then(|owner| self.names().multidimensional_array(owner)) else { return false };
                let sizes: Option<Vec<usize>> = args.iter().map(|a| if let Expr::Int(n) = a { usize::try_from(*n).ok() } else { None }).collect();
                let Some(sizes) = sizes.filter(|s| s.len() == rank as usize) else { return false };
                let Some(values) = super::data::element_values(self.names(), self.method.image, &element, *field, sizes.iter().product()) else { return false };
                Expr::MultiArrayInit { method: *method, sizes, values }
            }
            _ => return false,
        };
        stmt.kind = StmtKind::Assign(Expr::Temp(*temp), value);
        true
    }

    /// `newobj`。デリゲートの作成は `new D(target.Method)`。
    fn new_object(&mut self, token: u32, stack: &mut Vec<Expr>) -> Result<(), String> {
        let sig = self.names().method_sig(token).ok_or_else(|| tr!("Cannot read the constructor {token}", token = format!("0x{token:08X}")))?;
        let mut args = Vec::with_capacity(sig.params.len());
        for _ in 0..sig.params.len() {
            args.push(stack.pop().ok_or_else(|| tr!("The constructor has too few arguments"))?);
        }
        args.reverse();
        if let [target, Expr::FunctionPointer(method)] = args.as_slice() {
            let target = if *target == Expr::Null { None } else { Some(target.clone().boxed()) };
            stack.push(Expr::NewDelegate { ty: token, target, method: *method });
            return Ok(());
        }
        if let Some(stackalloc) = self.span_stackalloc(token, &args)? {
            stack.push(stackalloc);
            return Ok(());
        }
        // 1 バイトの定数の並びのスパン（`new ReadOnlySpan<byte>(データのアドレス, 長さ)`）。
        if let [Expr::AddressOf(data) | Expr::PointerTo(data), Expr::Int(count)] = args.as_slice() {
            let owner = self.names().method_owner(token).filter(|&owner| self.names().is_system_generic(owner, "ReadOnlySpan`1"));
            if let (Expr::Field { target: None, token: field }, Some(owner)) = (&**data, owner) {
                let element = self.names().instantiation(token).and_then(|(types, _)| types.into_iter().next());
                let values = element.as_ref().and_then(|e| super::data::element_values(self.names(), self.method.image, e, *field, *count as usize));
                if let (Some(to), Some(element), Some(values)) = (self.type_spec(owner), element, values) {
                    stack.push(Expr::Convert { to, checked: false, value: Expr::TypedArrayInit { element, values }.boxed() });
                    return Ok(());
                }
            }
        }
        let args = args
            .into_iter()
            .zip(sig.params)
            .map(|(a, ty)| match in_caller(self.names(), token, ty) {
                Some(ty) => self.coerce(a, &ty),
                None => a,
            })
            .collect();
        stack.push(Expr::New { method: token, args });
        Ok(())
    }

    /// `ceq`、`cgt`、`clt`（`.un` を含む）。`cgt.un` と null は `!= null`（C# のコンパイラの書き方）。
    fn compare(&self, name: &str, a: Expr, b: Expr) -> Expr {
        let op = match name {
            "ceq" => CmpOp::Eq,
            "cgt" | "cgt.un" => CmpOp::Gt,
            _ => CmpOp::Lt,
        };
        if name == "cgt.un" && (b == Expr::Null || a == Expr::Null) {
            return Expr::Compare(CmpOp::Ne, a.boxed(), b.boxed());
        }
        // C# のコンパイラは `x != 0` を `cgt.un x, 0`（符号なしで 0 より大きい = 0 でない）にする。符号つきの `> 0` に
        // 戻すと、上の位が立った値（負の値の列挙型など）で逆になる（作り直した IL の比較で見つけた）。浮動小数点の
        // `cgt.un` は NaN でも真で、`!= 0` とは違うので除く。
        if name == "cgt.un" && matches!(b, Expr::Int(0) | Expr::Long(0)) && !matches!(self.type_of(&a), Some(Ty::R4 | Ty::R8)) {
            let (a, b) = self.matched(a, b);
            return Expr::Compare(CmpOp::Ne, a.boxed(), b.boxed());
        }
        // bool と 0 / 1 の比較（`b == false`）は、否定にする。
        if op == CmpOp::Eq && b == Expr::Int(0) && (is_boolean(&a) || self.type_of(&a) == Some(Ty::Bool)) {
            return self.negate(a);
        }
        let (a, b) = self.matched(a, b);
        if name.ends_with(".un") && self.is_integer(&a) {
            return Expr::Compare(op, self.unsigned(a).boxed(), self.unsigned(b).boxed());
        }
        Expr::Compare(op, a.boxed(), b.boxed())
    }

    /// 比べる分岐（`beq`、`blt.un` など）の条件。`.un` の大小（NaN で真になる）は、逆の比較の否定にする。
    fn branch_condition(&self, name: &str, a: Expr, b: Expr) -> Expr {
        let base = name.trim_end_matches(".s");
        let (a, b) = self.matched(a, b);
        let (op, unordered) = match base {
            "beq" => (CmpOp::Eq, false),
            "bne.un" => (CmpOp::Ne, false),
            "bge" => (CmpOp::Ge, false),
            "bgt" => (CmpOp::Gt, false),
            "ble" => (CmpOp::Le, false),
            "blt" => (CmpOp::Lt, false),
            "bge.un" => (CmpOp::Ge, true),
            "bgt.un" => (CmpOp::Gt, true),
            "ble.un" => (CmpOp::Le, true),
            _ => (CmpOp::Lt, true),
        };
        if !unordered {
            return Expr::Compare(op, a.boxed(), b.boxed());
        }
        if self.is_integer(&a) {
            return Expr::Compare(op, self.unsigned(a).boxed(), self.unsigned(b).boxed());
        }
        // 浮動小数点数: `a >= b`（順序なしで真）は `!(a < b)`。
        Expr::Not(Expr::Compare(op.negate(), a.boxed(), b.boxed()).boxed())
    }
}

/// 条件の否定。比べる式は逆の比較に（整数と参照だけ。浮動小数点数の大小は `!` のまま）。
pub fn negate(condition: Expr) -> Expr {
    match condition {
        Expr::Not(inner) => *inner,
        Expr::Compare(op @ (CmpOp::Eq | CmpOp::Ne), a, b) => Expr::Compare(op.negate(), a, b),
        Expr::Bool(value) => Expr::Bool(!value),
        other => Expr::Not(other.boxed()),
    }
}

/// 書き方を戻したあとの `!(a <= b)` を、両辺が整数なら `a > b` にする。`if` や `while` に戻すときの否定（`structure.rs`）は
/// 型を知らないので `!` を付けたままにする。整数の比較の `cgt` のすぐあとの分岐（Roslyn の Release、エンジンが作る
/// エディット コンティニュの本体）が、これで元の書き方に戻る。浮動小数点数は NaN があるので変えない。
/// 型引数 `ty` に class の制約があるか（本体のメソッドと、その型の GenericParam の印）。
fn class_constrained(method: &Method, ty: &Ty) -> bool {
    const GENERIC_PARAM: usize = 0x2A;
    const REFERENCE: u32 = 0x4;
    let md = method.names.md;
    let Some(row) = method.row else { return false };
    let (owner, index) = match ty {
        Ty::MVar(i) => (row << 1 | 1, *i),
        Ty::Var(i) => (md.declaring_type(row).unwrap_or(0) << 1, *i),
        _ => return false,
    };
    (1..=md.rows(GENERIC_PARAM)).any(|g| md.cell(GENERIC_PARAM, g, 2) == owner && md.cell(GENERIC_PARAM, g, 0) == index && md.cell(GENERIC_PARAM, g, 1) & REFERENCE != 0)
}

pub fn simplify_negations(method: &Method, temps: &[(u32, Option<Ty>)], body: &mut [Stmt]) {
    let builder = Builder { method, groups: Vec::new(), leaders: BTreeSet::new(), temps: temps.to_vec(), next_dup: 0, operators: Vec::new(), constrained: None };
    super::ast::visit_expressions_mut(body, &mut |e| {
        let flipped = match &*e {
            Expr::Not(inner) => match &**inner {
                Expr::Compare(op, a, b) if builder.is_integer(a) && builder.is_integer(b) => Some(Expr::Compare(op.negate(), a.clone(), b.clone())),
                _ => None,
            },
            _ => None,
        };
        if let Some(flipped) = flipped {
            *e = flipped;
        }
    });
}

/// 返す値と代入する値を、行き先の型（メソッドの戻り値の型、代入先の型）に合わせる。IL は行き先の型で受けるだけなので、
/// C# では書けない組み合わせが残る。
/// - 型の違う `??`: C# の `a ?? b` は、b が a の型に変換できるか、a が b の型に変換できないと書けない（CS0019。
///   `JContainer _token ?? JValue _value` を JToken で返す）。左に行き先の型 R へのキャストを足す（`(R)a ?? b`）。左右の型が
///   分かって違い、左が R でなく、R が参照型のときだけ。
/// - 暗黙に変換できない整数: `unbox.any int64` を ulong で返す（`return (ulong)(long)value;`）。IL では同じ 64 ビットなので
///   変換の命令が無い（CS0266）。定数は C# が変換するので、そのまま。
/// `System.Threading.Tasks.Task<T>` か `ValueTask<T>` の TypeDef / TypeRef。
fn is_generic_task(names: &Names, token: u32) -> bool {
    use crate::debugger::metadata::{TYPE_DEF, TYPE_REF};
    let row = token & 0x00FF_FFFF;
    let table = match (token >> 24) as usize {
        TYPE_REF => TYPE_REF,
        TYPE_DEF => TYPE_DEF,
        _ => return false,
    };
    names.md.string(names.md.cell(table, row, 2)) == "System.Threading.Tasks" && matches!(names.md.string(names.md.cell(table, row, 1)), "Task`1" | "ValueTask`1")
}

pub fn fit_values(method: &Method, temps: &[(u32, Option<Ty>)], body: &mut [Stmt]) {
    let builder = Builder { method, groups: Vec::new(), leaders: BTreeSet::new(), temps: temps.to_vec(), next_dup: 0, operators: Vec::new(), constrained: None };
    fn coalesce(builder: &Builder, value: &mut Expr, to: &Ty) {
        let Expr::Coalesce(left, right) = value else { return };
        if matches!(**right, Expr::Coalesce(..)) {
            coalesce(builder, right, to);
        }
        // `as` やキャストの型は TypeSpec のトークンのことがあるので、ほどいて比べる（`x as ICollection<T>` と ICollection<T>）。
        let plain = |ty: Ty| match ty {
            Ty::Named { token, .. } => builder.type_spec(token).unwrap_or(ty),
            other => other,
        };
        let right_type = if matches!(**right, Expr::Coalesce(..)) { Some(to.clone()) } else { builder.type_of(right).map(plain) };
        let (Some(left_type), Some(right_type)) = (builder.type_of(left).map(plain), right_type) else { return };
        if left_type != right_type && left_type != plain(to.clone()) && typing::is_reference(&left_type) && typing::is_reference(&right_type) {
            let inner = std::mem::replace(&mut **left, Expr::Null);
            **left = Expr::Convert { to: to.clone(), checked: false, value: inner.boxed() };
        }
    }
    let fit = |value: &mut Expr, to: &Ty| {
        if matches!(value, Expr::Coalesce(..)) {
            if typing::is_reference(to) {
                coalesce(&builder, value, to);
            }
            return;
        }
        // 型の違う 2 つの値の `?:`（`c ? new Parsed() : new NotParsed()`）は、行き先の型にそろえる（C# 8 までは共通の型が要る。
        // 行き先で型が決まる C# 9 でも、IL は同じ）。
        if let (Expr::Conditional(_, a, b), true) = (&mut *value, typing::is_reference(to) && *to.unmodified() != Ty::Object) {
            let plain = |ty: Ty| match ty.unmodified().clone() {
                Ty::Named { token, value_type } => builder.type_spec(token).unwrap_or(Ty::Named { token, value_type }),
                other => other,
            };
            if let (Some(x), Some(y)) = (builder.type_of(a).map(plain), builder.type_of(b).map(plain)) {
                let target = plain(to.clone());
                if x != y && x != target && y != target && typing::is_reference(&x) && typing::is_reference(&y) && !matches!(**a, Expr::Null) && !matches!(**b, Expr::Null) {
                    let inner = std::mem::replace(&mut **a, Expr::Null);
                    **a = Expr::Convert { to: to.clone(), checked: false, value: inner.boxed() };
                }
            }
            return;
        }
        if typing::is_literal(value) || !typing::is_numeric(to) {
            return;
        }
        // 数の行き先の bool（`return total <= 0;` を int で返す）は `c ? 1 : 0` に戻す。Roslyn の Release は `c ? 0 : 1` を
        // 比較の命令の結果のまま返すので、C# では書けない（CS0029）。
        if typing::is_boolean(value) || builder.type_of(value) == Some(Ty::Bool) {
            let condition = std::mem::replace(value, Expr::Null);
            *value = Expr::Conditional(condition.boxed(), Expr::Int(1).boxed(), Expr::Int(0).boxed());
            return;
        }
        if builder.type_of(value).is_some_and(|from| typing::is_numeric(&from) && !typing::implicitly_converts(&from, to)) {
            let inner = std::mem::replace(value, Expr::Null);
            *value = Expr::Convert { to: to.clone(), checked: false, value: inner.boxed() };
        }
    };
    // async の本体の return は、`Task<T>` / `ValueTask<T>` の T を返す（async でない本体が Task<T> の値を返すときは、T を
    // 合わせる所が無い: Task は数でも bool でもない）。
    let returned = match &method.signature.ret {
        Ty::Generic { token, arguments, .. } if arguments.len() == 1 && is_generic_task(method.names, *token) => arguments[0].clone(),
        other => other.clone(),
    };
    // 符号の違う 64 ビットの整数（IL では同じ）の演算は、C# では書けない（CS0019 / CS0034）。符号つきにそろえる（符号なしで
    // 計算する命令の項は、組み立てで ulong へのキャストを付けてある。その相手は ulong にそろえる）。
    let mismatched = |a: &Expr, b: &Expr| -> Option<(bool, Ty)> {
        let typed = |e: &Expr| if typing::is_literal(e) || matches!(e, Expr::Literal(_)) { None } else { builder.type_of(e).map(|ty| ty.unmodified().clone()) };
        let unsigned = |e: &Expr| matches!(e, Expr::Convert { to: Ty::U8, .. });
        match (typed(a)?, typed(b)?) {
            (Ty::I8, Ty::U8) => Some(if unsigned(b) { (true, Ty::U8) } else { (false, Ty::I8) }),
            (Ty::U8, Ty::I8) => Some(if unsigned(a) { (false, Ty::U8) } else { (true, Ty::I8) }),
            _ => None,
        }
    };
    super::ast::visit_expressions_mut(body, &mut |e| {
        let plain_integers = matches!(e, Expr::Compare(..) | Expr::Binary(BinOp::And | BinOp::Or | BinOp::Xor, ..));
        // ビットの組み立て（ハッシュ）は、ふつう符号なしで書く。行き先が long なら、代入と return で合わせる。
        let sign_free = matches!(e, Expr::Binary(BinOp::And | BinOp::Or | BinOp::Xor | BinOp::Add | BinOp::Sub | BinOp::Mul, ..));
        let (a, b) = match e {
            Expr::Compare(_, a, b) => (a, b),
            Expr::Binary(op, a, b) if !matches!(op, BinOp::Shl | BinOp::Shr) => (a, b),
            _ => return,
        };
        // 違う列挙型どうしと、列挙型と整数のビット演算（IL では整数）。比較は `matched` が定数を、ここでは変数をそろえる。
        let enumeration = |e: &Expr| match builder.type_of(e).map(|t| t.unmodified().clone()) {
            Some(Ty::Named { token, value_type: true }) => builder.method.names.enum_of(token).or_else(|| builder.method.names.external_enum(token)).map(|(_, name)| name),
            _ => None,
        };
        let integer = |e: &Expr| !typing::is_literal(e) && builder.type_of(e).is_some_and(|t| typing::is_numeric(&t));
        let (x, y) = (enumeration(a), enumeration(b));
        if plain_integers && x != y && (x.is_some() || integer(a)) && (y.is_some() || integer(b)) {
            for (side, is_enum) in [(&mut *a, x.is_some()), (&mut *b, y.is_some())] {
                if is_enum {
                    let inner = std::mem::replace(&mut **side, Expr::Null);
                    **side = builder.enum_as_integer(inner);
                }
            }
            return;
        }
        // 負の long の定数と ulong（`x * 0xBF58476D1CE4E5B9UL`）は、定数を ulong で書く。
        let unsigned_long = |e: &Expr| builder.type_of(e).is_some_and(|t| *t.unmodified() == Ty::U8);
        let (a_is_unsigned, b_is_unsigned) = (unsigned_long(a), unsigned_long(b));
        for (side, other_is_unsigned) in [(&mut *a, b_is_unsigned), (&mut *b, a_is_unsigned)] {
            if other_is_unsigned && matches!(**side, Expr::Long(n) if n < 0) {
                let inner = std::mem::replace(&mut **side, Expr::Null);
                **side = builder.coerce(inner, &Ty::U8);
            }
        }
        // 整数と、列挙型の `?:`（`num + (c ? (E)0 : e)`）。
        if sign_free && !plain_integers {
            let (a_is_integer, b_is_integer) = (integer(a), integer(b));
            for (side, other) in [(&mut *a, b_is_integer), (&mut *b, a_is_integer)] {
                if other && matches!(&**side, Expr::Conditional(_, x, y) if enumeration(x).is_some() || enumeration(y).is_some()) {
                    let inner = std::mem::replace(&mut **side, Expr::Null);
                    **side = Expr::Convert { to: Ty::I4, checked: false, value: inner.boxed() };
                }
            }
        }
        // int と uint の演算は、C# では long になる（IL では 32 ビットのまま）。負の定数は uint の値に、ほかは int にそろえる。
        if sign_free {
            let typed = |e: &Expr| builder.type_of(e).map(|ty| ty.unmodified().clone());
            let signed = |ty: &Option<Ty>| matches!(ty, Some(Ty::I1 | Ty::I2 | Ty::I4));
            let (x, y) = (typed(a), typed(b));
            let unsigned_side = match (&x, &y) {
                (Some(Ty::U4), other) if signed(other) => Some((&mut *a, &mut *b)),
                (other, Some(Ty::U4)) if signed(other) => Some((&mut *b, &mut *a)),
                _ => None,
            };
            if let Some((unsigned, other)) = unsigned_side {
                if typing::is_literal(other) {
                    if matches!(**other, Expr::Int(n) if n < 0) {
                        let inner = std::mem::replace(&mut **other, Expr::Null);
                        **other = builder.coerce(inner, &Ty::U4);
                    }
                } else {
                    // 引数の型はもう合わせてあるので、ビットの演算の型（uint）は変えない。
                    let (side, to) = if plain_integers { (other, Ty::U4) } else { (unsigned, Ty::I4) };
                    let inner = std::mem::replace(&mut **side, Expr::Null);
                    **side = Expr::Convert { to, checked: false, value: inner.boxed() };
                }
                return;
            }
        }
        // uint と、定数の `?:`（`n >> 1 ^ ((n & 1) != 0 ? -5 : 0)`）。
        if sign_free {
            // 列挙型と、定数の `?:` も（`usage | (c ? 0 : 8)`）。
            let joined = |e: &Expr| builder.type_of(e).map(|t| t.unmodified().clone()).filter(|t| *t == Ty::U4 || matches!(t, Ty::Named { value_type: true, .. }));
            let (of_a, of_b) = (joined(a), joined(b));
            for (side, other) in [(&mut *a, of_b), (&mut *b, of_a)] {
                if let (Some(to), Expr::Conditional(_, x, y)) = (other, &mut **side) {
                    if matches!((&**x, &**y), (Expr::Int(_), Expr::Int(_))) {
                        for branch in [x, y] {
                            let inner = std::mem::replace(&mut **branch, Expr::Null);
                            **branch = builder.coerce(inner, &to);
                        }
                    }
                }
            }
        }
        if let Some((first, to)) = mismatched(a, b).map(|(first, to)| if sign_free && to == Ty::I8 { (!first, Ty::U8) } else { (first, to) }) {
            let side = if first { a } else { b };
            let inner = std::mem::replace(&mut **side, Expr::Null);
            **side = Expr::Convert { to, checked: false, value: inner.boxed() };
        }
    });
    // switch の値の型が、あとから分かったもの（配列の要素の char）。
    super::ast::visit_mut(body, &mut |stmt| {
        if let StmtKind::SwitchBlock { value, ty: ty @ None, .. } = &mut stmt.kind {
            // `ReadOnlySpan<char>` の添字は `ref readonly char`。
            *ty = builder
                .type_of(value)
                .map(|t| match t.unmodified() {
                    Ty::ByRef(inner) => inner.unmodified().clone(),
                    other => other.clone(),
                })
                .filter(|t| matches!(t, Ty::Char));
        }
        // bool の式を int の変数に入れる所（Roslyn の Release は `b ? 1 : 0` を比較のまま入れる。CS0029）。
        let stored = match &mut stmt.kind {
            StmtKind::Assign(target @ Expr::Local(_), value) => Some((builder.type_of(target), value)),
            StmtKind::Declare { local, value } => Some((builder.type_of(&Expr::Local(*local)), value)),
            _ => None,
        };
        if let Some((Some(Ty::I4), value)) = stored {
            if typing::is_boolean(value) && !matches!(value, Expr::Bool(_)) {
                let condition = match std::mem::replace(value, Expr::Null) {
                    Expr::Compare(CmpOp::Ne, inner, zero) if *zero == Expr::Bool(false) => *inner,
                    other => other,
                };
                *value = Expr::Conditional(condition.boxed(), Expr::Int(1).boxed(), Expr::Int(0).boxed());
            }
        }
        // for の増分の文も。
        let stmt = match &mut stmt.kind {
            StmtKind::For { step: Some(step), .. } => &mut **step,
            _ => stmt,
        };
        if let StmtKind::Compound { op, target, value } = &mut stmt.kind {
            if let (Expr::Int(n), Some(Ty::Bool)) = (&*value, builder.type_of(target)) {
                *value = Expr::Bool(*n != 0);
            }
            // 定数の `?:`（`n += c ? 9973 : 1` の n が uint。CS0266）。
            if matches!(value, Expr::Conditional(_, a, b) if matches!((&**a, &**b), (Expr::Int(_), Expr::Int(_)))) && builder.type_of(target).is_some_and(|t| *t.unmodified() == Ty::U4) {
                let inner = std::mem::replace(value, Expr::Null);
                *value = Expr::Convert { to: Ty::U4, checked: false, value: inner.boxed() };
            }
            // `value *= 0xBF58476D1CE4E5B9UL`（IL の定数は long）。
            if matches!(value, Expr::Long(n) if *n < 0) && !matches!(op, BinOp::Shl | BinOp::Shr) && builder.type_of(target).is_some_and(|t| *t.unmodified() == Ty::U8) {
                let inner = std::mem::replace(value, Expr::Null);
                *value = builder.coerce(inner, &Ty::U8);
            }
            // 32 ビットも同じ（`n ^= 1 << k` の n が uint。CS0266）。
            if !matches!(op, BinOp::Shl | BinOp::Shr) {
                let typed = |e: &Expr| builder.type_of(e).map(|t| t.unmodified().clone());
                match (typed(target), typed(value)) {
                    (Some(Ty::U4), Some(Ty::I1 | Ty::I2 | Ty::I4)) if matches!(value, Expr::Int(n) if *n < 0) => {
                        let inner = std::mem::replace(value, Expr::Null);
                        *value = builder.coerce(inner, &Ty::U4);
                    }
                    (Some(to @ Ty::U4), Some(Ty::I1 | Ty::I2 | Ty::I4)) | (Some(to @ Ty::I4), Some(Ty::U4)) if !typing::is_literal(value) => {
                        let inner = std::mem::replace(value, Expr::Null);
                        *value = Expr::Convert { to, checked: false, value: inner.boxed() };
                    }
                    _ => {}
                }
            }
            if !matches!(op, BinOp::Shl | BinOp::Shr) && !typing::is_literal(value) && !matches!(value, Expr::Literal(_)) {
                if let (Some(to @ (Ty::I8 | Ty::U8)), Some(from @ (Ty::I8 | Ty::U8))) = (builder.type_of(target).map(|t| t.unmodified().clone()), builder.type_of(value).map(|t| t.unmodified().clone())) {
                    if to != from {
                        let inner = std::mem::replace(value, Expr::Null);
                        *value = Expr::Convert { to, checked: false, value: inner.boxed() };
                    }
                }
            }
        }
    });
    // 行き先の型に合わせる。上で符号をそろえると式の型が変わるので、そのあと。
    super::ast::visit_mut(body, &mut |stmt| match &mut stmt.kind {
        StmtKind::Return(Some(value)) => fit(value, &returned),
        // 一時変数の型は推定なので、宣言の型が確かな行き先（ローカル変数、引数、フィールド）だけ。
        StmtKind::Assign(target @ (Expr::Local(_) | Expr::Arg(_) | Expr::Field { .. } | Expr::Property { .. }), value) => {
            if let Some(to) = builder.type_of(target) {
                fit(value, &to);
            }
        }
        // 一時変数は、上でそろえた符号が、推定した型と食い違うときだけ（あとでローカル変数の代入に畳む）。
        StmtKind::Assign(target @ Expr::Temp(_), value) => {
            if let (Some(to @ (Ty::I8 | Ty::U8)), Some(from @ (Ty::I8 | Ty::U8))) = (builder.type_of(target), builder.type_of(value)) {
                if to != from {
                    fit(value, &to);
                }
            }
        }
        _ => {}
    });
    super::ast::visit_expressions_mut(body, &mut |e| {
        // 型引数へのキャスト（`(T)tokens[i]`）は、クラスの値からは書けない。object を通す（IL は同じ）。
        if let Expr::Cast { ty, value } = e {
            // `x as T`（T は class の制約つき）は `isinst T; unbox.any T`。キャストにすると、T でない値で例外になる。
            if let (Some(parameter), Expr::As { ty: inner, .. }) = (builder.type_spec(*ty), &**value) {
                if inner == ty && class_constrained(method, &parameter) {
                    let taken = std::mem::replace(&mut **value, Expr::Null);
                    *e = taken;
                    return;
                }
            }
            let to_parameter = matches!(builder.type_spec(*ty), Some(Ty::Var(_) | Ty::MVar(_)));
            // object とインターフェイスの値は、そのまま書ける。型の分からない値も object を通す（キャストの IL は変わらない）。
            let direct = match builder.type_of(value).map(|from| from.unmodified().clone()) {
                Some(Ty::Object | Ty::Var(_) | Ty::MVar(_)) => true,
                Some(Ty::Named { token, .. } | Ty::Generic { token, .. }) => builder.method.names.is_interface(token) == Some(true),
                _ => false,
            };
            // 同じジェネリックな型の、型引数だけが違うもの（`(Func<R, T>)func` の func が `Func<R, object>`）も。
            let open = |arguments: &[Ty]| arguments.iter().any(|t| matches!(t, Ty::Var(_) | Ty::MVar(_)));
            let spec = |ty: Ty| match ty {
                Ty::Named { token, .. } => builder.type_spec(token).unwrap_or(ty),
                other => other,
            };
            let reinterpreted = match (builder.type_spec(*ty), builder.type_of(value).map(|from| spec(from.unmodified().clone()))) {
                (Some(Ty::Generic { token: to, arguments: a, .. }), Some(Ty::Generic { token: from, arguments: b, value_type: false })) => {
                    // 同じ型の別の実体、または、型引数のままの実体への、閉じた別の型の値（`(Mapper<T>)(object)new Sub<object>()`）。
                    builder.method.names.is_interface(to) != Some(true) && (to == from && a != b || to != from && open(&a) && !open(&b))
                }
                _ => false,
            };
            if reinterpreted || to_parameter && !direct && !matches!(**value, Expr::Box { .. } | Expr::As { .. } | Expr::Exception) {
                let inner = std::mem::replace(&mut **value, Expr::Null);
                **value = Expr::Convert { to: Ty::Object, checked: false, value: inner.boxed() };
            }
        }
    });
    // 呼び出しと new の引数の整数の定数を、引数の型に合わせる（`F(mode, 1)` の bool の `true`、char、列挙型）。組み立てでは
    // 合わせるが、分かれ道をまたいで評価スタックの値を一時変数に逃がすと（キャッシュしたラムダの `??`）、一時変数を畳んだ
    // あとに定数のまま戻る（CS1503）。
    super::ast::visit_expressions_mut(body, &mut |e| {
        // 配列の初期化子の要素も、要素の型に合わせる（`new HttpStatusCode[] { 201, 409 }`）。値型の TypeDef / TypeRef の要素だけ。
        if let Expr::ArrayInit { element, values } = e {
            let names = builder.method.names;
            let primitive = ["Boolean", "Char", "SByte", "Byte", "Int16", "UInt16", "Int32", "UInt32", "Int64", "UInt64", "Single", "Double", "IntPtr", "UIntPtr", "Decimal", "Object", "String"].iter().any(|n| names.is_system_generic(*element, n));
            if !primitive && matches!((*element >> 24) as usize, crate::debugger::metadata::TYPE_DEF | crate::debugger::metadata::TYPE_REF) {
                let ty = Ty::Named { token: *element, value_type: true };
                for value in values.iter_mut().filter(|v| matches!(v, Expr::Int(_))) {
                    let taken = std::mem::replace(value, Expr::Null);
                    *value = builder.coerce(taken, &ty);
                }
            }
            return;
        }
        // 箱に入れた整数の定数も、箱の型に合わせる（`HasFlag((Verbosity)16)`、`(object)(byte)1`）。
        if let Expr::Box { ty, value } = e {
            if matches!(**value, Expr::Int(_) | Expr::Long(_)) {
                let target = typing::primitive(builder.method.names, *ty);
                let known = matches!((*ty >> 24) as usize, crate::debugger::metadata::TYPE_DEF | crate::debugger::metadata::TYPE_REF);
                let taken = std::mem::replace(&mut **value, Expr::Null);
                **value = match target {
                    Some(Ty::I4 | Ty::I8) => taken,
                    Some(to @ (Ty::I1 | Ty::U1 | Ty::I2 | Ty::U2 | Ty::U4)) => {
                        let inner = builder.coerce(taken, &to);
                        Expr::Convert { to, checked: false, value: inner.boxed() }
                    }
                    Some(to) => builder.coerce(taken, &to),
                    // 整数の定数を箱に入れる、組み込みでない値型は列挙型。
                    None if known && !builder.method.names.is_system_generic(*ty, "IntPtr") && !builder.method.names.is_system_generic(*ty, "UIntPtr") => builder.coerce(taken, &Ty::Named { token: *ty, value_type: true }),
                    None => taken,
                };
            }
            return;
        }
        let (method_token, args) = match e {
            Expr::Call { method, args, .. } | Expr::New { method, args } | Expr::Property { method, args, .. } => (*method, args),
            _ => return,
        };
        let Some(sig) = builder.method.names.method_sig(method_token) else { return };
        if sig.params.len() != args.len() {
            return;
        }
        // ジェネリックな引数（`Assert.Equal<HttpStatusCode>(400, …)` の T）は、呼び出しの型引数で置き換えてから合わせる。
        let (types, methods) = builder.method.names.instantiation(method_token).unwrap_or_default();
        for (arg, param) in args.iter_mut().zip(&sig.params) {
            let param = param.substitute(&types, &methods).unwrap_or_else(|| param.clone());
            if matches!(arg, Expr::Int(_)) && !matches!(param.unmodified(), Ty::I4 | Ty::Object | Ty::Var(_) | Ty::MVar(_)) {
                let value = std::mem::replace(arg, Expr::Null);
                *arg = builder.coerce(value, &param);
            }
        }
    });
    // 算術の相手になる bool（`count += value > 1`）は `(value > 1 ? 1 : 0)` に戻す。Roslyn の Release は `c ? 1 : 0` を
    // 比較の命令（`cgt`）の結果のまま足すので、C# では書けない（CS0019）。`&`、`|`、`^` は bool どうしでも書けるので外す。
    let arithmetic = |op: BinOp| matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem | BinOp::Shl | BinOp::Shr);
    let boolean = |e: &Expr| typing::is_boolean(e) || builder.type_of(e) == Some(Ty::Bool);
    let as_number = |e: &mut Expr| {
        let condition = std::mem::replace(e, Expr::Null);
        *e = Expr::Conditional(condition.boxed(), Expr::Int(1).boxed(), Expr::Int(0).boxed());
    };
    super::ast::visit_mut(body, &mut |stmt| {
        if let StmtKind::Compound { op, value, .. } = &mut stmt.kind {
            if arithmetic(*op) && boolean(value) {
                as_number(value);
            }
        }
    });
    super::ast::visit_expressions_mut(body, &mut |e| {
        let Expr::Binary(op, a, b) = e else { return };
        if !arithmetic(*op) {
            return;
        }
        for side in [a, b] {
            if boolean(side) {
                as_number(side);
            }
        }
    });
    // インターフェイスのメソッドを、クラスの型の受け手で呼ぶ所は、受け手をインターフェイスにキャストする
    // （`((IList)list).CopyTo(array, 0)`、`((IDisposable)writer).Dispose()`）。C# のコンパイラは、クラスの公開のメソッドが
    // あればそれを呼ぶので、IL にこの形が残るのは明示的な実装のとき。キャストが無いと、そのメソッドが見えない（CS1503、
    // CS0122）。インターフェイスかが分からない型（参照が見つからない）では足さない。
    let names = method.names;
    // 型引数の値になる `?.`（`_readOnlyDictionary?[key] ?? fallback` の TValue）は、制約の無い型引数では書けない（CS8978）。
    // 受け手が単純な式（フィールド、ローカル変数、引数）なら、条件の式に戻す（`d != null ? d[key] : fallback`）。
    super::ast::visit_expressions_mut(body, &mut |e| {
        let Expr::Coalesce(left, right) = e else { return };
        let element = match &**left {
            Expr::Element { array, .. } => match &**array {
                Expr::NullConditional(receiver) => builder.type_of(receiver).and_then(|ty| match ty.unmodified() {
                    Ty::SzArray(element) => Some((**element).clone()),
                    _ => None,
                }),
                _ => None,
            },
            _ => None,
        };
        if !matches!(element.or_else(|| builder.type_of(left)), Some(Ty::Var(_) | Ty::MVar(_))) {
            return;
        }
        let (Expr::Call { target: Some(target), .. } | Expr::Property { target: Some(target), .. } | Expr::Field { target: Some(target), .. } | Expr::Element { array: target, .. }) = &mut **left else { return };
        let Expr::NullConditional(receiver) = &**target else { return };
        let receiver = (**receiver).clone();
        let simple = |e: &Expr| matches!(e, Expr::Local(_) | Expr::Arg(_)) || matches!(e, Expr::Field { target, .. } if target.as_deref().is_none_or(|t| matches!(t, Expr::Arg(0))));
        if !simple(&receiver) {
            return;
        }
        **target = receiver.clone();
        let test = Expr::Compare(CmpOp::Ne, receiver.boxed(), Expr::Null.boxed());
        let (access, fallback) = (std::mem::replace(&mut **left, Expr::Null), std::mem::replace(&mut **right, Expr::Null));
        *e = Expr::Conditional(test.boxed(), access.boxed(), fallback.boxed());
    });
    super::ast::visit_expressions_mut(body, &mut |e| {
        let (Expr::Call { method, target: Some(target), .. } | Expr::Property { method, target: Some(target), .. }) = e else { return };
        let Some(owner) = names.method_owner(*method) else { return };
        // 構造体のインターフェイスの明示的な実装（`((IComparable)unit).CompareTo(x)`。IL は `constrained.`）。
        if let Expr::AddressOf(inner) = &**target {
            if let Some(Ty::Named { token, value_type: true } | Ty::Generic { token, value_type: true, .. }) = builder.type_of(inner).map(|t| t.unmodified().clone()) {
                let called = names.method_ref(*method, &Default::default()).map(|m| m.name).unwrap_or_default();
                let params = names.method_sig(*method).map(|s| s.params).unwrap_or_default();
                if token != owner && names.is_interface(owner) == Some(true) && names.declares_method(token, &called, &params) == Some(false) {
                    **target = Expr::Convert { to: Ty::Named { token: owner, value_type: false }, checked: false, value: inner.clone() };
                }
            }
            return;
        }
        // 箱詰めした構造体で呼ぶもの（`((IComparable)unit).CompareTo(x)`）。
        if let Expr::Box { value, .. } = &**target {
            if names.is_interface(owner) == Some(true) {
                **target = Expr::Convert { to: Ty::Named { token: owner, value_type: false }, checked: false, value: value.clone() };
            }
            return;
        }
        // `writer?.Dispose()` も（`((IDisposable)writer)?.Dispose()`）。
        let target = if let Expr::NullConditional(inner) = &mut **target { inner } else { target };
        let Some(Ty::Named { token, .. } | Ty::Generic { token, .. }) = builder.type_of(target) else { return };
        if token != owner && names.is_interface(owner) == Some(true) && names.is_interface(token) == Some(false) {
            let inner = std::mem::replace(&mut **target, Expr::Null);
            **target = Expr::Convert { to: Ty::Named { token: owner, value_type: false }, checked: false, value: inner.boxed() };
        }
    });
}

/// `a && b`。C# の `&&` は左から結び付くので、`a && (b && c)` は `(a && b) && c`（書くと `a && b && c`）にする。
fn and_also(a: Expr, b: Expr) -> Expr {
    match b {
        Expr::AndAlso(b, c) => Expr::AndAlso(and_also(a, *b).boxed(), c),
        b => Expr::AndAlso(a.boxed(), b.boxed()),
    }
}

/// `a || b`（`and_also` と同じく左から結び付ける）。
fn or_else(a: Expr, b: Expr) -> Expr {
    match b {
        Expr::OrElse(b, c) => Expr::OrElse(or_else(a, *b).boxed(), c),
        b => Expr::OrElse(a.boxed(), b.boxed()),
    }
}

/// フィルターの条件をたどるときの決まりごと: 条件の終わり（`ldc.i4.0; cgt.un` の頭）、フィルターの外でも読む
/// ローカル変数、残りの命令の数。
struct FilterWalk {
    end: usize,
    outside: BTreeSet<u16>,
    /// フィルターの中で、ローカル変数を読む命令の数。
    reads: std::collections::BTreeMap<u16, usize>,
    budget: u32,
}

/// ローカル変数を読む命令（`ldloc`、`ldloca`）の番号。
fn local_read(instruction: &Instruction) -> Option<u16> {
    let name = instruction.op.name;
    if let Some(n) = name.strip_prefix("ldloc.").and_then(|n| n.parse::<u16>().ok()) {
        return Some(n);
    }
    match (name, &instruction.value) {
        ("ldloc" | "ldloc.s" | "ldloca" | "ldloca.s", Value::Var(index)) => Some(*index),
        _ => None,
    }
}

/// フィルターの道の文（ローカル変数への代入だけ）を、順に `known` に覚える。値に副作用の無いものは、読むところへ
/// 動かしても評価の順番が変わらない。副作用のあるもの（呼び出し、プロパティ）は、区切りの最後の文で、フィルターの
/// IL で 1 度だけ読む変数に限り、`known` に入れずに返す（`consume_pending` が、すぐあとの式に入れる）。値型を返す
/// 呼び出しの受け手（`t = x.Token; t.Equals(y)`）と、Debug の `t = 条件; … t` がこの形。
fn fold_filter_locals(stmts: Vec<StmtKind>, known: &mut Vec<(u16, Expr)>, walk: &FilterWalk) -> Option<Option<(Expr, Expr)>> {
    let mut pending: Option<(Expr, Expr)> = None;
    for kind in stmts {
        let StmtKind::Assign(target, mut value) = kind else { return None };
        // `dup` の一時変数をローカル変数に入れる形（`(full = F(x)) != null`）: 一時変数を読む所で代入する。
        if let (Some((Expr::Temp(held), _)), Expr::Local(local)) = (&pending, &target) {
            if value == Expr::Temp(*held) {
                known.retain(|(k, _)| k != local);
                let (temp, held) = pending.take()?;
                pending = Some((temp, Expr::Assign(target.boxed(), held.boxed())));
                continue;
            }
        }
        substitute_locals(&mut value, known);
        // 前の副作用のある代入は、すぐあとの代入の値（`t = x as T; b = t != null;`）に入れる。
        consume_pending(&mut value, &[], pending.take())?;
        let local = match &target {
            Expr::Local(local) => *local,
            Expr::Temp(_) => {
                pending = Some((target, value));
                continue;
            }
            // 反復子の状態機械のフィールドに移した例外（`this.<ex>5__3 = e;`）も、読む所で代入する。
            Expr::Field { target: Some(this), .. } if **this == Expr::Arg(0) => {
                pending = Some((target.clone(), Expr::Assign(target.boxed(), value.boxed())));
                continue;
            }
            _ => return None,
        };
        known.retain(|(k, _)| *k != local);
        // ハンドラーでも読む変数（`when (x is T t)` の t）は、読む所で代入する: `(t = x as T) != null`。
        if walk.outside.contains(&local) {
            pending = Some((target.clone(), Expr::Assign(target.boxed(), value.boxed())));
        } else if value.has_side_effects() {
            if walk.reads.get(&local) != Some(&1) {
                return None;
            }
            pending = Some((target, value));
        } else {
            known.push((local, value));
        }
    }
    Some(pending)
}

/// 副作用のある値の代入（`fold_filter_locals` が返したもの）を、すぐあとの式 `expr` の中の 1 か所の読みに入れる。
/// 入れてよいのは、`expr` の中でほかの副作用より先に評価される読みで、スタックに残る値（`expr` より先に評価
/// される）に副作用も読みも無いときだけ。アドレス（`ldloca`）は、呼び出しとプロパティの受け手のときだけ。
fn consume_pending(expr: &mut Expr, stack: &[Expr], pending: Option<(Expr, Expr)>) -> Option<()> {
    let Some((target, value)) = pending else { return Some(()) };
    let (mut reads, mut addresses, mut receivers) = (0, 0, 0);
    expr.walk(&mut |e| {
        let receiver = |t: &Expr| matches!(t, Expr::AddressOf(inner) if **inner == target);
        match e {
            _ if *e == target => reads += 1,
            Expr::AddressOf(inner) if **inner == target => addresses += 1,
            Expr::Call { target: Some(t), .. } if receiver(t) => receivers += 1,
            Expr::Property { target: Some(t), .. } if receiver(t) => receivers += 1,
            _ => {}
        }
    });
    if reads != 1 || addresses != receivers || stack.iter().any(|v| v.has_side_effects() || super::ast::mentions(v, &target)) || !read_first(expr, &target) {
        return None;
    }
    replace_once(expr, &target, value);
    Some(())
}

/// 式の中の `target` の最初の 1 つを `value` にする（入れた値の中の `target` は置き換えない）。
fn replace_once(expr: &mut Expr, target: &Expr, value: Expr) {
    fn visit(e: &mut Expr, target: &Expr, value: &mut Option<Expr>) {
        if value.is_some() && e == target {
            *e = value.take().unwrap_or(Expr::Null);
        } else if value.is_some() {
            e.for_each_child_mut(&mut |child| visit(child, target, value));
        }
    }
    visit(expr, target, &mut Some(value));
}

/// `expr` を評価するとき、`target` を読むのが、ほかの副作用（呼び出しなど）が終わるより先か。
pub(super) fn read_first(expr: &Expr, target: &Expr) -> bool {
    fn visit(e: &Expr, target: &Expr, found: &mut Option<bool>) {
        if found.is_some() {
            return;
        }
        if e == target {
            *found = Some(true);
            return;
        }
        e.for_each_child(&mut |child| visit(child, target, found));
        if found.is_none() && matches!(e, Expr::Call { .. } | Expr::New { .. } | Expr::Property { .. } | Expr::Assign(..) | Expr::NewDelegate { .. }) {
            *found = Some(false);
        }
    }
    let mut found = None;
    visit(expr, target, &mut found);
    found == Some(true)
}

/// 覚えたローカル変数を、その値に置き換える。
fn substitute_locals(expr: &mut Expr, known: &[(u16, Expr)]) {
    if known.is_empty() {
        return;
    }
    expr.walk_mut(&mut |e| {
        if let Expr::Local(local) = e {
            if let Some((_, value)) = known.iter().find(|(k, _)| k == local) {
                *e = value.clone();
            }
        }
    });
}

/// フィルターの道の文から、頭の `e = ex;`（`top` の道だけ。Debug と、例外を何度も読む Release）を外す。
fn filter_stored(stmts: Vec<Stmt>, top: bool) -> (Option<u16>, Vec<StmtKind>) {
    let mut stored = None;
    let mut rest = Vec::new();
    for (i, kind) in stmts.into_iter().map(|s| s.kind).enumerate() {
        match kind {
            StmtKind::Assign(Expr::Local(local), Expr::Exception) if i == 0 && top => stored = Some(local),
            other => rest.push(other),
        }
    }
    (stored, rest)
}

fn has_call(value: &Expr) -> bool {
    match value {
        Expr::Call { .. } | Expr::New { .. } | Expr::Property { .. } | Expr::Assign(..) => true,
        Expr::Binary(_, a, b) | Expr::Checked(_, a, b) | Expr::Compare(_, a, b) => has_call(a) || has_call(b),
        Expr::Field { target: Some(t), .. } => has_call(t),
        Expr::Cast { value, .. } | Expr::As { value, .. } | Expr::Box { value, .. } | Expr::Convert { value, .. } => has_call(value),
        _ => false,
    }
}

fn int(value: &Value) -> i64 {
    match value {
        Value::Int(n) => *n,
        _ => 0,
    }
}

fn float(value: &Value) -> f64 {
    match value {
        Value::Float(f) => *f,
        _ => 0.0,
    }
}

fn binop(name: &str) -> BinOp {
    match name {
        "add" => BinOp::Add,
        "sub" => BinOp::Sub,
        "mul" => BinOp::Mul,
        "div" => BinOp::Div,
        "rem" => BinOp::Rem,
        "and" => BinOp::And,
        "or" => BinOp::Or,
        "xor" => BinOp::Xor,
        "shl" => BinOp::Shl,
        _ => BinOp::Shr,
    }
}

fn is_compare_branch(name: &str) -> bool {
    ["beq", "bne.un", "bge", "bgt", "ble", "blt", "bge.un", "bgt.un", "ble.un", "blt.un"].contains(&name.trim_end_matches(".s"))
}

/// `conv.*` の変換先の型。
fn convert(name: &str, value: Expr) -> Option<Expr> {
    let checked = name.contains(".ovf");
    let target = name.trim_start_matches("conv.").trim_start_matches("ovf.").trim_end_matches(".un");
    let to = match target {
        "i1" => Ty::I1,
        "u1" => Ty::U1,
        "i2" => Ty::I2,
        "u2" => Ty::U2,
        "i4" => Ty::I4,
        "u4" => Ty::U4,
        "i8" => Ty::I8,
        "u8" => Ty::U8,
        "r4" => Ty::R4,
        "r8" | "r" => Ty::R8,
        "i" => Ty::IntPtr,
        "u" => Ty::UIntPtr,
        _ => return None,
    };
    Some(Expr::Convert { to, checked, value: value.boxed() })
}

/// 定数の変換は、変換先の型の定数にする（`(long)1` → `1L`）。
fn fold_constant(converted: Expr) -> Expr {
    let Expr::Convert { to, checked: false, value } = &converted else { return converted };
    match (to, &**value) {
        (Ty::I8, Expr::Int(n)) => Expr::Long(*n),
        // `ldc.i4.m1; conv.u8` は 32 ビットのゼロ拡張（`0xFFFFFFFF`）。符号を広げて ulong にすると、値が変わる。
        (Ty::U8, Expr::Int(n)) if *n < 0 => Expr::Long(*n as i32 as u32 as i64),
        (Ty::I4, Expr::Int(n)) => Expr::Int(*n),
        (Ty::R8, Expr::Int(n)) => Expr::Double(*n as f64),
        (Ty::R4, Expr::Int(n)) => Expr::Float(*n as f64),
        _ => converted,
    }
}

/// `(long)x` を `(ulong)x` にする（`x` が整数のときの、ulong との演算の相手）。
fn to_unsigned_long(value: Expr) -> Expr {
    match value {
        Expr::Convert { to: Ty::I8, checked: false, value } => Expr::Convert { to: Ty::U8, checked: false, value },
        other => other,
    }
}

/// アドレスの指す先。`&x` の先は `x`。
fn deref(address: Expr) -> Expr {
    match address {
        Expr::AddressOf(inner) => *inner,
        other => Expr::Deref(other.boxed()),
    }
}

/// C# の書き方のある呼び出し: プロパティ、インデクサー、演算子、`typeof`。
fn special_call(method: &MethodRef, token: u32, target: Option<Expr>, args: Vec<Expr>) -> Option<Expr> {
    let name = method.name.as_str();
    if let Some(_property) = name.strip_prefix("get_") {
        // 引数のある静的なアクセサーは、C# 14 の拡張プロパティの実装のメソッド。メソッドとして呼ぶ。
        if target.is_none() && !args.is_empty() {
            return None;
        }
        // ゲッター: 引数があればインデクサー。
        return Some(Expr::Property { target: target.map(Box::new), method: token, args });
    }
    if name.starts_with("set_") && !args.is_empty() {
        if target.is_none() && args.len() > 1 {
            return None;
        }
        let mut args = args;
        let value = args.pop()?;
        return Some(Expr::Assign(Expr::Property { target: target.map(Box::new), method: token, args }.boxed(), value.boxed()));
    }
    if name == "GetTypeFromHandle" && method.declaring_simple() == "Type" {
        if let [Expr::Token(ty)] = args.as_slice() {
            return Some(Expr::TypeOf(*ty));
        }
    }
    if target.is_none() {
        let binary = match name {
            "op_Addition" => Some(BinOp::Add),
            "op_Subtraction" => Some(BinOp::Sub),
            "op_Multiply" => Some(BinOp::Mul),
            "op_Division" => Some(BinOp::Div),
            "op_Modulus" => Some(BinOp::Rem),
            "op_BitwiseAnd" => Some(BinOp::And),
            "op_BitwiseOr" => Some(BinOp::Or),
            "op_ExclusiveOr" => Some(BinOp::Xor),
            "op_LeftShift" => Some(BinOp::Shl),
            "op_RightShift" => Some(BinOp::Shr),
            _ => None,
        };
        let compare = match name {
            "op_Equality" => Some(CmpOp::Eq),
            "op_Inequality" => Some(CmpOp::Ne),
            "op_LessThan" => Some(CmpOp::Lt),
            "op_LessThanOrEqual" => Some(CmpOp::Le),
            "op_GreaterThan" => Some(CmpOp::Gt),
            "op_GreaterThanOrEqual" => Some(CmpOp::Ge),
            _ => None,
        };
        if let [value] = args.as_slice() {
            let value = value.clone().boxed();
            match name {
                // 変換演算子は、キャストの形にする（`Type.op_Explicit(x)` は C# で直接呼べない）。
                "op_Implicit" | "op_Explicit" => return Some(Expr::Convert { to: method.sig.ret.clone(), checked: false, value }),
                // `++` と `--`（decimal など）: 呼んだ結果は、1 を足した値。
                "op_Increment" => return Some(Expr::Binary(BinOp::Add, value, Expr::Int(1).boxed())),
                "op_Decrement" => return Some(Expr::Binary(BinOp::Sub, value, Expr::Int(1).boxed())),
                "op_UnaryNegation" => return Some(Expr::Neg(value)),
                "op_LogicalNot" => return Some(Expr::Not(value)),
                "op_OnesComplement" => return Some(Expr::BitNot(value)),
                _ => {}
            }
        }
        if let [a, b] = args.as_slice() {
            if let Some(op) = binary {
                return Some(Expr::Binary(op, a.clone().boxed(), b.clone().boxed()));
            }
            if let Some(op) = compare {
                return Some(Expr::Compare(op, a.clone().boxed(), b.clone().boxed()));
            }
        }
    }
    None
}

/// 例外の値を使うか（内側の catch の中は、その catch の例外なので見ない）。
fn mentions_exception(body: &[Stmt]) -> bool {
    body.iter().any(|stmt| {
        let mut found = false;
        stmt.for_each_expression(&mut |e| e.walk(&mut |inner| found |= *inner == Expr::Exception));
        found
            || match &stmt.kind {
                StmtKind::Try { body, finally, fault, .. } => mentions_exception(body) || finally.iter().chain(fault.iter()).any(|inner| mentions_exception(inner)),
                _ => stmt.blocks().iter().any(|inner| mentions_exception(inner)),
            }
    })
}

/// catch のハンドラーの最初の文が `V_n = <例外>` なら、例外の変数の名前を付ける（使わなければ `pop` で捨てている）。
fn catch_variable(mut body: Vec<Stmt>) -> (Option<String>, Vec<Stmt>) {
    let first = body.iter().position(|s| !matches!(s.kind, StmtKind::Label(_)));
    if let Some(index) = first {
        // 型引数の例外（`catch (TException ex)`）は、`unbox.any` を通して受ける（`item = (TException)ex`）。
        if matches!(&body[index].kind, StmtKind::Assign(_, Expr::Exception)) || matches!(&body[index].kind, StmtKind::Assign(_, Expr::Cast { value, .. }) if **value == Expr::Exception) {
            return (Some("ex".into()), body);
        }
        // 例外を使わない catch（最初の `pop`）。
        if matches!(&body[index].kind, StmtKind::Expr(Expr::Exception)) {
            body.remove(index);
        }
    }
    // 変数に入れずにそのまま使うもの（Release の `catch (Exception e) { return F(e); }`）。
    if mentions_exception(&body) {
        return (Some("ex".into()), body);
    }
    (None, body)
}

/// 一時変数の名前（`build` が付けた番号から）。
pub fn temp_name(temp: u32) -> String {
    if temp >= 0xF000_0000 {
        format!("t{}", temp & 0x0FFF_FFFF)
    } else {
        format!("s{:x}_{}", temp >> 8, temp & 255)
    }
}
