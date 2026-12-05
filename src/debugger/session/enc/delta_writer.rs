//! メタデータの差分（Edit and Continue の世代 1 つ分）を書く（D-113 の土台 2）。
//!
//! 形は Roslyn の `EmitDifference` と同じ「最小の差分」で、`tests/fixtures/enc/EncTarget.1.meta`（Roslyn が書いた差分）と同じ
//! 並びにしてある。
//! - 表のストリームは `#-`。空の `#JTD` を置き、ヒープの大きさの印は 0xA7（添字はすべて 4 バイト、差分だけ、削除の印あり）。
//! - 差分の表に入れるのは、変えた行と足した行だけ。どの行かは EncMap（トークンの昇順）が示す。
//! - EncLog は、変えた行と足した行を関数 0 で並べる。参照の表（TypeRef、MemberRef、StandAloneSig など）を先に置く。
//! - Module の行（世代、名前、MVID、EncId、EncBaseId）は毎回書くが、EncLog と EncMap には載せない。ランタイムは、差分の
//!   MVID と EncBaseId を、差分の #GUID から読んで基準と突き合わせる。
//! - `#Strings`、`#US`、`#Blob` は、この世代で足した分だけを書く（先頭の 0 を含む）。添字は、前の世代までの長さに、差分の
//!   ヒープの中の位置を足した通しの位置。
//! - `#GUID` だけは、前の世代までの分を 0 で埋めてから、この世代の分を続ける（添字は 1 始まりの通し）。そのため MVID と
//!   EncBaseId も、この世代の #GUID に置き直す。
//!
//! 書いた差分は `Metadata::apply_delta` が読める（単体試験で、基準のアセンブリに重ねて確かめる）。

use std::collections::HashMap;

use crate::debugger::metadata::{delta_column_widths, write_compressed, write_user_string, DeltaBase, ENC_LOG, ENC_MAP, MODULE};

/// 参照の表（TypeRef、ModuleRef、MemberRef、StandAloneSig、TypeSpec、AssemblyRef、MethodSpec）。EncLog で定義より先に置く。
const REFERENCE_TABLES: [usize; 7] = [0x01, 0x1A, 0x0A, 0x11, 0x1B, 0x23, 0x2B];

pub struct DeltaWriter {
    base: DeltaBase,
    /// （表、行、列の値）。列の値は、`metadata.rs` の表の並び（`schema`）のまま。
    rows: Vec<(usize, u32, Vec<u32>)>,
    /// この世代で足した行の数（表ごと）。
    added: HashMap<usize, u32>,
    /// この世代のヒープ（先頭の 0 を含む）。
    strings: Vec<u8>,
    blobs: Vec<u8>,
    user_strings: Vec<u8>,
    guids: Vec<[u8; 16]>,
}

impl DeltaWriter {
    /// `base` は、差分を重ねる先のいまの状態（`Metadata::delta_base`）。
    pub fn new(base: DeltaBase) -> DeltaWriter {
        DeltaWriter { base, rows: Vec::new(), added: HashMap::new(), strings: vec![0], blobs: vec![0], user_strings: vec![0], guids: Vec::new() }
    }

    /// いまある行 `rid` を、列の値 `cells` に変える。
    pub fn update(&mut self, table: usize, rid: u32, cells: Vec<u32>) -> Result<(), String> {
        if rid == 0 || rid > self.base.rows[table] {
            return Err(format!("row {rid} of table {table:#04x} does not exist"));
        }
        self.put(table, rid, cells)
    }

    /// 表 `table` に行を足し、その行の番号を返す。
    pub fn add(&mut self, table: usize, cells: Vec<u32>) -> Result<u32, String> {
        let rid = self.base.rows[table] + self.added.get(&table).copied().unwrap_or(0) + 1;
        self.put(table, rid, cells)?;
        // 行を書けたときだけ数える（列の数が合わなければ、番号を使わない）。
        *self.added.entry(table).or_default() += 1;
        Ok(rid)
    }

