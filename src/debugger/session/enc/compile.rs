//! 最小の部分集合のコンパイル（D-113）。書き換えたメソッドの本体を、IL、ローカル変数のスロット、系列点にする。
//!
//! 受け付けるのは次のものだけで、ほかは理由（その行と書き方）を付けて断る。誤った IL は `ApplyChanges` を通ってしまう
//! ので、C# のコンパイラと同じ意味になると確かでないものは、すべて断る側に倒す。
//! - 型は `int`、`bool`、`string`（と戻り値の `void`）。変換は一切しない（C# が暗黙に変換する書き方も断る）。
//! - リテラル、ローカル変数（初期化子つきの宣言。`var` も）、引数、宣言している型のフィールドの読み書き。
//! - 算術（`+ - * / %`、`& | ^`）、比較、`&& || !`、単項の `-`。文字列の `+`、`==`、`!=` は、モジュールがすでに参照して
//!   いる `String.Concat(string, string)` / `op_Equality` / `op_Inequality` を呼ぶ。
//! - 文は、ブロック、`if` / `else`、`while`、`for`、`break` / `continue`、`return`、式の文（呼び出し、代入、`+=` など、
//!   `++` / `--`）。
//! - 呼び出しは、宣言している型のメソッドと、モジュールがすでに参照しているメソッド（MemberRef）。引数の型が完全に一致する
//!   ものが 1 つだけのときだけ（オーバーロードが 1 つに決まる）。ジェネリックなものは渡されない。
//!
//! 文の形はトークン（`source.rs`）で読み、行と列を持つ。式は、式の評価器の構文（`eval::syntax::parse`）で読む。
//! IL の形と系列点は Roslyn の Debug に合わせる（文ごとと、ブロックの `{` / `}` の `nop`。条件は bool の値にしてから分岐し、
//! while と for は条件を後ろに置く）。自前の逆コンパイラで戻すと、Roslyn の Debug のビルドを戻したものと同じ書き方になる
//! （違うのは、比べた値をローカル変数に入れずに分岐する所だけ。`engine.rs` の試験）。

use super::super::eval::syntax::{parse, Assignment, Expr};
use super::super::operators::{BinaryOp, UnaryOp};
use super::il_writer::{IlWriter, Label};
use super::slots::{PreviousSlot, SlotAllocator};
use super::source::{lex, text, Kind, Token};
use crate::debugger::pdb::SequencePoint;
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Type {
    Void,
    Bool,
    Int,
    String,
}

impl Type {
    /// 署名の要素の型（ECMA-335 II.23.1.16）。
    pub fn from_element(element: u8) -> Option<Type> {
        match element {
            0x01 => Some(Type::Void),
            0x02 => Some(Type::Bool),
            0x08 => Some(Type::Int),
            0x0E => Some(Type::String),
            _ => None,
        }
    }

    pub fn element(self) -> u8 {
        match self {
            Type::Void => 0x01,
            Type::Bool => 0x02,
            Type::Int => 0x08,
            Type::String => 0x0E,
        }
    }

    fn keyword(word: &str) -> Option<Type> {
        match word {
            "int" => Some(Type::Int),
            "bool" => Some(Type::Bool),
            "string" => Some(Type::String),
            _ => None,
        }
    }
}

/// 宣言している型のフィールド。
#[derive(Clone, Debug)]
pub(super) struct Field {
    pub name: String,
    pub token: u32,
    pub ty: Type,
    pub is_static: bool,
}

/// 呼べるメソッド（MethodDef か MemberRef）。`type_name` は宣言している型の完全な名前（`System.Console`）。
#[derive(Clone, Debug)]
pub(super) struct Method {
    pub type_name: String,
    pub name: String,
    pub token: u32,
    pub parameters: Vec<Type>,
    pub returns: Type,
    pub is_static: bool,
}

/// 書き換えるメソッドから見えるもの。
pub(super) struct Scope {
    /// 宣言している型の完全な名前（`Ns.Program`。入れ子の型は `Outer+Inner`）。
    pub type_name: String,
    pub is_static: bool,
    pub parameters: Vec<(String, Type)>,
    pub returns: Type,
    pub fields: Vec<Field>,
    pub methods: Vec<Method>,
    /// `using` の名前空間（型の名前を短く書いたときに探す）。
    pub namespaces: Vec<String>,
    /// 宣言している型のメンバーの名前（`fields` と `methods` に入らない、扱わない型のフィールドやプロパティも）。
    /// `名前.M(…)` の `名前` がこれなら、型の名前として読まない。
    pub member_names: Vec<String>,
    /// モジュールが宣言している型の完全な名前。`型.M(…)` の `型` がこのどれかも指せるなら（自前の `Console` など）断る。
    pub module_types: Vec<String>,
    /// 前の版のローカル変数のスロット（`slots.rs`）。
    pub previous: Vec<PreviousSlot>,
}

/// コンパイルの結果。`il` は書き終えていない（ローカル変数の署名のトークンを決めてから `finish` する）。
pub(super) struct Compiled {
    pub il: IlWriter,
    /// 新しい版のスロットの型（ローカル変数の署名の中身）。
    pub locals: Vec<Vec<u8>>,
    /// 名前のある変数（スロット、名前）。PDB に書く。
    pub variables: Vec<(u32, String)>,
    /// 系列点。文書の番号は 0 のまま（呼び出し側が入れる）。
    pub points: Vec<SequencePoint>,
}

/// コンパイルしなかった理由。`detail` はソースのその部分（訳さない）。
#[derive(Debug, PartialEq)]
pub(super) struct CompileError {
    pub line: u32,
    pub detail: String,
}

impl CompileError {
    pub fn message(&self) -> String {
        tr!("This change needs the delta helper (tools/encdelta): the engine does not compile line {line} ({detail}).", line = self.line, detail = self.detail)
    }
}

