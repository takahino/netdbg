//! メソッドの本体の IL を書く（D-113。エディット コンティニュの差分を Rust で作るための土台）。
//!
//! 命令は `il.rs` の表で引き、評価スタックの深さを数えて max stack を出す。分岐は、まずは長い形だけを書く（短い形への
//! 詰め直しは、あとで足す。長い形でも IL として正しい）。ラベルは前にも後ろにも置け、書き終えるときに位置を埋める。
//! スタックの深さが合わない（ラベルへ来る道ごとに違う、届かない所に命令がある）ときは、書き終えるときに `Err` にする。
//! 誤った IL を `ApplyChanges` に渡さないため、確かでない形は断る側に倒す。

use crate::debugger::il::{opcode, Flow, Operand, Stack};

/// 分岐の飛び先。`IlWriter::label` で作り、`mark` で位置を決める。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Label(usize);

#[derive(Default)]
pub struct IlWriter {
    code: Vec<u8>,
    /// いまの評価スタックの深さ。届かない所（無条件の分岐、return、throw のあと）は `None`。
    depth: Option<u32>,
    max: u32,
    /// ラベルごとの「位置、そこでのスタックの深さ」。
    labels: Vec<(Option<u32>, Option<u32>)>,
    /// 分岐のオペランドの位置と、飛び先、その分岐の次の命令の位置（相対の基準）。
    fixups: Vec<(usize, Label, u32)>,
    error: Option<String>,
}

/// 長い分岐のオペコード（短い形 `br.s` などを使わない）。
const BRANCHES: &[u16] = &[0x38, 0x39, 0x3A, 0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x44, 0xDD];

impl IlWriter {
    pub fn new() -> IlWriter {
        IlWriter { depth: Some(0), ..IlWriter::default() }
    }

    pub fn label(&mut self) -> Label {
        self.labels.push((None, None));
        Label(self.labels.len() - 1)
    }

    /// ラベルの位置をここにする。届く道のスタックの深さが違えば、書き終えるときに `Err`。
    pub fn mark(&mut self, label: Label) {
        let here = self.code.len() as u32;
        let entry = &mut self.labels[label.0];
        if entry.0.is_some() {
            self.fail(format!("label {} is marked twice", label.0));
            return;
        }
        entry.0 = Some(here);
        match (self.depth, entry.1) {
            (Some(a), Some(b)) if a != b => self.fail(format!("stack depth {a} and {b} meet at label {}", label.0)),
            (None, Some(b)) => self.depth = Some(b),
            (Some(a), None) => entry.1 = Some(a),
            _ => {}
        }
    }

    /// 次の命令の位置（系列点の IL の位置）。
    pub fn position(&self) -> u32 {
        self.code.len() as u32
    }

    /// いまの評価スタックの深さ。届かない所なら `None`。
    pub fn depth(&self) -> Option<u32> {
        self.depth
    }

    /// `label` へは、あとから（後ろ向きの分岐で）いまと同じ深さで飛んでくる、と先に決める。無条件の分岐のあとに置く
    /// ラベル（Roslyn の while の本体の頭）で、そこから先の深さが分かるようにする。違う深さで飛んでくれば、書き終えるときに `Err`。
    pub fn expect_depth(&mut self, label: Label) {
        match (self.depth, self.labels[label.0].1) {
            (Some(a), Some(b)) if a != b => self.fail(format!("stack depth {a} and {b} meet at label {}", label.0)),
            (Some(a), None) => self.labels[label.0].1 = Some(a),
            _ => {}
        }
    }

    /// オペランドの無い命令（`add`、`ret`、`ldarg.0` など）。
    pub fn op(&mut self, code: u16) {
        self.emit(code, &[], None);
    }

    /// `ret`。戻り値があれば 1 つ取り出す。そのあとスタックは空でなければならない。
    pub fn ret(&mut self, returns_value: bool) {
        let expected = returns_value as u32;
        if self.depth.is_some_and(|d| d != expected) {
            self.fail(format!("ret with {} values on the stack", self.depth.unwrap_or(0)));
            return;
        }
        self.emit(0x2A, &[], Some((expected, 0)));
    }

    /// 呼び出し（`call`、`callvirt`、`newobj`）。`pop` は引数の数（インスタンスなら this を含む）、`push` は戻り値の有無。
    pub fn call(&mut self, code: u16, token: u32, pop: u32, push: u32) {
        self.emit(code, &token.to_le_bytes(), Some((pop, push)));
    }

    /// トークンを取る命令（`ldfld`、`ldstr`、`box` など）。
    pub fn token(&mut self, code: u16, token: u32) {
        self.emit(code, &token.to_le_bytes(), None);
    }

