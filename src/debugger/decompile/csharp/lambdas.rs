//! ラムダのメソッドを、式の中に書く（`x => x * 3`、文が 2 つ以上なら複数の行の `x => { … }`）。表示用のクラスを戻した
//! ラムダ（`closures.rs`）もここで書く。入れたラムダの系列点は、式 1 つなら外の文の行に、複数の行なら本体の行に打つ
//! （本体の前に目印 `MARK` を埋め、メソッドを書き終えてから `resolve_lambdas` で置き直す）。

use super::*;
use crate::debugger::decompile::ast::visit_expressions;
/// 書いている文の中に入れたラムダ 1 つ: メソッドの行、系列点、ローカル変数の名前。
pub(super) struct PendingLambda {
    pub(super) row: u32,
    /// 式 1 つのラムダの系列点の IL オフセット（文の行に打つ）。
    pub(super) offsets: Vec<u32>,
    /// 複数の行で書いたラムダの本体の系列点（行は、目印の行からの数。列は、その行の字下げからの数）と、目印のメソッドの
    /// 行（入れ子のラムダは、外のラムダの目印から数える）。
    pub(super) body: Option<(u32, Vec<Point>)>,
    pub(super) locals: Vec<(u32, String)>,
}

/// 捕まえないラムダを置くコンパイラのクラス（`<>c`、ジェネリックなメソッドの `<>c__0`）。表示用のクラス
/// （`<>c__DisplayClass`）は含めない。
fn is_singleton_class(name: &str) -> bool {
    // 型引数の数（`<>c__0`1`）は名前のうしろに付く。
    let name = name.split('`').next().unwrap_or(name);
    name == "<>c" || name.strip_prefix("<>c__").is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

impl Writer<'_> {
    /// コンパイラが作ったラムダのメソッド（`<Run>b__2_0`）を、式 1 つのラムダ（`x => x * 3 + 1`）として書く。入れられる
    /// のは、何も捕まえないもの（`<>c` のシングルトンのメソッド）と、`this` だけを使うもの（同じ型のインスタンスのメソッド）
    /// で、本体が式 1 つのもの。入れたら、そのメソッドの系列点は、この文の行に打つ。
    pub(super) fn lambda_text(&self, method: u32, target: Option<&Expr>) -> Option<String> {
        self.lambda_text_with(method, target, false)
    }

    /// `lambda_text` と同じで、`typed` なら引数の型も書く（`(Exception outcome, Context _) => …`）。
    pub(super) fn lambda_text_with(&self, method: u32, target: Option<&Expr>, typed: bool) -> Option<String> {
        let names = self.names;
        let md = names.md;
        let row = names.method_definition(method)?;
        let name = md.string(md.cell(METHOD_DEF, row, 3));
        // 表示用のクラスを戻したラムダ（`closures.rs`）は、必ず入れる（外のメソッドは、表示用のクラスを消してある）。
        // 表示用のクラスのラムダの中では、同じ表示用のクラスのラムダは `this`（表示用のクラス）を相手に作る。
        let closure = self.closures.contains(&row) && (target.is_none() || (self.closure_body && target == Some(&Expr::Arg(0))));
        if self.written.contains(&row) || !(name.starts_with('<') && name.contains(">b__")) {
            return None;
        }
        let declaring = md.declaring_type(row)?;
        // 捕まえないラムダは `<>c` のメソッド。ジェネリックなメソッドは `<>c__0` のように番号が付く。
        let singleton = matches!(target, Some(Expr::Field { target: None, .. })) && is_singleton_class(md.string(md.cell(TYPE_DEF, declaring, 1)));
        let own_instance = target == Some(&Expr::Arg(0)) && Some(declaring) == self.type_row;
        if !singleton && !own_instance && !closure {
            return None;
        }
        let body = body::read(self.image, md.cell(METHOD_DEF, row, 0)).ok()?;
        // 入れ子の表示用のクラスのラムダは、外側の捕まえた変数を `this.CS$<>8__locals1.x` で読む。書き方を戻す前に `this.x` に
        // して、外の変数の名前で書く（`closures.rs`）。
        // async のラムダ（D-120）: 状態機械の MoveNext を本体として組み立てる。本体の系列点は MoveNext の行に付け、ラムダの
        // メソッド（kickoff）と SetStateMachine は、系列点の無いラムダとして書いたことにする。
        let asynced = super::prepare_async_with(names, self.image, row, &body, closure);
        let (prepared, body_row, async_prefix, hidden, machine_type) = match asynced {
            Some(asynced) => {
                let hidden: Vec<u32> = std::iter::once(row).chain(super::super::asyncs::set_state_machine(names, &asynced.machine)).collect();
                (asynced.prepared, asynced.machine.move_next, "async ", hidden, Some(asynced.machine.type_row))
            }
            None => (if closure { super::prepare_closure_lambda(names, self.image, row, &body) } else { prepare(names, self.image, row, &body) }.ok()?, row, "", Vec::new(), None),
        };
        // シングルトンの `this`（`<>c` のインスタンス）は書けない。
        let mut uses_singleton = false;
        visit_expressions(&prepared.statements, &mut |e| uses_singleton |= singleton && *e == Expr::Arg(0));
        if uses_singleton {
            return None;
        }
        let arguments = ilview::argument_names(names, row, &prepared.signature);
        let has_this = prepared.signature.has_this && !prepared.signature.explicit_this;
        let parameters = &arguments[has_this as usize..];
        // 外の変数と同じ名前の引数は、C# 8 から書ける（入れ子の関数での名前の隠し。書き出すプロジェクトは LangVersion
        // latest）。表示用のクラスのラムダが捕まえた変数と同じ名前の引数は、表示用のクラスを戻すときに断ってある
        // （`closures::lambda_parameters`。ここで断ると、外のメソッドが消した表示用のクラスを指してしまう）。
        // async のラムダの本体は、状態機械の型の型引数で書く（外の型とメソッドの型引数が、同じ名前で並ぶ）。
        let generics = match machine_type {
            Some(machine) => Generics { types: names.type_generics(machine), methods: Vec::new() },
            None => Generics { types: names.type_generics(declaring), methods: names.method_generics(row) },
        };
        // ref / in / out の引数は、型と印を書かないと、デリゲートに合わない（CS1676）。
        let by_ref = prepared.signature.params.iter().any(|t| matches!(t.unmodified(), Ty::ByRef(_)));
        let head = match parameters {
            _ if typed || by_ref => {
                let listed = names.method_def_sig(row).map(|sig| names.parameters(row, &sig)).unwrap_or_default();
                let texts: Vec<String> = listed.iter().map(|p| names.parameter_text(p, &generics)).collect();
                format!("({})", texts.join(", "))
            }
            [single] => single.clone(),
            _ => format!("({})", parameters.join(", ")),
        };
        // 使い回しのフィールドが残るメソッドは、式 1 つか中身の無いラムダだけ入れる（大きな本体はメソッドのまま）。
        let allow_block = self.inline_lambdas || closure;
        let text = match self.expression_lambda(&prepared, &arguments, &generics, body_row, closure) {
            Some(text) => format!("{async_prefix}{head} => {text}"),
            None if allow_block || prepared.statements.is_empty() => format!("{async_prefix}{head} =>{}", self.block_lambda(&prepared, &arguments, &generics, body_row, closure)?),
            None => return None,
        };
        // async のラムダのメソッドと SetStateMachine も、書いたことにする（系列点は無い。本体は MoveNext）。
        let mut pending = self.pending_lambdas.borrow_mut();
        for row in hidden {
            pending.push(PendingLambda { row, offsets: Vec::new(), body: None, locals: Vec::new() });
        }
        Some(text)
    }

    /// 本体が式 1 つのラムダ（`x => x * 3 + 1`）。ローカル変数と一時変数を使うものは、文の並びとして書く。
    fn expression_lambda(&self, prepared: &Prepared, arguments: &[String], generics: &Generics, row: u32, closure: bool) -> Option<String> {
        let [stmt] = prepared.statements.as_slice() else { return None };
        let expr = match &stmt.kind {
            StmtKind::Return(Some(e)) | StmtKind::Expr(e) => e.clone(),
            StmtKind::Assign(a, b) => Expr::Assign(a.clone().boxed(), b.clone().boxed()),
            _ => return None,
        };
        let mut unsupported = false;
        expr.walk(&mut |e| unsupported |= matches!(e, Expr::Temp(_) | Expr::Local(_)));
        if unsupported {
            return None;
        }
        let mut inner = Writer::new(&self.scope(), generics, arguments, &[], &[], self.current_type.clone());
        inner.outer_names = self.visible_names();
        inner.type_row = self.type_row;
        inner.inline_lambdas = self.inline_lambdas;
        inner.closure_body = closure;
        inner.captured_names = self.captured_names.clone();
        inner.closures = self.closures.clone();
        // ラムダの本体で戻した表示用のクラスのラムダ（外のラムダの引数を捕まえる、ラムダの中のラムダ）も、式の中に入れる。
        inner.closures.extend(&prepared.lifted.lambdas);
        inner.captured_names.extend(prepared.lifted.renamed.iter().map(|(k, v)| (*k, v.clone())));
        inner.closure_functions = self.closure_functions.clone();
        inner.closure_functions.extend(prepared.lifted.functions.iter().map(|(k, v)| (*k, v.clone())));
        inner.struct_functions = self.struct_functions.clone();
        inner.struct_names = self.struct_names.clone();
        let text = inner.expr(&expr, 0);
        let mut pending = self.pending_lambdas.borrow_mut();
        pending.push(PendingLambda { row, offsets: stmt.il.iter().chain(&stmt.merged).copied().collect(), body: None, locals: Vec::new() });
        pending.extend(inner.pending_lambdas.take());
        Some(text)
    }

    /// 文が 2 つ以上のラムダ。本体は複数の行で書く（文ごとに止まれるように、ラムダの系列点は本体の行に打つ）:
    ///
    /// ```text
    /// button.Click += new EventHandler((s, e) =>
    /// {
    ///     string text = …;
    /// });
    /// ```
    ///
    /// 返す文字列は、改行から始まり、本体の開き括弧の前に目印（`MARK`）を持つ。中身が無ければ ` { }`。goto のあるものは
    /// 入れない（メソッドのまま残す）。表示用のクラスを戻したもの（`closure`）も同じ書き方。
    fn block_lambda(&self, prepared: &Prepared, arguments: &[String], generics: &Generics, row: u32, closure: bool) -> Option<String> {
        let names = self.names;
        // 中身の無いラムダ（`()` => { }）。
        if prepared.statements.is_empty() {
            self.pending_lambdas.borrow_mut().push(PendingLambda { row, offsets: prepared.applied.end.clone(), body: None, locals: Vec::new() });
            return Some(" { }".to_string());
        }
        // ラムダのローカル変数は、外のローカル変数や引数と同じ名前にできない（CS0136）。
        let avoid: Vec<String> = arguments.iter().chain(self.locals).chain(self.arguments).chain(&self.outer_names).chain(self.local_functions.values()).cloned().collect();
        let local_names = with_captured_names(local_names(names, &prepared.locals, generics, &with_captured_avoid(avoid, prepared)), prepared);
        let mut inner = Writer::new(&self.scope(), generics, arguments, &local_names, &prepared.locals, self.current_type.clone());
        inner.outer_names = self.visible_names();
        inner.type_row = self.type_row;
        inner.inline_lambdas = self.inline_lambdas;
        inner.closure_body = closure;
        inner.captured_names = self.captured_names.clone();
        inner.closures = self.closures.clone();
        // ラムダの本体で戻した表示用のクラスのラムダ（外のラムダの引数を捕まえる、ラムダの中のラムダ）も、式の中に入れる。
        inner.closures.extend(&prepared.lifted.lambdas);
        inner.captured_names.extend(prepared.lifted.renamed.iter().map(|(k, v)| (*k, v.clone())));
        inner.closure_functions = self.closure_functions.clone();
        inner.closure_functions.extend(prepared.lifted.functions.iter().map(|(k, v)| (*k, v.clone())));
        inner.struct_functions = self.struct_functions.clone();
        inner.struct_names = self.struct_names.clone();
        let mut text = Text::new();
        // ラムダの本体の goto とラベル。外のメソッドのラベルと同じ名前にすると CS0158 なので、ラムダのメソッドの行を名前に入れる。
        inner.label_prefix = format!("IL_{row:x}_");
        inner.ref_temps = ref_temps_at_assignment(&prepared.statements, &prepared.temps);
        inner.returns_ref = matches!(prepared.signature.ret.unmodified(), Ty::ByRef(_));
        inner.ref_variables = prepared.temps.iter().filter(|(_, ty)| ty.as_ref().is_some_and(|t| matches!(t.unmodified(), Ty::ByRef(_)))).map(|(t, _)| *t).collect();
        write_declarations(names, generics, &prepared.statements, &prepared.locals, &local_names, arguments, &prepared.applied, &prepared.temps, &inner.ref_temps, matches!(prepared.signature.ret.unmodified(), Ty::ByRef(_)), &[], 1, &mut text);
        inner.block(&prepared.statements, 1, &mut text);
        // 中に入れたラムダの行は、この本体の中の行に置き直してから、この本体の目印から数える。
        inner.resolve_lambdas(&text);
        let mut points: Vec<Point> = inner.points.values().copied().collect();
        // 外した末尾の `return;` は、閉じ括弧の行。
        let close = text.lines + 1;
        points.extend(prepared.applied.end.iter().map(|&il_offset| Point { il_offset, line: close, start_column: 1, end_column: 2 }));
        let locals = local_names.iter().enumerate().map(|(i, name)| (i as u32, name.clone())).collect();
        let mut pending = self.pending_lambdas.borrow_mut();
        pending.push(PendingLambda { row, offsets: Vec::new(), body: Some((row, points)), locals });
        for nested in std::mem::take(&mut inner.lambdas).into_values() {
            pending.push(PendingLambda { row: nested.row, offsets: Vec::new(), body: Some((row, nested.points)), locals: nested.locals });
        }
        pending.extend(inner.pending_lambdas.take());
        let body = text.out.replace("\r\n", "\n");
        Some(format!("\n{MARK}{row}{MARK}{{\n{}\n}}", body.trim_end_matches('\n')))
    }
    /// 表示用のクラスのローカル関数（D-123 の 2 版）を、宣言の文として書く: 頭 `[async] 戻り値 F(引数)` と、複数の行の本体。
    /// 本体は表示用のクラスのラムダと同じく書く（`this.x` は捕まえた変数、`this.<>4__this` は外の `this`）。書けるかは、
    /// 表示用のクラスを戻すときに確かめてある（`closures::lambda_parameters`）。系列点とローカル変数は、その関数のメソッド
    /// （async なら状態機械の MoveNext）に付ける。
    pub(super) fn local_function(&mut self, row: u32, depth: usize, text: &mut Text) {
        let names = self.names;
        let md = names.md;
        let (Some(name), Ok(body)) = (self.closure_functions.get(&row).cloned(), body::read(self.image, md.cell(METHOD_DEF, row, 0))) else {
            text.line(depth, &format!("// local function 0x{row:x}"));
            return;
        };
        // 構造体の表示用のクラスを `ref` で受けるもの（型のメソッド。末尾の引数を外す）と、クラスの表示用のクラスのメソッド。
        let struct_tail = self.struct_functions.get(&row).copied();
        let asynced = if struct_tail.is_some() { None } else { super::prepare_async_with(names, self.image, row, &body, true) };
        let (prepared, body_row, hidden, machine_type) = match asynced {
            Some(asynced) => {
                let hidden: Vec<u32> = std::iter::once(row).chain(super::super::asyncs::set_state_machine(names, &asynced.machine)).collect();
                (asynced.prepared, asynced.machine.move_next, hidden, Some(asynced.machine.type_row))
            }
            None => match if struct_tail.is_some() { prepare(names, self.image, row, &body) } else { super::prepare_closure_lambda(names, self.image, row, &body) } {
                Ok(prepared) => (prepared, row, Vec::new(), None),
                Err(reason) => {
                    text.line(depth, &format!("// {reason}"));
                    return;
                }
            },
        };
        let declaring = md.declaring_type(row).unwrap_or(0);
        let header_generics = Generics { types: names.type_generics(declaring), methods: Vec::new() };
        let generics = match machine_type {
            Some(machine) => Generics { types: names.type_generics(machine), methods: Vec::new() },
            None => header_generics.clone(),
        };
        let pointers = names.local_types(body.local_signature).iter().any(|t| t.has_pointer());
        let Some(mut header) = names.local_function_header(row, &name, &header_generics, pointers, Some(struct_tail.unwrap_or(0))) else {
            text.line(depth, &format!("// local function {name}"));
            return;
        };
        if machine_type.is_some() {
            header = crate::debugger::decompile::writer::async_header(names, row, &header, &header_generics);
        }
        let arguments = ilview::argument_names(names, row, &prepared.signature);
        // 本体のローカル変数は、外の名前（引数、ローカル変数、ローカル関数）と重ならない名前にする（CS0136 と、外の変数を
        // 隠して捕まえた変数を読み違えるのを避ける）。
        let avoid: Vec<String> = arguments.iter().cloned().chain(self.visible_names()).chain(self.local_functions.values().cloned()).chain(self.closure_functions.values().cloned()).collect();
        let local_names = with_captured_names(local_names(names, &prepared.locals, &generics, &with_captured_avoid(avoid, &prepared)), &prepared);
        let mut inner = Writer::new(&self.scope(), &generics, &arguments, &local_names, &prepared.locals, self.current_type.clone());
        inner.type_row = self.type_row;
        inner.inline_lambdas = self.inline_lambdas;
        inner.closure_body = struct_tail.is_none();
        inner.struct_functions = self.struct_functions.clone();
        inner.struct_names = self.struct_names.clone();
        // 外した末尾の引数（構造体の表示用のクラス）の ldarg の番号。本体の `A_k.x` は、外のメソッドでの名前で書く。
        if let Some(tail) = struct_tail {
            let count = prepared.signature.params.len();
            let has_this = (prepared.signature.has_this && !prepared.signature.explicit_this) as usize;
            inner.struct_args = (count - tail..count).map(|i| (i + has_this) as u16).collect();
        }
        inner.captured_names = self.captured_names.clone();
        inner.captured_names.extend(prepared.lifted.renamed.iter().map(|(k, v)| (*k, v.clone())));
        inner.closures = self.closures.clone();
        inner.closures.extend(&prepared.lifted.lambdas);
        inner.closure_functions = self.closure_functions.clone();
        inner.closure_functions.extend(prepared.lifted.functions.iter().map(|(k, v)| (*k, v.clone())));
        inner.outer_names = self.visible_names();
        // ラベルは、外のメソッドのラベルと名前を分ける（同じスコープの中なので CS0158）。
        inner.label_prefix = format!("IL_{row:x}_");
        inner.ref_temps = ref_temps_at_assignment(&prepared.statements, &prepared.temps);
        inner.returns_ref = matches!(prepared.signature.ret.unmodified(), Ty::ByRef(_));
        inner.ref_variables = prepared.temps.iter().filter(|(_, ty)| ty.as_ref().is_some_and(|t| matches!(t.unmodified(), Ty::ByRef(_)))).map(|(t, _)| *t).collect();
        text.line(depth, &header);
        text.line(depth, "{");
        write_declarations(names, &generics, &prepared.statements, &prepared.locals, &local_names, &arguments, &prepared.applied, &prepared.temps, &inner.ref_temps, matches!(prepared.signature.ret.unmodified(), Ty::ByRef(_)), &[], depth + 1, text);
        inner.block(&prepared.statements, depth + 1, text);
        inner.resolve_lambdas(text);
        let (line, start_column, end_column) = text.line(depth, "}");
        let mut points: Vec<Point> = inner.points.values().copied().collect();
        // 外した末尾の `return;` は、閉じ括弧の行。
        points.extend(prepared.applied.end.iter().map(|&il_offset| Point { il_offset, line, start_column, end_column }));
        points.sort_by_key(|p| p.il_offset);
        let locals = local_names.iter().take(prepared.real_locals).enumerate().map(|(i, name)| (i as u32, name.clone())).collect();
        let kickoff = machine_type.map(|_| row);
        self.lambdas.insert(body_row, InlinedLambda { row: body_row, points, locals, awaits: prepared.awaits.clone(), kickoff });
        // async の kickoff と SetStateMachine は、系列点の無いメソッドとして書いたことにする。
        for hidden in hidden {
            self.lambdas.entry(hidden).or_insert_with(|| InlinedLambda { row: hidden, ..Default::default() });
        }
        // 本体の中に入れたラムダ（行は、もうこのテキストの中の行）。
        for (nested, lambda) in std::mem::take(&mut inner.lambdas) {
            self.lambdas.entry(nested).or_insert(lambda);
        }
    }

    /// 複数の行で書いたラムダの系列点を、目印の行（`Text::marks`）を基に、書いた行と列に置き直す。
    pub(super) fn resolve_lambdas(&mut self, text: &Text) {
        for (row, anchor) in std::mem::take(&mut self.anchors) {
            let (Some(lambda), Some(&(line, indent))) = (self.lambdas.get_mut(&row), text.marks.get(&anchor)) else { continue };
            for point in &mut lambda.points {
                point.line += line;
                point.start_column += indent;
                point.end_column += indent;
            }
        }
    }
}

/// 本体で表示用のクラスを戻したときの、捕まえた変数の名前（`closures::lift` が付けたもの。中のラムダはフィールドの名前で
/// 読むので、ローカル変数もその名前にする。`csharp::method_local_names` と同じ）。
fn with_captured_names(mut list: Vec<String>, prepared: &Prepared) -> Vec<String> {
    for (index, name) in &prepared.lifted.captured {
        if let Some(slot) = list.get_mut(*index as usize) {
            *slot = name.clone();
        }
    }
    list
}

/// 型から名前を付けるときに避ける名前に、捕まえた変数の名前を足す（型から付けた名前と重ならないように）。
fn with_captured_avoid(mut avoid: Vec<String>, prepared: &Prepared) -> Vec<String> {
    avoid.extend(prepared.lifted.captured.iter().map(|(_, name)| name.clone()));
    avoid
}