/// ソースの中の範囲（バイト）と、その始まりの行。
#[derive(Clone, Copy, Debug)]
struct Span {
    start: usize,
    end: usize,
    line: u32,
}

#[derive(Debug)]
enum Stmt {
    Block {
        open: Span,
        close: Span,
        items: Vec<Stmt>,
    },
    If {
        head: Span,
        condition: Expr,
        then: Box<Stmt>,
        otherwise: Option<Box<Stmt>>,
    },
    While {
        head: Span,
        condition: Expr,
        body: Box<Stmt>,
    },
    /// `for (初期化; 条件; 更新) 文`。どの部分も省ける（初期化は宣言か式の文）。
    For {
        init: Option<Box<Stmt>>,
        condition: Option<(Span, Expr)>,
        step: Option<(Span, Expr)>,
        body: Box<Stmt>,
    },
    Break(Span),
    Continue(Span),
    Return {
        span: Span,
        value: Option<Expr>,
    },
    /// 型の `None` は `var`。
    Local {
        span: Span,
        ty: Option<Type>,
        name: String,
        value: Expr,
    },
    Expr {
        span: Span,
        expr: Expr,
    },
    Empty,
}

/// `source` の `body`（バイトの範囲。ブロックの本体なら `{` から `}` まで、式の本体なら式だけ）をコンパイルする。
/// `user_string` は `ldstr` の文字列を差分の #US に足し、トークンを返す。
pub(super) fn compile(source: &str, body: Range<usize>, expression: bool, scope: &Scope, user_string: &mut dyn FnMut(&str) -> u32) -> Result<Compiled, CompileError> {
    let all = lex(source).map_err(|error| CompileError { line: error.0, detail: String::new() })?;
    let tokens: Vec<Token> = all.into_iter().filter(|t| t.span.start >= body.start && t.span.end <= body.end && t.kind != Kind::Directive).collect();
    if tokens.is_empty() {
        return Err(CompileError { line: line_of(source, body.start), detail: String::new() });
    }
    let mut parser = Parser { source, tokens: &tokens, at: 0 };
    let mut emitter = Emitter { source, scope, il: IlWriter::new(), points: Vec::new(), slots: SlotAllocator::new(&scope.previous), scopes: vec![Vec::new()], planned: vec![Vec::new()], variables: Vec::new(), loops: Vec::new(), user_string };
    if expression {
        let span = parser.span(0, tokens.len());
        let value = parser.expression(0, tokens.len())?;
        emitter.point(span)?;
        let ty = emitter.expr(&value, span)?;
        match (scope.returns, ty) {
            (Type::Void, Type::Void) => {}
            (Type::Void, _) => emitter.il.op(0x26), // pop
            (wanted, found) if wanted == found => {}
            _ => return Err(emitter.error(span)),
        }
        emitter.il.ret(scope.returns != Type::Void);
    } else {
        let block = parser.statement()?;
        if parser.at != tokens.len() {
            return Err(parser.error(parser.at));
        }
        let Stmt::Block { open, close, items } = block else { return Err(parser.error(0)) };
        emitter.planned[0] = direct_names(&items);
        emitter.point(open)?;
        emitter.il.op(0x00); // nop
        for item in &items {
            emitter.statement(item)?;
        }
        // 本体の終わりに届くなら、void は `}` で戻る。値を返すメソッドなら、C# のエラー（すべての道で値を返さない）。
        if emitter.il.depth().is_some() {
            if scope.returns != Type::Void {
                return Err(emitter.error(close));
            }
            emitter.point(close)?;
            emitter.il.ret(false);
        }
    }
    let Emitter { il, points, slots, variables, .. } = emitter;
    Ok(Compiled { il, locals: slots.finish(), variables, points })
}

fn line_of(source: &str, at: usize) -> u32 {
    source[..at].bytes().filter(|&b| b == b'\n').count() as u32 + 1
}

/// 行と列（1 始まり。列は UTF-16 の符号単位で数える。PDB と同じ）。
fn line_column(source: &str, at: usize) -> (u32, u32) {
    let start = source[..at].rfind('\n').map_or(0, |n| n + 1);
    (line_of(source, at), source[start..at].encode_utf16().count() as u32 + 1)
}

fn snippet(source: &str, span: Span) -> String {
    let text = source[span.start..span.end].lines().next().unwrap_or("").trim();
    match text.char_indices().nth(60) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_string(),
    }
}

/// ブロック（の文の並び）が直に宣言するローカル変数の名前。入れ子のブロックの分は、そのブロックに入ったときに数える。
fn direct_names(items: &[Stmt]) -> Vec<String> {
    items.iter().filter_map(|stmt| if let Stmt::Local { name, .. } = stmt { Some(name.clone()) } else { None }).collect()
}

struct Parser<'a> {
    source: &'a str,
    tokens: &'a [Token],
    at: usize,
}

