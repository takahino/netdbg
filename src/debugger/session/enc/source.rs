//! 書き換えたソースを前のソースと比べる（D-113 の「ソースの変化を見る」）。差分を Rust で作る道の入口の判定。
//!
//! 位置つきの字句解析でトークンに分け、型とメンバーの `{ }` をたどって、メソッドの本体（ブロックか `=>` の式）を取り出す。
//! - 本体を除いたトークンの並び（骨組み）が前後で同じなら、署名も宣言も変わっていない。違えば断る（メンバーの追加や
//!   削除、署名、フィールドの初期値、型の宣言の変更は、補助の道）。
//! - 骨組みが同じなら、本体は前後で順に対応する。文字が同じで行だけ動いた本体は行のずれ（`LineUpdate`）、文字が違う本体は
//!   書き換え（`BodyChange`）。
//! - 書き換えた本体（前か後ろ）に、この道で扱わない書き方（ラムダ、ローカル関数、async、yield、try、パターン、補間文字列、
//!   dynamic、ジェネリック）があれば断る。ファイルに `#if` か `#line` があれば、どのコードがコンパイルされたか、どの行かが
//!   決められないので断る。
//!
//! ここは字句と括弧の対応だけを見る。本体の中身を読めるか（最小の部分集合か）は、コンパイルの段がもう一度確かめる。

use super::lines::{line_map, LineMap, LineUpdate};
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Kind {
    Identifier,
    Number,
    String,
    /// 補間文字列（`$"…"`）。
    Interpolated,
    Char,
    Punctuation,
    Directive,
}

#[derive(Clone, Debug)]
pub(super) struct Token {
    pub kind: Kind,
    /// ソースの中のバイトの範囲。
    pub span: Range<usize>,
    /// 始まりと終わりの行（1 始まり）。
    pub line: u32,
    pub end_line: u32,
}

/// 字句に分けられなかった所の行。
pub(super) struct LexError(pub u32);

/// 2 文字と 3 文字の記号。`>>` は型引数の閉じ括弧と区別しないため、1 文字ずつにする（比べるのは文字だけなので困らない）。
const LONG_PUNCTUATION: [&str; 26] = ["??=", "<<=", "...", "=>", "??", "?.", "::", "++", "--", "&&", "||", "==", "!=", "<=", ">=", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "->", "<<", ".."];

pub(super) fn lex(source: &str) -> Result<Vec<Token>, LexError> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let (mut at, mut line) = (0usize, 1u32);
    // 行の頭（空白だけが前にある）か。`#` の指令は行の頭にだけ書ける。
    let mut line_start = true;
    while at < bytes.len() {
        let c = bytes[at];
        if c == b'\n' {
            line += 1;
            at += 1;
            line_start = true;
            continue;
        }
        if c.is_ascii_whitespace() {
            at += 1;
            continue;
        }
        let start = at;
        let start_line = line;
        let kind = if source[at..].starts_with("//") {
            at = source[at..].find('\n').map_or(bytes.len(), |n| at + n);
            continue;
        } else if source[at..].starts_with("/*") {
            let end = source[at + 2..].find("*/").ok_or(LexError(line))? + at + 4;
            line += count_lines(&source[at..end]);
            at = end;
            continue;
        } else if c == b'#' && line_start {
            at = source[at..].find('\n').map_or(bytes.len(), |n| at + n);
            Kind::Directive
        } else if let Some((end, interpolated)) = string_end(source, at, &mut line)? {
            at = end;
            if interpolated {
                Kind::Interpolated
            } else {
                Kind::String
            }
        } else if c == b'\'' {
            let mut end = at + 1;
            while end < bytes.len() && bytes[end] != b'\'' && bytes[end] != b'\n' {
                end += if bytes[end] == b'\\' { 2 } else { 1 };
            }
            if end >= bytes.len() || bytes[end] != b'\'' {
                return Err(LexError(line));
            }
            at = end + 1;
            Kind::Char
        } else if c.is_ascii_digit() || (c == b'.' && bytes.get(at + 1).is_some_and(u8::is_ascii_digit)) {
            at += 1;
            while at < bytes.len() && (bytes[at].is_ascii_alphanumeric() || bytes[at] == b'_' || (bytes[at] == b'.' && bytes.get(at + 1).is_some_and(u8::is_ascii_digit))) {
                at += 1;
            }
            Kind::Number
        } else if c == b'_' || c == b'@' || c.is_ascii_alphabetic() || c >= 0x80 {
            at += source[at..].chars().next().map_or(1, char::len_utf8);
            while let Some(next) = source[at..].chars().next().filter(|ch| ch.is_alphanumeric() || *ch == '_') {
                at += next.len_utf8();
            }
            Kind::Identifier
        } else {
            at += LONG_PUNCTUATION.iter().find(|p| source[at..].starts_with(*p)).map_or(1, |p| p.len());
            Kind::Punctuation
        };
        line_start = false;
        tokens.push(Token { kind, span: start..at, line: start_line, end_line: line });
    }
    Ok(tokens)
}

