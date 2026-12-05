//! 式木のラムダを C# のラムダに戻す（D-125）。
//!
//! C# のコンパイラは、`Expression<D>` を受ける所に渡したラムダを、`System.Linq.Expressions.Expression` の工場の呼び出しの
//! 組み立てにする（`ParameterExpression p = Expression.Parameter(typeof(T), "x"); … Expression.Lambda<D>(本体, new[] { p })`）。
//! メンバーは `ldtoken` と `MethodBase.GetMethodFromHandle` で渡すので、そのまま書くと C# にできない（`typeof([0x…])`）。
//! 制御構造を組んだあと、表示用のクラスを戻す前（`closures::lift`）に、次の順で戻す:
//!
//! 1. 同じブロックの直線の文の中で、組み立ての一時変数（1 回代入して 1 回読む、工場の呼び出しだけの値）と、要素ごとに代入する
//!    配列（`t = new Expression[2]; t[0] = a; t[1] = b;`）を畳む（Roslyn は評価スタックに値を積んだまま `stloc p` をするので、
//!    組み立ては一時変数に散る）。畳む値が読む変数を、間で書き換えるときは畳まない（引数の変数は使い回される）。
//! 2. `Expression.Lambda<D>(本体, 引数)` を `Expr::ExprLambda` にする。引数の変数は、`p = Expression.Parameter(…)` の代入ごとに
//!    新しい引数（使い回されるので、代入から次の代入まで）。本体は下の工場だけで組めるときだけ戻す（1 つでも知らない工場や
//!    形があれば、そのラムダは組み立てのまま）。
//! 3. 引数の変数が、もう `Expression.Parameter` の代入のほかに出てこなければ、その代入を消す。
//!
//! 捕まえた変数は `Expression.Field(Expression.Constant(d, typeof(DC)), f)`。`Constant(d)` を d そのものにして、ふつうの
//! フィールド `d.f` にする（`closures::lift` が捕まえた変数に戻す。戻せなくても `d.f` はコンパイルでき、同じ値）。手で書いた
//! `Expression.Constant(local)`（作るときに値を読む）をラムダにすると読む時が変わるので、定数はリテラル、箱詰めのリテラル、
//! コンパイラの作った型（表示用のクラス）の変数、`this` だけを受ける。
//!
//! 戻したラムダの本体には、書き方を戻す変換（`?.`、パターン、switch 式など。式木に書けない）を効かせない（`seal`）。

use super::ast::{BinOp, CmpOp, Expr, Stmt, StmtKind};
use super::names::Names;
use super::sig::Ty;
use crate::debugger::metadata::{FIELD, MEMBER_REF, METHOD_DEF, METHOD_SPEC, TYPE_DEF, TYPE_REF, TYPE_SPEC};
use std::collections::{HashMap, HashSet};

/// 式木のラムダを戻す。`locals` はローカル変数の型（表示用のクラスの変数を見分ける）。
pub fn lift(names: &Names, locals: &mut Vec<Ty>, body: &mut Vec<Stmt>) {
    let mut any = false;
    super::ast::visit_expressions(body, &mut |e| any |= is_factory(names, e, "Lambda"));
    if !any {
        return;
    }
    let mut lifter = Lifter { names, locals, next: 0, parameters: HashSet::new(), defaults: HashSet::new(), used_defaults: HashSet::new() };
    lifter.block(body);
    lifter.remove_parameter_setup(body);
    lifter.remove_unused_defaults(body);
}

/// 戻したラムダの本体を、書き換えのたどり方から閉じる（`Expr::ExprLambda::sealed`）。表示用のクラスを戻したあと、書き方を戻す
/// 変換の前に呼ぶ。
pub fn seal(body: &mut [Stmt]) {
    fn seal_expr(e: &mut Expr) {
        if let Expr::ExprLambda { body, sealed, .. } = e {
            seal_expr(body);
            *sealed = true;
            return;
        }
        e.for_each_child_mut(&mut |child| seal_expr(child));
    }
    super::ast::visit_mut(body, &mut |s| s.for_each_expression_mut(&mut |e| seal_expr(e)));
}

struct Lifter<'a> {
    names: &'a Names<'a>,
    locals: &'a mut Vec<Ty>,
    /// 次の引数の番号。
    next: u32,
    /// `Expression.Parameter` を入れたローカル変数。
    parameters: HashSet<u16>,
    /// いま既定値（`default(int?)`）が入っているローカル変数（Debug は `Expression.Constant(null, typeof(int?))` の null を
    /// ローカル変数に入れてから渡す）。
    defaults: HashSet<u16>,
    /// 式木の null に使った、既定値の変数（ほかで使わなければ、既定値の代入を消す）。
    used_defaults: HashSet<u16>,
}

/// 引数の変数の、いまの対応（ローカル変数 → 引数の番号と名前）。
type Bindings = HashMap<u16, (u32, String)>;