impl<'a> Parser<'a> {
    fn word(&self, i: usize) -> &'a str {
        self.tokens.get(i).map_or("", |t| if matches!(t.kind, Kind::Identifier | Kind::Punctuation) { text(self.source, t) } else { "" })
    }

    fn span(&self, from: usize, to: usize) -> Span {
        let to = to.max(from + 1).min(self.tokens.len());
        let from = from.min(to - 1);
        Span { start: self.tokens[from].span.start, end: self.tokens[to - 1].span.end, line: self.tokens[from].line }
    }

    fn error(&self, i: usize) -> CompileError {
        let span = self.span(i, (i + 1).min(self.tokens.len()));
        CompileError { line: span.line, detail: snippet(self.source, span) }
    }

    /// `from` から、括弧の外の `stop` の手前まで（無ければ `None`）。
    fn until(&self, from: usize, stop: &str) -> Option<usize> {
        let mut depth = 0i32;
        for i in from..self.tokens.len() {
            match self.word(i) {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" if depth > 0 => depth -= 1,
                word if depth == 0 && word == stop => return Some(i),
                ")" | "]" | "}" => return None,
                _ => {}
            }
        }
        None
    }

    /// トークン `from..to` を式として読む。
    fn expression(&self, from: usize, to: usize) -> Result<Expr, CompileError> {
        if from >= to {
            return Err(self.error(from));
        }
        let span = self.span(from, to);
        parse(&self.source[span.start..span.end]).map_err(|_| CompileError { line: span.line, detail: snippet(self.source, span) })
    }

    fn statement(&mut self) -> Result<Stmt, CompileError> {
        let start = self.at;
        match self.word(start) {
            "{" => {
                let open = self.span(start, start + 1);
                self.at += 1;
                let mut items = Vec::new();
                while self.at < self.tokens.len() && self.word(self.at) != "}" {
                    items.push(self.statement()?);
                }
                if self.at >= self.tokens.len() {
                    return Err(self.error(start));
                }
                let close = self.span(self.at, self.at + 1);
                self.at += 1;
                Ok(Stmt::Block { open, close, items })
            }
            ";" => {
                self.at += 1;
                Ok(Stmt::Empty)
            }
            keyword @ ("if" | "while") => {
                if self.word(start + 1) != "(" {
                    return Err(self.error(start));
                }
                let close = self.until(start + 2, ")").ok_or_else(|| self.error(start))?;
                let head = self.span(start, close + 1);
                let condition = self.expression(start + 2, close)?;
                self.at = close + 1;
                let then = Box::new(self.statement()?);
                if keyword == "while" {
                    return Ok(Stmt::While { head, condition, body: then });
                }
                let otherwise = if self.word(self.at) == "else" {
                    self.at += 1;
                    Some(Box::new(self.statement()?))
                } else {
                    None
                };
                Ok(Stmt::If { head, condition, then, otherwise })
            }
            "for" => {
                if self.word(start + 1) != "(" {
                    return Err(self.error(start));
                }
                // 初期化: `;` だけでなければ、宣言か式の文として読む（`;` まで読み進む）。
                self.at = start + 2;
                let init = if self.word(self.at) == ";" {
                    self.at += 1;
                    None
                } else {
                    match self.statement()? {
                        stmt @ (Stmt::Local { .. } | Stmt::Expr { .. }) => Some(Box::new(stmt)),
                        _ => return Err(self.error(start)),
                    }
                };
                let semicolon = self.until(self.at, ";").ok_or_else(|| self.error(start))?;
                let condition = if semicolon == self.at { None } else { Some((self.span(self.at, semicolon), self.expression(self.at, semicolon)?)) };
                let close = self.until(semicolon + 1, ")").ok_or_else(|| self.error(start))?;
                let step = if close == semicolon + 1 { None } else { Some((self.span(semicolon + 1, close), self.expression(semicolon + 1, close)?)) };
                self.at = close + 1;
                let body = Box::new(self.statement()?);
                Ok(Stmt::For { init, condition, step, body })
            }
            keyword @ ("break" | "continue") => {
                if self.word(start + 1) != ";" {
                    return Err(self.error(start));
                }
                self.at = start + 2;
                let span = self.span(start, start + 2);
                Ok(if keyword == "break" { Stmt::Break(span) } else { Stmt::Continue(span) })
            }
            "return" => {
                let end = self.until(start + 1, ";").ok_or_else(|| self.error(start))?;
                let value = if end == start + 1 { None } else { Some(self.expression(start + 1, end)?) };
                self.at = end + 1;
                Ok(Stmt::Return { span: self.span(start, end + 1), value })
            }
            word => {
                let end = self.until(start, ";").ok_or_else(|| self.error(start))?;
                let span = self.span(start, end + 1);
                self.at = end + 1;
                // `型 名前 = 式;`（型は int、bool、string、var）。
                let declared = Type::keyword(word).map(Some).or_else(|| (word == "var").then_some(None));
                if let Some(ty) = declared {
                    let name_token = self.tokens.get(start + 1).filter(|t| t.kind == Kind::Identifier).ok_or_else(|| self.error(start))?;
                    if self.word(start + 2) != "=" {
                        // 初期化子の無い宣言、複数の宣言は断る（使う前に値が入ることを確かめない）。
                        return Err(self.error(start));
                    }
                    let value = self.expression(start + 3, end)?;
                    return Ok(Stmt::Local { span, ty, name: text(self.source, name_token).to_string(), value });
                }
                const REFUSED: [&str; 13] = ["foreach", "do", "switch", "goto", "throw", "using", "lock", "try", "checked", "unchecked", "unsafe", "fixed", "else"];
                if REFUSED.contains(&word) || self.tokens[start].kind == Kind::Identifier && self.tokens.get(start + 1).is_some_and(|t| t.kind == Kind::Identifier) {
                    // ほかの型の宣言（`long x = …`）や、扱わない文。
                    return Err(self.error(start));
                }
                Ok(Stmt::Expr { span, expr: self.expression(start, end)? })
            }
        }
    }
}

/// ローカル変数（スコープごと）: 名前、スロット、型。
type Locals = Vec<(String, u32, Type)>;

struct Emitter<'a> {
    source: &'a str,
    scope: &'a Scope,
    il: IlWriter,
    points: Vec<SequencePoint>,
    slots: SlotAllocator<'a>,
    scopes: Vec<Locals>,
    variables: Vec<(u32, String)>,
    /// スコープごとの、そのブロックが直に宣言する名前（`scopes` と同じ並び）。C# では、宣言より前でその名前を使うことも、
    /// 囲むブロックが宣言する名前を入れ子で宣言し直すこともエラーなので、どちらも断る（宣言の前の名前を、同じ名前の
    /// フィールドと読み違えないため）。並んだブロック（2 つの `for (int i …)`）の同じ名前はよい。
    planned: Vec<Vec<String>>,
    /// 囲んでいるループの（break で飛ぶ先、continue で飛ぶ先）。内側が後ろ。
    loops: Vec<(Label, Label)>,
    user_string: &'a mut dyn FnMut(&str) -> u32,
}

