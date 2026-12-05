//! ポインターと `stackalloc`。
//!
//! IL のポインターの演算はバイト単位（`p + (nint)i * 4`）で、C# は要素の単位（`p + i`）。要素の大きさで割り戻し、
//! 指す先を読み書きする所は `p[i]` にする。`localloc` はバイト数を受け取るので、受け取る側（`Span<T>` の作成か
//! `T*` の変数への代入）の要素の型で、要素の数に直す。

use super::super::ast::{visit_expressions, BinOp, Expr, Stmt, StmtKind};
use super::super::sig::Ty;
use super::typing::primitive;
use super::{Builder, Out};
use crate::debugger::il::{Instruction, Value};
use std::collections::{HashMap, HashSet};

/// 要素の大きさ。組み込みの型はバイト数、そのほかの値型は `sizeof(T)`（IL の `sizeof` 命令）。
#[derive(Debug, PartialEq)]
enum Size {
    Bytes(i64),
    SizeOf(u32),
}

fn size_of(ty: &Ty) -> Option<Size> {
    Some(match ty.unmodified() {
        Ty::Bool | Ty::I1 | Ty::U1 => Size::Bytes(1),
        Ty::Char | Ty::I2 | Ty::U2 => Size::Bytes(2),
        Ty::I4 | Ty::U4 | Ty::R4 => Size::Bytes(4),
        Ty::I8 | Ty::U8 | Ty::R8 => Size::Bytes(8),
        Ty::Named { token, value_type: true } => Size::SizeOf(*token),
        // IntPtr とポインターの大きさは、ビット数で違う（IL では `sizeof` 命令）。型のトークンが無いので見比べられない。
        _ => return None,
    })
}

/// `conv.u` / `conv.i`（大きさや添字を、ポインターの幅にする変換）を外す。
fn without_native(value: &Expr) -> &Expr {
    match value {
        Expr::Convert { to: Ty::IntPtr | Ty::UIntPtr, checked: false, value } => without_native(value),
        other => other,
    }
}

/// バイト数を、要素の数にする。割り切れないものと、形の分からないものは `None`。
fn element_count(bytes: &Expr, element: &Ty) -> Option<Expr> {
    let size = size_of(element)?;
    match (without_native(bytes), &size) {
        (Expr::Int(b), Size::Bytes(n)) => (b % n == 0).then(|| Expr::Int(b / n)),
        (Expr::Checked(BinOp::Mul, count, scale) | Expr::Binary(BinOp::Mul, count, scale), _) if size_matches(scale, &size) => Some(without_native(count).clone()),
        (other, Size::Bytes(1)) => Some(other.clone()),
        _ => None,
    }
}

/// 読み書きの幅の型が、要素の型と同じ大きさの同じ種類か（`stind.i1` で byte、`ldind.u2` で char は同じに見る。
/// float と int は大きさが同じでも違う）。
fn fits(element: &Ty, access: &Ty) -> bool {
    let (element, access) = (element.unmodified(), access.unmodified());
    if element == access {
        return true;
    }
    let float = |t: &Ty| matches!(t, Ty::R4 | Ty::R8);
    matches!((size_of(element), size_of(access)), (Some(Size::Bytes(a)), Some(Size::Bytes(b))) if a == b) && float(element) == float(access)
}

fn size_matches(scale: &Expr, size: &Size) -> bool {
    match (scale, size) {
        (Expr::Int(b) | Expr::Long(b), Size::Bytes(n)) => b == n,
        (Expr::SizeOf(a), Size::SizeOf(b)) => a == b,
        _ => false,
    }
}

