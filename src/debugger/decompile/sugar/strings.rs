//! 文字列: `string.Concat` の連結と、文字列の補間（.NET の DefaultInterpolatedStringHandler、.NET Framework の string.Format）。

use super::*;

/// `string.Concat(a, b, c)`（引数がすべて string のもの）→ `a + b + c`。
pub(super) fn concat(context: &Context, body: &mut Vec<Stmt>) {
    fn rewrite(context: &Context, expr: &mut Expr) {
        for child in expr.children_mut() {
            rewrite(context, child);
        }
        let Expr::Call { method, target: None, args, .. } = expr else { return };
        let Some(m) = context.names.method_ref(*method, &Default::default()) else { return };
        if m.name != "Concat" || m.declaring != "string" {
            return;
        }
        // 5 つ以上は、string の配列で渡している（`string.Concat(new string[] { … })`）。
        let parts: Vec<Expr> = match (args.as_slice(), m.sig.params.as_slice()) {
            ([Expr::ArrayInit { values, .. }], [Ty::SzArray(element)]) if **element == Ty::String && values.len() >= 2 => values.clone(),
            (_, params) if (2..=4).contains(&args.len()) && params.iter().all(|p| *p == Ty::String) => std::mem::take(args),
            _ => return,
        };
        let mut parts = parts.into_iter();
        let first = parts.next().unwrap_or(Expr::Str(String::new()));
        *expr = parts.fold(first, |left, right| Expr::Binary(BinOp::Add, left.boxed(), right.boxed()));
    }
    for_each_block(body, &mut |block| {
        for stmt in block.iter_mut() {
            for e in stmt.expressions_mut() {
                rewrite(context, e);
            }
        }
    });
}

/// .NET 9 以降を参照する `'"' + text + c` の形を、`+` に戻す:
/// `c = q; t0 = new ReadOnlySpan<char>(in c); t1 = (ReadOnlySpan<char>)text; … string.Concat(t0, t1) …`。
/// スパンの変数のままだと、古い言語の版で書けない（CS8773、CS8168）。
pub(super) fn span_concat(context: &Context, body: &mut Vec<Stmt>) {
    let mut temps: HashMap<u32, usize> = HashMap::new();
    visit_expressions(body, &mut |e| {
        if let Expr::Temp(t) = e {
            *temps.entry(*t).or_insert(0) += 1;
        }
    });
    let locals = occurrences_with_lambdas(context, body);
    for_each_block(body, &mut |block| {
        let mut j = 1;
        while j < block.len() {
            match span_concat_at(context, block, j, &temps, &locals) {
                Some(first) => j = first + 1,
                None => j += 1,
            }
        }
    });
}

/// `block[j]` の中の 1 つを戻す。戻したら、その文の新しい位置。
fn span_concat_at(context: &Context, block: &mut Vec<Stmt>, j: usize, temps: &HashMap<u32, usize>, locals: &HashMap<u16, usize>) -> Option<usize> {
    let mut call = None;
    block[j].for_each_expression(&mut |e| {
        e.walk(&mut |e| {
            if let Expr::Call { method, target: None, args, .. } = e {
                if call.is_none()
                    && (2..=4).contains(&args.len())
                    && context.names.method_ref(*method, &Default::default()).is_some_and(|m| m.name == "Concat" && m.declaring == "string" && m.sig.params.iter().all(|p| matches!(p.unmodified(), Ty::Generic { .. })))
                {
                    call = Some(e.clone());
                }
            }
        })
    });
    let call = call?;
    let Expr::Call { args, .. } = &call else { return None };
    if !nothing_before(&block[j], &call) {
        return None;
    }
    let start = (0..j).rev().take_while(|&i| matches!(&block[i].kind, StmtKind::Assign(Expr::Temp(_) | Expr::Local(_), _))).last()?;
    let find = |variable: &Expr| {
        (start..j).find_map(|i| match &block[i].kind {
            StmtKind::Assign(target, value) if target == variable => Some((i, value.clone())),
            _ => None,
        })
    };
    let mut removed = Vec::new();
    let mut parts = Vec::new();
    for arg in args {
        let value = match arg {
            Expr::Temp(t) if temps.get(t) == Some(&2) => {
                let (i, value) = find(arg)?;
                removed.push(i);
                value
            }
            other => other.clone(),
        };
        match value {
            Expr::Convert { value, .. } => parts.push((*value, true)),
            Expr::New { args, .. } => {
                let [Expr::AddressOf(inner)] = args.as_slice() else { return None };
                match &**inner {
                    Expr::Local(l) if locals.get(l) == Some(&2) => {
                        let (i, value) = find(inner)?;
                        removed.push(i);
                        parts.push((value, false));
                    }
                    other => parts.push((other.clone(), false)),
                }
            }
            _ => return None,
        }
    }
    // 頭の 2 つが char どうしだと、C# では整数の足し算になる。間の文を飛び越えて動かさない。
    removed.sort_unstable();
    // 動かすのが文字列の定数だけなら、間に代入（使い回す変数 `c = q;`）が残っていてもよい（値も評価の順も変わらない）。
    let constant = |i: &usize| matches!(&block[*i].kind, StmtKind::Assign(_, Expr::Convert { value, .. }) if matches!(**value, Expr::Str(_)));
    let adjacent = removed.first().is_none_or(|&first| removed.len() == j - first) || removed.iter().all(constant);
    if !parts.iter().take(2).any(|(_, is_string)| *is_string) || !adjacent {
        return None;
    }
    let mut values = parts.into_iter().map(|(value, _)| value);
    let first = values.next()?;
    let sum = values.fold(first, |left, right| Expr::Binary(BinOp::Add, left.boxed(), right.boxed()));
    for e in block[j].expressions_mut() {
        substitute(e, &call, &sum);
    }
    for &i in removed.iter().rev() {
        let gone = block.remove(i);
        block[i].absorb(&gone);
    }
    Some(j - removed.len())
}

