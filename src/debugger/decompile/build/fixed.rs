//! `fixed` 文の頭。C# のコンパイラ（Roslyn）が作る IL の形を、`StmtKind::Fixed`（本体はまだ空）にする。本体は、
//! 制御構造を組んだあとに `decompile::fixed::form` が、後片付けの代入（`pinned = null`）までの文から作る。
//!
//! ```text
//! 配列:          <a>; dup; stloc PIN; brfalse L0; ldloc PIN; ldlen; conv.i4; brtrue L1;
//!                L0: ldc.i4.0; conv.u; stloc P; br B;  L1: ldloc PIN; ldc.i4.0; ldelema T; conv.u; stloc P;  B:
//! 文字列 (.NET Framework):  <s>; stloc PIN; ldloc PIN; conv.u; stloc P; ldloc P; brfalse B;
//!                ldloc P; call RuntimeHelpers.get_OffsetToStringData; add; stloc P;  B:
//! 文字列 (.NET。参照型の GetPinnableReference):  <x>; brtrue L1; ldc.i4.0; conv.u; br B;
//!                L1: <x>; call GetPinnableReference; stloc PIN; ldloc PIN; conv.u;  B: stloc P
//! アドレス:      <&x>; stloc PIN; ldloc PIN; conv.u; stloc P
//! ```
//!
//! PIN は pinned のローカル変数、P はポインターの変数。ほかの形（古い C# のコンパイラは PIN をそのままポインターに
//! 使う）は戻さない。PIN が文の中に残るので、`form` が断る。

use super::super::ast::{Expr, StmtKind};
use super::super::sig::Ty;
use super::Builder;
use crate::debugger::il::{Instruction, Value};

/// `stloc` の書き込む先。
pub(super) fn stored_local(instruction: &Instruction) -> Option<u16> {
    let name = instruction.op.name;
    if let Some(n) = name.strip_prefix("stloc.").and_then(|n| n.parse().ok()) {
        return Some(n);
    }
    match (name, &instruction.value) {
        ("stloc" | "stloc.s", Value::Var(index)) => Some(*index),
        _ => None,
    }
}

/// `ldloc` の読む先（`ldloca` は含めない）。
fn loaded_local(instruction: &Instruction) -> Option<u16> {
    let name = instruction.op.name;
    if let Some(n) = name.strip_prefix("ldloc.").and_then(|n| n.parse().ok()) {
        return Some(n);
    }
    match (name, &instruction.value) {
        ("ldloc" | "ldloc.s", Value::Var(index)) => Some(*index),
        _ => None,
    }
}

fn is_zero(instruction: &Instruction) -> bool {
    match instruction.op.name {
        "ldc.i4.0" => true,
        "ldc.i4" | "ldc.i4.s" => matches!(instruction.value, Value::Int(0)),
        _ => false,
    }
}

fn is_branch(instruction: &Instruction, names: &[&str], target: &Instruction) -> bool {
    names.contains(&instruction.op.name) && instruction.targets() == [target.offset]
}

const BRTRUE: [&str; 2] = ["brtrue", "brtrue.s"];
const BRFALSE: [&str; 2] = ["brfalse", "brfalse.s"];
const BR: [&str; 2] = ["br", "br.s"];

