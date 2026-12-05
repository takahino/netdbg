//! ビット数の違う対象を、隣のビット数のエンジンで開き直す。
//!
//! ICorDebug は、エンジンと対象のビット数が同じでないと動かない（target.rs）。拡張はプログラムのビット数でエンジンを
//! 選ぶが、`--ui` は利用者がエンジンを直接起動するので、エンジンが選び直す。先に同じフォルダの `netdbg-x86.exe` と
//! `netdbg-x64.exe`（Release の zip）、無ければ親フォルダの `x86\netdbg.exe` と `x64\netdbg.exe`（開発の dist と、
//! 以前の Release）を、同じ引数で起動する。

use crate::debugger::target::{self, Bits};
use std::path::{Path, PathBuf};

/// 対象（`--ui` の引数のプログラム、またはアタッチするプロセス）のビット数。調べられなければ `None`（このエンジンで
/// 開き、理由は起動のときに出る）。
pub fn target_bits(program: Option<&str>, attach: Option<u32>) -> Option<Bits> {
    if let Some(process_id) = attach {
        return target::bits_of_process(process_id).ok();
    }
    let data = std::fs::read(program?).ok()?;
    target::inspect(&data).map(|e| e.bits)
}

/// 隣のビット数のエンジン。先に、同じフォルダの `netdbg-x86.exe` / `netdbg-x64.exe` を見る（Release の zip）。無ければ、
/// 親フォルダの `x86` / `x64` の `netdbg.exe`（開発の `dist` と、以前の Release）を見る。
pub fn sibling_engine(bits: Bits) -> Result<PathBuf, String> {
    let me = std::env::current_exe().map_err(|e| tr!("Cannot tell where the engine is: {error}", error = e))?;
    if let Some(path) = sibling_of(&me, bits) {
        return Ok(path);
    }
    let flat = me.with_file_name(format!("netdbg-{}.exe", bits.name()));
    let legacy = me.parent().and_then(Path::parent).map(|dir| dir.join(bits.name()).join("netdbg.exe"));
    Err(tr!("The {bits} engine is not found (looked for {flat} and {legacy}).", bits = bits.name(), flat = flat.display(), legacy = legacy.map(|path| path.display().to_string()).unwrap_or_default()))
}

/// `current` の隣のビット数のエンジン。ファイルが無ければ `None`。
pub fn sibling_of(current: &Path, bits: Bits) -> Option<PathBuf> {
    let flat = current.with_file_name(format!("netdbg-{}.exe", bits.name()));
    if flat.is_file() {
        return Some(flat);
    }
    let legacy = current.parent()?.parent()?.join(bits.name()).join("netdbg.exe");
    legacy.is_file().then_some(legacy)
}

/// 画面の中から: 隣のビット数のエンジンを `--ui` で起動する（待たない。新しいエンジンが、自分のブラウザのタブを
/// 開く）。このエンジンの標準入出力は対象のためのパイプなので、引き継がせない。
pub fn start(bits: Bits, arguments: &[String]) -> Result<(), String> {
    use std::process::Stdio;
    let engine = sibling_engine(bits)?;
    std::process::Command::new(&engine).arg("--ui").args(arguments).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(|_| ()).map_err(|e| tr!("Cannot start {program}: {error}", program = engine.display(), error = e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sibling_prefers_the_flat_name_then_the_old_folders() {
        let root = std::env::temp_dir().join(format!("netdbg-sibling-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("x86")).unwrap();
        std::fs::create_dir_all(root.join("x64")).unwrap();
        let flat_x86 = root.join("netdbg-x86.exe");
        let flat_x64 = root.join("netdbg-x64.exe");
        let old_x86 = root.join("x86").join("netdbg.exe");
        let old_x64 = root.join("x64").join("netdbg.exe");
        for path in [&flat_x86, &flat_x64, &old_x86, &old_x64] {
            std::fs::write(path, b"").unwrap();
        }
        assert_eq!(sibling_of(&flat_x86, Bits::X64).unwrap(), flat_x64);
        assert_eq!(sibling_of(&old_x86, Bits::X64).unwrap(), old_x64);
        std::fs::remove_file(&flat_x64).unwrap();
        assert_eq!(sibling_of(&flat_x86, Bits::X64), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