    fn put(&mut self, table: usize, rid: u32, cells: Vec<u32>) -> Result<(), String> {
        if table == MODULE || table == ENC_LOG || table == ENC_MAP {
            return Err(format!("table {table:#04x} is written by the delta writer itself"));
        }
        let widths = delta_column_widths(table);
        if cells.len() != widths.len() {
            return Err(format!("table {table:#04x} has {} columns, not {}", widths.len(), cells.len()));
        }
        if self.rows.iter().any(|(t, r, _)| *t == table && *r == rid) {
            return Err(format!("row {rid} of table {table:#04x} is written twice"));
        }
        self.rows.push((table, rid, cells));
        Ok(())
    }

    /// この世代の #Blob に値を足し、通しの位置を返す。
    pub fn blob(&mut self, value: &[u8]) -> u32 {
        let at = self.base.heaps.blobs + self.blobs.len() as u32;
        write_compressed(&mut self.blobs, value.len() as u32);
        self.blobs.extend_from_slice(value);
        at
    }

    /// この世代の #Strings に文字を足し、通しの位置を返す。
    pub fn string(&mut self, value: &str) -> u32 {
        let at = self.base.heaps.strings + self.strings.len() as u32;
        self.strings.extend_from_slice(value.as_bytes());
        self.strings.push(0);
        at
    }

    /// この世代の #US に `ldstr` の文字列を足し、そのトークン（0x70 と通しの位置）を返す。
    pub fn user_string(&mut self, value: &str) -> u32 {
        let at = self.base.heaps.user_strings + self.user_strings.len() as u32;
        write_user_string(&mut self.user_strings, value);
        0x7000_0000 | at
    }

    /// この世代の #GUID に足し、通しの添字（1 始まり）を返す。
    fn guid(&mut self, value: [u8; 16]) -> u32 {
        self.guids.push(value);
        self.base.heaps.guids + self.guids.len() as u32
    }

    /// メタデータの差分のバイト列。`enc_id` はこの世代の ID（世代ごとに違う値。次の差分の EncBaseId になる）。
    pub fn finish(mut self, enc_id: [u8; 16]) -> Vec<u8> {
        // Module の行。名前、MVID、EncBaseId も、この世代のヒープに置き直す（Roslyn と同じ）。
        let name = self.base.module_name.clone();
        let name = self.string(&name);
        let mvid = self.guid(self.base.mvid);
        let enc = self.guid(enc_id);
        let enc_base = self.base.enc_id.map_or(0, |id| self.guid(id));
        let module = vec![self.base.generation, name, mvid, enc, enc_base];

        let token = |table: usize, rid: u32| ((table as u32) << 24) | rid;
        let mut log: Vec<u32> = self.rows.iter().map(|(table, rid, _)| token(*table, *rid)).collect();
        // 参照の表を先に（並びは保つ）。
        log.sort_by_key(|t| !REFERENCE_TABLES.contains(&((t >> 24) as usize)));
        let mut map = log.clone();
        map.sort_unstable();
        // 差分の表の行は、表ごとに EncMap と同じ順（行の番号の昇順）。
        self.rows.sort_by_key(|(table, rid, _)| token(*table, *rid));
        let mut tables: Vec<(usize, Vec<Vec<u32>>)> = vec![(MODULE, vec![module])];
        for (table, _, cells) in self.rows {
            match tables.iter_mut().find(|(t, _)| *t == table) {
                Some((_, list)) => list.push(cells),
                None => tables.push((table, vec![cells])),
            }
        }
        tables.push((ENC_LOG, log.iter().map(|&t| vec![t, 0]).collect()));
        tables.push((ENC_MAP, map.iter().map(|&t| vec![t]).collect()));
        tables.sort_by_key(|(table, _)| *table);

        let mut stream = Vec::new();
        stream.extend_from_slice(&0u32.to_le_bytes()); // 予約
        stream.extend_from_slice(&[2, 0]); // 版 2.0
        stream.push(0xA7); // 添字はすべて 4 バイト（0x07）、差分だけ（0x20）、削除の印あり（0x80）
        stream.push(1); // 予約
        let valid: u64 = tables.iter().fold(0, |bits, (table, _)| bits | 1 << table);
        stream.extend_from_slice(&valid.to_le_bytes());
        stream.extend_from_slice(&0u64.to_le_bytes()); // 並べ替えの印（差分では使わない）
        for (_, rows) in &tables {
            stream.extend_from_slice(&(rows.len() as u32).to_le_bytes());
        }
        for (table, rows) in &tables {
            let widths = delta_column_widths(*table);
            for row in rows {
                for (value, width) in row.iter().zip(&widths) {
                    stream.extend_from_slice(&value.to_le_bytes()[..*width]);
                }
            }
        }
        // #GUID: 前の世代までの分を 0 で埋める。
        let mut guids = vec![0u8; self.base.heaps.guids as usize * 16];
        for guid in &self.guids {
            guids.extend_from_slice(guid);
        }
        let streams = [("#-", stream), ("#Strings", self.strings), ("#US", self.user_strings), ("#GUID", guids), ("#Blob", self.blobs), ("#JTD", Vec::new())];
        root(streams.map(|(name, mut data)| {
            pad(&mut data);
            (name, data)
        }))
    }
}

