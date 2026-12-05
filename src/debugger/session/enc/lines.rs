//! 書き換えの前後の行（D-059 の第 2 段階、D-113 の土台 3）。
//!
//! - 行のずれ（`LineUpdate`）: 中身が同じまま、上の行が増えたり減ったりして動いたメンバー。PDB の行をずらす。
//! - 行の対応（`LineMap`）: 書き換えたメソッドの、新旧で同じ文字の行の組。止まっている関数を新しい版に乗り換える位置を
//!   決める。
//!
//! 補助（`tools/encdelta`）は、どちらも JSON で返す（`lineUpdates`、`lineMaps`）。差分を Rust で作る道は、同じ型を
//! ここの `line_map` で作る。規則は補助の `EditAnalyzer.LineMap` と同じ（前後の空白を除いた行の、最長共通部分列）。

use serde_json::Value;

/// 文書 `file` の `start_line`..=`end_line`（前のソースの行。1 始まり）にあるメンバーが、`delta` 行動いた。
#[derive(Clone, Debug, PartialEq)]
pub(super) struct LineUpdate {
    pub file: String,
    pub start_line: u32,
    pub end_line: u32,
    pub delta: i32,
}

/// 文書 `file` の `old_start_line`..=`old_end_line`（前のソースの行）にあるメソッドの、（古い行、新しい行）の組。
#[derive(Clone, Debug, PartialEq)]
pub(super) struct LineMap {
    pub file: String,
    pub old_start_line: u32,
    pub old_end_line: u32,
    pub lines: Vec<(u32, u32)>,
}

impl LineUpdate {
    /// 補助の応答の `lineUpdates`。形の合わない項目は飛ばす。
    pub fn from_reply(reply: &Value) -> Vec<LineUpdate> {
        let items = reply.get("lineUpdates").and_then(Value::as_array).into_iter().flatten();
        items
            .filter_map(|item| {
                let number = |key: &str| item.get(key).and_then(Value::as_u64).map(|n| n as u32);
                Some(LineUpdate { file: item.get("file")?.as_str()?.to_string(), start_line: number("startLine")?, end_line: number("endLine")?, delta: item.get("delta")?.as_i64()? as i32 })
            })
            .collect()
    }
}

impl LineMap {
    /// 補助の応答の `lineMaps`。形の合わない項目は飛ばす。
    pub fn from_reply(reply: &Value) -> Vec<LineMap> {
        let items = reply.get("lineMaps").and_then(Value::as_array).into_iter().flatten();
        items
            .filter_map(|item| {
                let number = |key: &str| item.get(key).and_then(Value::as_u64).map(|n| n as u32);
                let pairs = item.get("lines").and_then(Value::as_array).into_iter().flatten();
                let lines = pairs.filter_map(|pair| Some((pair.get(0)?.as_u64()? as u32, pair.get(1)?.as_u64()? as u32))).collect();
                Some(LineMap { file: item.get("file")?.as_str()?.to_string(), old_start_line: number("oldStartLine")?, old_end_line: number("oldEndLine")?, lines })
            })
            .collect()
    }
}

/// 書き換えたメソッドの行の対応を作る。`old` と `new` はソース全体、範囲はメソッドの行（1 始まり、両端を含む）。
/// 行は前後の空白を除いて比べる（字下げだけを変えた行も対応させる）。
pub(super) fn line_map(file: &str, old: &str, old_lines: (u32, u32), new: &str, new_lines: (u32, u32)) -> LineMap {
    let slice = |text: &str, (first, last): (u32, u32)| -> Vec<String> { text.lines().skip(first as usize - 1).take((last + 1 - first) as usize).map(|line| line.trim().to_string()).collect() };
    let (a, b) = (slice(old, old_lines), slice(new, new_lines));
    let lines = longest_common_subsequence(&a, &b).into_iter().map(|(i, j)| (old_lines.0 + i as u32, new_lines.0 + j as u32)).collect();
    LineMap { file: file.to_string(), old_start_line: old_lines.0, old_end_line: old_lines.1, lines }
}

/// 最長共通部分列の添字の組。同じ長さの候補が複数あるときは、補助と同じく、前の列を先に進める方を選ぶ。
fn longest_common_subsequence(a: &[String], b: &[String]) -> Vec<(usize, usize)> {
    let width = b.len() + 1;
    let mut table = vec![0u32; (a.len() + 1) * width];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            table[i * width + j] = if a[i] == b[j] { table[(i + 1) * width + j + 1] + 1 } else { table[(i + 1) * width + j].max(table[i * width + j + 1]) };
        }
    }
    let mut pairs = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            pairs.push((i, j));
            i += 1;
            j += 1;
        } else if table[(i + 1) * width + j] >= table[i * width + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/enc").join(name)).unwrap()
    }

    /// Main（12〜21 行）の書き換え: 出力の文字列を変えた 19 行目だけが対応しない。
    #[test]
    fn the_unchanged_lines_of_an_edited_method_are_paired() {
        let map = line_map("Program.cs", &fixture("Program.cs.txt"), (12, 21), &fixture("Program.1.cs.txt"), (12, 21));
        assert_eq!((map.old_start_line, map.old_end_line), (12, 21));
        let expected: Vec<(u32, u32)> = (12..=21).filter(|&line| line != 19).map(|line| (line, line)).collect();
        assert_eq!(map.lines, expected);
    }

    /// 行を足すと、その後ろの行は動いた先と対応し、字下げだけの違いは同じ行とみなす。
    #[test]
    fn inserted_lines_shift_the_pairs_after_them() {
        let old = "void F()\n{\n    a();\n    b();\n}\n";
        let new = "void F()\n{\n    a();\n    added();\n        b();\n}\n";
        assert_eq!(line_map("x.cs", old, (1, 5), new, (1, 6)).lines, [(1, 1), (2, 2), (3, 3), (4, 5), (5, 6)]);
    }

    #[test]
    fn the_helper_reply_is_read_into_the_same_types() {
        let reply = json!({
            "lineUpdates": [{ "file": "a.cs", "startLine": 3, "endLine": 7, "delta": -2 }, { "file": "broken" }],
            "lineMaps": [{ "file": "a.cs", "oldStartLine": 10, "oldEndLine": 12, "lines": [[10, 10], [12, 13]] }],
        });
        assert_eq!(LineUpdate::from_reply(&reply), [LineUpdate { file: "a.cs".into(), start_line: 3, end_line: 7, delta: -2 }]);
        assert_eq!(LineMap::from_reply(&reply), [LineMap { file: "a.cs".into(), old_start_line: 10, old_end_line: 12, lines: vec![(10, 10), (12, 13)] }]);
        assert!(LineMap::from_reply(&json!({})).is_empty());
    }
}