fn count_lines(text: &str) -> u32 {
    text.bytes().filter(|&b| b == b'\n').count() as u32
}

/// `at` から文字列のリテラルが始まるなら、その終わりと、補間文字列か。行の数は `line` に足す。
fn string_end(source: &str, at: usize, line: &mut u32) -> Result<Option<(usize, bool)>, LexError> {
    let rest = &source[at..];
    let prefix = rest.bytes().take_while(|&b| b == b'$' || b == b'@').count();
    if rest.as_bytes().get(prefix) != Some(&b'"') || prefix > 0 && !rest[..prefix].bytes().all(|b| b == b'$' || b == b'@') {
        return Ok(None);
    }
    let dollars = rest[..prefix].bytes().filter(|&b| b == b'$').count();
    let verbatim = rest[..prefix].contains('@');
    let quotes = rest[prefix..].bytes().take_while(|&b| b == b'"').count();
    let body = at + prefix;
    let end = if quotes >= 3 {
        // 生の文字列（`"""…"""`）は、同じ数の `"` で終わる。中の補間は読まない。
        let closing = "\"".repeat(quotes);
        source[body + quotes..].find(&closing).map(|n| body + quotes + n + quotes)
    } else {
        quoted_end(source, body + 1, verbatim, dollars > 0)
    };
    let end = end.ok_or(LexError(*line))?;
    *line += count_lines(&source[at..end]);
    Ok(Some((end, dollars > 0)))
}

/// `"` のあとの `from` から、閉じる `"` の次の位置。補間文字列なら、`{ }` の中の式（入れ子の文字列も）を読み飛ばす。
fn quoted_end(source: &str, from: usize, verbatim: bool, interpolated: bool) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut at = from;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' if !verbatim => at += 2,
            b'"' if verbatim && bytes.get(at + 1) == Some(&b'"') => at += 2,
            b'"' => return Some(at + 1),
            b'\n' if !verbatim => return None,
            b'{' if interpolated && bytes.get(at + 1) == Some(&b'{') => at += 2,
            b'{' if interpolated => {
                // 式の中: 括弧を数え、入れ子の文字列と文字は丸ごと飛ばす。
                let mut depth = 1;
                at += 1;
                while depth > 0 {
                    let mut ignored = 0;
                    match bytes.get(at)? {
                        b'{' => depth += 1,
                        b'}' => depth -= 1,
                        b'"' | b'$' | b'@' => {
                            if let Ok(Some((end, _))) = string_end(source, at, &mut ignored) {
                                at = end;
                                continue;
                            }
                        }
                        b'\'' => {
                            at += 1;
                            while *bytes.get(at)? != b'\'' {
                                at += if bytes[at] == b'\\' { 2 } else { 1 };
                            }
                        }
                        _ => {}
                    }
                    at += 1;
                }
            }
            _ => at += 1,
        }
    }
    None
}