impl Builder<'_> {
    /// フィールドとメソッドの受け手がポインターなら、指す先にする（`p->X`。そのまま書くと `p.X` になり、C# では誤り）。
    pub(super) fn through_pointer(&self, target: Expr) -> Expr {
        match self.type_of(&target).as_ref().map(Ty::unmodified) {
            Some(Ty::Pointer(_)) => Expr::Indirect(target.boxed()),
            _ => target,
        }
    }

    /// `localloc` の結果を `T*` の変数に入れる所: `T* p = stackalloc T[n]`。
    pub(super) fn pointer_stackalloc(&self, target: &Expr, value: Expr) -> Expr {
        let Expr::StackAlloc { element: None, count, init, .. } = &value else { return value };
        let Some(Ty::Pointer(element)) = self.type_of(target).map(|t| t.unmodified().clone()) else { return value };
        let Some(count) = element_count(count, &element) else { return value };
        match self.typed_initializer(init, &element, &count) {
            Some(init) => Expr::StackAlloc { element: Some(*element), count: count.boxed(), span: false, init },
            None => value,
        }
    }

    /// `new Span<T>(localloc(bytes), count)`: `stackalloc T[count]`。バイト数が `count` 個分のときだけ。
    /// 初期化子つきのもの（`stackalloc int[] { 1 }`）は、`stackalloc_initializer` が値を集めてある。
    pub(super) fn span_stackalloc(&self, token: u32, args: &[Expr]) -> Result<Option<Expr>, String> {
        let names = self.names();
        if !names.method_owner(token).is_some_and(|owner| names.is_system_generic(owner, "Span`1")) {
            return Ok(None);
        }
        let (bytes, count, init) = match args {
            [Expr::StackAlloc { element: None, count: bytes, init, .. }, count] => (bytes, count, init),
            // 値を書き込む形が `stackalloc_initializer` の知らないもの（`dup` で使い回した `localloc`）。`byte*` の
            // 一時変数のまま書くと、ポインターを使わないメソッドに `unsafe` が無いので断る。
            [temp @ Expr::Temp(_), _] if matches!(self.type_of(temp), Some(Ty::Pointer(_))) => return Err(tr!("{name} cannot be turned back into C# yet", name = "localloc")),
            _ => return Ok(None),
        };
        let Some(element) = names.instantiation(token).and_then(|(types, _)| types.into_iter().next()) else { return Ok(None) };
        let count = without_native(count);
        if element_count(bytes, &element).as_ref() != Some(count) {
            return Ok(None);
        }
        Ok(self.typed_initializer(init, &element, count).map(|init| Expr::StackAlloc { element: Some(element), count: count.clone().boxed(), span: true, init }))
    }

    /// 初期化子の値を、要素の型に合わせる。値の数が要素の数 `count` と違えば `None`（バイト数を割った要素の大きさが、
    /// 書き込みの幅と違う）。初期化子が無ければ空のまま。
    fn typed_initializer(&self, init: &[Expr], element: &Ty, count: &Expr) -> Option<Vec<Expr>> {
        if init.is_empty() {
            return Some(Vec::new());
        }
        if *count != Expr::Int(init.len() as i64) {
            return None;
        }
        Some(init.iter().map(|value| self.coerce(value.clone(), element)).collect())
    }

    /// `localloc`（`code[index]`）のあとの、初期化子の書き込み（`stackalloc int[] { 1, 2 }`）。C# のコンパイラは要素ごとに
    /// `dup; [位置; add;] 値; stind.X` を並べる（既定の値の要素は書かない）。値を要素の順に並べたもの（書かない要素は 0）と、
    /// 続きの命令の位置を返す。バイト数 `bytes` が定数で、値の命令が文を作らず、分岐も書き込みも `dup` も含まないときだけ。
    /// 形が違えば `None`（ふつうの組み立てに任せる）。
    pub(super) fn stackalloc_initializer(&mut self, index: usize, bytes: &Expr, end: u32) -> Option<(Vec<Expr>, u32)> {
        // 書き込む先のアドレス（`dup` した `localloc`）の印。組み立てでは作らない番号の一時変数。
        const MARK: Expr = Expr::Temp(u32::MAX);
        let Expr::Int(total) = *without_native(bytes) else { return None };
        let code = self.method.code;
        let usable = |c: &Instruction, leaders: &std::collections::BTreeSet<u32>| c.offset < end && !leaders.contains(&c.offset);
        let mut stores: Vec<(i64, i64, Expr)> = Vec::new();
        let mut i = index + 1;
        while code.get(i).is_some_and(|c| c.op.name == "dup" && usable(c, &self.leaders)) {
            // 定数の要素をまとめて写す形（`cpblk`）。値は PE の像のデータから読む。
            if let Some((copied, next)) = self.copied_initializer(i, end) {
                stores.extend(copied);
                i = next;
                continue;
            }
            let mut scratch = vec![MARK];
            let mut out = Out { stmts: Vec::new(), group: None };
            let mut j = i + 1;
            let store = loop {
                let c = code.get(j).filter(|c| usable(c, &self.leaders))?;
                let name = c.op.name;
                if name.starts_with("stind.") || name == "stobj" {
                    break c;
                }
                if name == "dup" || name == "localloc" || name.starts_with("st") || !c.targets().is_empty() || matches!(name, "ret" | "throw" | "rethrow" | "endfinally" | "endfilter") {
                    return None;
                }
                self.instruction(c, &mut scratch, &mut out).ok()?;
                j += 1;
            };
            let [address, value] = <[Expr; 2]>::try_from(scratch).ok()?;
            let mut marked = false;
            value.walk(&mut |e| marked |= *e == MARK);
            if marked || !out.stmts.is_empty() {
                return None;
            }
            let offset = match address {
                Expr::Temp(u32::MAX) => 0,
                Expr::Binary(BinOp::Add, a, b) if *a == MARK => match without_native(&b) {
                    Expr::Int(k) => *k,
                    Expr::Binary(BinOp::Mul, k, s) => match (without_native(k), without_native(s)) {
                        (Expr::Int(k), Expr::Int(s)) => k * s,
                        _ => return None,
                    },
                    _ => return None,
                },
                _ => return None,
            };
            let token = if let Value::Token(token) = store.value { token } else { 0 };
            let Size::Bytes(size) = size_of(&self.access_type(store.op.name, token)?)? else { return None };
            stores.push((offset, size, value));
            i = j + 1;
        }
        // 書き込みのあと、アドレスはすぐ受け取る側（`T*` の変数か、`new Span<T>(p, 数)`）に渡る。そのあとも `dup` で
        // 使い回すもの（Release でポインターを変数に入れない `p[3] = 7;`）は、初期化子ではない。
        let received = code.get(i).is_some_and(|c| c.op.name.starts_with("stloc")) || code.get(i + 1).is_some_and(|c| c.op.name == "newobj");
        let size = stores.first()?.1;
        if !received || stores.iter().any(|s| s.1 != size) || total % size != 0 {
            return None;
        }
        let mut values: Vec<Option<Expr>> = vec![None; (total / size) as usize];
        for (offset, _, value) in stores {
            // `cpblk` で写した値（変数の要素の所は既定の値）は、あとの書き込みで上書きされる。
            let slot = values.get_mut(usize::try_from(offset / size).ok()?).filter(|_| offset % size == 0)?;
            *slot = Some(value);
        }
        let next = code.get(i).map_or_else(|| code[i - 1].end(), |c| c.offset);
        Some((values.into_iter().map(|v| v.unwrap_or(Expr::Int(0))).collect(), next))
    }

    /// `code[at]` の `dup` から始まる、定数の要素をまとめて写す並び。.NET は
    /// `dup; ldtoken F; call RuntimeHelpers.CreateSpan<T>; stloc S; ldloca S; ldc.i4.0; call ReadOnlySpan<T>.get_Item;
    /// ldc N; [unaligned.]; cpblk`、.NET Framework（byte の要素）は `dup; ldsflda F; ldc N; [unaligned.]; cpblk`。
    /// 位置 0 から N バイト分の（位置、大きさ、値）と、続きの命令の番号。
    fn copied_initializer(&self, at: usize, end: u32) -> Option<(Vec<(i64, i64, Expr)>, usize)> {
        let code = self.method.code;
        let names = self.names();
        let op = |k: usize| code.get(k).filter(|c| c.offset < end && !self.leaders.contains(&c.offset));
        let token = |c: &Instruction| if let Value::Token(t) = c.value { Some(t) } else { None };
        let called = |c: &Instruction, declaring: &str, name: &str| c.op.name == "call" && token(c).and_then(|t| names.method_ref(t, &Default::default())).is_some_and(|m| m.declaring.contains(declaring) && m.name == name);
        let source = op(at + 1)?;
        let (field, element, mut k) = match source.op.name {
            "ldsflda" => (token(source)?, Ty::U1, at + 2),
            "ldtoken" => {
                let create = op(at + 2)?;
                if !called(create, "RuntimeHelpers", "CreateSpan") {
                    return None;
                }
                let element = names.instantiation(token(create)?)?.1.into_iter().next()?;
                let (store, address, zero, item) = (op(at + 3)?, op(at + 4)?, op(at + 5)?, op(at + 6)?);
                let same_local = super::fixed::stored_local(store).is_some_and(|local| matches!(address.value, Value::Var(v) if v == local) && address.op.name.starts_with("ldloca"));
                if !same_local || int_constant(zero) != Some(0) || !called(item, "ReadOnlySpan", "get_Item") {
                    return None;
                }
                (token(source)?, element, at + 7)
            }
            _ => return None,
        };
        let bytes = int_constant(op(k)?)?;
        k += 1;
        if op(k)?.op.name == "unaligned." {
            k += 1;
        }
        if op(k)?.op.name != "cpblk" {
            return None;
        }
        let Size::Bytes(size) = size_of(&element)? else { return None };
        if bytes % size != 0 {
            return None;
        }
        let values = super::super::data::element_values(names, self.method.image, &element, field, (bytes / size) as usize)?;
        Some((values.into_iter().enumerate().map(|(n, value)| (n as i64 * size, size, value)).collect(), k + 1))
    }

    /// ポインターの足し引き（`add` / `sub` の片方がポインター）: バイト数を要素の数にする（`p + 8` → `p + 2`）。
    /// ポインターでないか、要素の大きさが分からない（`void*`、ポインターのポインター）ものは `Ok(None)`（そのまま）。
    /// 割り戻せないもの（要素の境でない所を指す `(byte*)p + 1`）と、ポインターどうしの引き算は断る。
    pub(super) fn pointer_offset(&self, op: BinOp, a: &Expr, b: &Expr) -> Result<Option<Expr>, String> {
        let element = |e: &Expr| match self.type_of(e).as_ref().map(Ty::unmodified) {
            Some(Ty::Pointer(element)) => Some((**element).clone()),
            _ => None,
        };
        let refuse = || Err(tr!("{name} cannot be turned back into C# yet", name = if op == BinOp::Add { "add" } else { "sub" }));
        // `i + p` も同じ（足し算だけ）。
        let (pointer, offset, ty) = match (element(a), element(b)) {
            (Some(_), Some(_)) => return refuse(),
            (Some(ty), None) => (a, b, ty),
            (None, Some(ty)) if op == BinOp::Add => (b, a, ty),
            _ => return Ok(None),
        };
        if !matches!(op, BinOp::Add | BinOp::Sub) || size_of(&ty).is_none() {
            return Ok(None);
        }
        match element_count(offset, &ty) {
            Some(count) => Ok(Some(Expr::Binary(op, pointer.clone().boxed(), count.boxed()))),
            None => refuse(),
        }
    }

    /// ポインターの指す先（`ldind` / `stind` / `ldobj` / `stobj`）: `p[i]`。要素の大きさの分かるポインターでなければ
    /// `Ok(None)`。読み書きの幅が要素の型と違う所は、ポインターのキャストを通す（`*(int*)bytes = v` →
    /// `((int*)bytes)[0] = v`）。幅の分からない所（`stind.i`）は断る（要素として書くと、違う幅で読み書きする）。
    pub(super) fn pointer_element(&self, address: &Expr, name: &str, token: u32) -> Result<Option<Expr>, String> {
        let element = |e: &Expr| match self.type_of(e).as_ref().map(Ty::unmodified) {
            Some(Ty::Pointer(element)) if size_of(element).is_some() => Some((**element).clone()),
            _ => None,
        };
        let (pointer, index, ty) = match address {
            Expr::Binary(BinOp::Add, p, index) => match element(p) {
                Some(ty) => (p.clone(), index.clone(), ty),
                None => return Ok(None),
            },
            p => match element(p) {
                Some(ty) => (p.clone().boxed(), Expr::Int(0).boxed(), ty),
                None => return Ok(None),
            },
        };
        let access = self.access_type(name, token).ok_or_else(|| tr!("{name} cannot be turned back into C# yet", name = name))?;
        if fits(&ty, &access) {
            return Ok(Some(Expr::Element { array: pointer, index }));
        }
        let address = if *index == Expr::Int(0) { *pointer } else { Expr::Binary(BinOp::Add, pointer, index) };
        let cast = Expr::Convert { to: Ty::Pointer(Box::new(access)), checked: false, value: address.boxed() };
        Ok(Some(Expr::Element { array: cast.boxed(), index: Expr::Int(0).boxed() }))
    }

    /// `ldind` / `stind` の幅の型（`ldobj` / `stobj` は命令の型）。
    fn access_type(&self, name: &str, token: u32) -> Option<Ty> {
        if name == "ldobj" || name == "stobj" {
            return Some(primitive(self.names(), token).unwrap_or(Ty::Named { token, value_type: true }));
        }
        Some(match name.split('.').nth(1)? {
            "i1" => Ty::I1,
            "u1" => Ty::U1,
            "i2" => Ty::I2,
            "u2" => Ty::U2,
            "i4" => Ty::I4,
            "u4" => Ty::U4,
            "i8" => Ty::I8,
            "r4" => Ty::R4,
            "r8" => Ty::R8,
            _ => return None,
        })
    }

    /// `dup` で使い回す `localloc`（Release で、ポインターを変数に入れずに使うもの）は、`byte*` として受ける
    /// （`byte* t = stackalloc byte[16]; t[3] = 7;`）。違う幅で読み書きする所は `pointer_element` が断る。
    pub(super) fn byte_stackalloc(value: Expr) -> Expr {
        match value {
            Expr::StackAlloc { element: None, count, init, .. } if init.is_empty() => Expr::StackAlloc { element: Some(Ty::U1), count: without_native(&count).clone().boxed(), span: false, init },
            other => other,
        }
    }
}