impl Lifter<'_> {
    fn block(&mut self, block: &mut Vec<Stmt>) {
        self.split_parameters(block);
        for stmt in block.iter_mut() {
            stmt.for_each_block_mut(&mut |inner| self.block(inner));
        }
        fold_builders(self.names, block);
        let mut bindings: Bindings = HashMap::new();
        self.defaults.clear();
        for stmt in block.iter_mut() {
            stmt.for_each_expression_mut(&mut |e| self.convert_in(e, &mut bindings));
            if let StmtKind::Assign(Expr::Local(local), value) = &stmt.kind {
                if matches!(value, Expr::Default(_)) {
                    self.defaults.insert(*local);
                } else {
                    self.defaults.remove(local);
                }
            }
            match &stmt.kind {
                StmtKind::Assign(Expr::Local(local), value) => {
                    if let Some(name) = parameter_name(self.names, value) {
                        let id = self.next;
                        self.next += 1;
                        bindings.insert(*local, (id, name));
                        self.parameters.insert(*local);
                    } else {
                        bindings.remove(local);
                    }
                }
                // 入れ子のブロックで代入した変数は、ここから先では対応を外す。
                _ => {
                    let mut assigned = Vec::new();
                    stmt.for_each_block(&mut |inner| {
                        super::ast::visit(inner, &mut |s| {
                            if let StmtKind::Assign(Expr::Local(l), _) = &s.kind {
                                assigned.push(*l);
                            }
                        })
                    });
                    for l in assigned {
                        bindings.remove(&l);
                    }
                }
            }
        }
    }

    /// 引数の変数を、`p = Expression.Parameter(…)` の代入ごとに別のローカル変数に分ける（Debug は 1 つの変数を、中のラムダの
    /// 引数にも次のラムダの引数にも使い回す。分けないと、外のラムダの組み立ての一時変数が読む変数を間で書き換えることになり、
    /// 畳めない）。読む所は、次の代入までの同じブロックの文（入れ子のブロックの中も）。入れ子のブロックでその変数に代入するなら、
    /// そこから先は分けない。
    fn split_parameters(&mut self, block: &mut [Stmt]) {
        let mut current: HashMap<u16, u16> = HashMap::new();
        let mut seen: HashSet<u16> = HashSet::new();
        for stmt in block.iter_mut() {
            let setup = match &stmt.kind {
                StmtKind::Assign(Expr::Local(p), value) if parameter_name(self.names, value).is_some() => Some(*p),
                _ => None,
            };
            // 入れ子のブロックで代入する変数は、ここから分けない。
            let mut nested = Vec::new();
            stmt.for_each_block(&mut |inner| {
                super::ast::visit(inner, &mut |s| {
                    if let StmtKind::Assign(Expr::Local(l), _) = &s.kind {
                        nested.push(*l);
                    }
                })
            });
            for l in &nested {
                current.remove(l);
            }
            // 読む所を、いまの変数に。
            let renames: Vec<(u16, u16)> = current.iter().filter(|(a, b)| a != b).map(|(a, b)| (*a, *b)).collect();
            if !renames.is_empty() {
                let rename = |e: &mut Expr| {
                    e.walk_mut(&mut |x| {
                        if let Expr::Local(l) = x {
                            if let Some((_, to)) = renames.iter().find(|(from, _)| from == l) {
                                *l = *to;
                            }
                        }
                    })
                };
                match &mut stmt.kind {
                    StmtKind::Assign(target, value) if setup.is_some() => {
                        let _ = target;
                        rename(value);
                    }
                    _ => {
                        stmt.for_each_expression_mut(&mut |e| rename(e));
                        stmt.for_each_block_mut(&mut |inner| super::ast::visit_mut(inner, &mut |s| s.for_each_expression_mut(&mut |e| rename(e))));
                    }
                }
            }
            match setup {
                Some(p) if seen.contains(&p) => {
                    let fresh = self.locals.len() as u16;
                    let ty = self.locals.get(p as usize).cloned().unwrap_or(Ty::Object);
                    self.locals.push(ty);
                    if let StmtKind::Assign(target, _) = &mut stmt.kind {
                        *target = Expr::Local(fresh);
                    }
                    current.insert(p, fresh);
                }
                Some(p) => {
                    seen.insert(p);
                    current.insert(p, p);
                }
                None => {
                    if let StmtKind::Assign(Expr::Local(l), _) = &stmt.kind {
                        current.remove(l);
                        seen.remove(l);
                    }
                }
            }
        }
    }

    /// 式の中の、いちばん外の `Expression.Lambda` を戻す（中のものは `lambda` が戻す）。
    fn convert_in(&mut self, e: &mut Expr, bindings: &mut Bindings) {
        if is_factory(self.names, e, "Lambda") {
            if let Some(lambda) = self.lambda(e, bindings) {
                *e = lambda;
                return;
            }
        }
        e.for_each_child_mut(&mut |child| self.convert_in(child, bindings));
    }

    /// `Expression.Lambda<D>(本体, new ParameterExpression[] { … })` を `ExprLambda` に。
    fn lambda(&mut self, e: &Expr, bindings: &mut Bindings) -> Option<Expr> {
        let Expr::Call { method, target: None, args, .. } = e else { return None };
        let [body, parameters] = args.as_slice() else { return None };
        let mut list = Vec::new();
        // 本体の中で引数を作る形（Release の `dup; stloc p`）を先に結び付ける。
        let mut local = bindings.clone();
        self.bind_inline(body, &mut local);
        for p in elements(self.names, parameters)? {
            let p = match p {
                Expr::Assign(target, value) => {
                    if let (Expr::Local(l), Some(name)) = (&*target, parameter_name(self.names, &value)) {
                        let id = self.next;
                        self.next += 1;
                        local.insert(*l, (id, name));
                        self.parameters.insert(*l);
                    }
                    *target
                }
                other => other,
            };
            let Expr::Local(l) = p else { return None };
            list.push(local.get(&l)?.clone());
        }
        let converted = self.tree(body, &local)?;
        // 一時変数が残れば戻さない（本体は書き換えのたどり方が降りないので、一時変数を畳む変換と食い違う）。
        let mut temp = false;
        converted.walk(&mut |x| temp |= matches!(x, Expr::Temp(_)));
        if temp {
            return None;
        }
        Some(Expr::ExprLambda { parameters: list, body: converted.boxed(), lambda: *method, sealed: false })
    }

    /// 本体の中の `p = Expression.Parameter(…)`（式の中の代入）を、引数として結び付ける。
    fn bind_inline(&mut self, e: &Expr, bindings: &mut Bindings) {
        e.walk(&mut |x| {
            if let Expr::Assign(target, value) = x {
                if let (Expr::Local(l), Some(name)) = (&**target, parameter_name(self.names, value)) {
                    let id = self.next;
                    self.next += 1;
                    bindings.insert(*l, (id, name));
                    self.parameters.insert(*l);
                }
            }
        });
    }

    /// 式木の組み立て `e` を、C# の式に。組めなければ `None`。
    fn tree(&mut self, e: &Expr, bindings: &Bindings) -> Option<Expr> {
        match e {
            Expr::Local(l) => {
                let (id, name) = bindings.get(l)?;
                return Some(Expr::LambdaParameter { id: *id, name: name.clone() });
            }
            Expr::Assign(target, value) if parameter_name(self.names, value).is_some() => {
                let Expr::Local(l) = &**target else { return None };
                let (id, name) = bindings.get(l)?;
                return Some(Expr::LambdaParameter { id: *id, name: name.clone() });
            }
            _ => {}
        }
        let Expr::Call { method, target: None, args, .. } = e else { return None };
        let (owner, name) = member(self.names, *method)?;
        if owner != ("System.Linq.Expressions", "Expression") {
            return None;
        }
        let args: Vec<Expr> = args.iter().map(|a| normalize_type(self.names, a)).collect();
        let args = &args;
        self.tree_inner(name, args, bindings, e)
    }

    fn tree_inner(&mut self, name: &str, args: &[Expr], bindings: &Bindings, e: &Expr) -> Option<Expr> {
        let compare = |op: CmpOp| Some(op);
        let cmp = match name {
            "Equal" => compare(CmpOp::Eq),
            "NotEqual" => compare(CmpOp::Ne),
            "LessThan" => compare(CmpOp::Lt),
            "LessThanOrEqual" => compare(CmpOp::Le),
            "GreaterThan" => compare(CmpOp::Gt),
            "GreaterThanOrEqual" => compare(CmpOp::Ge),
            _ => None,
        };
        let binary = match name {
            "Add" => Some((BinOp::Add, false)),
            "Subtract" => Some((BinOp::Sub, false)),
            "Multiply" => Some((BinOp::Mul, false)),
            "AddChecked" => Some((BinOp::Add, true)),
            "SubtractChecked" => Some((BinOp::Sub, true)),
            "MultiplyChecked" => Some((BinOp::Mul, true)),
            "Divide" => Some((BinOp::Div, false)),
            "Modulo" => Some((BinOp::Rem, false)),
            "And" => Some((BinOp::And, false)),
            "Or" => Some((BinOp::Or, false)),
            "ExclusiveOr" => Some((BinOp::Xor, false)),
            "LeftShift" => Some((BinOp::Shl, false)),
            "RightShift" => Some((BinOp::Shr, false)),
            _ => None,
        };
        // 二項の工場は `(a, b)` か `(a, b, liftToNull, method)`（演算子のメソッドは、C# が同じものを選ぶ）。
        if cmp.is_some() || binary.is_some() || matches!(name, "AndAlso" | "OrElse" | "Coalesce") {
            if !matches!(args.len(), 2..=4) {
                return None;
            }
            let a = self.tree(&args[0], bindings)?.boxed();
            let b = self.tree(&args[1], bindings)?.boxed();
            return Some(match (cmp, binary, name) {
                (Some(op), _, _) => Expr::Compare(op, a, b),
                (_, Some((op, true)), _) => Expr::Checked(op, a, b),
                (_, Some((op, false)), _) => Expr::Binary(op, a, b),
                (_, _, "AndAlso") => Expr::AndAlso(a, b),
                (_, _, "OrElse") => Expr::OrElse(a, b),
                _ => Expr::Coalesce(a, b),
            });
        }
        match (name, args) {
            ("Constant", [value]) | ("Constant", [value, Expr::TypeOf(_)]) => self.constant(value),
            ("Parameter", _) => None,
            ("Field", [target, field]) => {
                let token = field_of(self.names, field)?;
                if *target == Expr::Null && has_declaring_type(field) && (token >> 24) as usize == FIELD {
                    return None;
                }
                let target = self.instance(target, bindings, token)?;
                Some(Expr::Field { target, token })
            }
            ("Property", [target, getter]) => {
                let token = method_of(self.names, getter)?;
                if *target == Expr::Null && has_declaring_type(getter) && (token >> 24) as usize == METHOD_DEF {
                    return None;
                }
                let target = self.instance(target, bindings, token)?;
                Some(Expr::Property { target, method: token, args: Vec::new() })
            }
            ("Call", _) => {
                let at = args.iter().position(|a| method_of(self.names, a).is_some())?;
                let token = method_of(self.names, &args[at])?;
                // 型のハンドルつきの MethodDef（ジェネリックな自分の型の静的メソッド）は型引数を書けない。MemberRef は持ち主が
                // 実体化した型なので、そのまま書ける。演算子のメソッド（C# 14 の配列からスパンへの `op_Implicit`）は、C# では
                // 呼べず、キャストにすると ref 構造体を式木に入れることになるので戻さない。
                if (at == 0 || args[0] == Expr::Null) && has_declaring_type(&args[at]) && (token >> 24) as usize == METHOD_DEF {
                    return None;
                }
                if let Some((owner, n)) = member(self.names, token).filter(|(_, n)| n.starts_with("op_")) {
                    // C# 14 の、配列からスパンへの暗黙の変換。引数の所に配列を書けば、同じ変換になる。
                    let from_array = self.names.method_sig(token).is_some_and(|s| matches!(s.params.as_slice(), [Ty::SzArray(_)]));
                    let span = matches!(owner, ("System", "ReadOnlySpan`1" | "Span`1"));
                    let value = match &args[at + 1..] {
                        [single] => elements(self.names, single).unwrap_or_else(|| vec![single.clone()]),
                        _ => return None,
                    };
                    return match value.as_slice() {
                        [value] if n == "op_Implicit" && span && from_array => self.tree(value, bindings),
                        _ => None,
                    };
                }
                let target = match at {
                    0 => None,
                    1 => self.instance(&args[0], bindings, token)?,
                    _ => return None,
                };
                let rest = &args[at + 1..];
                let values: Vec<Expr> = match rest {
                    [single] => match elements(self.names, single) {
                        Some(list) => list,
                        None => vec![single.clone()],
                    },
                    other => other.to_vec(),
                };
                let mut converted = Vec::with_capacity(values.len());
                for v in &values {
                    converted.push(self.tree(v, bindings)?);
                }
                // インデクサーの読み出し（`get_Item` は C# で直接呼べない。CS0571）。
                if target.is_some() && !converted.is_empty() && member(self.names, token).is_some_and(|(_, n)| n == "get_Item") {
                    return Some(Expr::Property { target, method: token, args: converted });
                }
                Some(Expr::Call { method: token, virtual_call: target.is_some(), target, args: converted })
            }
            ("Not", [value]) => Some(Expr::Not(self.tree(value, bindings)?.boxed())),
            ("OnesComplement", [value]) => Some(Expr::BitNot(self.tree(value, bindings)?.boxed())),
            ("Negate", [value]) => Some(Expr::Neg(self.tree(value, bindings)?.boxed())),
            ("Convert", [value, Expr::TypeOf(ty)]) | ("Convert", [value, Expr::TypeOf(ty), _]) => Some(Expr::Cast { ty: *ty, value: self.tree(value, bindings)?.boxed() }),
            ("TypeAs", [value, Expr::TypeOf(ty)]) => Some(Expr::As { ty: *ty, value: self.tree(value, bindings)?.boxed() }),
            ("Condition", [test, a, b]) | ("Condition", [test, a, b, Expr::TypeOf(_)]) => Some(Expr::Conditional(self.tree(test, bindings)?.boxed(), self.tree(a, bindings)?.boxed(), self.tree(b, bindings)?.boxed())),
            ("ArrayIndex", [array, index]) => Some(Expr::Element { array: self.tree(array, bindings)?.boxed(), index: self.tree(index, bindings)?.boxed() }),
            ("NewArrayInit", [Expr::TypeOf(element), list]) => {
                let mut values = Vec::new();
                for v in elements(self.names, list)? {
                    values.push(self.tree(&v, bindings)?);
                }
                Some(Expr::ArrayInit { element: *element, values })
            }
            ("NewArrayBounds", [Expr::TypeOf(element), list]) => match elements(self.names, list)?.as_slice() {
                [size] => Some(Expr::NewArray { element: *element, size: self.tree(size, bindings)?.boxed() }),
                _ => None,
            },
            ("ArrayLength", [array]) => Some(Expr::Length(self.tree(array, bindings)?.boxed())),
            // 引数の無いコンストラクターは `Expression.New(typeof(T))`。そのコンストラクターのトークンを探す。
            // このモジュールにコンストラクターのトークンが無ければ（ほかのアセンブリの型を式木の中だけで作る）、型で書く。
            ("New", [Expr::TypeOf(ty)]) => Some(match default_constructor(self.names, *ty) {
                Some(method) => Expr::New { method, args: Vec::new() },
                None => Expr::NewOf { ty: *ty, args: Vec::new() },
            }),
            ("New", [ctor, rest @ ..]) if rest.len() <= 2 => {
                let token = method_of(self.names, ctor)?;
                let values = match rest.first() {
                    Some(list) => elements(self.names, list)?,
                    None => Vec::new(),
                };
                let mut converted = Vec::with_capacity(values.len());
                for v in &values {
                    converted.push(self.tree(v, bindings)?);
                }
                // 2 引数の `GetMethodFromHandle`（実体化したジェネリックな型のコンストラクター。匿名型も）は、型で書く。3 つ目の
                // 引数（匿名型のメンバーの並び）は、型から決まるので書かない。
                match declaring_type_of(ctor) {
                    Some(ty) => Some(Expr::NewOf { ty, args: converted }),
                    None => Some(Expr::New { method: token, args: converted }),
                }
            }
            ("MemberInit", [new, bindings_list]) => {
                let created = self.tree(new, bindings)?;
                let mut members = Vec::new();
                for binding in elements(self.names, bindings_list)? {
                    let Expr::Call { method, target: None, args, .. } = &binding else { return None };
                    if member(self.names, *method)? != (("System.Linq.Expressions", "Expression"), "Bind") {
                        return None;
                    }
                    let [which, value] = args.as_slice() else { return None };
                    let member_name = if let Some(setter) = method_of(self.names, which) { member(self.names, setter)?.1.strip_prefix("set_")?.to_string() } else { field_name(self.names, field_of(self.names, which)?)? };
                    members.push((super::names::ident(&member_name), self.tree(value, bindings)?));
                }
                Some(Expr::Initializer { new: created.boxed(), collection: Vec::new(), members })
            }
            ("ListInit", [new, inits]) => {
                let created = self.tree(new, bindings)?;
                let mut collection = Vec::new();
                for init in elements(self.names, inits)? {
                    let Expr::Call { method, target: None, args, .. } = &init else { return None };
                    if member(self.names, *method)? != (("System.Linq.Expressions", "Expression"), "ElementInit") {
                        return None;
                    }
                    let [_, rest @ ..] = args.as_slice() else { return None };
                    let values: Vec<Expr> = match rest {
                        [single] => elements(self.names, single).unwrap_or_else(|| vec![single.clone()]),
                        other => other.to_vec(),
                    };
                    let mut converted = Vec::with_capacity(values.len());
                    for v in &values {
                        converted.push(self.tree(v, bindings)?);
                    }
                    collection.push(converted);
                }
                Some(Expr::Initializer { new: created.boxed(), collection, members: Vec::new() })
            }
            ("Quote", [inner]) => self.lambda_inner(inner, bindings),
            ("Lambda", _) => self.lambda_inner(e, bindings),
            _ => None,
        }
    }

    fn lambda_inner(&mut self, e: &Expr, bindings: &Bindings) -> Option<Expr> {
        let mut local = bindings.clone();
        self.lambda(e, &mut local)
    }

    /// メンバーの受け手: `null` なら静的、そのほかは組み立て。
    fn instance(&mut self, target: &Expr, bindings: &Bindings, _member: u32) -> Option<Option<Box<Expr>>> {
        match target {
            Expr::Null => Some(None),
            other => Some(Some(self.tree(other, bindings)?.boxed())),
        }
    }

    /// `Expression.Constant(value[, typeof(T)])` の値。リテラル、箱詰めのリテラル、表示用のクラスの変数と `this` だけ。
    fn constant(&mut self, value: &Expr) -> Option<Expr> {
        let default_local = match value {
            Expr::Local(l) => Some(*l),
            Expr::Box { value: inner, .. } => match **inner {
                Expr::Local(l) => Some(l),
                _ => None,
            },
            _ => None,
        };
        if let Some(l) = default_local.filter(|l| self.defaults.contains(l)) {
            self.used_defaults.insert(l);
            return Some(Expr::Null);
        }
        let names = self.names;
        match value {
            Expr::Int(_) | Expr::Long(_) | Expr::Float(_) | Expr::Double(_) | Expr::Str(_) | Expr::Null | Expr::Bool(_) | Expr::Char(_) | Expr::Literal(_) => Some(value.clone()),
            Expr::TypeOf(_) => Some(value.clone()),
            // decimal の定数（箱に入れたものも）。
            Expr::New { .. } if is_decimal_constant(names, value) => Some(value.clone()),
            Expr::Box { value: inner, .. } if is_decimal_constant(names, inner) => Some((**inner).clone()),
            // 既定値の Nullable を箱に入れたもの（`(object)int2` の int2 が `default(int?)`）は null。
            Expr::Box { value: inner, .. } if matches!(**inner, Expr::Default(_)) || matches!(**inner, Expr::Local(l) if self.defaults.contains(&l)) => Some(Expr::Null),
            Expr::Box { ty, value: inner } => {
                let literal = matches!(**inner, Expr::Int(_) | Expr::Long(_) | Expr::Float(_) | Expr::Double(_) | Expr::Bool(_) | Expr::Char(_));
                if !literal {
                    return None;
                }
                let system = |n: &str| names.is_system_generic(*ty, n);
                Some(match (&**inner, ty) {
                    (Expr::Int(n), _) if system("Boolean") => Expr::Bool(*n != 0),
                    (Expr::Int(n), _) if system("Char") => Expr::Char(*n as u16),
                    (Expr::Int(_), _) if ["Int32", "Int16", "SByte", "Byte", "UInt16"].iter().any(|n| system(n)) => (**inner).clone(),
                    (Expr::Int(_) | Expr::Long(_), _) if ["UInt32", "UInt64", "Int64"].iter().any(|n| system(n)) => Expr::Cast { ty: *ty, value: inner.clone() },
                    (Expr::Int(_) | Expr::Long(_), _) => Expr::Cast { ty: *ty, value: inner.clone() },
                    _ => (**inner).clone(),
                })
            }
            // 表示用のクラス（捕まえた変数の入れ物）と `this`。既定値を入れた変数は、その既定値（null）。
            Expr::Arg(0) => Some(Expr::Arg(0)),
            Expr::Local(l) if self.defaults.contains(l) => Some(Expr::Null),
            Expr::Local(l) if self.locals.get(*l as usize).is_some_and(|ty| is_display_class(names, ty)) => Some(value.clone()),
            Expr::Field { token, .. } if field_type_is_display_class(names, *token) => Some(value.clone()),
            _ => None,
        }
    }

    /// 式木の null に使った既定値の変数が、もう既定値の代入のほかに出てこなければ、その代入を消す。
    fn remove_unused_defaults(&self, body: &mut Vec<Stmt>) {
        for &local in &self.used_defaults {
            let target = Expr::Local(local);
            let mut other = 0usize;
            super::ast::visit(body, &mut |s| {
                let setup = matches!(&s.kind, StmtKind::Assign(Expr::Local(l), Expr::Default(_)) if *l == local);
                s.for_each_expression(&mut |e| e.walk(&mut |x| other += (*x == target) as usize));
                if setup {
                    other -= 1;
                }
            });
            if other == 0 {
                remove_where(body, &|s| matches!(&s.kind, StmtKind::Assign(Expr::Local(l), Expr::Default(_)) if *l == local));
            }
        }
    }

    /// 引数の変数（`p = Expression.Parameter(…)`）の代入が、もうほかに使われていなければ消す。
    fn remove_parameter_setup(&self, body: &mut Vec<Stmt>) {
        for &local in &self.parameters {
            let target = Expr::Local(local);
            let mut other = 0usize;
            super::ast::visit(body, &mut |s| {
                let setup = matches!(&s.kind, StmtKind::Assign(Expr::Local(l), value) if *l == local && parameter_name(self.names, value).is_some());
                s.for_each_expression(&mut |e| {
                    e.walk(&mut |x| {
                        if *x == target {
                            other += 1;
                        }
                    })
                });
                if setup {
                    other -= 1;
                }
            });
            if other == 0 {
                remove_setup(self.names, body, local);
            }
        }
    }
}