    /// 32 ビットの整数の定数。小さい値は短い形にする。
    pub fn ldc_i4(&mut self, value: i32) {
        match value {
            -1 => self.op(0x15),
            0..=8 => self.op(0x16 + value as u16),
            -128..=127 => self.emit(0x1F, &[value as i8 as u8], None),
            _ => self.emit(0x20, &value.to_le_bytes(), None),
        }
    }

    /// ローカル変数か引数の番号を取る命令（`ldloc`、`stloc`、`ldarg`、`starg`、`ldloca`、`ldarga` の 2 バイトの形）。
    pub fn var(&mut self, code: u16, index: u16) {
        self.emit(code, &index.to_le_bytes(), None);
    }

    /// 分岐（長い形）。
    pub fn branch(&mut self, code: u16, target: Label) {
        if !BRANCHES.contains(&code) {
            self.fail(format!("{code:#x} is not a long branch"));
            return;
        }
        let depth_after_pop = self.depth.map(|d| d.saturating_sub(pop_count(code)));
        self.emit(code, &0u32.to_le_bytes(), None);
        let at = self.code.len() - 4;
        self.fixups.push((at, target, self.code.len() as u32));
        // 飛び先のスタックの深さは、分岐の時点の深さ（条件はもう取り出してある）。
        let entry = &mut self.labels[target.0];
        match (depth_after_pop, entry.1) {
            (Some(a), Some(b)) if a != b => self.fail(format!("stack depth {a} and {b} meet at label {}", target.0)),
            (Some(a), None) => self.labels[target.0].1 = Some(a),
            _ => {}
        }
    }

    fn emit(&mut self, code: u16, operand: &[u8], calls: Option<(u32, u32)>) {
        let Some(op) = opcode(code) else {
            self.fail(format!("unknown opcode {code:#x}"));
            return;
        };
        let Some(depth) = self.depth else {
            self.fail(format!("{} cannot be reached", op.name));
            return;
        };
        let (pop, push) = match (op.pop, op.push, calls) {
            (Stack::Fixed(p), Stack::Fixed(q), None) => (p as u32, q as u32),
            (Stack::Call, Stack::Call, Some(counts)) => counts,
            _ => {
                self.fail(format!("{} needs its stack counts", op.name));
                return;
            }
        };
        let expected = match op.operand {
            Operand::None => 0,
            Operand::Int8 | Operand::Var8 | Operand::ShortBranch | Operand::Byte => 1,
            Operand::Var16 => 2,
            Operand::Int64 | Operand::Float64 => 8,
            Operand::Switch => {
                self.fail("switch is not written yet".into());
                return;
            }
            _ => 4,
        };
        if operand.len() != expected {
            self.fail(format!("{} takes {expected} operand bytes", op.name));
            return;
        }
        if depth < pop {
            self.fail(format!("{} pops {pop} from a stack of {depth}", op.name));
            return;
        }
        if code >> 8 == 0xFE {
            self.code.push(0xFE);
        }
        self.code.push(code as u8);
        self.code.extend_from_slice(operand);
        let after = depth - pop + push;
        self.max = self.max.max(after);
        self.depth = match op.flow {
            Flow::Branch | Flow::Return | Flow::Throw | Flow::EndHandler => None,
            _ => Some(after),
        };
    }

    fn fail(&mut self, message: String) {
        self.error.get_or_insert(message);
    }

    /// 本体（ヘッダーと IL）を書く。`local_signature` はローカル変数の StandAloneSig のトークン（無ければ 0）。
    /// 例外の節はまだ書かない（D-113 の最初の範囲では、try のある本体を断る）。
    pub fn finish(mut self, local_signature: u32) -> Result<Vec<u8>, String> {
        if let Some(error) = self.error {
            return Err(error);
        }
        if self.depth.is_some() {
            return Err("the body does not end with ret, throw or a branch".into());
        }
        for (at, label, next) in std::mem::take(&mut self.fixups) {
            let target = self.labels[label.0].0.ok_or_else(|| format!("label {} is never marked", label.0))?;
            let relative = target as i64 - next as i64;
            self.code[at..at + 4].copy_from_slice(&(relative as i32).to_le_bytes());
        }
        let size = self.code.len();
        let mut out = Vec::with_capacity(size + 12);
        if size < 64 && self.max <= 8 && local_signature == 0 {
            // tiny: 下位 2 ビットが 2、上位 6 ビットが長さ。
            out.push(((size as u8) << 2) | 0x2);
        } else {
            // fat: フラグ 3（fat）| 0x10（ローカル変数を 0 で始める）、ヘッダーの長さ 3（4 バイト単位）。
            out.extend_from_slice(&(0x3013u16).to_le_bytes());
            out.extend_from_slice(&(self.max.min(u16::MAX as u32) as u16).to_le_bytes());
            out.extend_from_slice(&(size as u32).to_le_bytes());
            out.extend_from_slice(&local_signature.to_le_bytes());
        }
        out.extend_from_slice(&self.code);
        Ok(out)
    }
}