/// メソッドの本体 1 つ（メソッド、コンストラクター、演算子、アクセサー）。
#[derive(Clone, Debug)]
struct Body {
    /// 宣言の頭（属性、修飾子、名前、引数）のトークン。
    header: Range<usize>,
    /// 本体のトークン（ブロックなら `{` と `}` を含む。式の本体なら `=>` のあとから `;` の前まで）。
    tokens: Range<usize>,
    /// ジェネリックなメソッドか、ジェネリックな型のメンバー。
    generic: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Block {
    Namespace,
    Type {
        generic: bool,
    },
    /// プロパティ、インデクサー、イベントの `{ }`（中にアクセサー）。
    Accessors {
        generic: bool,
    },
}

pub(super) fn text<'a>(source: &'a str, token: &Token) -> &'a str {
    &source[token.span.clone()]
}

/// 型とメンバーの `{ }` をたどって、本体を取り出す。
fn bodies(source: &str, tokens: &[Token]) -> Vec<Body> {
    let is = |i: usize, s: &str| tokens[i].kind == Kind::Punctuation && text(source, &tokens[i]) == s;
    let mut found = Vec::new();
    let mut stack = vec![Block::Namespace];
    let mut header = 0;
    let mut i = 0;
    while i < tokens.len() {
        let token = &tokens[i];
        if token.kind == Kind::Directive {
            if header == i {
                header = i + 1;
            }
            i += 1;
            continue;
        }
        let top = *stack.last().unwrap();
        let generic_scope = matches!(top, Block::Type { generic: true } | Block::Accessors { generic: true });
        let opens_block = is(i, "{");
        let expression_body = is(i, "=>") && top != Block::Namespace;
        if !opens_block && !expression_body {
            if is(i, "}") && stack.len() > 1 {
                stack.pop();
            }
            if is(i, "}") || is(i, ";") {
                header = i + 1;
            }
            i += 1;
            continue;
        }
        let shape = Header::read(source, tokens, header..i);
        // 初期化子（`= { 1, 2 }`、`= x => x`）は本体ではない。骨組みとして残す。
        if shape.initializer {
            i = if opens_block { matching(source, tokens, i) + 1 } else { i + 1 };
            continue;
        }
        if expression_body {
            // 式の本体: 括弧の外の `;` まで。
            let mut depth = 0i32;
            let mut end = i + 1;
            while end < tokens.len() && !(depth == 0 && is(end, ";")) {
                match text(source, &tokens[end]) {
                    "(" | "[" | "{" => depth += 1,
                    ")" | "]" | "}" => depth -= 1,
                    _ => {}
                }
                end += 1;
            }
            found.push(Body { header: header..i, tokens: i + 1..end, generic: generic_scope || shape.generic_method });
            i = end + 1;
            header = i;
            continue;
        }
        match top {
            _ if shape.type_declaration => stack.push(Block::Type { generic: generic_scope || shape.generic_type }),
            _ if shape.namespace => stack.push(Block::Namespace),
            Block::Type { .. } if !shape.parameters && !shape.operator => stack.push(Block::Accessors { generic: generic_scope }),
            Block::Type { .. } | Block::Accessors { .. } => {
                let end = matching(source, tokens, i);
                found.push(Body { header: header..i, tokens: i..end + 1, generic: generic_scope || shape.generic_method });
                i = end + 1;
                header = i;
                continue;
            }
            // 名前空間の中の、型でない `{ }`（トップレベルの文）。骨組みとして残す。
            Block::Namespace => {
                i = matching(source, tokens, i) + 1;
                header = i;
                continue;
            }
        }
        i += 1;
        header = i;
    }
    found
}

/// 宣言の頭（`{` か `=>` の前）の形。属性（`[ ]`）の中は見ない。
#[derive(Default)]
struct Header {
    /// 括弧の外に `=` がある（フィールドやプロパティの初期化子）。
    initializer: bool,
    /// `class` などが引数より前にある（`where T : class` の制約は数えない）。
    type_declaration: bool,
    namespace: bool,
    /// 引数の `(` がある（メソッド、コンストラクター）。
    parameters: bool,
    operator: bool,
    /// 型の名前の直後に `<`（`class C<T>`）。
    generic_type: bool,
    /// 引数の `(` の直前が `>`（`M<T>(`）。
    generic_method: bool,
}