fn remove_setup(names: &Names, block: &mut Vec<Stmt>, local: u16) {
    remove_where(block, &|s| matches!(&s.kind, StmtKind::Assign(Expr::Local(l), value) if *l == local && parameter_name(names, value).is_some()));
}

/// `remove` に当たる文を消す（入れ子のブロックも）。系列点は次の文にまとめる（無ければ前の文）。
fn remove_where(block: &mut Vec<Stmt>, remove: &dyn Fn(&Stmt) -> bool) {
    let mut i = 0;
    while i < block.len() {
        if remove(&block[i]) {
            let removed = block.remove(i);
            // 系列点は次の文にまとめる（無ければ前の文）。
            if let Some(next) = block.get_mut(i) {
                next.absorb(&removed);
            } else if let Some(previous) = i.checked_sub(1).and_then(|p| block.get_mut(p)) {
                previous.absorb(&removed);
            }
            continue;
        }
        block[i].for_each_block_mut(&mut |inner| remove_where(inner, remove));
        i += 1;
    }
}

/// 同じブロックの直線の文の中で、組み立ての一時変数と、要素ごとに代入する配列を畳む（変わらなくなるまで）。
fn fold_builders(names: &Names, block: &mut Vec<Stmt>) {
    loop {
        let mut changed = false;
        // 要素ごとの配列: `t = new T[n]; t[0] = a; …; t[n-1] = z;`（間に、組み立ての一時変数の代入があってもよい）。
        let mut i = 0;
        while i < block.len() {
            if let Some((end, values)) = array_at(names, block, i) {
                let StmtKind::Assign(target, Expr::NewArray { element, .. }) = &block[i].kind else { unreachable!() };
                let (target, element) = (target.clone(), *element);
                let mut stmt = Stmt::new(StmtKind::Assign(target.clone(), Expr::ArrayInit { element, values }), block[i].il);
                let mut kept = Vec::new();
                for (k, s) in block[i..=end].iter().enumerate() {
                    let store = matches!(&s.kind, StmtKind::Assign(Expr::Element { array, .. }, _) if **array == target);
                    if k == 0 || store {
                        stmt.absorb(s);
                    } else {
                        kept.push(s.clone());
                    }
                }
                let mut replacement = kept;
                replacement.push(stmt);
                block.splice(i..=end, replacement);
                changed = true;
            }
            i += 1;
        }
        // 1 回代入して 1 回読む、組み立ての一時変数。
        let counts = temp_counts(block);
        // 既定値しか代入しない変数（Debug は、式木の null に使う Nullable の変数に何度も `default` を入れ直す）。代入し直しても
        // 値は変わらないので、畳むのを止めない。
        let mut assigned_other: HashSet<u16> = HashSet::new();
        let mut assigned_default: HashSet<u16> = HashSet::new();
        super::ast::visit(block, &mut |s| {
            if let StmtKind::Assign(Expr::Local(l), value) = &s.kind {
                if matches!(value, Expr::Default(_)) {
                    assigned_default.insert(*l);
                } else {
                    assigned_other.insert(*l);
                }
            }
        });
        let default_only: Vec<Expr> = assigned_default.difference(&assigned_other).map(|l| Expr::Local(*l)).collect();
        let mut i = 0;
        while i < block.len() {
            let StmtKind::Assign(Expr::Temp(t), value) = &block[i].kind else {
                i += 1;
                continue;
            };
            let (t, value) = (*t, value.clone());
            if counts.get(&t) != Some(&2) || !is_builder(names, &value) {
                i += 1;
                continue;
            }
            let reads: Vec<Expr> = read_variables(&value).into_iter().filter(|v| !default_only.contains(v)).collect();
            let mut j = i + 1;
            let mut found = None;
            while j < block.len() {
                let mut mentions = false;
                block[j].for_each_expression(&mut |e| e.walk(&mut |x| mentions |= *x == Expr::Temp(t)));
                let mut nested = false;
                block[j].for_each_block(&mut |_| nested = true);
                // if の条件は、入れ子のブロックより前に 1 回だけ評価する（一時変数を読むのは 1 か所で、それが条件）。
                if mentions && (!nested || matches!(block[j].kind, StmtKind::If { .. })) {
                    found = Some(j);
                    break;
                }
                // 間の文: 入れ子のブロックが無く、値が読む変数を書き換えない。
                if nested || mentions || assigns_any(&block[j], &reads) {
                    break;
                }
                j += 1;
            }
            let Some(j) = found else {
                i += 1;
                continue;
            };
            let mut replaced = false;
            block[j].for_each_expression_mut(&mut |e| {
                e.walk_mut(&mut |x| {
                    if !replaced && *x == Expr::Temp(t) {
                        *x = value.clone();
                        replaced = true;
                    }
                })
            });
            let removed = block.remove(i);
            block[j - 1].absorb(&removed);
            changed = true;
        }
        if !changed {
            return;
        }
    }
}

