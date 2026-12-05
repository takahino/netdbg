//! ローカル関数を、外のメソッドの中に戻すための見分け（D-123）。
//!
//! Roslyn は、メソッド `M` の中のローカル関数 `F` を、同じ型のメソッド `<M>g__F|N_K` にする。何も捕まえないものは静的
//! メソッド（`this` だけを使うものはインスタンスメソッド）。変数を捕まえるものは、表示用のクラスを引数（構造体なら
//! `ref`）に受けるか、表示用のクラスのメソッドになる。外のメソッドがジェネリックなら、その型引数がローカル関数の型引数として
//! 前に足される。
//!
//! 最初の版は、何も捕まえない（表示用のクラスの引数を持たない）、型引数の無いものだけを、M の本体の最後にローカル関数として
//! 書く。M の中に書けると確かめられないもの（M のほかから呼ぶ、名前が重なる）は、今までどおり型のメソッドとして書く。
//!
//! M がオーバーロードで名前が重なるときは、`|N_K` の N（Roslyn が型のメンバーにつける番号）で、どの M かを決める。同じ M の
//! ラムダ（`<M>b__N_K`）、表示用のクラス（`<>c__DisplayClassN_K`）、状態機械（`<M>d__N`）、ラムダの使い回しのフィールド
//! （`<>9__N_K`）も同じ N なので、それぞれの M の IL が参照するものの番号と突き合わせる。

use super::names::{ident, Names};
use super::sig::Ty;
use crate::debugger::metadata::{METHOD_DEF, TYPE_DEF};
use std::collections::{HashMap, HashSet};

/// 戻すローカル関数 1 つ: 外のメソッドの行と、ローカル関数の名前。
#[derive(Debug, Clone, PartialEq)]
pub struct LocalFunction {
    pub container: u32,
    pub name: String,
}

/// `<M>g__F|N_K` を M と F に分ける。M に `<` `>` `.` が入ることがある（`<Main>$`、明示的な実装）ので、最後の `>g__` で切る。
pub fn split_name(raw: &str) -> Option<(&str, &str)> {
    let rest = raw.strip_prefix('<')?;
    let at = rest.rfind(">g__")?;
    let container = &rest[..at];
    let tail = &rest[at + 4..];
    let (name, _) = tail.split_once('|')?;
    (!container.is_empty() && !name.is_empty()).then_some((container, name))
}