impl Builder<'_> {
    /// pinned のローカル変数の、pinned を外した型。
    fn pinned_type(&self, local: u16) -> Option<&Ty> {
        match self.method.locals.get(local as usize)? {
            Ty::Pinned(inner) => Some(inner),
            _ => None,
        }
    }

    fn is_pointer_local(&self, local: u16) -> bool {
        matches!(self.method.locals.get(local as usize).map(Ty::unmodified), Some(Ty::Pointer(_)))
    }

    /// 呼び出しの命令が、名前 `name` の引数の無いメソッドを呼ぶか。
    fn calls(&self, instruction: &Instruction, name: &str) -> bool {
        let Value::Token(token) = instruction.value else { return false };
        matches!(instruction.op.name, "call" | "callvirt") && self.names().method_ref(token, &Default::default()).is_some_and(|m| m.name == name && m.sig.params.is_empty())
    }

    /// 命令 `index` から始まる fixed 文の頭: 文と、頭の次の命令のオフセット。`stack` は、`index` の前で積まれている
    /// 値（右辺の 1 つだけのとき）。頭の中の命令へ、頭の外から飛ぶ所があれば、形が同じでも戻さない。
    pub(super) fn fixed_header(&self, index: usize, stack: &[Expr]) -> Option<(StmtKind, u32)> {
        let [value] = stack else { return None };
        let code = self.method.code;
        let at = |k: usize| code.get(index + k);
        let (kind, last) = match code[index].op.name {
            "dup" => self.array_header(index, value)?,
            "brtrue" | "brtrue.s" => self.reference_header(index, value)?,
            _ => {
                let pinned = stored_local(&code[index])?;
                match self.pinned_type(pinned)? {
                    Ty::String => self.string_header(index, pinned, value)?,
                    Ty::ByRef(_) => self.address_header(index, pinned, value)?,
                    _ => return None,
                }
            }
        };
        let end = at(last)?.end();
        let start = code[index].offset;
        // 頭の中の命令（最初のものを除く）へ、頭の外から飛ぶ所が無いこと。
        let inside = |offset: u32| offset > start && offset < end;
        let entered = code.iter().filter(|i| i.offset < start || i.offset >= end).any(|i| i.targets().iter().any(|&t| inside(t)));
        let bounded = self.method.clauses.iter().any(|c| [c.try_range.start, c.try_range.end, c.handler.start, c.handler.end, c.filter_start].into_iter().any(inside));
        (!entered && !bounded).then_some((kind, end))
    }

    /// 配列: `fixed (T* p = a)`。命令 `index` は `dup`。
    fn array_header(&self, index: usize, value: &Expr) -> Option<(StmtKind, usize)> {
        let code = self.method.code;
        let c = |k: usize| code.get(index + k);
        let pinned = stored_local(c(1)?)?;
        if !matches!(self.pinned_type(pinned)?, Ty::SzArray(_)) {
            return None;
        }
        let pointer = stored_local(c(9)?)?;
        let shape = is_branch(c(2)?, &BRFALSE, c(7)?)
            && loaded_local(c(3)?) == Some(pinned)
            && c(4)?.op.name == "ldlen"
            && c(5)?.op.name == "conv.i4"
            && is_branch(c(6)?, &BRTRUE, c(11)?)
            && is_zero(c(7)?)
            && c(8)?.op.name == "conv.u"
            && BR.contains(&c(10)?.op.name)
            && c(10)?.targets() == [c(15)?.end()]
            && loaded_local(c(11)?) == Some(pinned)
            && is_zero(c(12)?)
            && c(13)?.op.name == "ldelema"
            && c(14)?.op.name == "conv.u"
            && stored_local(c(15)?) == Some(pointer);
        (shape && self.is_pointer_local(pointer)).then(|| (StmtKind::Fixed { local: pointer, pinned, init: value.clone(), body: Vec::new() }, 15))
    }

    /// .NET Framework の文字列: `fixed (char* p = s)`。命令 `index` は `stloc PIN`。
    fn string_header(&self, index: usize, pinned: u16, value: &Expr) -> Option<(StmtKind, usize)> {
        let code = self.method.code;
        let c = |k: usize| code.get(index + k);
        let pointer = stored_local(c(3)?)?;
        let shape = loaded_local(c(1)?) == Some(pinned)
            && c(2)?.op.name == "conv.u"
            && loaded_local(c(4)?) == Some(pointer)
            && BRFALSE.contains(&c(5)?.op.name)
            && c(5)?.targets() == [c(9)?.end()]
            && loaded_local(c(6)?) == Some(pointer)
            && self.calls(c(7)?, "get_OffsetToStringData")
            && c(8)?.op.name == "add"
            && stored_local(c(9)?) == Some(pointer);
        (shape && self.is_pointer_local(pointer)).then(|| (StmtKind::Fixed { local: pointer, pinned, init: value.clone(), body: Vec::new() }, 9))
    }

    /// 参照型の `GetPinnableReference`（.NET の文字列）: `fixed (char* p = s)`。命令 `index` は `brtrue` で、その前の
    /// 命令 1 つが右辺を積む（ローカル変数か引数。null の判定のあと、もう一度同じ命令で積む）。
    fn reference_header(&self, index: usize, value: &Expr) -> Option<(StmtKind, usize)> {
        let code = self.method.code;
        let c = |k: usize| code.get(index + k);
        let load = code.get(index.checked_sub(1)?)?;
        let simple = load.op.name.starts_with("ldarg") && !load.op.name.starts_with("ldarga") || loaded_local(load).is_some();
        if !simple || self.method.depths.get(index - 1) != Some(&Some(0)) {
            return None;
        }
        let pinned = stored_local(c(6)?)?;
        let pointer = stored_local(c(9)?)?;
        let shape = is_branch(c(0)?, &BRTRUE, c(4)?)
            && is_zero(c(1)?)
            && c(2)?.op.name == "conv.u"
            && is_branch(c(3)?, &BR, c(9)?)
            && c(4)?.op.name == load.op.name
            && c(4)?.value == load.value
            && self.calls(c(5)?, "GetPinnableReference")
            && matches!(self.pinned_type(pinned)?, Ty::ByRef(_))
            && loaded_local(c(7)?) == Some(pinned)
            && c(8)?.op.name == "conv.u";
        (shape && self.is_pointer_local(pointer)).then(|| (StmtKind::Fixed { local: pointer, pinned, init: value.clone(), body: Vec::new() }, 9))
    }

    /// アドレス: `fixed (T* p = &x)`。値型の `GetPinnableReference`（`Span<T>`）は `fixed (T* p = span)`。
    /// 命令 `index` は `stloc PIN`。
    fn address_header(&self, index: usize, pinned: u16, value: &Expr) -> Option<(StmtKind, usize)> {
        let code = self.method.code;
        let c = |k: usize| code.get(index + k);
        let pointer = stored_local(c(3)?)?;
        let shape = loaded_local(c(1)?) == Some(pinned) && matches!(c(2)?.op.name, "conv.u" | "conv.i") && self.is_pointer_local(pointer);
        if !shape {
            return None;
        }
        let init = match value {
            Expr::AddressOf(inner) => Expr::PointerTo(inner.clone()),
            Expr::Call { method, target: Some(target), args, .. } if args.is_empty() && self.names().method_ref(*method, &Default::default()).is_some_and(|m| m.name == "GetPinnableReference") => match &**target {
                Expr::AddressOf(inner) => (**inner).clone(),
                _ => return None,
            },
            // ref の引数（`fixed (T* p = &info)`）。
            Expr::Arg(_) if matches!(self.type_of(value).as_ref().map(Ty::unmodified), Some(Ty::ByRef(_))) => Expr::PointerTo(value.clone().boxed()),
            _ => return None,
        };
        Some((StmtKind::Fixed { local: pointer, pinned, init, body: Vec::new() }, 3))
    }

    /// pinned のローカル変数への代入が後片付け（`null` か `0`）なら、`pinned = null` の形にそろえる。
    pub(super) fn unpin(&self, target: &Expr, value: &Expr) -> Option<StmtKind> {
        let Expr::Local(local) = target else { return None };
        self.pinned_type(*local)?;
        let zero = match value {
            Expr::Null | Expr::Int(0) => true,
            Expr::Convert { value, .. } => matches!(**value, Expr::Int(0)),
            _ => false,
        };
        zero.then(|| StmtKind::Assign(target.clone(), Expr::Null))
    }
}