/// `block[i]` が `t = new T[n]` で、そのあと `t[0]`…`t[n-1]` への代入が順に続く（間は組み立ての一時変数の代入だけ）なら、
/// 最後の代入の位置と値の並び。
fn array_at(names: &Names, block: &[Stmt], i: usize) -> Option<(usize, Vec<Expr>)> {
    let StmtKind::Assign(target @ Expr::Temp(_), Expr::NewArray { size, element }) = &block[i].kind else { return None };
    let _ = element;
    let Expr::Int(count) = **size else { return None };
    let count = usize::try_from(count).ok().filter(|&c| c > 0)?;
    let mut values = Vec::with_capacity(count);
    let mut j = i + 1;
    while values.len() < count {
        let stmt = block.get(j)?;
        match &stmt.kind {
            StmtKind::Assign(Expr::Element { array, index }, value) if **array == *target => {
                if **index != Expr::Int(values.len() as i64) || mentions(value, target) {
                    return None;
                }
                values.push(value.clone());
            }
            StmtKind::Assign(Expr::Temp(_), value) if is_builder(names, value) && !mentions(value, target) => {}
            // 中のラムダの引数（`p2 = Expression.Parameter(…)`。外のラムダの組み立ての途中で作る）と、Debug の Nullable の既定値の
            // 変数（`guid2 = default(Guid?)`。式木の null に使う）。
            StmtKind::Assign(Expr::Local(_), value) if parameter_name(names, value).is_some() || matches!(value, Expr::Default(_)) => {}
            _ => return None,
        }
        j += 1;
    }
    Some((j - 1, values))
}