/// 型 `type_row` のメソッドのうち、外のメソッドの中に戻すローカル関数。`nested` は型の行から入れ子の型の行への表（参照を
/// 入れ子の型のメソッドからも探す）。
pub fn local_functions(names: &Names, image: &[u8], type_row: u32, nested: &HashMap<u32, Vec<u32>>) -> HashMap<u32, LocalFunction> {
    let md = names.md;
    // コンパイラの作った型（`<>c`、表示用のクラス、状態機械）の中のものは扱わない。
    if md.string(md.cell(TYPE_DEF, type_row, 1)).starts_with('<') {
        return HashMap::new();
    }
    let methods: Vec<u32> = md.child_rows(TYPE_DEF, type_row, 5, METHOD_DEF).collect();
    let name_of = |row: u32| md.string(md.cell(METHOD_DEF, row, 3));
    // 型のメンバーの名前（同じ名前のローカル関数は、外のメソッドの中で型のメンバーを隠すので、戻さない）。
    let mut members: HashSet<String> = methods.iter().map(|&m| name_of(m).to_string()).collect();
    members.extend(names.md.child_rows(TYPE_DEF, type_row, 4, crate::debugger::metadata::FIELD).map(|f| md.string(md.cell(crate::debugger::metadata::FIELD, f, 1)).to_string()));
    members.extend(names.properties(type_row).into_iter().map(|p| p.name));
    for &inner in nested.get(&type_row).into_iter().flatten() {
        members.insert(super::names::without_arity(md.string(md.cell(TYPE_DEF, inner, 1))).to_string());
    }
    let mut candidates: HashMap<u32, LocalFunction> = HashMap::new();
    let mut ordinals: HashMap<u32, HashSet<u32>> = HashMap::new();
    for &row in &methods {
        let Some((container_name, name)) = split_name(name_of(row)) else { continue };
        if container_name == ".ctor" || container_name == ".cctor" || md.cell(METHOD_DEF, row, 0) == 0 || !names.method_generics(row).is_empty() {
            continue;
        }
        let Some(sig) = names.method_def_sig(row) else { continue };
        // 表示用のクラス（やコンパイラの作った型）を受けるもの（変数を捕まえる）は、末尾に並ぶ `ref 構造体の表示用のクラス`
        // だけ受け入れる（D-123 の 2 版。外のメソッドが構造体を戻せなければ、その引数を受けるローカル関数として書く）。
        let tail = struct_parameters(names, &sig.params);
        if sig.params[..sig.params.len() - tail].iter().any(|ty| compiler_type(names, ty)) {
            continue;
        }
        let Some(container) = container_of(names, image, &methods, container_name, name_of(row), &mut ordinals) else { continue };
        if !names.method_generics(container).is_empty() || members.contains(name) || ident(name) != name {
            continue;
        }
        candidates.insert(row, LocalFunction { container, name: name.to_string() });
    }
    if candidates.is_empty() {
        return candidates;
    }
    // 同じ外のメソッドで、名前の重なるローカル関数（別のスコープのもの）は、どれも戻さない（同じスコープに並べると CS0128）。
    let mut seen: HashMap<(u32, String), usize> = HashMap::new();
    for f in candidates.values() {
        *seen.entry((f.container, f.name.clone())).or_insert(0) += 1;
    }
    candidates.retain(|_, f| seen.get(&(f.container, f.name.clone())) == Some(&1));
    // 引数の名前と重なるローカル関数も戻さない（外のメソッドと、そのローカル関数の引数）。
    let parameter_names = |row: u32| -> Vec<String> { names.method_def_sig(row).map(|sig| names.parameters(row, &sig).into_iter().map(|p| p.name).collect()).unwrap_or_default() };
    let clashing: Vec<u32> = candidates
        .iter()
        .filter(|(_, f)| {
            let mut scope: Vec<String> = parameter_names(f.container);
            for (other, g) in &candidates {
                if g.container == f.container {
                    scope.extend(parameter_names(*other));
                }
            }
            scope.contains(&f.name)
        })
        .map(|(row, _)| *row)
        .collect();
    for row in clashing {
        candidates.remove(&row);
    }
    // 参照元: 型と入れ子の型の、すべてのメソッドの IL の呼び出しとデリゲートの作成。
    let mut referrers: HashMap<u32, HashSet<u32>> = HashMap::new();
    let mut scanned = Vec::new();
    collect_types(type_row, nested, &mut scanned);
    for t in scanned {
        for method in md.child_rows(TYPE_DEF, t, 5, METHOD_DEF) {
            let rva = md.cell(METHOD_DEF, method, 0);
            if rva == 0 {
                continue;
            }
            let Ok(body) = super::body::read(image, rva) else { continue };
            for instruction in crate::debugger::il::instructions(body.code) {
                let crate::debugger::il::Value::Token(token) = instruction.value else { continue };
                if !matches!(token >> 24, 0x06 | 0x0A) {
                    continue;
                }
                if let Some(target) = names.method_definition(token) {
                    if candidates.contains_key(&target) {
                        referrers.entry(target).or_default().insert(method);
                    }
                }
            }
        }
    }
    // async として書ける外のメソッドとローカル関数の、状態機械の MoveNext（そこからの呼び出しは、M の中の呼び出しになる）。
    // 参照元に MoveNext があるときだけ調べる（`prepare_async` は重い）。
    let needs_async = referrers.values().flatten().any(|&r| name_of(r) == "MoveNext" || name_of(r).ends_with(".MoveNext"));
    let mut moves: HashMap<u32, u32> = HashMap::new();
    if needs_async {
        let rows: HashSet<u32> = candidates.iter().flat_map(|(row, f)| [*row, f.container]).collect();
        for row in rows {
            if let Some(move_next) = async_move_next(names, image, row) {
                moves.insert(row, move_next);
            }
        }
    }
    // 参照元が、外のメソッドと、戻すと決めた兄弟のローカル関数（と、それが async なら状態機械の MoveNext）だけのものを
    // 残す。外したものから呼ばれるものも外れるので、変わらなくなるまで繰り返す。
    loop {
        let accepted: HashSet<u32> = candidates.keys().copied().collect();
        let allowed_for = |container: u32| -> HashSet<u32> {
            let mut allowed: HashSet<u32> = std::iter::once(container).chain(accepted.iter().copied().filter(|r| candidates[r].container == container)).collect();
            let kickoffs: Vec<u32> = allowed.iter().copied().collect();
            for kickoff in kickoffs {
                if let Some(&move_next) = moves.get(&kickoff) {
                    allowed.insert(move_next);
                }
            }
            allowed
        };
        let rejected: Vec<u32> = candidates
            .iter()
            .filter(|(row, f)| {
                let allowed = allowed_for(f.container);
                referrers.get(row).is_some_and(|from| from.iter().any(|r| !allowed.contains(r)))
            })
            .map(|(row, _)| *row)
            .collect();
        if rejected.is_empty() {
            break;
        }
        for row in rejected {
            candidates.remove(&row);
        }
    }
    candidates
}