/// 名前の指すもの。
enum Place {
    Local(u32, Type),
    /// 引数の番号（インスタンスのメソッドなら this の分を足したもの）。
    Argument(u16, Type),
    Field(Field),
}

impl Emitter<'_> {
    fn error(&self, span: Span) -> CompileError {
        CompileError { line: span.line, detail: snippet(self.source, span) }
    }

    /// 系列点を置く。スタックは空でなければならない（届かない文は断る）。
    fn point(&mut self, span: Span) -> Result<(), CompileError> {
        if self.il.depth() != Some(0) {
            return Err(self.error(span));
        }
        let ((start_line, start_column), (end_line, end_column)) = (line_column(self.source, span.start), line_column(self.source, span.end));
        self.points.push(SequencePoint { il_offset: self.il.position(), document: 0, start_line, start_column, end_line, end_column });
        Ok(())
    }

    fn statement(&mut self, stmt: &Stmt) -> Result<(), CompileError> {
        match stmt {
            Stmt::Empty => Ok(()),
            Stmt::Block { open, close, items } => {
                self.point(*open)?;
                self.il.op(0x00);
                self.scopes.push(Vec::new());
                self.planned.push(direct_names(items));
                for item in items {
                    self.statement(item)?;
                }
                self.scopes.pop();
                self.planned.pop();
                if self.il.depth().is_some() {
                    self.point(*close)?;
                    self.il.op(0x00);
                }
                Ok(())
            }
            Stmt::If { head, condition, then, otherwise } => {
                self.point(*head)?;
                let skip = self.il.label();
                self.branch_on(condition, false, skip, *head)?;
                self.embedded(then)?;
                match otherwise {
                    None => self.il.mark(skip),
                    Some(otherwise) => {
                        let end = self.il.label();
                        if self.il.depth().is_some() {
                            self.il.branch(0x38, end); // br
                        }
                        self.il.mark(skip);
                        self.embedded(otherwise)?;
                        self.il.mark(end);
                    }
                }
                Ok(())
            }
            Stmt::While { head, condition, body } => {
                // Roslyn と同じ形: 条件へ飛び、本体、条件（系列点はここ）、真なら本体の頭へ戻る。本体の頭へは、後ろから
                // いまと同じ深さで飛んでくると先に決めておく（無条件の分岐のあとなので）。
                let (test, start, end) = (self.il.label(), self.il.label(), self.il.label());
                self.il.expect_depth(start);
                self.il.branch(0x38, test); // br
                self.il.mark(start);
                self.loops.push((end, test));
                self.embedded(body)?;
                self.loops.pop();
                self.il.mark(test);
                self.point(*head)?;
                self.branch_on(condition, true, start, *head)?;
                self.il.mark(end);
                Ok(())
            }
            Stmt::For { init, condition, step, body } => {
                // Roslyn と同じ形: 初期化、条件へ飛ぶ、本体、更新（continue の先）、条件、真なら本体の頭へ。初期化の変数は
                // for の中だけで見える。条件が無ければ、いつも本体へ戻る（抜けるのは break だけ）。
                self.scopes.push(Vec::new());
                self.planned.push(init.iter().flat_map(|init| direct_names(std::slice::from_ref(&**init))).collect());
                if let Some(init) = init {
                    self.statement(init)?;
                }
                let (test, start, next, end) = (self.il.label(), self.il.label(), self.il.label(), self.il.label());
                self.il.expect_depth(start);
                self.il.branch(0x38, test);
                self.il.mark(start);
                self.loops.push((end, next));
                self.embedded(body)?;
                self.loops.pop();
                self.il.mark(next);
                // 本体の終わりに届かず continue も無ければ、更新には来ない（書かない。届かない命令は書けない）。
                if let Some((span, step)) = step.as_ref().filter(|_| self.il.depth().is_some()) {
                    self.point(*span)?;
                    self.expression_statement(step, *span)?;
                }
                self.il.mark(test);
                match condition {
                    Some((span, condition)) => {
                        self.point(*span)?;
                        self.branch_on(condition, true, start, *span)?;
                    }
                    None => self.il.branch(0x38, start),
                }
                self.il.mark(end);
                self.scopes.pop();
                self.planned.pop();
                Ok(())
            }
            Stmt::Break(span) | Stmt::Continue(span) => {
                // ループの外の break / continue は C# のエラー。
                let &(end, next) = self.loops.last().ok_or_else(|| self.error(*span))?;
                self.point(*span)?;
                self.il.branch(0x38, if matches!(stmt, Stmt::Break(_)) { end } else { next });
                Ok(())
            }
            Stmt::Return { span, value } => {
                self.point(*span)?;
                match (value, self.scope.returns) {
                    (None, Type::Void) => {}
                    (Some(value), wanted) if wanted != Type::Void => {
                        if self.expr(value, *span)? != wanted {
                            return Err(self.error(*span));
                        }
                    }
                    _ => return Err(self.error(*span)),
                }
                self.il.ret(self.scope.returns != Type::Void);
                Ok(())
            }
            Stmt::Local { span, ty, name, value } => {
                // 同じ名前の変数、引数、フィールドがもうあるか、同じ名前を二度宣言する（C# のエラーか、読み違えやすい形）。
                let taken = self.scope.fields.iter().any(|f| f.name == *name) || self.scope.parameters.iter().any(|(n, _)| n == name);
                if self.lookup(name).is_some() || taken || self.redeclares(name) {
                    return Err(self.error(*span));
                }
                self.point(*span)?;
                let found = self.expr(value, *span)?;
                if found == Type::Void || ty.is_some_and(|ty| ty != found) {
                    return Err(self.error(*span));
                }
                let slot = self.slots.take(name, &[found.element()]);
                self.il.var(0xFE0E, slot as u16); // stloc
                self.scopes.last_mut().unwrap().push((name.clone(), slot, found));
                self.variables.push((slot, name.clone()));
                Ok(())
            }
            Stmt::Expr { span, expr } => {
                self.point(*span)?;
                self.expression_statement(expr, *span)
            }
        }
    }

    /// 条件 `condition`（bool の値にする）が `jump_if` なら `target` へ飛ぶ。`&&` や比較も、いったん bool の値にしてから
    /// 分岐する（Roslyn の Debug と同じ形。エディット コンティニュは Debug のビルドだけが相手で、自前の逆コンパイラも
    /// この形を元の条件の書き方に戻す）。
    fn branch_on(&mut self, condition: &Expr, jump_if: bool, target: Label, span: Span) -> Result<(), CompileError> {
        if self.expr(condition, span)? != Type::Bool {
            return Err(self.error(span));
        }
        self.il.branch(if jump_if { 0x3A } else { 0x39 }, target); // brtrue / brfalse
        Ok(())
    }

    /// 式の文: 呼び出し（戻り値は捨てる）、代入、`++` / `--`。
    fn expression_statement(&mut self, expr: &Expr, span: Span) -> Result<(), CompileError> {
        match expr {
            Expr::Call(..) => {
                if self.expr(expr, span)? != Type::Void {
                    self.il.op(0x26); // pop
                }
                Ok(())
            }
            Expr::Assign(target, assignment, value) => {
                let place = self.place(target).ok_or_else(|| self.error(span))?;
                let ty = place_type(&place);
                self.load_receiver(&place);
                let found = match assignment {
                    Assignment::Plain => self.expr(value, span)?,
                    Assignment::Compound(op) => {
                        self.load(&place);
                        let right = self.expr(value, span)?;
                        self.binary(*op, ty, right, span)?
                    }
                    Assignment::Coalesce => return Err(self.error(span)),
                };
                if found != ty {
                    return Err(self.error(span));
                }
                self.store(&place);
                Ok(())
            }
            Expr::Increment { target, decrement, .. } => {
                let place = self.place(target).ok_or_else(|| self.error(span))?;
                if place_type(&place) != Type::Int {
                    return Err(self.error(span));
                }
                self.load_receiver(&place);
                self.load(&place);
                self.il.ldc_i4(1);
                self.il.op(if *decrement { 0x59 } else { 0x58 });
                self.store(&place);
                Ok(())
            }
            _ => Err(self.error(span)),
        }
    }

    /// if / while / for の中の文。宣言だけを置くのは C# のエラー（`if (a) int x = 1;`）。
    fn embedded(&mut self, stmt: &Stmt) -> Result<(), CompileError> {
        if let Stmt::Local { span, .. } = stmt {
            return Err(self.error(*span));
        }
        self.statement(stmt)
    }

    /// 名前 `name` の宣言が、囲むブロックの宣言と重なるか、同じブロックで二度目か。
    fn redeclares(&self, name: &str) -> bool {
        let (current, enclosing) = self.planned.split_last().expect("the body scope");
        enclosing.iter().flatten().any(|n| n == name) || current.iter().filter(|n| *n == name).count() > 1
    }

    /// 名前（ローカル変数、引数、フィールド）。
    fn lookup(&self, name: &str) -> Option<Place> {
        if let Some((_, slot, ty)) = self.scopes.iter().rev().flatten().find(|(n, ..)| n == name) {
            return Some(Place::Local(*slot, *ty));
        }
        if self.planned.iter().flatten().any(|n| n == name) {
            // このブロックか囲むブロックが、あとで宣言するローカル変数の名前。
            return None;
        }
        if let Some(index) = self.scope.parameters.iter().position(|(n, _)| n == name) {
            let shift = if self.scope.is_static { 0 } else { 1 };
            return Some(Place::Argument(index as u16 + shift, self.scope.parameters[index].1));
        }
        let field = self.scope.fields.iter().find(|f| f.name == name)?;
        // 静的なメソッドからインスタンスのフィールドは読めない（C# のエラー）。
        (field.is_static || !self.scope.is_static).then(|| Place::Field(field.clone()))
    }

    /// 読み書きできる場所: 名前、`this.フィールド`、`型.静的なフィールド`。
    fn place(&self, expr: &Expr) -> Option<Place> {
        match expr {
            Expr::Name(name) => self.lookup(name),
            Expr::Member(target, name) => {
                let field = self.scope.fields.iter().find(|f| f.name == *name)?;
                let this = matches!(&**target, Expr::Name(n) if n == "this") && !self.scope.is_static && !field.is_static;
                let by_type = field.is_static && dotted(target).is_some_and(|t| self.lookup(t.split('.').next().unwrap_or("")).is_none() && self.names_type(&t, &self.scope.type_name));
                (this || by_type).then(|| Place::Field(field.clone()))
            }
            _ => None,
        }
    }

    /// インスタンスのフィールドに書く前の `this`。
    fn load_receiver(&mut self, place: &Place) {
        if let Place::Field(field) = place {
            if !field.is_static {
                self.il.op(0x02); // ldarg.0
            }
        }
    }

    /// 読む。インスタンスのフィールドでは、`this` を自分で積む（書くときの `this` は `load_receiver` が先に積んである）。
    fn load(&mut self, place: &Place) {
        match place {
            Place::Local(slot, _) => self.il.var(0xFE0C, *slot as u16),
            Place::Argument(index, _) => self.il.var(0xFE09, *index),
            Place::Field(field) if field.is_static => self.il.token(0x7E, field.token), // ldsfld
            Place::Field(field) => {
                self.il.op(0x02);
                self.il.token(0x7B, field.token); // ldfld
            }
        }
    }

    fn store(&mut self, place: &Place) {
        match place {
            Place::Local(slot, _) => self.il.var(0xFE0E, *slot as u16),
            Place::Argument(index, _) => self.il.var(0xFE0B, *index),
            Place::Field(field) if field.is_static => self.il.token(0x80, field.token), // stsfld
            Place::Field(field) => self.il.token(0x7D, field.token),                    // stfld
        }
    }

    /// `written`（`Console`、`System.Console`）が、完全な名前 `full` の型を指すか。短い名前は、`using` の名前空間か、
    /// 書き換えるメソッドの型と同じ名前空間で探す。
    fn names_type(&self, written: &str, full: &str) -> bool {
        if written == full {
            return true;
        }
        let (namespace, simple) = full.rsplit_once('.').unwrap_or(("", full));
        let own_namespace = self.scope.type_name.rsplit_once('.').map_or("", |(n, _)| n);
        written == simple && (namespace == own_namespace || self.scope.namespaces.iter().any(|n| n == namespace))
    }

    /// 式を積み、その型を返す。
    fn expr(&mut self, expr: &Expr, span: Span) -> Result<Type, CompileError> {
        match expr {
            Expr::Int(value) => {
                self.il.ldc_i4(*value);
                Ok(Type::Int)
            }
            Expr::Bool(value) => {
                self.il.ldc_i4(*value as i32);
                Ok(Type::Bool)
            }
            Expr::Str(value) => {
                let token = (self.user_string)(value);
                self.il.token(0x72, token); // ldstr
                Ok(Type::String)
            }
            Expr::Name(_) | Expr::Member(..) => {
                let place = self.place(expr).ok_or_else(|| self.error(span))?;
                self.load(&place);
                Ok(place_type(&place))
            }
            Expr::Unary(op, operand) => {
                let ty = self.expr(operand, span)?;
                match (op, ty) {
                    (UnaryOp::Not, Type::Bool) => {
                        self.il.ldc_i4(0);
                        self.il.op(0xFE01); // ceq
                    }
                    (UnaryOp::Negate, Type::Int) => self.il.op(0x65), // neg
                    (UnaryOp::Plus, Type::Int) => {}
                    _ => return Err(self.error(span)),
                }
                Ok(ty)
            }
            Expr::Binary(op @ (BinaryOp::And | BinaryOp::Or), left, right) => {
                // 短絡: 左で決まれば右を評価しない。
                if self.expr(left, span)? != Type::Bool {
                    return Err(self.error(span));
                }
                let (decided, end) = (self.il.label(), self.il.label());
                self.il.branch(if *op == BinaryOp::And { 0x39 } else { 0x3A }, decided);
                if self.expr(right, span)? != Type::Bool {
                    return Err(self.error(span));
                }
                self.il.branch(0x38, end);
                self.il.mark(decided);
                self.il.ldc_i4((*op == BinaryOp::Or) as i32);
                self.il.mark(end);
                Ok(Type::Bool)
            }
            Expr::Binary(op, left, right) => {
                if matches!(op, BinaryOp::Divide | BinaryOp::Remainder) && matches!(**right, Expr::Int(0)) {
                    // 定数の 0 で割るのは C# のエラー。
                    return Err(self.error(span));
                }
                let left = self.expr(left, span)?;
                let right = self.expr(right, span)?;
                self.binary(*op, left, right, span)
            }
            Expr::Call(target, arguments) => self.call(target, arguments, span),
            _ => Err(self.error(span)),
        }
    }

    /// 2 つの値（積んである）の演算。
    fn binary(&mut self, op: BinaryOp, left: Type, right: Type, span: Span) -> Result<Type, CompileError> {
        use BinaryOp::*;
        if left != right {
            return Err(self.error(span));
        }
        let code = match (op, left) {
            (Add, Type::Int) => 0x58,
            (Subtract, Type::Int) => 0x59,
            (Multiply, Type::Int) => 0x5A,
            (Divide, Type::Int) => 0x5B,
            (Remainder, Type::Int) => 0x5D,
            (BitAnd, Type::Int | Type::Bool) => 0x5F,
            (BitOr, Type::Int | Type::Bool) => 0x60,
            (BitXor, Type::Int | Type::Bool) => 0x61,
            (Equal | NotEqual | Less | LessOrEqual | Greater | GreaterOrEqual, Type::Int) | (Equal | NotEqual, Type::Bool) => {
                let (code, negate) = match op {
                    Equal => (0xFE01, false),
                    NotEqual => (0xFE01, true),
                    Less => (0xFE04, false),
                    GreaterOrEqual => (0xFE04, true),
                    Greater => (0xFE02, false),
                    _ => (0xFE02, true), // LessOrEqual
                };
                self.il.op(code);
                if negate {
                    self.il.ldc_i4(0);
                    self.il.op(0xFE01);
                }
                return Ok(Type::Bool);
            }
            (Add | Equal | NotEqual, Type::String) => {
                let (name, returns) = match op {
                    Add => ("Concat", Type::String),
                    Equal => ("op_Equality", Type::Bool),
                    _ => ("op_Inequality", Type::Bool),
                };
                let method = self.scope.methods.iter().find(|m| m.type_name == "System.String" && m.name == name && m.is_static && m.parameters == [Type::String, Type::String] && m.returns == returns).ok_or_else(|| self.error(span))?;
                self.il.call(0x28, method.token, 2, 1);
                return Ok(returns);
            }
            _ => return Err(self.error(span)),
        };
        self.il.op(code);
        Ok(left)
    }

    /// 呼び出し。候補は、名前と引数の数と静的かどうかで絞り、引数の型が完全に一致するものが 1 つだけなら呼ぶ。
    fn call(&mut self, target: &Expr, arguments: &[Expr], span: Span) -> Result<Type, CompileError> {
        let scope = self.scope;
        let own = |m: &&Method| m.type_name == scope.type_name;
        let candidates: Vec<&Method> = match target {
            // `M(…)`: 宣言している型のメソッド（インスタンスのメソッドは、インスタンスのメソッドからだけ）。
            Expr::Name(name) => scope.methods.iter().filter(own).filter(|m| m.name == *name && (m.is_static || !scope.is_static)).collect(),
            // `this.M(…)`
            Expr::Member(receiver, name) if matches!(&**receiver, Expr::Name(n) if n == "this") => scope.methods.iter().filter(own).filter(|m| m.name == *name && !m.is_static && !scope.is_static).collect(),
            // `型.M(…)`: その型の静的なメソッド。
            Expr::Member(receiver, name) => {
                let written = dotted(receiver).ok_or_else(|| self.error(span))?;
                // 型の名前に見えても、同じ名前の変数や引数やフィールドがあれば、それのメンバーになる（ここでは扱わない）。
                let first = written.split('.').next().unwrap_or("");
                if self.lookup(first).is_some() || self.planned.iter().flatten().any(|n| n == first) || scope.fields.iter().any(|f| f.name == first) || scope.member_names.iter().any(|n| n == first) {
                    return Err(self.error(span));
                }
                let found: Vec<&Method> = scope.methods.iter().filter(|m| m.name == *name && m.is_static && self.names_type(&written, &m.type_name)).collect();
                // 同じ書き方が、モジュールの別の型も指せるなら、どちらか決めない。
                if found.iter().any(|m| scope.module_types.iter().any(|t| *t != m.type_name && self.names_type(&written, t))) {
                    return Err(self.error(span));
                }
                found
            }
            _ => return Err(self.error(span)),
        };
        let candidates: Vec<&Method> = candidates.into_iter().filter(|m| m.parameters.len() == arguments.len()).collect();
        if candidates.is_empty() {
            return Err(self.error(span));
        }
        // this を積むかは、引数より先に決める（静的とインスタンスが混ざれば断る）。
        let instance = !candidates[0].is_static;
        if candidates.iter().any(|m| m.is_static == instance) {
            return Err(self.error(span));
        }
        if instance {
            self.il.op(0x02);
        }
        let mut types = Vec::with_capacity(arguments.len());
        for argument in arguments {
            types.push(self.expr(argument, span)?);
        }
        let mut matching = candidates.iter().filter(|m| m.parameters == types);
        let (Some(method), None) = (matching.next(), matching.next()) else { return Err(self.error(span)) };
        let pop = arguments.len() as u32 + instance as u32;
        self.il.call(if instance { 0x6F } else { 0x28 }, method.token, pop, (method.returns != Type::Void) as u32);
        Ok(method.returns)
    }
}