/// 並んだ 2 つの文が、`stackalloc` のために C# のコンパイラが作ったローカル変数の受け渡しなら、その変数の番号。
/// 数（`num = n; … stackalloc T[num] …`。数を `localloc` と `Span<T>` の作成の 2 度使うので変数に入れる）と、
/// Debug の写し（`t = stackalloc T[n]; s = t;`）。
fn stackalloc_local(first: &Stmt, second: &Stmt) -> Option<u16> {
    let StmtKind::Assign(Expr::Local(local), value) = &first.kind else { return None };
    if let Expr::StackAlloc { element: Some(_), .. } = value {
        return matches!(&second.kind, StmtKind::Assign(_, Expr::Local(read)) if read == local).then_some(*local);
    }
    if value.has_side_effects() {
        return None;
    }
    let mut found = false;
    second.for_each_expression(&mut |e| e.walk(&mut |x| found |= matches!(x, Expr::StackAlloc { element: Some(_), count, .. } if **count == Expr::Local(*local))));
    found.then_some(*local)
}

/// `stackalloc_local` の変数を、式に戻す（`stackalloc T[n]`、`s = stackalloc T[n]`）。変数がその受け渡しのほかに
/// 出てこないときだけ（受け渡し 1 つにつき、代入と読みの 2 回）。`cond ? stackalloc T[n] : new T[n]` は、こうして
/// 枝が 1 つの代入になってから `?:` に戻る（宣言と別の代入に `stackalloc` は書けない。CS8353）。
pub(super) fn inline_stackalloc_locals(body: &mut Vec<Stmt>) {
    fn count(block: &[Stmt], pairs: &mut HashMap<u16, usize>) {
        for pair in block.windows(2) {
            if let Some(local) = stackalloc_local(&pair[0], &pair[1]) {
                *pairs.entry(local).or_insert(0) += 1;
            }
        }
        for stmt in block {
            stmt.for_each_block(&mut |inner| count(inner, pairs));
        }
    }
    fn rewrite(block: &mut Vec<Stmt>, allowed: &HashSet<u16>) {
        let mut i = 0;
        while i + 1 < block.len() {
            let Some(local) = stackalloc_local(&block[i], &block[i + 1]).filter(|l| allowed.contains(l)) else {
                i += 1;
                continue;
            };
            let first = block.remove(i);
            let StmtKind::Assign(_, value) = &first.kind else { continue };
            let next = &mut block[i];
            next.for_each_expression_mut(&mut |e| {
                e.walk_mut(&mut |x| {
                    if *x == Expr::Local(local) {
                        *x = value.clone();
                    }
                })
            });
            let mut merged = Stmt::new(next.kind.clone(), first.il);
            merged.absorb(&first);
            merged.absorb(next);
            *next = merged;
        }
        for stmt in block.iter_mut() {
            stmt.for_each_block_mut(&mut |inner| rewrite(inner, allowed));
        }
    }
    let mut pairs = HashMap::new();
    count(body, &mut pairs);
    if pairs.is_empty() {
        return;
    }
    let mut total: HashMap<u16, usize> = HashMap::new();
    visit_expressions(body, &mut |e| {
        if let Expr::Local(local) = e {
            *total.entry(*local).or_insert(0) += 1;
        }
    });
    let allowed: HashSet<u16> = pairs.into_iter().filter(|(local, n)| total.get(local) == Some(&(2 * n))).map(|(local, _)| local).collect();
    rewrite(body, &allowed);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn native(value: Expr) -> Expr {
        Expr::Convert { to: Ty::UIntPtr, checked: false, value: value.boxed() }
    }

    #[test]
    fn byte_counts_become_element_counts() {
        // `stackalloc int[n]`: `(nuint)n * 4`（mul.ovf.un）。
        let bytes = Expr::Checked(BinOp::Mul, native(Expr::Arg(0)).boxed(), Expr::Int(4).boxed());
        assert_eq!(element_count(&bytes, &Ty::I4), Some(Expr::Arg(0)));
        assert_eq!(element_count(&bytes, &Ty::I8), None);
        // 定数は、掛け算を畳んだバイト数。
        assert_eq!(element_count(&native(Expr::Int(16)), &Ty::Char), Some(Expr::Int(8)));
        assert_eq!(element_count(&native(Expr::Int(15)), &Ty::Char), None);
        // byte は掛け算が無い。
        assert_eq!(element_count(&native(Expr::Local(3)), &Ty::U1), Some(Expr::Local(3)));
        // 構造体は `sizeof(T)` を掛ける。
        let point = Ty::Named { token: 0x0200_0005, value_type: true };
        let bytes = Expr::Checked(BinOp::Mul, native(Expr::Local(1)).boxed(), Expr::SizeOf(0x0200_0005).boxed());
        assert_eq!(element_count(&bytes, &point), Some(Expr::Local(1)));
        assert_eq!(element_count(&native(Expr::Local(1)), &point), None);
    }
}

/// 整数の定数を積む命令（`ldc.i4.3`、`ldc.i4.s 16`、`ldc.i4 8205`）の値。
fn int_constant(instruction: &Instruction) -> Option<i64> {
    let name = instruction.op.name;
    match (name, &instruction.value) {
        ("ldc.i4.m1", _) => Some(-1),
        ("ldc.i4" | "ldc.i4.s", Value::Int(v)) => Some(*v),
        _ => name.strip_prefix("ldc.i4.").and_then(|n| n.parse().ok()),
    }
}