/// 名前が `container_name` の外のメソッドのうち、ローカル関数 `raw`（`<M>g__F|N_K`）を入れているもの。オーバーロードで
/// 名前が重なるときは、N を IL が参照する番号に持つ版が 1 つだけのときに、その版。`ordinals` は版ごとの番号の覚え。
fn container_of(names: &Names, image: &[u8], methods: &[u32], container_name: &str, raw: &str, ordinals: &mut HashMap<u32, HashSet<u32>>) -> Option<u32> {
    let md = names.md;
    let same: Vec<u32> = methods.iter().copied().filter(|&m| md.string(md.cell(METHOD_DEF, m, 3)) == container_name).collect();
    if let [only] = same.as_slice() {
        return Some(*only);
    }
    let ordinal = function_ordinal(raw)?;
    let mut found = same.into_iter().filter(|&m| ordinals.entry(m).or_insert_with(|| referenced_ordinals(names, image, m, container_name)).contains(&ordinal));
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// `<M>g__F|N_K`（クラスの表示用のクラスのメソッドは `<M>g__F|N`）の N。
pub(super) fn function_ordinal(raw: &str) -> Option<u32> {
    let tail = &raw[raw.rfind('|')? + 1..];
    leading_number(tail.split('_').next()?)
}

/// 文字列の頭の数字（数字だけでできているときだけ）。
fn leading_number(text: &str) -> Option<u32> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse().ok()).flatten()
}

/// `<prefix>` の後ろの、`_` の前までの番号。
fn number_after(raw: &str, prefix: &str) -> Option<u32> {
    leading_number(raw.strip_prefix(prefix)?.split('_').next()?)
}

/// 外のメソッド `row`（名前は `container_name`）の IL が参照する、コンパイラの作ったメソッド、型、フィールドの番号 N。
fn referenced_ordinals(names: &Names, image: &[u8], row: u32, container_name: &str) -> HashSet<u32> {
    use crate::debugger::il::{instructions, Value};
    let md = names.md;
    let mut out = HashSet::new();
    let rva = md.cell(METHOD_DEF, row, 0);
    if rva == 0 {
        return out;
    }
    let Ok(body) = super::body::read(image, rva) else { return out };
    let own = format!("<{container_name}>");
    // 表示用のクラス（`<>c__DisplayClassN_K`）と、状態機械（`<M>d__N`）。
    let type_ordinal = |type_row: u32| -> Option<u32> {
        let name = md.string(md.cell(TYPE_DEF, type_row, 1));
        number_after(name, "<>c__DisplayClass").or_else(|| number_after(name, &format!("{own}d__")))
    };
    // ラムダ（`<M>b__N_K`）と、ローカル関数（`<M>g__F|N_K`）。
    let method_ordinal = |method: u32| -> Option<u32> {
        let name = md.string(md.cell(METHOD_DEF, method, 3));
        let rest = name.strip_prefix(own.as_str())?;
        number_after(rest, "b__").or_else(|| rest.starts_with("g__").then(|| function_ordinal(rest)).flatten())
    };
    for instruction in instructions(body.code) {
        let Value::Token(token) = instruction.value else { continue };
        let ordinal = match token >> 24 {
            0x02 => type_ordinal(token & 0x00FF_FFFF),
            0x06 | 0x0A | 0x2B => match names.method_definition(token) {
                Some(method) => method_ordinal(method).or_else(|| md.declaring_type(method).and_then(type_ordinal)),
                None => field_ordinal(names, token, &type_ordinal),
            },
            0x04 => field_ordinal(names, token, &type_ordinal),
            _ => None,
        };
        out.extend(ordinal);
    }
    out
}