fn place_type(place: &Place) -> Type {
    match place {
        Place::Local(_, ty) | Place::Argument(_, ty) => *ty,
        Place::Field(field) => field.ty,
    }
}

/// `A.B.C` を点でつないだ名前に。
fn dotted(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Name(name) => Some(name.clone()),
        Expr::Member(target, name) => Some(format!("{}.{name}", dotted(target)?)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debugger::il::instructions;

    fn method(type_name: &str, name: &str, token: u32, parameters: &[Type], returns: Type, is_static: bool) -> Method {
        Method { type_name: type_name.into(), name: name.into(), token, parameters: parameters.to_vec(), returns, is_static }
    }

    /// tests/smoke/enc/Program.cs の Program に近いもの。
    fn scope(parameters: &[(&str, Type)], returns: Type) -> Scope {
        Scope {
            type_name: "Program".into(),
            is_static: true,
            parameters: parameters.iter().map(|(n, t)| (n.to_string(), *t)).collect(),
            returns,
            fields: vec![Field { name: "counter".into(), token: 0x0400_0001, ty: Type::Int, is_static: true }],
            methods: vec![
                method("Program", "Compute", 0x0600_0001, &[Type::Int], Type::Int, true),
                method("System.Console", "WriteLine", 0x0A00_000C, &[Type::String], Type::Void, true),
                method("System.Console", "WriteLine", 0x0A00_000D, &[Type::Int], Type::Void, true),
                method("System.String", "Concat", 0x0A00_000E, &[Type::String, Type::String], Type::String, true),
            ],
            namespaces: vec!["System".into()],
            member_names: vec!["Text".into()],
            module_types: vec!["Program".into()],
            previous: Vec::new(),
        }
    }

    /// `source` の最初の `{` から最後の `}` までを本体としてコンパイルし、命令の名前と結果を返す。
    fn compiled(source: &str, scope: &Scope) -> Result<(Vec<String>, Compiled), CompileError> {
        let body = source.find('{').unwrap()..source.rfind('}').unwrap() + 1;
        let mut next = 0x7000_0001;
        let mut strings = |_: &str| {
            next += 0x10;
            next
        };
        let compiled = compile(source, body, false, scope, &mut strings)?;
        let Compiled { il, locals, variables, points } = compiled;
        let body = il.finish(0x1100_0001).map_err(|detail| CompileError { line: 0, detail })?;
        let code = if body[0] & 3 == 2 { &body[1..] } else { &body[12..] };
        let names = instructions(code).map(|i| i.op.name.to_string()).collect();
        Ok((names, Compiled { il: IlWriter::new(), locals, variables, points }))
    }

    #[test]
    fn a_constant_change_compiles_to_the_same_shape_as_roslyn() {
        let (names, compiled) = compiled("static int Compute(int x)\n{\n    return x + 2;\n}", &scope(&[("x", Type::Int)], Type::Int)).unwrap();
        assert_eq!(names, ["nop", "ldarg", "ldc.i4.2", "add", "ret"]);
        let lines: Vec<_> = compiled.points.iter().map(|p| (p.il_offset, p.start_line, p.start_column, p.end_column)).collect();
        assert_eq!(lines, [(0, 2, 1, 2), (1, 3, 5, 18)], "{{ と return の文");
    }

    #[test]
    fn locals_if_while_and_calls() {
        let source = "static void Loop()\n{\n    int total = 0;\n    int i = 0;\n    while (i < 3)\n    {\n        total += Compute(i);\n        i++;\n    }\n    if (total > 5 && !(total == 7)) Console.WriteLine(total); else Console.WriteLine(\"small\");\n    counter = counter + 1;\n}";
        let (names, compiled) = compiled(source, &scope(&[], Type::Void)).unwrap();
        assert!(names.starts_with(&["nop", "ldc.i4.0", "stloc", "ldc.i4.0", "stloc", "br"].map(String::from)), "{names:?}");
        assert!(names.contains(&"brtrue".to_string()) && names.contains(&"clt".to_string()), "{names:?}");
        assert_eq!(names.last().map(String::as_str), Some("ret"));
        assert_eq!(compiled.variables, [(0, "total".to_string()), (1, "i".to_string())]);
        assert_eq!(compiled.locals, [vec![0x08], vec![0x08]]);
        // 系列点: {、2 つの宣言、while の {、2 つの文、while の }、while の条件（Roslyn と同じく後ろ）、if と、その中の 2 つの文、counter の文、}。
        let lines: Vec<u32> = compiled.points.iter().map(|p| p.start_line).collect();
        assert_eq!(lines, [2, 3, 4, 6, 7, 8, 9, 5, 10, 10, 10, 11, 12], "if の中の文にも");
    }

    /// 前の版のスロットを保つ: total が 0、i が 1 のまま、新しい message は後ろ。
    #[test]
    fn previous_slots_are_kept() {
        let mut scope = scope(&[], Type::Void);
        scope.previous = vec![PreviousSlot { name: Some("total".into()), ty: vec![0x08] }, PreviousSlot { name: Some("i".into()), ty: vec![0x08] }];
        let (_, compiled) = compiled("void F()\n{\n    string message = \"a\" + \"b\";\n    int i = 1;\n    Console.WriteLine(message);\n}", &scope).unwrap();
        assert_eq!(compiled.variables, [(2, "message".to_string()), (1, "i".to_string())]);
        assert_eq!(compiled.locals, [vec![0x08], vec![0x08], vec![0x0E]]);
    }

    #[test]
    fn anything_outside_the_subset_is_refused() {
        let int_scope = scope(&[("x", Type::Int)], Type::Int);
        for (body, line) in [
            ("{\n    long y = x;\n    return 1;\n}", 2),
            ("{\n    foreach (var c in \"ab\") { }\n    return 1;\n}", 2),
            // ループの外の break、if の中に宣言だけを置く（どちらも C# のエラー）。
            ("{\n    break;\n}", 2),
            ("{\n    if (x > 0) int y = 1;\n    return 1;\n}", 2),
            ("{\n    return x + \"a\";\n}", 2),
            ("{\n    int y;\n    return 1;\n}", 2),
            ("{\n    if (x) return 1;\n    return 2;\n}", 2),
            ("{\n    if (x > 0) return 1;\n}", 3),
            ("{\n    return Compute(\"a\");\n}", 2),
            ("{\n    return Missing(x);\n}", 2),
            ("{\n    return x / 0;\n}", 2),
            ("{\n    int x = 1;\n    return x;\n}", 2),
            ("{\n    return 1;\n    return 2;\n}", 3),
            ("{\n    Console.WriteLine(true);\n    return 1;\n}", 2),
            ("{\n    var s = x.ToString();\n    return 1;\n}", 2),
            // 扱わない型のメンバー（Text）を、型の名前と読まない。
            ("{\n    Text.Trim();\n    return 1;\n}", 2),
            // 宣言の前に名前を使う（同じ名前のフィールドに書いてしまわない）、同じ名前を宣言し直す、フィールドを隠す宣言。
            ("{\n    y = 1;\n    int y = 2;\n    return y;\n}", 2),
            ("{\n    if (x > 0) { int y = 1; }\n    int y = 2;\n    return y;\n}", 2),
            ("{\n    int counter = 2;\n    return counter;\n}", 2),
        ] {
            // 宣言の頭と `{` を同じ 1 行目に置く（行の番号は、本体の 2 行目から）。
            let error = compiled(&format!("int F(int x) {body}"), &int_scope).map(|(names, _)| names).expect_err(body);
            assert_eq!(error.line, line, "{body}: {error:?}");
        }
    }

    /// 文字列の比較と連結は、参照している String のメソッドを呼ぶ。無ければ断る。
    #[test]
    fn string_operators_need_referenced_methods() {
        let mut string_scope = scope(&[("s", Type::String)], Type::Bool);
        string_scope.methods.push(method("System.String", "op_Equality", 0x0A00_0010, &[Type::String, Type::String], Type::Bool, true));
        let (names, _) = compiled("bool F(string s)\n{\n    return s + \"x\" == \"ax\";\n}", &string_scope).unwrap();
        assert_eq!(names, ["nop", "ldarg", "ldstr", "call", "ldstr", "call", "ret"]);
        assert!(compiled("bool F(string s)\n{\n    return s != \"x\";\n}", &string_scope).is_err(), "op_Inequality を参照していない");
    }

    /// 式の本体（`=> 式;`）。
    #[test]
    fn an_expression_body_returns_its_value() {
        let source = "static int Twice(int x) => x * 2;";
        let body = source.find("x *").unwrap()..source.rfind(';').unwrap();
        let compiled = compile(source, body, true, &scope(&[("x", Type::Int)], Type::Int), &mut |_| 0x7000_0001).unwrap();
        let code = compiled.il.finish(0).unwrap();
        assert_eq!(instructions(&code[1..]).map(|i| i.op.name).collect::<Vec<_>>(), ["ldarg", "ldc.i4.2", "mul", "ret"]);
        assert_eq!(compiled.points.len(), 1);
    }
}