impl Header {
    fn read(source: &str, tokens: &[Token], range: Range<usize>) -> Header {
        #[derive(PartialEq)]
        enum TypeName {
            None,
            Expected,
            Seen,
        }
        let mut shape = Header::default();
        let mut depth = 0i32;
        let mut previous = "";
        let mut name = TypeName::None;
        for i in range {
            let word = match tokens[i].kind {
                Kind::Identifier | Kind::Punctuation => text(source, &tokens[i]),
                Kind::Directive => continue,
                _ => "",
            };
            match word {
                "[" => depth += 1,
                "]" => depth -= 1,
                "(" => {
                    if depth == 0 && !shape.parameters && !shape.type_declaration {
                        shape.parameters = true;
                        shape.generic_method = previous == ">";
                    }
                    depth += 1;
                }
                ")" => depth -= 1,
                _ if depth > 0 => {}
                "=" => shape.initializer = true,
                "namespace" => shape.namespace = true,
                "operator" => shape.operator = true,
                "class" | "struct" | "interface" | "record" | "enum" if !shape.parameters && !shape.type_declaration => {
                    shape.type_declaration = true;
                    name = TypeName::Expected;
                }
                // `record struct R<T>` の `struct` は名前ではない。
                "class" | "struct" if name == TypeName::Expected => {}
                _ if name == TypeName::Expected && tokens[i].kind == Kind::Identifier => name = TypeName::Seen,
                "<" if name == TypeName::Seen => {
                    shape.generic_type = true;
                    name = TypeName::None;
                }
                _ => name = TypeName::None,
            }
            previous = word;
        }
        shape
    }
}