/// 分岐が取り出す数（条件の値）。
fn pop_count(code: u16) -> u32 {
    match code {
        0x38 | 0xDD => 0,
        0x39 | 0x3A => 1,
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debugger::il::instructions;

    /// `static int Max(int a, int b) { if (a > b) return a; return b; }` を書き、読み戻す。
    #[test]
    fn a_branching_body_is_written_and_read_back() {
        let mut w = IlWriter::new();
        let else_label = w.label();
        w.op(0x02); // ldarg.0
        w.op(0x03); // ldarg.1
        w.branch(0x3E, else_label); // ble
        w.op(0x02);
        w.ret(true);
        w.mark(else_label);
        w.op(0x03);
        w.ret(true);
        let body = w.finish(0).unwrap();
        assert_eq!(body[0] & 0x3, 0x2, "tiny のヘッダー");
        let code = &body[1..];
        assert_eq!(code.len(), (body[0] >> 2) as usize);
        let read: Vec<_> = instructions(code).collect();
        assert_eq!(read.iter().map(|i| i.op.name).collect::<Vec<_>>(), ["ldarg.0", "ldarg.1", "ble", "ldarg.0", "ret", "ldarg.1", "ret"]);
        assert_eq!(read[2].targets(), &[read[5].offset], "分岐が else のラベルを指す");
    }

    #[test]
    fn large_constants_calls_and_locals_use_a_fat_header() {
        let mut w = IlWriter::new();
        w.ldc_i4(1000);
        w.ldc_i4(-1);
        w.ldc_i4(5);
        w.op(0x58); // add
        w.op(0x58);
        w.call(0x28, 0x0A00_0001, 1, 0); // call void Console::WriteLine(int)
        w.ret(false);
        let body = w.finish(0x1100_0001).unwrap();
        assert_eq!(u16::from_le_bytes([body[0], body[1]]) & 0x3, 0x3, "fat");
        assert_eq!(u16::from_le_bytes([body[2], body[3]]), 3, "max stack");
        assert_eq!(u32::from_le_bytes([body[8], body[9], body[10], body[11]]), 0x1100_0001);
        let names: Vec<_> = instructions(&body[12..]).map(|i| i.op.name).collect();
        assert_eq!(names, ["ldc.i4", "ldc.i4.m1", "ldc.i4.5", "add", "add", "call", "ret"]);
    }

    /// 無条件の分岐のあとのラベル（Roslyn の while の本体の頭）は、先に深さを決めておけば、そこから書ける。
    #[test]
    fn a_label_after_an_unconditional_branch_can_expect_its_depth() {
        let mut w = IlWriter::new();
        let (test, start) = (w.label(), w.label());
        w.expect_depth(start);
        w.branch(0x38, test);
        w.mark(start);
        assert_eq!(w.depth(), Some(0), "本体の頭の深さが分かる");
        w.op(0x00);
        w.mark(test);
        w.op(0x16);
        w.branch(0x3A, start);
        w.ret(false);
        assert!(w.finish(0).is_ok());

        let mut w = IlWriter::new();
        let start = w.label();
        w.expect_depth(start);
        w.op(0x16);
        w.branch(0x38, start); // 深さ 1 で飛ぶ（決めた深さは 0）
        assert!(w.finish(0).is_err());
    }

    #[test]
    fn wrong_bodies_are_refused() {
        let mut w = IlWriter::new();
        w.op(0x58); // add（空のスタック）
        w.ret(false);
        assert!(w.finish(0).is_err(), "取り出せない");

        let mut w = IlWriter::new();
        w.op(0x16);
        assert!(w.finish(0).is_err(), "ret で終わらない");

        let mut w = IlWriter::new();
        let end = w.label();
        w.op(0x16);
        w.branch(0x38, end); // br（スタックに 1 つ）
        w.mark(end);
        w.op(0x26); // pop
        let other = w.label();
        w.branch(0x38, other);
        w.mark(other);
        w.ret(false);
        assert!(w.finish(0).is_ok(), "深さが合う");

        let mut w = IlWriter::new();
        let join = w.label();
        w.op(0x16);
        w.op(0x16);
        w.branch(0x3A, join); // brtrue: 深さ 1 で join へ
        w.branch(0x38, join); // br: 深さ 1（合う）
        w.mark(join);
        w.ret(true);
        assert!(w.finish(0).is_ok());

        let mut w = IlWriter::new();
        let missing = w.label();
        w.branch(0x38, missing);
        assert!(w.finish(0).is_err(), "置いていないラベル");
    }
}