fn mentions(e: &Expr, target: &Expr) -> bool {
    let mut found = false;
    e.walk(&mut |x| found |= x == target);
    found
}

/// ブロックの中の一時変数ごとの出てくる数（代入先を含む。入れ子のブロックも）。
fn temp_counts(block: &[Stmt]) -> HashMap<u32, usize> {
    let mut counts = HashMap::new();
    super::ast::visit(block, &mut |s| {
        s.for_each_expression(&mut |e| {
            e.walk(&mut |x| {
                if let Expr::Temp(t) = x {
                    *counts.entry(*t).or_insert(0) += 1;
                }
            })
        })
    });
    counts
}

/// 値が読むローカル変数と引数。
fn read_variables(e: &Expr) -> Vec<Expr> {
    let mut out = Vec::new();
    e.walk(&mut |x| {
        if matches!(x, Expr::Local(_) | Expr::Arg(_) | Expr::Temp(_)) && !out.contains(x) {
            out.push(x.clone());
        }
    });
    out
}

/// 文が、`variables` のどれかに代入するか（式の中の代入も）。
fn assigns_any(stmt: &Stmt, variables: &[Expr]) -> bool {
    if let StmtKind::Assign(target, _) = &stmt.kind {
        if variables.contains(target) {
            return true;
        }
    }
    let mut found = false;
    stmt.for_each_expression(&mut |e| {
        e.walk(&mut |x| {
            if let Expr::Assign(target, _) = x {
                found |= variables.contains(target);
            }
        })
    });
    found
}