/// メタデータの先頭（BSJB）とストリームの見出し。
fn root(streams: [(&str, Vec<u8>); 6]) -> Vec<u8> {
    let version = b"v4.0.30319\0\0";
    let mut headers = Vec::new();
    for (name, _) in &streams {
        let mut entry = name.as_bytes().to_vec();
        entry.push(0);
        pad(&mut entry);
        headers.push(entry);
    }
    let head = 16 + version.len() + 4 + headers.iter().map(|h| 8 + h.len()).sum::<usize>();
    let mut out = Vec::new();
    out.extend_from_slice(&0x424A_5342u32.to_le_bytes());
    out.extend_from_slice(&[1, 0, 1, 0]);
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(version.len() as u32).to_le_bytes());
    out.extend_from_slice(version);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(streams.len() as u16).to_le_bytes());
    let mut offset = head;
    for ((_, data), header) in streams.iter().zip(&headers) {
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(header);
        offset += data.len();
    }
    for (_, data) in streams {
        out.extend_from_slice(&data);
    }
    out
}

fn pad(bytes: &mut Vec<u8>) {
    while !bytes.len().is_multiple_of(4) {
        bytes.push(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debugger::metadata::{Metadata, MEMBER_REF, METHOD_DEF, STAND_ALONE_SIG};

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/enc").join(name)).unwrap()
    }

    fn base() -> Metadata {
        Metadata::from_pe(&fixture("EncTarget.dll")).unwrap()
    }

    fn cells(md: &Metadata, table: usize, row: u32) -> Vec<u32> {
        (0..delta_column_widths(table).len()).map(|column| md.cell(table, row, column)).collect()
    }

    /// 基準のアセンブリ（Roslyn の試験の見本）のメソッド 1 つの本体の位置（RVA）を変える差分を書き、重ねて読む。
    #[test]
    fn a_body_update_delta_is_read_back_by_the_metadata_reader() {
        let mut md = base();
        let original = cells(&md, METHOD_DEF, 1);
        let mut updated = original.clone();
        updated[0] = 0x40; // 差分の IL の中の位置
        let mut writer = DeltaWriter::new(md.delta_base());
        writer.update(METHOD_DEF, 1, updated).unwrap();
        let tokens = md.apply_delta(writer.finish([7; 16])).unwrap();
        assert_eq!(tokens, vec![0x0600_0001]);
        assert_eq!(md.cell(METHOD_DEF, 1, 0), 0x40, "RVA が新しい版になる");
        assert_eq!(cells(&md, METHOD_DEF, 1)[1..], original[1..], "名前と署名は前のまま");
    }

    /// Roslyn が書いた差分と同じ並び: ヒープの印、Module の行、#GUID の 0 埋め、先頭の 0 を含めた通しの位置。
    #[test]
    fn the_module_row_and_heaps_are_laid_out_like_roslyn_does() {
        let md = base();
        let roslyn = Metadata::parse(fixture("EncTarget.1.meta")).unwrap();
        let mut writer = DeltaWriter::new(md.delta_base());
        writer.update(METHOD_DEF, 1, cells(&md, METHOD_DEF, 1)).unwrap();
        let ours = writer.finish([7; 16]);
        let table_stream = |bytes: &[u8]| {
            let offset = u32::from_le_bytes(bytes[0x20..0x24].try_into().unwrap()) as usize;
            bytes[offset + 6]
        };
        assert_eq!(table_stream(&ours), table_stream(&fixture("EncTarget.1.meta")), "ヒープの大きさの印");
        let ours = Metadata::parse(ours).unwrap();
        let module = |m: &Metadata| (0..5).map(|column| m.cell(MODULE, 1, column)).collect::<Vec<_>>();
        let (r, o) = (module(&roslyn), module(&ours));
        assert_eq!((o[0], o[2], o[3], o[4]), (r[0], r[2], r[3], r[4]), "世代 1、MVID は 2、EncId は 3、EncBaseId は無し");
        assert_eq!(o[1], md.delta_base().heaps.strings + 1, "名前は差分の #Strings の先頭の 0 の次");
        assert_eq!(ours.guid(2), md.mvid(), "MVID を差分の #GUID に置き直す");
        assert_eq!(ours.guid(1), Some([0; 16]), "前の世代の分は 0 で埋める");
    }

    /// 足した行（ローカル変数の署名、メソッドの参照）、文字列、Blob、`ldstr` の文字列が、重ねたあとに読める。2 世代目は、
    /// 1 世代目の EncId を EncBaseId に持ち、行の番号とヒープの位置が続きになる。
    #[test]
    fn added_rows_and_heaps_are_read_back_across_two_generations() {
        let mut md = base();
        let (signatures, references) = (md.rows(STAND_ALONE_SIG), md.rows(MEMBER_REF));

        let mut writer = DeltaWriter::new(md.delta_base());
        let locals = writer.blob(&[0x07, 0x01, 0x08]);
        assert_eq!(writer.add(STAND_ALONE_SIG, vec![locals]).unwrap(), signatures + 1);
        let class = md.cell(MEMBER_REF, 1, 0);
        let (name, signature) = (writer.string("Added"), writer.blob(&[0x00, 0x00, 0x01]));
        assert_eq!(writer.add(MEMBER_REF, vec![class, name, signature]).unwrap(), references + 1);
        let text = writer.user_string("new 'text'");
        let tokens = md.apply_delta(writer.finish([1; 16])).unwrap();
        assert_eq!(tokens, vec![0x0A00_0000 | (references + 1), 0x1100_0000 | (signatures + 1)]);
        assert_eq!(md.blob(md.cell(STAND_ALONE_SIG, signatures + 1, 0)).unwrap(), [0x07, 0x01, 0x08]);
        assert_eq!(md.string(md.cell(MEMBER_REF, references + 1, 1)), "Added");
        assert_eq!(md.user_string(text).as_deref(), Some("new 'text'"));
        assert_eq!(md.enc_id(), Some([1; 16]));

        let next = md.delta_base();
        assert_eq!((next.generation, next.enc_id), (2, Some([1; 16])));
        let mut writer = DeltaWriter::new(next);
        assert_eq!(writer.add(STAND_ALONE_SIG, vec![locals]).unwrap(), signatures + 2);
        let second = writer.user_string("second");
        md.apply_delta(writer.finish([2; 16])).unwrap();
        assert_eq!(md.user_string(text).as_deref(), Some("new 'text'"), "前の世代の文字列も読める");
        assert_eq!(md.user_string(second).as_deref(), Some("second"));
        assert_eq!(md.enc_id(), Some([2; 16]));
        assert_eq!(md.mvid(), base().mvid());
        assert_eq!(md.rows(STAND_ALONE_SIG), signatures + 2);
    }

    #[test]
    fn rows_must_fit_the_table() {
        let md = base();
        let mut writer = DeltaWriter::new(md.delta_base());
        assert!(writer.update(METHOD_DEF, 1, vec![0; 3]).is_err(), "列の数が違う");
        assert!(writer.update(METHOD_DEF, 1, vec![0; 6]).is_ok());
        assert!(writer.update(METHOD_DEF, 1, vec![0; 6]).is_err(), "同じ行を二度");
        assert!(writer.update(METHOD_DEF, md.rows(METHOD_DEF) + 1, vec![0; 6]).is_err(), "無い行は変えられない");
        assert!(writer.add(MODULE, vec![0; 5]).is_err(), "Module の行は書き手が書く");
        assert!(writer.add(STAND_ALONE_SIG, vec![0; 2]).is_err());
        assert_eq!(writer.add(STAND_ALONE_SIG, vec![0]).unwrap(), md.rows(STAND_ALONE_SIG) + 1, "断った行は番号を使わない");
    }
}