/// 補間の形にする値: 箱詰めは書かなくても起きるので外す。
fn hole(value: &Expr, alignment: Option<i64>, format: Option<String>) -> Part {
    let value = match value {
        Expr::Box { value, .. } => (**value).clone(),
        other => other.clone(),
    };
    Part::Hole { value, alignment, format }
}

/// 続けて並んだ文字列の部分を 1 つにする。
fn push_text(parts: &mut Vec<Part>, text: &str) {
    match parts.last_mut() {
        Some(Part::Text(last)) => last.push_str(text),
        _ => parts.push(Part::Text(text.to_string())),
    }
}

/// 補間の書式に書ける文字か（`"`、`\`、括弧、改行は、補間の書式の中では意味が変わる）。
fn plain_format(format: &str) -> bool {
    !format.is_empty() && !format.contains(['"', '\\', '{', '}', '\n', '\r'])
}

/// `h = new DefaultInterpolatedStringHandler(n, m); h.AppendLiteral("a"); h.AppendFormatted(x); … h.ToStringAndClear() …` →
/// `… $"a{x}" …`（.NET 6 以降のコンパイラの形。h はここでしか使わない）。系列点は、まとめた先の文に残す。
pub(super) fn interpolated_handlers(context: &Context, block: &mut Vec<Stmt>) {
    let mut i = 0;
    while i + 1 < block.len() {
        let rewritten = (|| {
            let (handler, created) = match &block[i].kind {
                StmtKind::Assign(h @ (Expr::Local(_) | Expr::Temp(_)), created) => (h.clone(), created),
                StmtKind::Declare { local, value } => (Expr::Local(*local), value),
                _ => return None,
            };
            let Expr::New { method, .. } = created else { return None };
            if !context.names.method_ref(*method, &Default::default()).is_some_and(|m| m.declaring.ends_with("DefaultInterpolatedStringHandler")) {
                return None;
            }
            let on_handler = |target: &Expr| match target {
                Expr::AddressOf(inner) => **inner == handler,
                other => *other == handler,
            };
            let mut parts = Vec::new();
            let mut j = i + 1;
            while j < block.len() {
                let StmtKind::Expr(call @ Expr::Call { target: Some(target), args, .. }) = &block[j].kind else { break };
                if !on_handler(target) || args.iter().any(|a| mentions(a, &handler)) {
                    break;
                }
                match (call_name(context, call)?.0.as_str(), args.as_slice()) {
                    ("AppendLiteral", [Expr::Str(text)]) => push_text(&mut parts, text),
                    ("AppendFormatted", [value]) => parts.push(hole(value, None, None)),
                    ("AppendFormatted", [value, Expr::Int(alignment)]) => parts.push(hole(value, Some(*alignment), None)),
                    ("AppendFormatted", [value, Expr::Str(format)]) if plain_format(format) => parts.push(hole(value, None, Some(format.clone()))),
                    ("AppendFormatted", [value, Expr::Null]) => parts.push(hole(value, None, None)),
                    ("AppendFormatted", [value, Expr::Int(alignment), Expr::Str(format)]) if plain_format(format) => parts.push(hole(value, Some(*alignment), Some(format.clone()))),
                    _ => break,
                }
                j += 1;
            }
            if j >= block.len() || parts.is_empty() {
                return None;
            }
            // 作る文、足す文、文字列にする所のほかで、h を使っていない。
            if occurrences(block, &handler) != j - i + 1 {
                return None;
            }
            let value = Expr::Interpolated(parts);
            let mut next = block[j].clone();
            let mut replaced = 0;
            for e in next.expressions_mut() {
                e.walk_mut(&mut |e| {
                    let is_finish = matches!(e, Expr::Call { target: Some(target), args, .. } if args.is_empty() && on_handler(target)) && call_name(context, e).is_some_and(|(name, _)| name == "ToStringAndClear");
                    if is_finish {
                        *e = value.clone();
                        replaced += 1;
                    }
                });
            }
            if replaced != 1 {
                return None;
            }
            let mut stmt = Stmt::new(next.kind.clone(), block[i].il);
            for absorbed in &block[i..=j] {
                stmt.absorb(absorbed);
            }
            Some((stmt, j))
        })();
        if let Some((stmt, j)) = rewritten {
            block.splice(i..=j, [stmt]);
        }
        i += 1;
    }
}

