//! 書き換えたメソッドのローカル変数のスロット（D-113 の土台 3）。
//!
//! 止まっているフレームを新しい版に乗り換えると、ランタイムはローカル変数をスロットの番号で引き継ぐ。そこで、前の版の
//! スロットはすべて同じ番号と型のまま前に残し（使わなくなったものも消さない）、新しい本体の変数は、名前と型が同じ前の
//! スロットに当てる。合うものが無ければ後ろに足す。Roslyn は PDB の CDI（EncLocalSlotMap）で同じことをするが、ここでは
//! 読まない。名前の無いスロット（コンパイラの一時変数）には当てない。

use crate::debugger::metadata::{write_compressed, Reader};

/// 前の版のスロット 1 つ: PDB の名前（無ければ `None`）と、ローカル変数の署名の中の型のバイト列。
pub(super) struct PreviousSlot {
    pub name: Option<String>,
    pub ty: Vec<u8>,
}

/// 割り当ての結果。`types` は新しい版のスロットの型（前の版の分が先頭にそのまま並ぶ）、`assigned` は新しい本体の
/// 変数ごとのスロットの番号。
#[cfg(test)]
#[derive(Debug, PartialEq)]
pub(super) struct Slots {
    pub types: Vec<Vec<u8>>,
    pub assigned: Vec<u32>,
}

/// スロットを宣言の順に 1 つずつ決める（コンパイルしながら使う）。
pub(super) struct SlotAllocator<'a> {
    previous: &'a [PreviousSlot],
    taken: Vec<bool>,
    types: Vec<Vec<u8>>,
}

impl<'a> SlotAllocator<'a> {
    pub fn new(previous: &'a [PreviousSlot]) -> SlotAllocator<'a> {
        SlotAllocator { previous, taken: vec![false; previous.len()], types: previous.iter().map(|slot| slot.ty.clone()).collect() }
    }

    /// 変数 `name`（型 `ty`）のスロット。名前と型が同じ前のスロットがまだ空いていればそれ、無ければ後ろに足す。
    pub fn take(&mut self, name: &str, ty: &[u8]) -> u32 {
        let reused = self.previous.iter().enumerate().position(|(index, slot)| !self.taken[index] && slot.name.as_deref() == Some(name) && slot.ty == ty);
        match reused {
            Some(index) => {
                self.taken[index] = true;
                index as u32
            }
            None => {
                self.types.push(ty.to_vec());
                self.types.len() as u32 - 1
            }
        }
    }

    /// 新しい版のスロットの型（前の版の分が先頭）。
    pub fn finish(self) -> Vec<Vec<u8>> {
        self.types
    }
}

/// `wanted` は新しい本体の変数（宣言の順の、名前と型）。同じ名前が二度あれば（別のブロック）、前のスロットを順に当てる。
#[cfg(test)]
pub(super) fn assign(previous: &[PreviousSlot], wanted: &[(String, Vec<u8>)]) -> Slots {
    let mut allocator = SlotAllocator::new(previous);
    let assigned = wanted.iter().map(|(name, ty)| allocator.take(name, ty)).collect();
    Slots { types: allocator.finish(), assigned }
}

/// ローカル変数の署名（StandAloneSig の Blob。II.23.2.6）: 0x07、数、型の並び。
pub(super) fn local_signature(types: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![0x07];
    write_compressed(&mut out, types.len() as u32);
    for ty in types {
        out.extend_from_slice(ty);
    }
    out
}

/// ローカル変数の署名（0x07、数、型の並び）を、型ごとのバイト列に分ける。読めない形（関数ポインターなど）なら `None`。
pub(super) fn split_local_signature(blob: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut r = Reader::new(blob);
    if r.u8().ok()? != 0x07 {
        return None;
    }
    let count = r.unsigned().ok()?;
    let mut types = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let start = r.pos;
        skip_type(&mut r)?;
        types.push(blob[start..r.pos].to_vec());
    }
    r.at_end().then_some(types)
}