/// 組み立ての値（工場、メンバーのハンドル、リテラル、変数を読むだけ）か。動かしても動きが変わらない。
fn is_builder(names: &Names, e: &Expr) -> bool {
    let mut ok = true;
    e.walk(&mut |x| {
        ok &= match x {
            Expr::Call { method, target: None, .. } => match member(names, *method) {
                Some((("System.Linq.Expressions", "Expression"), _)) => true,
                Some((("System.Reflection", "MethodBase"), "GetMethodFromHandle")) | Some((("System.Reflection", "FieldInfo"), "GetFieldFromHandle")) => true,
                Some((("System", "Type"), "GetTypeFromHandle")) | Some((("System", "Array"), "Empty")) => true,
                _ => false,
            },
            // decimal の定数（`new decimal(2)` は `2m` と書く）。
            Expr::New { .. } if is_decimal_constant(names, x) => true,
            Expr::Call { .. } | Expr::New { .. } | Expr::Property { .. } | Expr::Assign(..) | Expr::NewDelegate { .. } | Expr::Await { .. } | Expr::Element { .. } => false,
            _ => true,
        };
    });
    ok
}

/// `Expression.<name>(…)` の呼び出しか。
fn is_factory(names: &Names, e: &Expr, name: &str) -> bool {
    matches!(e, Expr::Call { method, target: None, .. } if member(names, *method).is_some_and(|(owner, n)| owner == ("System.Linq.Expressions", "Expression") && n == name))
}

