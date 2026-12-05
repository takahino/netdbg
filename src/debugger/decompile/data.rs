//! PE の像に置かれたデータ（FieldRVA）を、値の並びにする。配列の初期化子（`new int[] { 1, 2, 3 }`）を戻すのに使う。

use super::ast::Expr;
use super::decl::{char_literal, float_literal};
use super::names::{Generics, Names};
use super::sig::Ty;

/// 要素の型 `element`（型のトークン）の配列 `count` 個分の値を、フィールド `field` のデータから読む。
/// 組み込みの数値の型、bool、char と、それを値の型にする列挙型だけ。読めなければ `None`。
pub fn array_values(names: &Names, image: &[u8], element: u32, field: u32, count: usize) -> Option<Vec<Expr>> {
    let (element_name, cast) = match enum_of(names, element) {
        Some((underlying, name)) => (names.ty(&underlying, &Generics::default()), Some(name)),
        None => (names.type_token(element, &[], &Generics::default()), None),
    };
    read_values(names, image, &element_name, cast, field, count)
}

/// 多次元の配列（`new int[2, 3]`）の初期化子の値。要素の型 `element` はシグネチャの型。並びは行の順（C# の初期化子と同じ）。
pub fn element_values(names: &Names, image: &[u8], element: &Ty, field: u32, count: usize) -> Option<Vec<Expr>> {
    let (element_name, cast) = match element {
        Ty::Named { token, .. } => match enum_of(names, *token) {
            Some((underlying, name)) => (names.ty(&underlying, &Generics::default()), Some(name)),
            None => return None,
        },
        other => (names.ty(other, &Generics::default()), None),
    };
    read_values(names, image, &element_name, cast, field, count)
}

/// `RuntimeHelpers.CreateSpan<element>(field)` の値。数はデータの器の大きさ（`__StaticArrayInitTypeSize=16_Align=4`、か組み込みの型）から。
pub fn span_values(names: &Names, image: &[u8], element: &Ty, field: u32) -> Option<Vec<Expr>> {
    let bytes = match names.field_def_type(field & 0x00FF_FFFF)? {
        Ty::U1 | Ty::I1 => 1,
        Ty::I2 | Ty::U2 => 2,
        Ty::I4 | Ty::U4 => 4,
        Ty::I8 | Ty::U8 => 8,
        Ty::Named { token, .. } => {
            let holder = names.type_token(token, &[], &Generics::default());
            let digits = holder.split("__StaticArrayInitTypeSize").nth(1)?.trim_start_matches(|c: char| !c.is_ascii_digit());
            digits.split(|c: char| !c.is_ascii_digit()).next()?.parse::<usize>().ok()?
        }
        _ => return None,
    };
    let underlying = match element {
        Ty::Named { token, .. } => enum_of(names, *token)?.0,
        other => other.clone(),
    };
    let size = match underlying {
        Ty::Bool | Ty::U1 | Ty::I1 => 1,
        Ty::I2 | Ty::U2 | Ty::Char => 2,
        Ty::I4 | Ty::U4 | Ty::R4 => 4,
        Ty::I8 | Ty::U8 | Ty::R8 => 8,
        _ => return None,
    };
    element_values(names, image, element, field, bytes / size)
}

/// 列挙型（このモジュールのものか、参照先のもの）の値の型と名前。
fn enum_of(names: &Names, token: u32) -> Option<(Ty, String)> {
    names.enum_of(token).or_else(|| names.external_enum(token))
}

/// 組み込みの型 `element_name` の値を `count` 個読む。`cast` は列挙型の名前（`(Color)1` と書く）。
fn read_values(names: &Names, image: &[u8], element_name: &str, cast: Option<String>, field: u32, count: usize) -> Option<Vec<Expr>> {
    let field_row = field & 0x00FF_FFFF;
    if field >> 24 != 0x04 {
        return None;
    }
    let start = crate::debugger::target::file_offset(image, *names.lookups().field_rva.get(&field_row)?)?;
    let size = match element_name {
        "bool" | "byte" | "sbyte" => 1,
        "short" | "ushort" | "char" => 2,
        "int" | "uint" | "float" => 4,
        "long" | "ulong" | "double" => 8,
        _ => return None,
    };
    let bytes = image.get(start..start.checked_add(size * count)?)?;
    let values = bytes
        .chunks_exact(size)
        .map(|chunk| {
            let mut buffer = [0u8; 8];
            buffer[..size].copy_from_slice(chunk);
            let raw = u64::from_le_bytes(buffer);
            let text = match element_name {
                "bool" => (raw != 0).to_string(),
                "byte" => (raw as u8).to_string(),
                "sbyte" => (raw as u8 as i8).to_string(),
                "short" => (raw as u16 as i16).to_string(),
                "ushort" => (raw as u16).to_string(),
                "char" => char_literal(raw as u16),
                "int" => (raw as u32 as i32).to_string(),
                "uint" => format!("{}u", raw as u32),
                "float" => float_literal(f32::from_bits(raw as u32) as f64, true),
                "long" => format!("{}L", raw as i64),
                "ulong" => format!("{raw}UL"),
                _ => float_literal(f64::from_bits(raw), false),
            };
            Expr::Literal(match &cast {
                // 負の値は括弧に入れる（`(Color)-1` は CS0075）。
                Some(name) if text.starts_with('-') => format!("({name})({text})"),
                Some(name) => format!("({name}){text}"),
                None => text,
            })
        })
        .collect();
    Some(values)
}
