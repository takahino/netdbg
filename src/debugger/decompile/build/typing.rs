//! 式の型の推定と、型に合わせた定数の直し（`1` を `true` に、`0` を `null` に、など）。条件の形（`!= null`、`!= 0`）も。

use super::super::ast::{visit_expressions, visit_expressions_mut, BinOp, CmpOp, Expr, Stmt, StmtKind};
use super::super::names::Names;
use super::super::sig::Ty;
use super::{negate, Builder};
use crate::debugger::metadata::{FIELD, MEMBER_REF};

impl Builder<'_> {
    /// 条件として使う値: bool はそのまま、参照は `!= null`、整数は `!= 0`。
    pub(super) fn truthy(&self, value: Expr) -> Expr {
        if is_boolean(&value) {
            return value;
        }
        // `volatile bool` のフィールドの型は修飾子つき。
        match self.type_of(&value).map(|ty| ty.unmodified().clone()) {
            Some(Ty::Bool) => value,
            Some(ty) if is_reference(&ty) => Expr::Compare(CmpOp::Ne, value.boxed(), Expr::Null.boxed()),
            // 箱詰めした値（ジェネリックの T）と、`as` の結果は、null と比べる（`x is T` / `x != null`）。
            _ if matches!(value, Expr::As { .. } | Expr::Box { .. } | Expr::Null | Expr::Str(_)) => Expr::Compare(CmpOp::Ne, value.boxed(), Expr::Null.boxed()),
            _ => Expr::Compare(CmpOp::Ne, value.boxed(), Expr::Int(0).boxed()),
        }
    }

    /// 比べる 2 つの値の型をそろえる（char と整数の定数、bool と 0 / 1 など）。
    pub(super) fn matched(&self, a: Expr, b: Expr) -> (Expr, Expr) {
        match (self.type_of(&a), self.type_of(&b)) {
            (Some(ty), _) if is_literal(&b) => {
                let b = self.coerce(b, &ty);
                (a, b)
            }
            (_, Some(ty)) if is_literal(&a) => {
                let a = self.coerce(a, &ty);
                (a, b)
            }
            _ => (a, b),
        }
    }

    /// 型が、組み込みでない値型（列挙型、構造体）か。
    pub(super) fn is_value_type(&self, value: &Expr) -> bool {
        matches!(self.type_of(value), Some(Ty::Named { value_type: true, .. } | Ty::Generic { value_type: true, .. }))
    }

    fn enum_underlying(&self, token: u32) -> Option<Ty> {
        let names = self.names();
        names.enum_of(token).or_else(|| names.external_enum(token)).map(|(underlying, _)| underlying)
    }

    /// 列挙型（組み込みでない値型）の値を、整数の演算の項にする: `(int)x`。値の型は列挙型の値の型（分からなければ int）。
    pub(super) fn enum_as_integer(&self, value: Expr) -> Expr {
        let Some(Ty::Named { token, value_type: true }) = self.type_of(&value) else { return value };
        let names = self.names();
        let to = names.enum_of(token).or_else(|| names.external_enum(token)).map_or(Ty::I4, |(underlying, _)| underlying);
        Expr::Convert { to, checked: false, value: value.boxed() }
    }

    pub(super) fn is_integer(&self, value: &Expr) -> bool {
        matches!(self.type_of(value), Some(Ty::I1 | Ty::U1 | Ty::I2 | Ty::U2 | Ty::I4 | Ty::U4 | Ty::I8 | Ty::U8 | Ty::Char | Ty::IntPtr | Ty::UIntPtr)) || matches!(value, Expr::Int(_) | Expr::Long(_))
    }

    /// 符号なしとして扱う（`div.un` など）: 符号つきの整数なら、符号なしの型に変換する。
    pub(super) fn unsigned(&self, value: Expr) -> Expr {
        let to = match self.type_of(&value) {
            Some(Ty::I1 | Ty::I2 | Ty::I4) => Ty::U4,
            Some(Ty::I8) => Ty::U8,
            Some(Ty::IntPtr) => Ty::UIntPtr,
            _ if matches!(value, Expr::Int(_)) => return value,
            _ => return value,
        };
        Expr::Convert { to, checked: false, value: value.boxed() }
    }

    /// 値を型 `ty` に合う書き方にする（定数の bool、char、列挙型、符号なし、null）。
    pub(super) fn coerce(&self, value: Expr, ty: &Ty) -> Expr {
        let ty = ty.unmodified();
        match (&value, ty) {
            (Expr::Int(n), Ty::Bool) => Expr::Bool(*n != 0),
            (Expr::Int(n), Ty::Char) => Expr::Char(*n as u16),
            (Expr::Int(n), Ty::U4) if *n < 0 => Expr::Literal(format!("{}u", *n as i32 as u32)),
            (Expr::Int(n), Ty::U1) if *n < 0 => Expr::Literal(format!("unchecked((byte)({n}))")),
            (Expr::Int(n), Ty::U2) if *n < 0 => Expr::Literal(format!("unchecked((ushort)({n}))")),
            (Expr::Int(n), Ty::I8) => Expr::Long(*n),
            (Expr::Int(n), Ty::U8) => Expr::Literal(format!("{}UL", *n as u64)),
            (Expr::Long(n), Ty::U8) if *n < 0 => Expr::Literal(format!("{}UL", *n as u64)),
            (Expr::Int(n), Ty::R4) => Expr::Float(*n as f64),
            (Expr::Int(n), Ty::R8) => Expr::Double(*n as f64),
            (Expr::Int(0), ty) if is_reference(ty) => Expr::Null,
            // 列挙型の値と定数の `?:`（`c ? (BsonAutoId)x : 10`）は、枝ごとに。
            (Expr::Conditional(condition, a, b), Ty::Named { value_type: true, .. }) if matches!(**a, Expr::Int(_)) || matches!(**b, Expr::Int(_)) => {
                Expr::Conditional(condition.clone(), self.coerce((**a).clone(), ty).boxed(), self.coerce((**b).clone(), ty).boxed())
            }
            // 値の型が ulong / uint の列挙型の、上の位が立った定数: `(E)9223372036854775808UL`（CS0221）。
            (Expr::Int(n) | Expr::Long(n), Ty::Named { token, value_type: true }) if *n < 0 && matches!(self.enum_underlying(*token), Some(Ty::U8 | Ty::U4)) => {
                let inner = if self.enum_underlying(*token) == Some(Ty::U8) { format!("{}UL", *n as u64) } else { format!("{}u", *n as i32 as u32) };
                Expr::Convert { to: ty.clone(), checked: false, value: Expr::Literal(inner).boxed() }
            }
            // 値型の定数（列挙型）: `(Color)1`。
            (Expr::Int(_) | Expr::Long(_), Ty::Named { value_type: true, .. } | Ty::Generic { value_type: true, .. }) => Expr::Convert { to: ty.clone(), checked: false, value: value.boxed() },
            // 列挙型の値を、整数の型の所へ渡す（`Write(sbyte)` に列挙型の値）: C# ではキャストが要る（IL では変換しない）。
            (_, Ty::I1 | Ty::U1 | Ty::I2 | Ty::U2 | Ty::I4 | Ty::U4 | Ty::I8 | Ty::U8) if !is_literal(&value) && self.is_value_type(&value) => Expr::Convert { to: ty.clone(), checked: false, value: value.boxed() },
            // 別の列挙型の値（IL では同じ整数）: キャストが要る。
            (_, Ty::Named { token, value_type: true }) if !is_literal(&value) && matches!(self.type_of(&value), Some(Ty::Named { token: other, value_type: true }) if other != *token) => {
                Expr::Convert { to: ty.clone(), checked: false, value: value.boxed() }
            }
            // 整数を列挙型の所へ（定数でない式）: キャストが要る。
            (_, Ty::Named { value_type: true, .. } | Ty::Generic { value_type: true, .. }) if !is_literal(&value) && self.type_of(&value).is_some_and(|t| is_numeric(&t)) => Expr::Convert { to: ty.clone(), checked: false, value: value.boxed() },
            // 数値の型どうしで、C# の暗黙の変換が無いもの（符号の違い、大きい型から小さい型）: IL は黙って切り詰めるので、
            // キャストを書く。
            (_, target) if is_numeric(target) && !is_literal(&value) && self.type_of(&value).is_some_and(|from| is_numeric(&from) && !implicitly_converts(&from, target)) => Expr::Convert { to: ty.clone(), checked: false, value: value.boxed() },
            // ポインターを ref の引数へ渡す所: `ref *p`、`ref *(long*)p`。
            (_, Ty::ByRef(element)) if matches!(self.type_of(&value).as_ref().map(Ty::unmodified), Some(Ty::Pointer(_))) => {
                let pointer = Ty::Pointer(element.clone());
                let value = if self.type_of(&value).as_ref().map(Ty::unmodified) == Some(&pointer) { value } else { Expr::Convert { to: pointer, checked: false, value: value.boxed() } };
                Expr::AddressOf(Expr::Indirect(value.boxed()).boxed())
            }
            // nint と nuint（IL では同じ値）。定数は、直に変換する。
            (Expr::Convert { to: Ty::IntPtr, checked: false, value: inner }, Ty::UIntPtr) if matches!(**inner, Expr::Int(n) if n >= 0) => Expr::Convert { to: Ty::UIntPtr, checked: false, value: inner.clone() },
            (_, Ty::IntPtr | Ty::UIntPtr) if self.type_of(&value).is_some_and(|from| matches!(from.unmodified(), Ty::IntPtr | Ty::UIntPtr) && from.unmodified() != ty) => Expr::Convert { to: ty.clone(), checked: false, value: value.boxed() },
            // 違う型のポインターと、ポインターの幅の整数（IL では同じ値）をポインターの所へ: キャストが要る（`(long*)bytes`）。
            // `void*` への代入だけは、C# でも暗黙に変換される。
            (_, Ty::Pointer(element)) if **element != Ty::Void && self.type_of(&value).is_some_and(|from| matches!(from.unmodified(), Ty::Pointer(_) | Ty::IntPtr | Ty::UIntPtr) && from.unmodified() != ty) => {
                Expr::Convert { to: ty.clone(), checked: false, value: value.boxed() }
            }
            // bool の式を整数として使う所（比べた結果を int に入れる）は、そのまま（C# では書けないが、まれ）。
            _ => value,
        }
    }

    /// 条件の否定。整数か参照どうしの大小は、逆の比較にする（浮動小数点数は NaN があるので `!` のまま）。
    pub(super) fn negate(&self, condition: Expr) -> Expr {
        match condition {
            Expr::Compare(op, a, b) if self.is_integer(&a) || self.is_integer(&b) => Expr::Compare(op.negate(), a, b),
            other => negate(other),
        }
    }

    /// 一時変数の型が決まったあとで、一時変数に入れた定数をその型に直す（`s = 0` を `s = false` に）。最初に入れたのが
    /// 定数だったために型が決まっていなければ、あとで入れた式の型にする。
    pub(super) fn coerce_temps(&mut self, body: &mut [Stmt]) {
        // 一時変数から一時変数へ写す所（`s13 = sd`）は、写し元の型が決まってから決まるので、変わらなくなるまで繰り返す。
        for _ in 0..4 {
            let mut assigned: Vec<(u32, Option<Ty>)> = Vec::new();
            visit_assignments(body, &mut |temp, value| assigned.push((temp, self.type_of(value).filter(|_| !is_literal(value)).map(|ty| ty.unmodified().clone()))));
            let mut changed = false;
            for (temp, ty) in assigned {
                if let (Some(entry), Some(ty)) = (self.temps.iter_mut().find(|(t, _)| *t == temp), ty) {
                    if (entry.1.is_none() || entry.1 == Some(Ty::I4)) && entry.1.as_ref() != Some(&ty) {
                        entry.1 = Some(ty);
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        self.widen_mixed_temps(body);
        // 別々の参照型を入れる一時変数（`s = new Just<int>(…)` と `s = Maybe.Nothing<int>()`）は、使い道の型にする。
        let mixed = self.forget_mixed_references(body);
        self.type_temps_by_use(body);
        for (temp, ty) in mixed {
            if let Some(entry) = self.temps.iter_mut().find(|(t, ty)| *t == temp && ty.is_none()) {
                entry.1 = Some(ty);
            }
        }
        self.type_literal_temps(body);
        self.type_boolean_temps(body);
        let temps = self.temps.clone();
        rewrite_assignments(body, &mut |temp, value| {
            if let Some(Some(ty)) = temps.iter().find(|(t, _)| *t == temp).map(|(_, ty)| ty.clone()) {
                *value = self.coerce(value.clone(), &ty);
            }
        });
        // 型が決まる前に入れた定数（`t[0] = 35` の t が char[] と分かった）を、入れる先の型に直す。
        super::super::ast::visit_mut(body, &mut |s| {
            if let StmtKind::Assign(target, value) = &mut s.kind {
                if is_literal(value) && matches!(target, Expr::Element { array, .. } if matches!(**array, Expr::Temp(_))) {
                    if let Some(ty) = self.type_of(target) {
                        *value = self.coerce(value.clone(), &ty);
                    }
                }
            }
        });
        // 型が決まる前に作った条件（`t != 0`）は、bool の一時変数なら `t` / `!t`、参照なら `t != null`。
        let type_of_temp = |e: &Expr| match e {
            Expr::Temp(t) => temps.iter().find(|(temp, _)| temp == t).and_then(|(_, ty)| ty.clone()),
            _ => None,
        };
        visit_expressions_mut(body, &mut |e| {
            let replacement = match e {
                Expr::Compare(op @ (CmpOp::Eq | CmpOp::Ne), a, b) if **b == Expr::Int(0) => match type_of_temp(a) {
                    Some(Ty::Bool) => Some(if *op == CmpOp::Ne { (**a).clone() } else { Expr::Not(a.clone()) }),
                    Some(ty) if is_reference(&ty) => Some(Expr::Compare(*op, a.clone(), Expr::Null.boxed())),
                    _ => None,
                },
                _ => None,
            };
            if let Some(replacement) = replacement {
                *e = replacement;
            }
        });
    }

    /// 型の違う値を入れる一時変数のうち、object（か箱詰め）を入れるものは object にする。最初に入れた値の型のままだと、
    /// 分かれ道のもう一方の代入が書けない（`s = DBNull.Value; … s = serializer.Deserialize(…)` を DBNull で宣言して CS0266。
    /// `s = new Guid(a)`（箱詰め）と `s = a`（byte[]）で CS0029）。
    fn widen_mixed_temps(&mut self, body: &[Stmt]) {
        let mut assigned: Vec<(u32, Option<Ty>, bool)> = Vec::new();
        visit_assignments(body, &mut |temp, value| {
            if !is_literal(value) && *value != Expr::Null {
                assigned.push((temp, self.type_of(value), matches!(value, Expr::Box { .. })));
            }
        });
        for (temp, ty) in self.temps.iter_mut() {
            let values: Vec<&(u32, Option<Ty>, bool)> = assigned.iter().filter(|(t, _, _)| t == temp).collect();
            let objects = values.iter().any(|(_, ty, boxed)| *boxed || *ty == Some(Ty::Object));
            let mixed = values.iter().any(|(_, other, boxed)| *boxed || other != ty);
            if objects && mixed && *ty != Some(Ty::Object) {
                *ty = Some(Ty::Object);
            }
        }
        // 箱に入れた値だけを入れる一時変数。
        let mut only_boxes = std::collections::HashSet::new();
        visit_assignments(body, &mut |temp, value| {
            if matches!(value, Expr::Box { .. }) {
                only_boxes.insert(temp);
            }
        });
        visit_assignments(body, &mut |temp, value| {
            if !matches!(value, Expr::Box { .. }) {
                only_boxes.remove(&temp);
            }
        });
        // 値型を箱に入れて、一度だけ読む一時変数は、その値型（読む所で箱に入る）。
        let mut reads = std::collections::HashMap::new();
        visit_expressions(body, &mut |e| {
            if let Expr::Temp(t) = e {
                *reads.entry(*t).or_insert(0usize) += 1;
            }
        });
        let mut single: std::collections::HashMap<u32, Vec<Option<Ty>>> = std::collections::HashMap::new();
        visit_assignments(body, &mut |temp, value| {
            let ty = match value {
                Expr::Box { value, .. } => self.type_of(value).filter(|ty| matches!(ty.unmodified(), Ty::Generic { value_type: true, .. })),
                _ => None,
            };
            single.entry(temp).or_default().push(ty);
        });
        for (temp, ty) in self.temps.iter_mut() {
            if let (Some([Some(value)]), Some(2)) = (single.get(temp).map(Vec::as_slice), reads.get(temp)) {
                *ty = Some(value.clone());
            }
        }
        // 型引数の値を箱詰めして、メンバーの受け手にだけ使う一時変数は、型引数の型（制約のメンバーを呼べる。CS1061）。
        let mut boxed: Vec<(u32, Option<Ty>)> = Vec::new();
        visit_assignments(body, &mut |temp, value| {
            let ty = match value {
                Expr::Box { ty, .. } => self.type_spec(*ty).filter(|ty| matches!(ty, Ty::Var(_) | Ty::MVar(_))),
                _ => None,
            };
            boxed.push((temp, ty));
        });
        let (mut uses, mut receivers) = (std::collections::HashMap::new(), std::collections::HashMap::new());
        visit_expressions(body, &mut |e| match e {
            Expr::Temp(t) => *uses.entry(*t).or_insert(0usize) += 1,
            Expr::Call { target: Some(t), .. } | Expr::Property { target: Some(t), .. } | Expr::Field { target: Some(t), .. } => {
                if let Expr::Temp(t) = **t {
                    *receivers.entry(t).or_insert(0usize) += 1;
                }
            }
            _ => {}
        });
        // 値型を箱に入れて、インターフェイスのメンバーの受け手にだけ使う一時変数は、そのインターフェイス（CS1061）。
        let mut interfaces: std::collections::HashMap<u32, Option<u32>> = std::collections::HashMap::new();
        visit_expressions(body, &mut |e| {
            let (Expr::Call { target: Some(t), method, .. } | Expr::Property { target: Some(t), method, .. }) = e else { return };
            if let Expr::Temp(t) = **t {
                let owner = self.names().method_owner(*method).filter(|o| self.names().is_interface(*o) == Some(true));
                interfaces.entry(t).and_modify(|known| *known = known.filter(|k| Some(*k) == owner)).or_insert(owner);
            }
        });
        let interfaces: std::collections::HashMap<u32, Option<Ty>> = interfaces.into_iter().map(|(t, owner)| (t, owner.map(|o| self.type_spec(o).unwrap_or(Ty::Named { token: o, value_type: false })))).collect();
        for (temp, ty) in self.temps.iter_mut() {
            let mut values = boxed.iter().filter(|(t, _)| t == temp);
            if let (Some((_, None)), Some(Some(owner)), Some(Ty::Object)) = (values.next(), interfaces.get(temp), &ty) {
                let received = receivers.get(temp).copied().unwrap_or(0);
                if uses.get(temp) == Some(&(received + boxed.iter().filter(|(t, _)| t == temp).count())) && only_boxes.contains(temp) {
                    *ty = Some(owner.clone());
                    continue;
                }
            }
            let mut values = boxed.iter().filter(|(t, _)| t == temp);
            // 代入の左辺の分を除いた、すべての使い道が受け手。
            if let (Some((_, Some(parameter))), None) = (values.next(), values.next()) {
                let received = receivers.get(temp).copied().unwrap_or(0);
                if received > 0 && uses.get(temp) == Some(&(received + 1)) {
                    *ty = Some(parameter.clone());
                }
            }
        }
    }

    /// 違う参照型の値を入れる一時変数の型を消して、（番号、前の型）を返す。それを写す一時変数も。
    fn forget_mixed_references(&mut self, body: &[Stmt]) -> Vec<(u32, Ty)> {
        let mut assigned: Vec<(u32, Option<u32>, Option<Ty>)> = Vec::new();
        visit_assignments(body, &mut |temp, value| {
            let source = if let Expr::Temp(t) = value { Some(*t) } else { None };
            if !matches!(value, Expr::Null | Expr::Str(_)) && !is_literal(value) {
                assigned.push((temp, source, self.type_of(value).map(|ty| ty.unmodified().clone())));
            }
        });
        let plain = |ty: &Ty| match ty {
            Ty::Named { token, .. } => self.type_spec(*token).unwrap_or_else(|| ty.clone()),
            other => other.clone(),
        };
        let mut mixed: Vec<u32> = Vec::new();
        loop {
            let before = mixed.len();
            for (temp, ty) in &self.temps {
                let Some(ty) = ty.as_ref().filter(|ty| is_reference(ty) && **ty != Ty::Object && !mixed.contains(temp)) else { continue };
                let differs = |other: &Ty| is_reference(other) && plain(other) != plain(ty.unmodified());
                if assigned.iter().any(|(t, source, other)| t == temp && (other.as_ref().is_some_and(differs) || source.is_some_and(|s| mixed.contains(&s)))) {
                    mixed.push(*temp);
                }
            }
            if mixed.len() == before {
                break;
            }
        }
        let mut out = Vec::new();
        for (temp, ty) in self.temps.iter_mut().filter(|(t, _)| mixed.contains(t)) {
            out.extend(ty.take().map(|ty| (*temp, ty)));
        }
        out
    }

    /// 代入からは型が分からない一時変数（定数や `typeof` だけを入れたもの）に、使い道の型を付ける: 呼び出しの引数なら
    /// その引数の型、呼び出しの受け手なら、そのメソッドを宣言している型。
    fn type_temps_by_use(&mut self, body: &[Stmt]) {
        let unknown: Vec<u32> = self.temps.iter().filter(|(_, ty)| ty.is_none()).map(|(t, _)| *t).collect();
        if unknown.is_empty() {
            return;
        }
        let names = self.names();
        let mut found: Vec<(u32, Ty)> = Vec::new();
        super::super::ast::visit(body, &mut |s| match &s.kind {
            StmtKind::Assign(target, Expr::Temp(t)) if unknown.contains(t) && !matches!(target, Expr::Temp(_)) => found.extend(self.type_of(target).map(|ty| (*t, ty))),
            StmtKind::Return(Some(Expr::Temp(t))) if unknown.contains(t) => found.push((*t, self.method.signature.ret.clone())),
            _ => {}
        });
        visit_expressions(body, &mut |e| {
            let (method, target, args) = match e {
                Expr::Call { method, target, args, .. } | Expr::Property { method, target, args } => (*method, target.as_deref(), args.as_slice()),
                Expr::New { method, args } => (*method, None, args.as_slice()),
                _ => return,
            };
            if let Some(Expr::Temp(t)) = target {
                if let (true, Some(owner)) = (unknown.contains(t), names.method_owner(method)) {
                    found.push((*t, Ty::Named { token: owner, value_type: false }));
                }
            }
            let Some(sig) = names.method_sig(method) else { return };
            for (arg, ty) in args.iter().zip(sig.params) {
                if let (Expr::Temp(t), Some(ty)) = (arg, in_caller(names, method, ty)) {
                    if unknown.contains(t) && !matches!(ty, Ty::Object) {
                        found.push((*t, ty));
                    }
                }
            }
        });
        for (temp, ty) in found {
            if let Some(entry) = self.temps.iter_mut().find(|(t, ty)| *t == temp && ty.is_none()) {
                entry.1 = Some(ty);
            }
        }
        // 一時変数から一時変数へ写す所（`s1 = s0`）は、片方の型が分かれば、もう片方も同じ型（`s0 = null` の s0 を object に
        // すると、使う所の型の s1 へ写せない。CS0266）。
        let mut copies: Vec<(u32, u32)> = Vec::new();
        visit_assignments(body, &mut |temp, value| {
            if let Expr::Temp(source) = value {
                copies.push((temp, *source));
            }
        });
        loop {
            let mut changed = false;
            for &(a, b) in &copies {
                for (from, to) in [(a, b), (b, a)] {
                    let Some(ty) = self.temps.iter().find(|(t, _)| *t == from).and_then(|(_, ty)| ty.clone()) else { continue };
                    if let Some(entry) = self.temps.iter_mut().find(|(t, ty)| *t == to && ty.is_none()) {
                        entry.1 = Some(ty);
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// 整数の定数だけを入れる一時変数（`s = 1; … s = 0;`）に、受ける側の型を付ける: bool の変数に入れるなら bool、列挙型の
    /// 引数に渡すなら列挙型。IL では bool も列挙型も整数で、分かれ道で合流した値の型は受ける側でしか分からない。
    /// 0 と 1 だけを入れ、bool と `&` `|` `^` で組む一時変数（`x is bool b && b` の `s & b`）は bool（CS0019）。
    fn type_boolean_temps(&mut self, body: &[Stmt]) {
        let mut found: Vec<u32> = Vec::new();
        visit_expressions(body, &mut |e| {
            if let Expr::Binary(BinOp::And | BinOp::Or | BinOp::Xor, a, b) = e {
                for (side, other) in [(a, b), (b, a)] {
                    if let Expr::Temp(t) = **side {
                        if is_boolean(other) || self.type_of(other) == Some(Ty::Bool) {
                            found.push(t);
                        }
                    }
                }
            }
        });
        if found.is_empty() {
            return;
        }
        let mut other_values: Vec<u32> = Vec::new();
        visit_assignments(body, &mut |temp, value| {
            if !matches!(value, Expr::Int(0 | 1)) {
                other_values.push(temp);
            }
        });
        for (temp, ty) in self.temps.iter_mut() {
            if found.contains(temp) && !other_values.contains(temp) && matches!(ty, None | Some(Ty::I4)) {
                *ty = Some(Ty::Bool);
            }
        }
    }

    fn type_literal_temps(&mut self, body: &[Stmt]) {
        let mut candidates: Vec<u32> = self.temps.iter().filter(|(_, ty)| matches!(ty, None | Some(Ty::I4))).map(|(t, _)| *t).collect();
        let mut assigned: Vec<(u32, Expr)> = Vec::new();
        visit_assignments(body, &mut |temp, value| assigned.push((temp, value.clone())));
        // 定数のほかのものを入れる一時変数を除く（除いたものを写す一時変数も）。
        loop {
            let before = candidates.len();
            let kept: Vec<u32> = candidates.iter().copied().filter(|t| assigned.iter().filter(|(a, _)| a == t).all(|(_, v)| matches!(v, Expr::Int(_)) || matches!(v, Expr::Temp(s) if candidates.contains(s)))).collect();
            candidates = kept;
            if candidates.len() == before {
                break;
            }
        }
        if candidates.is_empty() {
            return;
        }
        let names = self.names();
        let mut uses: Vec<(u32, Ty)> = Vec::new();
        super::super::ast::visit(body, &mut |s| match &s.kind {
            StmtKind::Assign(target, Expr::Temp(t)) if !matches!(target, Expr::Temp(_)) && candidates.contains(t) => uses.extend(self.type_of(target).map(|ty| (*t, ty))),
            StmtKind::Return(Some(Expr::Temp(t))) if candidates.contains(t) => uses.push((*t, self.method.signature.ret.clone())),
            _ => {}
        });
        visit_expressions(body, &mut |e| {
            let (method, args) = match e {
                Expr::Call { method, args, .. } | Expr::Property { method, args, .. } | Expr::New { method, args } => (*method, args),
                _ => return,
            };
            let Some(sig) = names.method_sig(method) else { return };
            for (arg, ty) in args.iter().zip(sig.params) {
                if let (Expr::Temp(t), Some(ty)) = (arg, in_caller(names, method, ty)) {
                    if candidates.contains(t) {
                        uses.push((*t, ty));
                    }
                }
            }
        });
        let mut typed: Vec<(u32, Ty)> = Vec::new();
        for &temp in &candidates {
            let mut types = uses.iter().filter(|(t, _)| *t == temp).map(|(_, ty)| ty.unmodified());
            if let Some(first) = types.next() {
                if types.all(|ty| ty == first) && matches!(first, Ty::Bool | Ty::Char | Ty::Named { value_type: true, .. }) {
                    typed.push((temp, first.clone()));
                }
            }
        }
        // 写し元も同じ型（`s1 = s0`）。
        let mut i = 0;
        while i < typed.len() {
            let (temp, ty) = typed[i].clone();
            for (_, value) in assigned.iter().filter(|(t, _)| *t == temp) {
                if let Expr::Temp(source) = value {
                    if !typed.iter().any(|(t, _)| t == source) {
                        typed.push((*source, ty.clone()));
                    }
                }
            }
            i += 1;
        }
        for (temp, ty) in typed {
            if let Some(entry) = self.temps.iter_mut().find(|(t, _)| *t == temp) {
                entry.1 = Some(ty);
            }
        }
    }

    /// 式の型（分かるものだけ）。
    pub fn type_of(&self, value: &Expr) -> Option<Ty> {
        let names = self.names();
        match value {
            Expr::Local(index) => self.method.locals.get(*index as usize).cloned(),
            Expr::Arg(index) => {
                let sig = self.method.signature;
                let index = *index as usize;
                if sig.has_this && !sig.explicit_this {
                    if index == 0 {
                        self.method.this_type.clone()
                    } else {
                        sig.params.get(index - 1).cloned()
                    }
                } else {
                    sig.params.get(index).cloned()
                }
            }
            Expr::Temp(temp) => self.temps.iter().find(|(t, _)| t == temp).and_then(|(_, ty)| ty.clone()),
            Expr::Int(_) => Some(Ty::I4),
            Expr::Long(_) => Some(Ty::I8),
            Expr::Float(_) => Some(Ty::R4),
            Expr::Double(_) => Some(Ty::R8),
            Expr::Str(_) => Some(Ty::String),
            Expr::Bool(_) | Expr::Compare(..) | Expr::Not(_) => Some(Ty::Bool),
            Expr::Char(_) => Some(Ty::Char),
            Expr::Convert { to, .. } => Some(to.clone()),
            Expr::Default(ty) => Some(ty.clone()),
            Expr::Field { token, .. } => field_type(names, *token).and_then(|t| in_caller(names, *token, t)),
            // セッターの型は、最後の引数（値）の型。
            Expr::Property { method, .. } | Expr::Call { method, .. } => names.method_sig(*method).and_then(|s| {
                let ty = if s.ret.is_void() && matches!(value, Expr::Property { .. }) { s.params.last().cloned()? } else { s.ret };
                in_caller(names, *method, ty)
            }),
            Expr::Element { array, .. } => match self.type_of(array)?.unmodified().clone() {
                Ty::SzArray(element) | Ty::Pointer(element) => Some(*element),
                _ => None,
            },
            Expr::Elements { array, .. } => match self.type_of(array)?.unmodified().clone() {
                Ty::Array { element, .. } => Some(*element),
                _ => None,
            },
            Expr::Length(_) => Some(Ty::I4),
            Expr::Await { get_result, .. } => names.method_sig(*get_result).and_then(|s| in_caller(names, *get_result, s.ret)),
            Expr::StackAlloc { element: Some(element), span: false, .. } => Some(Ty::Pointer(Box::new(element.clone()))),
            // `ref readonly` の戻り値（`ReadOnlySpan<T>` の添字）は修飾子つき。
            Expr::Deref(inner) => match self.type_of(inner)?.unmodified() {
                Ty::ByRef(inner) | Ty::Pointer(inner) => Some((**inner).clone()),
                _ => None,
            },
            Expr::AddressOf(inner) => self.type_of(inner).map(|t| Ty::ByRef(Box::new(t))),
            Expr::PointerTo(inner) => self.type_of(inner).map(|t| Ty::Pointer(Box::new(t))),
            Expr::Indirect(inner) => match self.type_of(inner)?.unmodified() {
                Ty::Pointer(inner) => Some((**inner).clone()),
                _ => None,
            },
            // C# では、int より小さい整数（と char）の演算の結果は int。
            // 片側が定数なら、もう一方の型（C# は定数をその型に変換する。`90 - value` は value が uint なら uint）。
            Expr::Binary(..) if self.operators.iter().any(|(e, _)| e == value) => self.operators.iter().find(|(e, _)| e == value).map(|(_, ty)| ty.clone()),
            // シフトの型は、左の項だけで決まる。
            Expr::Binary(BinOp::Shl | BinOp::Shr, a, _) => self.type_of(a).map(promote),
            Expr::Binary(_, a, b) | Expr::Checked(_, a, b) => {
                let (first, second) = if is_literal(a) && !is_literal(b) { (b, a) } else { (a, b) };
                self.type_of(first).filter(|t| !matches!(t, Ty::Bool)).or_else(|| self.type_of(second)).map(promote)
            }
            Expr::Neg(inner) | Expr::BitNot(inner) => self.type_of(inner).map(promote),
            Expr::Conditional(_, a, b) if matches!((&**a, &**b), (Expr::Long(_), Expr::Long(_))) => Some(Ty::I8),
            // 値型の `x?.M ?? 既定値`。
            Expr::Coalesce(_, b) => self.type_of(b).filter(|ty| is_numeric(ty) || *ty == Ty::Bool).filter(|_| !is_literal(b)),
            Expr::Assign(target, _) => self.type_of(target),
            Expr::New { method, .. } | Expr::MultiArrayInit { method, .. } => names.method_owner(*method).map(|token| Ty::Named { token, value_type: false }),
            Expr::NewDelegate { ty, .. } => names.method_owner(*ty).map(|token| Ty::Named { token, value_type: false }),
            Expr::TypedArrayInit { element, .. } => Some(Ty::SzArray(Box::new(element.clone()))),
            Expr::NewArray { element, .. } | Expr::ArrayInit { element, .. } => {
                let value_type = || names.enum_of(*element).is_some() || names.external_enum(*element).is_some();
                Some(Ty::SzArray(Box::new(primitive(names, *element).unwrap_or_else(|| Ty::Named { token: *element, value_type: value_type() }))))
            }
            // `unbox.any` の組み込みの型（`(long)value`）は、その数値の型。
            Expr::Cast { ty, .. } => Some(primitive(names, *ty).unwrap_or_else(|| Ty::Named { token: *ty, value_type: names.is_value_type_token(*ty) == Some(true) })),
            Expr::As { ty, .. } => Some(Ty::Named { token: *ty, value_type: false }),
            Expr::TypeOf(_) => system_type(names),
            _ => None,
        }
    }
}

/// フィールドのトークン（FieldDef、MemberRef）の型。
pub(in crate::debugger::decompile) fn field_type(names: &Names, token: u32) -> Option<Ty> {
    let row = token & 0x00FF_FFFF;
    match (token >> 24) as usize {
        FIELD => names.field_def_type(row),
        MEMBER_REF => super::super::sig::field(names.md.blob(names.md.cell(MEMBER_REF, row, 2)).ok()?).ok(),
        _ => None,
    }
}

/// 呼び出し先やフィールドのシグネチャの型を、呼び出す側の文脈の型にする（型引数を置き換える）。置き換えられない
/// 型引数が残れば `None`（型は分からない）。
pub(in crate::debugger::decompile) fn in_caller(names: &Names, token: u32, ty: Ty) -> Option<Ty> {
    match names.instantiation(token) {
        Some((types, methods)) => ty.substitute(&types, &methods),
        None => Some(ty),
    }
}

/// 参照型か（null を入れられる）。
pub(super) fn is_reference(ty: &Ty) -> bool {
    matches!(ty.unmodified(), Ty::String | Ty::Object | Ty::SzArray(_) | Ty::Array { .. } | Ty::Named { value_type: false, .. } | Ty::Generic { value_type: false, .. })
}

/// 式そのものが bool（比べた結果など）。
pub(super) fn is_boolean(value: &Expr) -> bool {
    matches!(value, Expr::Bool(_) | Expr::Compare(..) | Expr::Not(_))
}

pub(super) fn is_literal(value: &Expr) -> bool {
    matches!(value, Expr::Int(_) | Expr::Long(_))
}

/// 一時変数への代入（入れ子の中も）を、たどる。
pub(super) fn visit_assignments(body: &[Stmt], f: &mut impl FnMut(u32, &Expr)) {
    for stmt in body {
        match &stmt.kind {
            StmtKind::Assign(Expr::Temp(temp), value) => f(*temp, value),
            StmtKind::If { then, otherwise, .. } => {
                visit_assignments(then, f);
                visit_assignments(otherwise, f);
            }
            StmtKind::Try { body, catches, finally, fault } => {
                visit_assignments(body, f);
                for catch in catches {
                    visit_assignments(&catch.body, f);
                }
                for inner in finally.iter().chain(fault.iter()) {
                    visit_assignments(inner, f);
                }
            }
            _ => {}
        }
    }
}

/// 一時変数への代入の値を、書き換える。
pub(super) fn rewrite_assignments(body: &mut [Stmt], f: &mut impl FnMut(u32, &mut Expr)) {
    for stmt in body {
        match &mut stmt.kind {
            StmtKind::Assign(Expr::Temp(temp), value) => f(*temp, value),
            StmtKind::If { then, otherwise, .. } => {
                rewrite_assignments(then, f);
                rewrite_assignments(otherwise, f);
            }
            StmtKind::Try { body, catches, finally, fault } => {
                rewrite_assignments(body, f);
                for catch in catches {
                    rewrite_assignments(&mut catch.body, f);
                }
                for inner in finally.iter_mut().chain(fault.iter_mut()) {
                    rewrite_assignments(inner, f);
                }
            }
            _ => {}
        }
    }
}

/// 組み込みの数値の型か（char を含む）。
pub(super) fn is_numeric(ty: &Ty) -> bool {
    matches!(ty.unmodified(), Ty::I1 | Ty::U1 | Ty::I2 | Ty::U2 | Ty::I4 | Ty::U4 | Ty::I8 | Ty::U8 | Ty::R4 | Ty::R8 | Ty::Char)
}

/// C# の暗黙の数値変換があるか（同じ型を含む）。IL の評価スタックでは 32 ビットより小さい型は int なので、ここで
/// 判定するのは「宣言の型」どうし。
pub(super) fn implicitly_converts(from: &Ty, to: &Ty) -> bool {
    use Ty::*;
    let (from, to) = (from.unmodified(), to.unmodified());
    from == to
        || matches!(
            (from, to),
            (I1, I2 | I4 | I8 | R4 | R8)
                | (U1, I2 | U2 | I4 | U4 | I8 | U8 | R4 | R8)
                | (I2, I4 | I8 | R4 | R8)
                | (U2, I4 | U4 | I8 | U8 | R4 | R8)
                | (I4, I8 | R4 | R8)
                | (U4, I8 | U8 | R4 | R8)
                | (I8 | U8, R4 | R8)
                | (Char, U2 | I4 | U4 | I8 | U8 | R4 | R8)
                | (R4, R8)
        )
}

/// 演算の結果の型: int より小さい整数と char は int になる（C# の数値の昇格）。
fn promote(ty: Ty) -> Ty {
    match ty {
        Ty::I1 | Ty::U1 | Ty::I2 | Ty::U2 | Ty::Char => Ty::I4,
        other => other,
    }
}

/// `System.Type` のトークン（`typeof(T)` の型）。このモジュールが参照する TypeRef か、CoreLib そのものなら TypeDef。
fn system_type(names: &Names) -> Option<Ty> {
    use crate::debugger::metadata::{TYPE_DEF, TYPE_REF};
    let md = names.md;
    let named = |table: usize, row: u32| md.string(md.cell(table, row, 1)) == "Type" && md.string(md.cell(table, row, 2)) == "System";
    let token = (1..=md.rows(TYPE_REF)).find(|&row| named(TYPE_REF, row)).map(|row| (TYPE_REF as u32) << 24 | row).or_else(|| (1..=md.rows(TYPE_DEF)).find(|&row| named(TYPE_DEF, row)).map(|row| (TYPE_DEF as u32) << 24 | row))?;
    Some(Ty::Named { token, value_type: false })
}

/// `System` の組み込みの数値の型（TypeRef か TypeDef のトークン）。
pub(super) fn primitive(names: &Names, token: u32) -> Option<Ty> {
    use crate::debugger::metadata::{TYPE_DEF, TYPE_REF};
    let table = match (token >> 24) as usize {
        TYPE_REF => TYPE_REF,
        TYPE_DEF => TYPE_DEF,
        _ => return None,
    };
    let (md, row) = (names.md, token & 0x00FF_FFFF);
    if md.string(md.cell(table, row, 2)) != "System" {
        return None;
    }
    Some(match md.string(md.cell(table, row, 1)) {
        "Boolean" => Ty::Bool,
        "Char" => Ty::Char,
        "SByte" => Ty::I1,
        "Byte" => Ty::U1,
        "Int16" => Ty::I2,
        "UInt16" => Ty::U2,
        "Int32" => Ty::I4,
        "UInt32" => Ty::U4,
        "Int64" => Ty::I8,
        "UInt64" => Ty::U8,
        "Single" => Ty::R4,
        "Double" => Ty::R8,
        _ => return None,
    })
}