/// `Expression.Parameter(typeof(T), "name")` なら、その名前。
fn parameter_name(names: &Names, e: &Expr) -> Option<String> {
    let Expr::Call { method, target: None, args, .. } = e else { return None };
    if member(names, *method)? != (("System.Linq.Expressions", "Expression"), "Parameter") {
        return None;
    }
    match args.as_slice() {
        [ty, Expr::Str(name)] if matches!(normalize_type(names, ty), Expr::TypeOf(_)) => Some(name.clone()),
        _ => None,
    }
}

/// `Type.GetTypeFromHandle(ldtoken T)`（`typeof(T)` が畳まれずに残った形。コンストラクターの中など）を `typeof(T)` に。
fn normalize_type(names: &Names, e: &Expr) -> Expr {
    if let Expr::Call { method, target: None, args, .. } = e {
        if let [Expr::Token(ty)] = args.as_slice() {
            if member(names, *method) == Some((("System", "Type"), "GetTypeFromHandle")) {
                return Expr::TypeOf(*ty);
            }
        }
    }
    e.clone()
}

/// 配列の組み立て（`new T[] { … }`）か `Array.Empty<T>()` の要素。
fn elements(names: &Names, e: &Expr) -> Option<Vec<Expr>> {
    match e {
        Expr::ArrayInit { values, .. } => Some(values.clone()),
        Expr::Call { method, target: None, args, .. } if args.is_empty() && member(names, *method)? == (("System", "Array"), "Empty") => Some(Vec::new()),
        _ => None,
    }
}

/// `(MethodInfo)MethodBase.GetMethodFromHandle(ldtoken m[, ldtoken T])` の m。
fn method_of(names: &Names, e: &Expr) -> Option<u32> {
    let e = strip_cast(e);
    let Expr::Call { method, target: None, args, .. } = e else { return None };
    if member(names, *method)? != (("System.Reflection", "MethodBase"), "GetMethodFromHandle") {
        return None;
    }
    match args.as_slice() {
        [Expr::Token(m)] | [Expr::Token(m), Expr::Token(_)] if matches!((*m >> 24) as usize, METHOD_DEF | MEMBER_REF | METHOD_SPEC) => Some(*m),
        _ => None,
    }
}

/// `FieldInfo.GetFieldFromHandle(ldtoken f[, ldtoken T])` の f。2 引数（ジェネリックな型のフィールド）は、型引数を書けないので
/// 静的なものを戻せない。インスタンスのフィールドは名前だけで書くのでよい。
fn field_of(names: &Names, e: &Expr) -> Option<u32> {
    let e = strip_cast(e);
    let Expr::Call { method, target: None, args, .. } = e else { return None };
    if member(names, *method)? != (("System.Reflection", "FieldInfo"), "GetFieldFromHandle") {
        return None;
    }
    match args.as_slice() {
        [Expr::Token(f)] | [Expr::Token(f), Expr::Token(_)] if matches!((*f >> 24) as usize, FIELD | MEMBER_REF) => Some(*f),
        _ => None,
    }
}