/// フィールドの番号: ラムダの使い回し（`<>9__N_K`）か、表示用のクラスか状態機械のフィールド。
fn field_ordinal(names: &Names, token: u32, type_ordinal: &dyn Fn(u32) -> Option<u32>) -> Option<u32> {
    let (declaring, name) = super::closures::field_of(names, token)?;
    number_after(name, "<>9__").or_else(|| type_ordinal(declaring))
}

/// 型と、その入れ子の型（入れ子の入れ子も）の行。
fn collect_types(row: u32, nested: &HashMap<u32, Vec<u32>>, out: &mut Vec<u32>) {
    out.push(row);
    for &inner in nested.get(&row).into_iter().flatten() {
        collect_types(inner, nested, out);
    }
}

/// 引数の型が、コンパイラの作った型（`<>c__DisplayClass` など。`ref` も）か。
pub(super) fn compiler_type(names: &Names, ty: &Ty) -> bool {
    match ty.unmodified() {
        Ty::ByRef(inner) => compiler_type(names, inner),
        Ty::Named { token, .. } | Ty::Generic { token, .. } if (*token >> 24) as usize == TYPE_DEF => names.md.string(names.md.cell(TYPE_DEF, *token & 0x00FF_FFFF, 1)).starts_with('<'),
        _ => false,
    }
}

/// 引数の末尾に並ぶ `ref 構造体の表示用のクラス`（変数を捕まえるローカル関数が受ける。スコープごとに 1 つ）の数。
pub(super) fn struct_parameters(names: &Names, params: &[Ty]) -> usize {
    params.iter().rev().take_while(|ty| matches!(ty.unmodified(), Ty::ByRef(inner) if display_struct(names, inner).is_some())).count()
}

/// 型が、値型の表示用のクラス（`<>c__DisplayClassN_K`。ジェネリックでないもの）なら、その型の行。
pub(super) fn display_struct(names: &Names, ty: &Ty) -> Option<u32> {
    let Ty::Named { token, value_type: true } = ty.unmodified() else { return None };
    if (*token >> 24) as usize != TYPE_DEF {
        return None;
    }
    let row = *token & 0x00FF_FFFF;
    names.md.string(names.md.cell(TYPE_DEF, row, 1)).starts_with("<>c__DisplayClass").then_some(row)
}

/// async メソッドとして書ける（`prepare_async` が通る）なら、その状態機械の MoveNext の行。
fn async_move_next(names: &Names, image: &[u8], kickoff: u32) -> Option<u32> {
    let rva = names.md.cell(METHOD_DEF, kickoff, 0);
    let body = super::body::read(image, rva).ok()?;
    super::csharp::prepare_async(names, image, kickoff, &body).map(|asynced| asynced.machine.move_next)
}

#[cfg(test)]
mod tests {
    use super::split_name;

    #[test]
    fn splits_local_function_names() {
        assert_eq!(split_name("<Main>g__Twice|0_0"), Some(("Main", "Twice")));
        assert_eq!(split_name("<<Main>$>g__Local|0_1"), Some(("<Main>$", "Local")));
        assert_eq!(split_name("<get_Value>g__Compute|3_0"), Some(("get_Value", "Compute")));
        assert_eq!(split_name("<Main>b__0_0"), None);
        assert_eq!(split_name("<Main>g__Old0_0"), None);
    }

    #[test]
    fn reads_method_ordinals() {
        assert_eq!(super::function_ordinal("<Main>g__Twice|12_0"), Some(12));
        assert_eq!(super::function_ordinal("<Main>g__Bump|3"), Some(3));
        assert_eq!(super::function_ordinal("<Main>g__Bump|x_0"), None);
        assert_eq!(super::number_after("<>c__DisplayClass7_1", "<>c__DisplayClass"), Some(7));
        assert_eq!(super::number_after("<Run>d__4", "<Run>d__"), Some(4));
        assert_eq!(super::number_after("<>9__", "<>9__"), None);
    }
}