/// `open` の `{` に対応する `}` の添字。閉じていなければ最後のトークン。
fn matching(source: &str, tokens: &[Token], open: usize) -> usize {
    let mut depth = 0;
    for (i, token) in tokens.iter().enumerate().skip(open) {
        if token.kind != Kind::Punctuation {
            continue;
        }
        match text(source, token) {
            "{" => depth += 1,
            "}" => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
    }
    tokens.len() - 1
}

/// 書き換えた本体 1 つ。行は 1 始まりで両端を含む（宣言の頭から本体の終わりまで）。
#[derive(Clone, Debug, PartialEq)]
pub(super) struct BodyChange {
    pub old_lines: (u32, u32),
    pub new_lines: (u32, u32),
    /// 新しいソースの中の、本体のバイトの範囲。
    pub new_body: Range<usize>,
    /// 式の本体（`=> 式;`）か。
    pub expression: bool,
}

impl BodyChange {
    pub fn line_map(&self, file: &str, old: &str, new: &str) -> LineMap {
        line_map(file, old, self.old_lines, new, self.new_lines)
    }
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct SourceChanges {
    pub bodies: Vec<BodyChange>,
    pub line_updates: Vec<LineUpdate>,
}

/// この道で扱えない理由と、その行（新しいソースの行）。文は表示するときに訳す（`message`）。
#[derive(Debug, PartialEq)]
pub(super) struct Refusal {
    pub line: u32,
    pub reason: Reason,
}

#[derive(Debug, PartialEq)]
pub(super) enum Reason {
    /// 字句に分けられない（閉じない文字列や注記）。
    Unreadable,
    /// メソッドの本体の外（宣言、署名、初期化子）が変わった。
    Declaration,
    /// ジェネリックなメソッドか、ジェネリックな型のメソッド。
    Generic,
    /// 扱わない書き方。C# の書き方そのまま（`=>`、`async`、`#if` など）か、`LOCAL_FUNCTION`。
    Uses(String),
}

/// `Reason::Uses` の、ローカル関数の印（C# の書き方ではないので、表示するときに訳す）。
const LOCAL_FUNCTION: &str = "local function";

impl Refusal {
    pub fn message(&self) -> String {
        let line = self.line;
        match &self.reason {
            Reason::Unreadable => tr!("This change needs the delta helper (tools/encdelta): line {line} cannot be read as C#.", line = line),
            Reason::Declaration => tr!("This change needs the delta helper (tools/encdelta): something other than method bodies was changed (line {line}).", line = line),
            Reason::Generic => tr!("This change needs the delta helper (tools/encdelta): line {line} is in a generic method or a method of a generic type.", line = line),
            Reason::Uses(construct) => {
                let construct = if construct == LOCAL_FUNCTION { tr_str!("a local function") } else { construct.as_str() };
                tr!("This change needs the delta helper (tools/encdelta): line {line} uses {construct}.", line = line, construct = construct)
            }
        }
    }
}

/// ファイル `file` の前のソース `old` と書き換えたソース `new` を比べる。
pub(super) fn compare(file: &str, old: &str, new: &str) -> Result<SourceChanges, Refusal> {
    let unreadable = |LexError(line)| Refusal { line, reason: Reason::Unreadable };
    let (old_tokens, new_tokens) = (lex(old).map_err(unreadable)?, lex(new).map_err(unreadable)?);
    // 条件つきのコンパイルと `#line` は、前後どちらのソースにあっても断る（行は、その指令の行）。
    for (source, tokens) in [(old, &old_tokens), (new, &new_tokens)] {
        for token in tokens.iter().filter(|t| t.kind == Kind::Directive) {
            let directive = text(source, token)[1..].trim_start().split(|c: char| !c.is_alphabetic()).next().unwrap_or("");
            if ["if", "elif", "else", "endif", "define", "undef", "line"].contains(&directive) {
                return Err(uses(token.line, &format!("#{directive}")));
            }
        }
    }
    let (old_bodies, new_bodies) = (bodies(old, &old_tokens), bodies(new, &new_tokens));
    let (old_skeleton, new_skeleton) = (skeleton(old, &old_tokens, &old_bodies), skeleton(new, &new_tokens, &new_bodies));
    if old_skeleton.len() != new_skeleton.len() || old_skeleton.iter().zip(&new_skeleton).any(|(a, b)| a.0 != b.0) {
        let line = old_skeleton.iter().zip(&new_skeleton).find(|(a, b)| a.0 != b.0).map_or_else(|| new_skeleton.last().map_or(1, |t| t.1), |(_, b)| b.1);
        return Err(Refusal { line, reason: Reason::Declaration });
    }
    let mut changes = SourceChanges::default();
    for (before, after) in old_bodies.iter().zip(&new_bodies) {
        let (old_lines, new_lines) = (before.lines(&old_tokens), after.lines(&new_tokens));
        let (old_span, new_span) = (before.span(&old_tokens), after.span(&new_tokens));
        if old[old_span] == new[new_span.clone()] {
            let update = LineUpdate { file: file.to_string(), start_line: old_lines.0, end_line: old_lines.1, delta: new_lines.0 as i32 - old_lines.0 as i32 };
            // 同じ行の本体（`get { … } set { … }`）は、行のずれを 1 つにする（PDB では行の範囲でメソッドを引くので、二重にずらさない）。
            if update.delta != 0 && !changes.line_updates.contains(&update) {
                changes.line_updates.push(update);
            }
            continue;
        }
        if after.generic {
            return Err(Refusal { line: new_lines.0, reason: Reason::Generic });
        }
        // 前の本体の書き方も見る（ラムダを消した書き換えも、表示用のクラスが変わる）。行は、新しいソースの行で伝える。
        for (source, tokens, body, is_new) in [(old, &old_tokens, before, false), (new, &new_tokens, after, true)] {
            let line_of = |i: usize| if is_new { tokens[i].line } else { new_lines.0 };
            if let Some(found) = body.header.clone().find(|&i| tokens[i].kind == Kind::Identifier && text(source, &tokens[i]) == "async") {
                return Err(uses(line_of(found), "async"));
            }
            if let Some((i, construct)) = unsupported(source, tokens, body.tokens.clone()) {
                return Err(uses(line_of(i), &construct));
            }
        }
        changes.bodies.push(BodyChange { old_lines, new_lines, new_body: new_span, expression: !is_block(new, &new_tokens, after) });
    }
    Ok(changes)
}

/// 骨組み: 本体の外のトークンの文字と行。本体は 1 つの印（`\0`）にする。指令は数えない（`#region` は骨組みを変えない）。
fn skeleton(source: &str, tokens: &[Token], bodies: &[Body]) -> Vec<(String, u32)> {
    let mut out = Vec::new();
    let mut next = bodies.iter().peekable();
    let mut i = 0;
    while i < tokens.len() {
        if let Some(body) = next.next_if(|b| b.tokens.start == i) {
            out.push(("\u{0}".to_string(), tokens[i].line));
            i = body.tokens.end.max(i + 1);
            continue;
        }
        if tokens[i].kind != Kind::Directive {
            out.push((text(source, &tokens[i]).to_string(), tokens[i].line));
        }
        i += 1;
    }
    out
}

impl Body {
    /// 宣言の頭から本体の終わりまでの行。
    fn lines(&self, tokens: &[Token]) -> (u32, u32) {
        let last = self.tokens.end.max(self.tokens.start + 1) - 1;
        (tokens[self.header.start.min(self.tokens.start)].line, tokens[last].end_line)
    }

    /// 本体のバイトの範囲。
    fn span(&self, tokens: &[Token]) -> Range<usize> {
        if self.tokens.is_empty() {
            return 0..0;
        }
        tokens[self.tokens.start].span.start..tokens[self.tokens.end - 1].span.end
    }
}

fn is_block(source: &str, tokens: &[Token], body: &Body) -> bool {
    tokens.get(body.tokens.start).is_some_and(|t| text(source, t) == "{")
}

fn uses(line: u32, construct: &str) -> Refusal {
    Refusal { line, reason: Reason::Uses(construct.to_string()) }
}

/// 本体の中の、この道で扱わない書き方の最初のもの（トークンの添字と、書き方の名前）。
fn unsupported(source: &str, tokens: &[Token], range: Range<usize>) -> Option<(usize, String)> {
    const KEYWORDS: [&str; 12] = ["delegate", "async", "await", "yield", "try", "catch", "finally", "is", "switch", "when", "dynamic", "stackalloc"];
    // `(` の前の名前がこれなら、`) {` はローカル関数ではない。
    const STATEMENTS: [&str; 11] = ["if", "while", "for", "foreach", "switch", "using", "lock", "fixed", "catch", "checked", "unchecked"];
    for i in range.clone() {
        let token = &tokens[i];
        let word = text(source, token);
        match token.kind {
            Kind::Interpolated => return Some((i, "$\"…\"".into())),
            Kind::Identifier if KEYWORDS.contains(&word) => return Some((i, word.into())),
            Kind::Punctuation if word == "=>" => return Some((i, "=>".into())),
            Kind::Punctuation if word == "{" && i > range.start && text(source, &tokens[i - 1]) == ")" => {
                // ローカル関数（`int F(int x) { … }`）: `)` に対応する `(` の前が、文のキーワードでも `new` のあとの型でもない名前。
                let mut depth = 0;
                let mut open = i - 1;
                while open > range.start {
                    match text(source, &tokens[open]) {
                        ")" => depth += 1,
                        "(" => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    open -= 1;
                }
                let name = open.checked_sub(1).filter(|&k| k > range.start).map(|k| (&tokens[k], tokens.get(k.wrapping_sub(1))));
                if let Some((name, before)) = name {
                    let created = before.is_some_and(|b| text(source, b) == "new");
                    if name.kind == Kind::Identifier && !STATEMENTS.contains(&text(source, name)) && text(source, name) != "new" && !created {
                        return Some((i, LOCAL_FUNCTION.into()));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/enc").join(name)).unwrap()
    }

    const BASE: &str = "using System;\n\nclass C\n{\n    int field = 1;\n\n    int Add(int a, int b)\n    {\n        return a + b;\n    }\n\n    int Twice(int x) => x * 2;\n\n    int Value { get { return field; } set { field = value; } }\n}\n";

    fn body_lines(changes: &SourceChanges) -> Vec<((u32, u32), (u32, u32))> {
        changes.bodies.iter().map(|b| (b.old_lines, b.new_lines)).collect()
    }

    #[test]
    fn the_same_source_has_no_changes() {
        assert_eq!(compare("c.cs", BASE, BASE), Ok(SourceChanges::default()));
        let comment = BASE.replace("int field = 1;", "int field = 1; // 説明");
        assert_eq!(compare("c.cs", BASE, &comment), Ok(SourceChanges::default()), "本体の外の注記");
    }

    #[test]
    fn an_edited_block_body_is_a_body_change() {
        let edited = BASE.replace("return a + b;", "return a - b;");
        let changes = compare("c.cs", BASE, &edited).unwrap();
        assert_eq!(body_lines(&changes), [((7, 10), (7, 10))]);
        assert!(!changes.bodies[0].expression);
        assert_eq!(&edited[changes.bodies[0].new_body.clone()], "{\n        return a - b;\n    }");
        assert!(changes.line_updates.is_empty());
    }

    #[test]
    fn expression_bodies_and_accessors_are_bodies_too() {
        let edited = BASE.replace("x * 2", "x * 3").replace("return field;", "return field + 1;");
        let changes = compare("c.cs", BASE, &edited).unwrap();
        assert_eq!(body_lines(&changes), [((12, 12), (12, 12)), ((14, 14), (14, 14))]);
        assert!(changes.bodies[0].expression);
        assert_eq!(&edited[changes.bodies[0].new_body.clone()], "x * 3");
    }

    /// 上に行を足すと、その下の変えていない本体は行のずれになり、変えた本体は新しい行で対応する。
    #[test]
    fn bodies_below_inserted_lines_are_shifted() {
        let edited = BASE.replace("    int field = 1;\n", "    int field = 1;\n    // 足した説明\n").replace("x * 2", "x * 3");
        let changes = compare("c.cs", BASE, &edited).unwrap();
        assert_eq!(changes.line_updates, [LineUpdate { file: "c.cs".into(), start_line: 7, end_line: 10, delta: 1 }, LineUpdate { file: "c.cs".into(), start_line: 14, end_line: 14, delta: 1 }]);
        assert_eq!(body_lines(&changes), [((12, 12), (13, 13))]);
    }

    #[test]
    fn declarations_must_not_change() {
        for edited in [BASE.replace("int b)", "long b)"), BASE.replace("int field = 1;", "int field = 2;"), BASE.replace("class C", "class D"), BASE.replace("    int Twice", "    void Added() { }\n    int Twice")] {
            let refusal = compare("c.cs", BASE, &edited).unwrap_err();
            assert_eq!(refusal.reason, Reason::Declaration, "{edited}");
        }
    }

    /// Roslyn の試験の見本（Compute と Main の書き換え、Helper の追加）は、メソッドを足すので断る。足さなければ本体 2 つ。
    #[test]
    fn the_fixture_edit_adds_a_method() {
        let (old, new) = (fixture("Program.cs.txt"), fixture("Program.1.cs.txt"));
        assert_eq!(compare("Program.cs", &old, &new).unwrap_err().line, 23, "Helper の宣言の行");
        let without_helper = new[..new.find("\n    static int Helper").unwrap()].to_string() + "\n}\n";
        let changes = compare("Program.cs", &old, &without_helper.replace("return Helper(x);", "return x * 100;")).unwrap();
        assert_eq!(body_lines(&changes), [((7, 10), (7, 10)), ((12, 21), (12, 21))]);
        assert_eq!(changes.bodies[1].line_map("Program.cs", &old, &without_helper).lines.len(), 9);
    }

    #[test]
    fn unsupported_constructs_in_an_edited_body_are_refused() {
        let cases = [
            ("return a + b;", "Func<int> f = () => a; return f();", "=>"),
            ("return a + b;", "int Local(int v) { return v; } return Local(a);", LOCAL_FUNCTION),
            ("return a + b;", "try { return a; } finally { }", "try"),
            ("return a + b;", "return a is 1 ? 1 : b;", "is"),
            ("return a + b;", "return $\"{a}\".Length;", "$\"…\""),
            ("return a + b;", "dynamic d = a; return d;", "dynamic"),
            ("int Add(int a, int b)\n    {", "async int Add(int a, int b)\n    {", "async"),
        ];
        for (from, to, construct) in cases {
            let reason = compare("c.cs", BASE, &BASE.replace(from, to)).expect_err(construct).reason;
            // async は署名の変更なので、骨組みで断る。
            let expected = if construct == "async" { Reason::Declaration } else { Reason::Uses(construct.into()) };
            assert_eq!(reason, expected, "{construct}");
        }
        // 書き換えていない本体のラムダは問わない。
        let lambda = BASE.replace("x * 2", "new Func<int, int>(y => y)(x)");
        let changes = compare("c.cs", &lambda, &lambda.replace("return a + b;", "return a * b;")).unwrap();
        assert_eq!(changes.bodies.len(), 1);
        assert!(compare("c.cs", BASE, &BASE.replace("return a + b;", "var p = new Point(1, 2) { X = 3 }; return p.X;")).is_ok(), "オブジェクト初期化子はローカル関数ではない");
    }

    #[test]
    fn generic_methods_and_conditional_compilation_are_refused() {
        let generic = BASE.replace("int Add(int a, int b)", "int Add<T>(int a, int b)");
        assert!(compare("c.cs", &generic, &generic.replace("return a + b;", "return a - b;")).unwrap_err().reason == Reason::Generic);
        let generic_type = BASE.replace("class C\n", "class C<T>\n");
        assert!(compare("c.cs", &generic_type, &generic_type.replace("return a + b;", "return a - b;")).is_err());
        // 戻り値の型や基底の型の `<` は、ジェネリックなメソッドではない。
        let plain = BASE.replace("class C\n", "class C : System.Collections.Generic.List<int>\n").replace("int Add(int a, int b)", "List<int> Add(int a, int b)");
        assert!(compare("c.cs", &plain, &plain.replace("return a + b;", "return a - b;")).is_ok());
        let record = BASE.replace("class C\n", "record struct C<T>(int A)\n");
        assert!(compare("c.cs", &record, &record.replace("return a + b;", "return a - b;")).is_err(), "record struct の型引数");
        let conditional = BASE.replace("        return a + b;\n", "#if DEBUG\n        return a + b;\n#endif\n");
        assert!(compare("c.cs", &conditional, &conditional).unwrap_err().reason == Reason::Uses("#if".into()));
        let region = BASE.replace("    int field = 1;\n", "    #region 領域\n    int field = 1;\n    #endregion\n");
        assert!(compare("c.cs", &region, &region).is_ok(), "#region は問わない");
    }

    /// 字句の境目: 文字列と文字の中の括弧と注記の印、逐語的な文字列、生の文字列、補間の入れ子。
    #[test]
    fn braces_inside_literals_and_comments_do_not_count() {
        let tricky = BASE.replace("return a + b;", "var s = \"{ // }\" + @\"a \"\" } b\" + '}' + \"\"\"\n raw } \" \n\"\"\"; /* } */ var t = $\"x{(a > 0 ? \"{\" : $\"{b}\")}y\"; return a + b;");
        let refusal = compare("c.cs", BASE, &tricky).unwrap_err();
        assert_eq!(refusal.reason, Reason::Uses("$\"…\"".into()), "本体の書き換えとして読め、補間文字列で断る");
        let plain = tricky.replace("var t = $\"x{(a > 0 ? \"{\" : $\"{b}\")}y\"; ", "");
        assert_eq!(compare("c.cs", BASE, &plain).unwrap().bodies.len(), 1);
        assert!(compare("c.cs", BASE, &BASE.replace("return a + b;", "return \"open")).is_err(), "閉じない文字列");
    }
}