/// `string.Format` の書式の部品: 文字列そのものか、`{番号,幅:書式}`。
#[derive(Debug, PartialEq)]
pub(super) enum FormatItem {
    Text(String),
    Hole { index: usize, alignment: Option<i64>, format: Option<String> },
}

/// `string.Format` の書式を読む（`{{` と `}}` は括弧そのもの）。読めないもの（閉じない括弧、対の無い `}`、補間に書けない
/// 書式）は `None`。元のコードなら実行のときに FormatException になるので、補間の形にはしない。
pub(super) fn parse_format(format: &str) -> Option<Vec<FormatItem>> {
    let mut items = Vec::new();
    let mut text = String::new();
    let mut chars = format.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' | '}' if chars.peek() == Some(&c) => {
                chars.next();
                text.push(c);
            }
            '{' => {
                let mut item = String::new();
                let closed = chars.by_ref().any(|c| {
                    if c == '}' {
                        return true;
                    }
                    item.push(c);
                    false
                });
                if !closed {
                    return None;
                }
                let (head, format) = match item.split_once(':') {
                    Some((head, format)) => (head, Some(format.to_string())),
                    None => (item.as_str(), None),
                };
                let (index, alignment) = match head.split_once(',') {
                    Some((index, alignment)) => (index, Some(alignment.trim().parse::<i64>().ok()?)),
                    None => (head, None),
                };
                if format.as_deref().is_some_and(|f| !plain_format(f)) {
                    return None;
                }
                if !text.is_empty() {
                    items.push(FormatItem::Text(std::mem::take(&mut text)));
                }
                items.push(FormatItem::Hole { index: index.trim().parse().ok()?, alignment, format });
            }
            '}' => return None,
            other => text.push(other),
        }
    }
    if !text.is_empty() {
        items.push(FormatItem::Text(text));
    }
    Some(items)
}
/// `string.Format("{0} has {1:F2}", a, b)`（.NET Framework のコンパイラの形）→ `$"{a} has {b:F2}"`。値の順に穴を書く書式
/// （値を読む順が変わらない）か、値に副作用が無いときだけ。
pub(super) fn format_interpolation(context: &Context, expr: &Expr) -> Option<Expr> {
    let Expr::Call { target: None, args, .. } = expr else { return None };
    let (name, declaring) = call_name(context, expr)?;
    if name != "Format" || !(declaring == "string" || declaring.ends_with(".String")) {
        return None;
    }
    let [Expr::Str(format), rest @ ..] = args.as_slice() else { return None };
    let values: Vec<&Expr> = match rest {
        [Expr::ArrayInit { values, .. }] => values.iter().collect(),
        // 引数が 1 つなら、`object[]` の変数を渡す（params の配列そのもの）呼び出しと見分けられない。型の分かる形だけ。
        [single @ (Expr::Box { .. } | Expr::Str(_))] => vec![single],
        many @ [_, _] | many @ [_, _, _] => many.iter().collect(),
        _ => return None,
    };
    let mut parts = Vec::new();
    let mut used = Vec::new();
    for item in parse_format(format)? {
        match item {
            FormatItem::Text(text) => push_text(&mut parts, &text),
            FormatItem::Hole { index, alignment, format } => {
                used.push(index);
                parts.push(hole(values.get(index)?, alignment, format));
            }
        }
    }
    // どの値も一度だけ使う。順が入れ替わるなら、どの値にも副作用が無い。
    let mut sorted = used.clone();
    sorted.sort_unstable();
    if sorted != (0..values.len()).collect::<Vec<_>>() {
        return None;
    }
    if used.windows(2).any(|w| w[0] > w[1]) && values.iter().any(|v| v.has_side_effects()) {
        return None;
    }
    Some(Expr::Interpolated(parts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hole(index: usize, alignment: Option<i64>, format: Option<&str>) -> FormatItem {
        FormatItem::Hole { index, alignment, format: format.map(str::to_string) }
    }

    #[test]
    fn format_strings_are_split_into_text_and_holes() {
        assert_eq!(parse_format("{0} has {1,5:F2} {{x}}").unwrap(), vec![hole(0, None, None), FormatItem::Text(" has ".into()), hole(1, Some(5), Some("F2")), FormatItem::Text(" {x}".into())]);
        assert_eq!(parse_format("plain").unwrap(), vec![FormatItem::Text("plain".into())]);
    }

    #[test]
    fn format_strings_that_would_throw_are_not_read() {
        assert_eq!(parse_format("{0"), None, "閉じない括弧");
        assert_eq!(parse_format("a } b"), None, "対の無い閉じ括弧");
        assert_eq!(parse_format("{x}"), None, "番号でない");
        assert_eq!(parse_format("{0:a\"b}"), None, "補間に書けない書式");
    }
}