/// 型の署名 1 つ（ECMA-335 II.23.2.12。ローカル変数の前置き BYREF と PINNED、修飾子も含む）を読み飛ばす。
fn skip_type(r: &mut Reader) -> Option<()> {
    match r.u8().ok()? {
        // CMOD_REQD / CMOD_OPT（トークン）、BYREF、PINNED、PTR、SZARRAY は、続く型を読む。
        0x1F | 0x20 => {
            r.unsigned().ok()?;
            skip_type(r)
        }
        0x10 | 0x45 | 0x0F | 0x1D => skip_type(r),
        0x01..=0x0E | 0x16 | 0x18 | 0x19 | 0x1C => Some(()),
        // VALUETYPE / CLASS（トークン）、VAR / MVAR（番号）。
        0x11 | 0x12 | 0x13 | 0x1E => r.unsigned().ok().map(|_| ()),
        // ARRAY: 要素の型、次元、大きさの並び、下限の並び。
        0x14 => {
            skip_type(r)?;
            r.unsigned().ok()?;
            for _ in 0..r.unsigned().ok()? {
                r.unsigned().ok()?;
            }
            for _ in 0..r.unsigned().ok()? {
                r.signed().ok()?;
            }
            Some(())
        }
        // GENERICINST: CLASS か VALUETYPE、トークン、型引数の数、型引数。
        0x15 => {
            r.u8().ok()?;
            r.unsigned().ok()?;
            for _ in 0..r.unsigned().ok()? {
                skip_type(r)?;
            }
            Some(())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INT: u8 = 0x08;
    const STRING: u8 = 0x0E;

    fn slot(name: Option<&str>, ty: u8) -> PreviousSlot {
        PreviousSlot { name: name.map(str::to_string), ty: vec![ty] }
    }

    /// EncTarget の Main（total、i、r と、名前の無い一時変数）を書き換えた: r を消し、message を足す。
    #[test]
    fn previous_slots_keep_their_numbers_and_new_variables_go_last() {
        let previous = [slot(Some("total"), INT), slot(Some("i"), INT), slot(Some("r"), INT), slot(None, 0x02)];
        let wanted = [("total".to_string(), vec![INT]), ("message".to_string(), vec![STRING]), ("i".to_string(), vec![INT])];
        let slots = assign(&previous, &wanted);
        assert_eq!(slots.assigned, [0, 4, 1]);
        assert_eq!(slots.types, [vec![INT], vec![INT], vec![INT], vec![0x02], vec![STRING]], "消した r と一時変数のスロットも残す");
        assert_eq!(local_signature(&slots.types), [0x07, 5, INT, INT, INT, 0x02, STRING]);
    }

    /// 型を変えた変数は前のスロットを使わない（ランタイムが別の型の値を引き継がないように）。名前の無いスロットには当てない。
    #[test]
    fn a_variable_whose_type_changed_gets_a_new_slot() {
        let previous = [slot(Some("x"), INT), slot(None, STRING)];
        let slots = assign(&previous, &[("x".to_string(), vec![STRING]), ("x".to_string(), vec![INT])]);
        assert_eq!(slots.assigned, [2, 0]);
    }

    /// 前の版の署名を型ごとに分ける: int、ジェネリックのインスタンス（List<string>）、配列、BYREF つきの CLASS。
    #[test]
    fn a_local_signature_is_split_into_types() {
        let blob = [0x07, 4, INT, 0x15, 0x12, 0x09, 1, STRING, 0x1D, INT, 0x10, 0x12, 0x05];
        let types = split_local_signature(&blob).unwrap();
        assert_eq!(types, [vec![INT], vec![0x15, 0x12, 0x09, 1, STRING], vec![0x1D, INT], vec![0x10, 0x12, 0x05]]);
        assert_eq!(local_signature(&types), blob);
        assert!(split_local_signature(&[0x07, 1, 0x1B]).is_none(), "関数ポインターは読まない");
        assert!(split_local_signature(&[0x07, 2, INT]).is_none(), "足りない");
    }

    /// 同じ名前の変数が二つ（別のブロック）なら、前の版の同じ名前のスロットを順に当てる。
    #[test]
    fn variables_with_the_same_name_take_the_previous_slots_in_order() {
        let previous = [slot(Some("item"), INT), slot(Some("item"), INT)];
        let slots = assign(&previous, &[("item".to_string(), vec![INT]), ("item".to_string(), vec![INT]), ("item".to_string(), vec![INT])]);
        assert_eq!(slots.assigned, [0, 1, 2]);
    }
}