/// `GetMethodFromHandle(m, typeof(T).TypeHandle)` の T。
fn declaring_type_of(e: &Expr) -> Option<u32> {
    match strip_cast(e) {
        Expr::Call { args, .. } => match args.as_slice() {
            [Expr::Token(_), Expr::Token(ty)] => Some(*ty),
            _ => None,
        },
        _ => None,
    }
}

/// `GetMethodFromHandle` の 2 引数の形（宣言している型を渡す）か。
fn has_declaring_type(e: &Expr) -> bool {
    matches!(strip_cast(e), Expr::Call { args, .. } if args.len() == 2)
}

fn strip_cast(e: &Expr) -> &Expr {
    match e {
        Expr::Cast { value, .. } => strip_cast(value),
        other => other,
    }
}

fn field_name(names: &Names, token: u32) -> Option<String> {
    let md = names.md;
    let row = token & 0x00FF_FFFF;
    match (token >> 24) as usize {
        FIELD => Some(md.string(md.cell(FIELD, row, 1)).to_string()),
        MEMBER_REF => Some(md.string(md.cell(MEMBER_REF, row, 1)).to_string()),
        _ => None,
    }
}

/// メソッドのトークン（MethodDef、MemberRef、MethodSpec）の、持ち主の型の（名前空間、名前）とメソッドの名前。
fn member<'a>(names: &Names<'a>, token: u32) -> Option<((&'a str, &'a str), &'a str)> {
    let md = names.md;
    let row = token & 0x00FF_FFFF;
    match (token >> 24) as usize {
        METHOD_DEF => {
            let owner = md.declaring_type(row)?;
            Some(((md.string(md.cell(TYPE_DEF, owner, 2)), md.string(md.cell(TYPE_DEF, owner, 1))), md.string(md.cell(METHOD_DEF, row, 3))))
        }
        MEMBER_REF => {
            let parent = md.cell(MEMBER_REF, row, 0);
            let name = md.string(md.cell(MEMBER_REF, row, 1));
            let named = |token: u32| -> Option<(&'a str, &'a str)> {
                let r = token & 0x00FF_FFFF;
                match (token >> 24) as usize {
                    TYPE_DEF => Some((md.string(md.cell(TYPE_DEF, r, 2)), md.string(md.cell(TYPE_DEF, r, 1)))),
                    TYPE_REF => Some((md.string(md.cell(TYPE_REF, r, 2)), md.string(md.cell(TYPE_REF, r, 1)))),
                    _ => None,
                }
            };
            let owner = match parent & 7 {
                0 => named((TYPE_DEF as u32) << 24 | parent >> 3)?,
                1 => named((TYPE_REF as u32) << 24 | parent >> 3)?,
                // 実体化したジェネリックな型（`ReadOnlySpan<Guid>`）は、元の型で。
                4 => match md.blob(md.cell(TYPE_SPEC, parent >> 3, 0)).ok().and_then(|b| super::sig::type_spec(b).ok())? {
                    Ty::Generic { token, .. } => named(token)?,
                    _ => return None,
                },
                _ => return None,
            };
            Some((owner, name))
        }
        METHOD_SPEC => {
            let coded = md.cell(METHOD_SPEC, row, 0);
            let method = if coded & 1 == 0 { (METHOD_DEF as u32) << 24 | coded >> 1 } else { (MEMBER_REF as u32) << 24 | coded >> 1 };
            member(names, method)
        }
        _ => None,
    }
}

/// 型が、表示用のクラス（`<>c__DisplayClass…`）か。
fn is_display_class(names: &Names, ty: &Ty) -> bool {
    match ty.unmodified() {
        Ty::Named { token, .. } | Ty::Generic { token, .. } if (*token >> 24) as usize == TYPE_DEF => names.md.string(names.md.cell(TYPE_DEF, *token & 0x00FF_FFFF, 1)).starts_with("<>c__DisplayClass"),
        _ => false,
    }
}

/// フィールドの型が表示用のクラスか（入れ子の表示用のクラスの鎖 `CS$<>8__locals1`）。
fn field_type_is_display_class(names: &Names, token: u32) -> bool {
    super::build::field_type(names, token).is_some_and(|ty| is_display_class(names, &ty))
}

/// 型（TypeDef、TypeRef、TypeSpec のトークン）の、引数の無いコンストラクターのトークン。このモジュールの型なら MethodDef、
/// ほかの型なら、このモジュールにある MemberRef（`new T()` をどこかで呼んでいれば）。
fn default_constructor(names: &Names, ty: u32) -> Option<u32> {
    let md = names.md;
    let row = ty & 0x00FF_FFFF;
    let no_parameters = |token: u32| names.method_sig(token).is_some_and(|sig| sig.params.is_empty() && sig.has_this);
    if (ty >> 24) as usize == TYPE_DEF {
        return md.method_rows_named(row, ".ctor").into_iter().map(|r| (METHOD_DEF as u32) << 24 | r).find(|&t| no_parameters(t));
    }
    let tag = match (ty >> 24) as usize {
        TYPE_REF => 1,
        TYPE_SPEC => 4,
        _ => return None,
    };
    (1..=md.rows(MEMBER_REF)).map(|r| (MEMBER_REF as u32) << 24 | r).find(|&t| {
        let r = t & 0x00FF_FFFF;
        md.cell(MEMBER_REF, r, 0) == (row << 3 | tag) && md.string(md.cell(MEMBER_REF, r, 1)) == ".ctor" && no_parameters(t)
    })
}

/// `new decimal(リテラル, …)`（decimal の定数）か。
fn is_decimal_constant(names: &Names, e: &Expr) -> bool {
    let Expr::New { method, args } = e else { return false };
    member(names, *method) == Some((("System", "Decimal"), ".ctor")) && args.iter().all(|a| matches!(a, Expr::Int(_) | Expr::Long(_) | Expr::Bool(_)))
}
