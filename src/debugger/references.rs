//! 参照しているアセンブリ（AssemblyRef）を、要るときだけファイルから読む（D-111）。
//!
//! 逆コンパイルは、モジュールの中だけでは分からないこと（フレームワークの型と名前が重なるか）を、参照先のメタデータで
//! 確かめる。読むのはファイルのメタデータだけで、ランタイムは読み込まない。見つからない参照は、無いものとして扱う
//! （呼び出し側は、モジュールの中だけの判定に戻る）。
//!
//! 探す順:
//! 1. モジュールのフォルダーと、アプリのフォルダー
//! 2. モジュールの `.deps.json` が書いているパッケージの、NuGet のフォルダーの中のファイル（ライブラリの出力には、参照した
//!    パッケージの DLL が写されない）
//! 3. .NET Framework のモジュール（mscorlib を参照し、System.Runtime を参照しない）は、Windows の
//!    `Microsoft.NET\Framework\v4.0.30319`（と WPF）。それ以外は、.NET の共有フレームワーク（いちばん新しい版）
//!
//! デバッグ中に読み込まれたモジュールのパスは使わない。読み込みの順で答えが変わると、同じ exe でもキャッシュのフォルダー
//! （参照の印を名前に入れる）がセッションごとに変わり、前のセッションで置いたブレークポイントが結び付かなくなる。
//!
//! ビット数では分けない。メタデータを読むだけなので、どちらのフォルダーの部品でも同じに読める。

use crate::debugger::metadata::{Metadata, FIELD, METHOD_DEF, PARAM, TYPE_DEF};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

const ASSEMBLY_REF: usize = 0x23;
const ASSEMBLY: usize = 0x20;
const CUSTOM_ATTRIBUTE: usize = 0x0C;
/// HasCustomAttribute の、Assembly の印。
const ON_ASSEMBLY: u32 = 14;
const EXPORTED_TYPE: usize = 0x27;
/// TypeAttributes の見える範囲（VisibilityMask）と、public。
const VISIBILITY_MASK: u32 = 0x7;
const PUBLIC: u32 = 0x1;
/// ExportedType の、型の転送の印（facade の転送は、見える範囲が 0 のことがある）。
const FORWARDER: u32 = 0x0020_0000;

pub struct References {
    folders: Vec<PathBuf>,
    /// `.deps.json` のパッケージの DLL（単純名の小文字から）。
    packages: HashMap<String, PathBuf>,
    /// 書き戻すプロジェクト（`--decompile-project`）のとき: 直に参照していない部品の型も、名前の重なりに数える。
    whole: bool,
    /// 読んでいるモジュールのアセンブリの単純名（`InternalsVisibleTo` で見えるもの）。
    own: String,
    opened: RefCell<HashMap<String, Option<Rc<Metadata>>>>,
}

impl References {
    /// `md` のモジュールの参照を探す用意。`module_path` はモジュールのファイル（ディスクに無ければ `None`）、`app` はアプリの
    /// フォルダー。
    pub fn for_module(md: &Metadata, module_path: Option<&Path>, app: Option<&Path>) -> References {
        let mut folders = Vec::new();
        folders.extend(module_path.and_then(Path::parent).map(Path::to_path_buf));
        folders.extend(app.map(Path::to_path_buf));
        let names = assembly_ref_names(md);
        let framework = names.iter().any(|n| n.eq_ignore_ascii_case("mscorlib")) && !names.iter().any(|n| n.eq_ignore_ascii_case("System.Runtime"));
        if framework {
            if let Some(windows) = std::env::var_os("WINDIR").map(PathBuf::from) {
                let v4 = windows.join("Microsoft.NET").join("Framework").join("v4.0.30319");
                folders.push(v4.join("WPF"));
                folders.push(v4);
            }
        } else {
            // モジュールが参照する版（System.Runtime の版の頭）の共有フレームワーク。無ければ、いちばん新しい版。
            let major = (1..=md.rows(ASSEMBLY_REF)).find(|&row| md.string(md.cell(ASSEMBLY_REF, row, 6)).eq_ignore_ascii_case("System.Runtime")).map(|row| u64::from(md.cell(ASSEMBLY_REF, row, 0)));
            folders.extend(shared_frameworks(major));
        }
        folders.dedup();
        let packages = module_path.map(package_files).unwrap_or_default();
        let own = if md.rows(ASSEMBLY) > 0 { md.string(md.cell(ASSEMBLY, 1, 7)).to_string() } else { String::new() };
        References { folders, packages, whole: false, own, opened: RefCell::default() }
    }

    /// 書き戻すプロジェクトのビルドは、直に参照していない部品（フレームワークの全体、パッケージの依存先）も参照するので、
    /// その型とも名前が重なる（`System.IO.ErrorEventArgs`。CS0104）。
    pub fn with_whole_framework(mut self) -> References {
        self.whole = true;
        self
    }

    /// 名前の重なりを見る部品の単純名。
    fn visible_assemblies(&self, md: &Metadata) -> Vec<String> {
        let mut names = assembly_ref_names(md);
        if self.whole {
            names.extend(self.packages.keys().cloned());
            let web = names.iter().any(|n| n.to_ascii_lowercase().starts_with("microsoft.aspnetcore"));
            let desktop = names.iter().any(|n| n.eq_ignore_ascii_case("System.Windows.Forms") || n.eq_ignore_ascii_case("PresentationFramework"));
            for folder in &self.folders {
                let text = folder.to_string_lossy();
                if !text.contains("shared") || (text.contains("AspNetCore.App") && !web) || (text.contains("WindowsDesktop.App") && !desktop) {
                    continue;
                }
                let Ok(entries) = std::fs::read_dir(folder) else { continue };
                names.extend(entries.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("dll"))).filter_map(|p| Some(p.file_stem()?.to_str()?.to_string())));
            }
            names.sort_by_key(|n| n.to_ascii_lowercase());
            names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        }
        names
    }

    /// 参照の単純名のファイル。見つからなければ `None`。
    pub fn locate(&self, name: &str) -> Option<PathBuf> {
        self.packages
            .get(&name.to_ascii_lowercase())
            .cloned()
            .filter(|_| !self.folders.first().is_some_and(|folder| folder.join(format!("{name}.dll")).is_file()))
            .or_else(|| self.folders.iter().flat_map(|folder| ["dll", "exe"].map(|ext| folder.join(format!("{name}.{ext}")))).find(|path| path.is_file()))
    }

    /// 参照のメタデータ（一度開いたものは覚える）。
    pub fn open(&self, name: &str) -> Option<Rc<Metadata>> {
        let key = name.to_ascii_lowercase();
        if let Some(found) = self.opened.borrow().get(&key) {
            return found.clone();
        }
        let opened = self.locate(name).and_then(|path| std::fs::read(path).ok()).and_then(|image| Metadata::from_pe(&image).ok()).map(Rc::new);
        self.opened.borrow_mut().insert(key, opened.clone());
        opened
    }

    /// `md` の参照それぞれの、見つかったファイル（名前の順。見つからない参照は `None`）。キャッシュの印に使う。
    pub fn resolved(&self, md: &Metadata) -> Vec<(String, Option<PathBuf>)> {
        let mut names = assembly_ref_names(md);
        names.sort_by_key(|n| n.to_ascii_lowercase());
        names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        names
            .into_iter()
            .map(|name| {
                let path = self.locate(&name);
                (name, path)
            })
            .collect()
    }

    /// 参照の解決の印（見つかったファイルのパス、大きさ、更新の時刻から作る 8 桁の十六進）。参照が見つかるかで出力が
    /// 変わるので、逆コンパイルのキャッシュの名前に入れる（書いたソースと合成した PDB が食い違わないように）。
    pub fn fingerprint(&self, md: &Metadata) -> String {
        let mut text = String::new();
        for (name, path) in self.resolved(md) {
            text.push_str(&name.to_ascii_lowercase());
            if let Some(path) = path {
                let meta = std::fs::metadata(&path).ok();
                let modified = meta.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
                text.push_str(&format!("={}:{}:{modified}", path.to_string_lossy().to_ascii_lowercase(), meta.map_or(0, |m| m.len())));
            }
            text.push('\n');
        }
        format!("{:08x}", fnv1a(text.as_bytes()) as u32)
    }

    /// 参照しているアセンブリの、入れ子でない public な型の「名前空間、名前（型引数の数の印つき）」。転送された型
    /// （facade の ExportedType）も入れる。
    pub fn public_types(&self, md: &Metadata) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let own = if md.rows(ASSEMBLY) > 0 { md.string(md.cell(ASSEMBLY, 1, 7)).to_string() } else { String::new() };
        for name in self.visible_assemblies(md) {
            let Some(other) = self.open(&name) else { continue };
            let friend = is_friend(&other, &own);
            for row in 1..=other.rows(TYPE_DEF) {
                if (friend || other.cell(TYPE_DEF, row, 0) & VISIBILITY_MASK == PUBLIC) && other.enclosing_type(row).is_none() {
                    out.push((other.string(other.cell(TYPE_DEF, row, 2)).to_string(), other.string(other.cell(TYPE_DEF, row, 1)).to_string()));
                }
            }
            // Implementation の下位 2 ビットが 2 なら、入れ子の型の転送（外側の ExportedType の中）。
            for row in 1..=other.rows(EXPORTED_TYPE) {
                let flags = other.cell(EXPORTED_TYPE, row, 0);
                if (flags & VISIBILITY_MASK == PUBLIC || flags & FORWARDER != 0) && other.cell(EXPORTED_TYPE, row, 4) & 3 != 2 {
                    out.push((other.string(other.cell(EXPORTED_TYPE, row, 3)).to_string(), other.string(other.cell(EXPORTED_TYPE, row, 2)).to_string()));
                }
            }
        }
        out
    }
}

impl References {
    /// アセンブリ `assembly`（単純名）の、入れ子でない型 `namespace.name` の TypeAttributes。facade の転送
    /// （ExportedType）は、転送先のアセンブリをたどる。見つからなければ `None`。
    pub fn type_attributes(&self, assembly: &str, namespace: &str, name: &str) -> Option<u32> {
        self.type_attributes_at(assembly, namespace, name, 0)
    }

    fn type_attributes_at(&self, assembly: &str, namespace: &str, name: &str, depth: u32) -> Option<u32> {
        let (other, row) = self.find_type(assembly, namespace, name, depth)?;
        Some(other.cell(TYPE_DEF, row, 0))
    }

    /// アセンブリ `assembly` の列挙型 `namespace.name` の、値の器（`value__`）のフィールドのシグネチャ。列挙型でないか、
    /// 見つからなければ `None`。
    pub fn enum_value_signature(&self, assembly: &str, namespace: &str, name: &str) -> Option<Vec<u8>> {
        const STATIC: u32 = 0x10;
        let (other, row) = self.find_type(assembly, namespace, name, 0)?;
        if other.base_type_name(row).as_deref() != Some("System.Enum") {
            return None;
        }
        let field = other.child_rows(TYPE_DEF, row, 4, FIELD).find(|&f| other.cell(FIELD, f, 0) & STATIC == 0)?;
        other.blob(other.cell(FIELD, field, 2)).ok().map(<[u8]>::to_vec)
    }

    /// 入れ子でない型 `namespace.name` を宣言しているアセンブリのメタデータと、TypeDef の行。facade の転送をたどる。
    fn find_type(&self, assembly: &str, namespace: &str, name: &str, depth: u32) -> Option<(Rc<Metadata>, u32)> {
        if depth > 4 {
            return None;
        }
        // 入れ子の型（`Dictionary`2/Enumerator`）は、外側の型から。
        if let Some((outer, inner)) = name.rsplit_once('/') {
            let (other, outer) = self.find_type(assembly, namespace, outer, depth)?;
            let row = (1..=other.rows(TYPE_DEF)).find(|&row| other.string(other.cell(TYPE_DEF, row, 1)) == inner && other.enclosing_type(row) == Some(outer))?;
            return Some((other, row));
        }
        let other = self.open(assembly)?;
        let named = |table: usize, row: u32, name_column: usize| other.string(other.cell(table, row, name_column)) == name && other.string(other.cell(table, row, name_column + 1)) == namespace;
        if let Some(row) = (1..=other.rows(TYPE_DEF)).find(|&row| named(TYPE_DEF, row, 1) && other.enclosing_type(row).is_none()) {
            return Some((other, row));
        }
        // Implementation の下位 2 ビットが 1 なら AssemblyRef（転送先）。
        let row = (1..=other.rows(EXPORTED_TYPE)).find(|&row| named(EXPORTED_TYPE, row, 2) && other.cell(EXPORTED_TYPE, row, 4) & 3 == 1)?;
        let target = other.cell(EXPORTED_TYPE, row, 4) >> 2;
        let target = other.string(other.cell(ASSEMBLY_REF, target, 6)).to_string();
        self.find_type(&target, namespace, name, depth + 1)
    }

    /// アセンブリ `assembly` の型 `namespace.name` が、名前が `method` の public なメソッドを宣言しているか。型が見つからなければ `None`。
    /// `params` があれば、引数の型も同じもの（型のトークンを持たない、組み込みの型だけの並び）。
    pub fn declares_method(&self, assembly: &str, namespace: &str, name: &str, method: &str, params: Option<&[crate::debugger::decompile::sig::Ty]>) -> Option<bool> {
        const PUBLIC: u32 = 6;
        let (other, row) = self.find_type(assembly, namespace, name, 0)?;
        let same = |m: u32| params.is_none_or(|params| other.blob(other.cell(METHOD_DEF, m, 4)).ok().and_then(|blob| crate::debugger::decompile::sig::method(blob).ok()).is_some_and(|s| s.params == params));
        Some(other.methods_named(row, method).into_iter().any(|shape| other.cell(METHOD_DEF, shape.token & 0x00FF_FFFF, 2) & 0x7 == PUBLIC && same(shape.token & 0x00FF_FFFF)))
    }

    /// アセンブリ `assembly` の型 `namespace.name` の、名前が `method` で引数が `count` 個のメソッドが拡張メソッドか。多重定義で
    /// 答えが割れるときと、型かメソッドが見つからないときは `None`。
    pub fn is_extension_method(&self, assembly: &str, namespace: &str, name: &str, method: &str, count: usize) -> Option<bool> {
        let (other, row) = self.find_type(assembly, namespace, name, 0)?;
        // ほかのアセンブリから呼べるもの（public、family、famorassem）だけを比べる（`Enumerable` の中の private の補助は数えない）。
        let callable = |token: u32| matches!(other.cell(METHOD_DEF, token & 0x00FF_FFFF, 2) & 0x7, 4..=6);
        let answers: Vec<bool> = other.methods_named(row, method).into_iter().filter(|shape| shape.parameters.len() == count && callable(shape.token)).map(|shape| shape.is_extension).collect();
        let first = *answers.first()?;
        answers.iter().all(|&a| a == first).then_some(first)
    }

    /// アセンブリ `assembly` の型 `namespace.name` の、名前が `method` で引数が `count` 個のメソッドが仮想か。多重定義で答えが
    /// 割れるときと、型かメソッドが見つからないときは `None`。
    pub fn is_virtual_method(&self, assembly: &str, namespace: &str, name: &str, method: &str, count: usize) -> Option<bool> {
        const VIRTUAL: u32 = 0x40;
        let (other, row) = self.find_type(assembly, namespace, name, 0)?;
        let mut answers = other.methods_named(row, method).into_iter().filter(|shape| shape.parameters.len() == count).map(|shape| other.cell(METHOD_DEF, shape.token & 0x00FF_FFFF, 2) & VIRTUAL != 0);
        let first = answers.next()?;
        answers.all(|a| a == first).then_some(first)
    }

    /// アセンブリ `assembly` の型 `namespace.name` が宣言する、ほかのアセンブリから呼べる、名前が `method` で引数が `count` 個の
    /// メソッドの数（多重定義か。`null` を渡すときに、引数の型でキャストするかを決める）。型が見つからなければ `None`。
    pub fn overload_count(&self, assembly: &str, namespace: &str, name: &str, method: &str, count: usize) -> Option<usize> {
        let (other, row) = self.find_type(assembly, namespace, name, 0)?;
        // internal（と private protected）は、`InternalsVisibleTo` で見えるときだけ。
        let friend = is_friend(&other, &self.own);
        let callable = |token: u32| matches!(other.cell(METHOD_DEF, token & 0x00FF_FFFF, 2) & 0x7, 4..=6) || friend && matches!(other.cell(METHOD_DEF, token & 0x00FF_FFFF, 2) & 0x7, 2..=3);
        // 省略できる引数と params を省いて呼べるものも（`SetValidator(v)` と `SetValidator(v, params string[] sets)`）。
        let matches = |shape: &crate::debugger::metadata::MethodShape| shape.parameters.len() == count || shape.parameters.len() > count && count > 0 && shape.parameters[count..].iter().all(|p| p.optional || p.is_params);
        Some(other.methods_named(row, method).into_iter().filter(|shape| matches(shape) && callable(shape.token)).count())
    }

    /// アセンブリ `assembly` の型 `namespace.name` が宣言する、ほかのアセンブリから呼べる、名前が `method` のメソッドのシグネチャ。
    pub fn method_signatures(&self, assembly: &str, namespace: &str, name: &str, method: &str) -> Vec<Vec<u8>> {
        let Some((other, row)) = self.find_type(assembly, namespace, name, 0) else { return Vec::new() };
        let callable = |m: u32| matches!(other.cell(METHOD_DEF, m, 2) & 0x7, 4..=6);
        other.method_rows_named(row, method).into_iter().filter(|&m| callable(m)).filter_map(|m| other.blob(other.cell(METHOD_DEF, m, 4)).ok().map(<[u8]>::to_vec)).collect()
    }

    /// アセンブリ `assembly` の型 `namespace.name` が宣言する、名前が `method` で引数が `count` 個のメソッドの、`out` の
    /// 引数の位置（0 始まり。Param の Out の印）。多重定義で答えが割れるとき（同じ数の引数で out の位置が違う）と、型か
    /// メソッドが見つからないときは `None`。`by_ref` は呼び出しの ByRef の位置で、out がその外にある候補は別の多重定義。
    pub fn out_parameters(&self, assembly: &str, namespace: &str, name: &str, method: &str, count: usize, by_ref: &[usize]) -> Option<Vec<usize>> {
        self.marked_parameters(assembly, namespace, name, method, count, by_ref, 0x2)
    }

    /// `out_parameters` と同じで、`in` の引数（Param の In の印だけのもの）の位置。
    pub fn in_parameters(&self, assembly: &str, namespace: &str, name: &str, method: &str, count: usize, by_ref: &[usize]) -> Option<Vec<usize>> {
        self.marked_parameters(assembly, namespace, name, method, count, by_ref, 0x1)
    }

    /// Param の In と Out の印のうち、`mark` だけが付いた ByRef の引数の位置。
    #[allow(clippy::too_many_arguments)]
    fn marked_parameters(&self, assembly: &str, namespace: &str, name: &str, method: &str, count: usize, by_ref: &[usize], mark: u32) -> Option<Vec<usize>> {
        let (other, row) = self.find_type(assembly, namespace, name, 0)?;
        let mut answers: Vec<Vec<usize>> = Vec::new();
        for shape in other.methods_named(row, method).into_iter().filter(|shape| shape.parameters.len() == count) {
            let method_row = shape.token & 0x00FF_FFFF;
            // 同じ数の引数でも、ref の引数の位置が違うものは別のメソッド（`Mutex(bool, string, out bool)` と、選択肢を受けるもの）。
            if other.blob(other.cell(METHOD_DEF, method_row, 4)).ok().and_then(by_ref_positions).is_some_and(|found| found != by_ref) {
                continue;
            }
            let mut outs: Vec<usize> = other.child_rows(METHOD_DEF, method_row, 5, PARAM).filter(|&param| other.cell(PARAM, param, 0) & 0x3 == mark).filter_map(|param| (other.cell(PARAM, param, 1) as usize).checked_sub(1)).collect();
            outs.sort_unstable();
            if outs.iter().all(|i| by_ref.contains(i)) && !answers.contains(&outs) {
                answers.push(outs);
            }
        }
        match answers.as_slice() {
            [only] => Some(only.clone()),
            _ => None,
        }
    }
}

/// `other` が、`own` に internal を見せているか（`InternalsVisibleTo("own…")`）。
fn is_friend(other: &Metadata, own: &str) -> bool {
    !own.is_empty()
        && (1..=other.rows(CUSTOM_ATTRIBUTE)).filter(|&row| other.cell(CUSTOM_ATTRIBUTE, row, 0) & 0x1F == ON_ASSEMBLY).any(|row| {
            other.blob(other.cell(CUSTOM_ATTRIBUTE, row, 2)).is_ok_and(|blob| {
                // prolog（01 00）、文字列の長さ（1 か 2 バイト）、`名前` か `名前, PublicKey=…`。
                let start = if blob.get(2).is_some_and(|b| b & 0x80 != 0) { 4 } else { 3 };
                let Some(rest) = blob.get(start..).and_then(|b| b.strip_prefix(own.as_bytes())) else { return false };
                blob.get(2).is_some_and(|&n| n as usize == own.len()) || rest.first() == Some(&b',')
            })
        })
}

/// モジュールの隣の `.deps.json` が書いているパッケージの DLL のうち、NuGet のフォルダーにあるもの。読めなければ空（参照が
/// 見つからないのと同じに扱う）。
fn package_files(module: &Path) -> HashMap<String, PathBuf> {
    let mut out = HashMap::new();
    let Some(deps) = std::fs::read(module.with_extension("deps.json")).ok().and_then(|text| serde_json::from_slice::<serde_json::Value>(&text).ok()) else { return out };
    let root = std::env::var_os("NUGET_PACKAGES").map(PathBuf::from).or_else(|| std::env::var_os("USERPROFILE").map(|home| PathBuf::from(home).join(".nuget").join("packages")));
    let (Some(root), Some(targets), Some(libraries)) = (root, deps["targets"].as_object(), deps["libraries"].as_object()) else { return out };
    for (library, assets) in targets.values().filter_map(|t| t.as_object()).flatten() {
        let Some(package) = libraries.get(library).and_then(|l| l["path"].as_str()) else { continue };
        for file in assets["runtime"].as_object().into_iter().flat_map(|r| r.keys()) {
            let path = root.join(package).join(file);
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()).filter(|_| path.is_file()) {
                out.insert(stem.to_ascii_lowercase(), path);
            }
        }
    }
    out
}

/// メソッドのシグネチャの、ByRef の引数の位置。
fn by_ref_positions(blob: &[u8]) -> Option<Vec<usize>> {
    use crate::debugger::decompile::sig;
    let method = sig::method(blob).ok()?;
    Some(method.params.iter().enumerate().filter(|(_, t)| matches!(t.unmodified(), sig::Ty::ByRef(_))).map(|(i, _)| i).collect())
}

impl References {
    /// 名前が `method` で引数が `count` 個のメソッドの、`ref readonly` の引数（`RequiresLocationAttribute`）の位置。
    pub fn location_parameters(&self, assembly: &str, namespace: &str, name: &str, method: &str, count: usize) -> Vec<usize> {
        let Some((other, row)) = self.find_type(assembly, namespace, name, 0) else { return Vec::new() };
        let mut found = Vec::new();
        for shape in other.methods_named(row, method).into_iter().filter(|shape| shape.parameters.len() == count) {
            for param in other.child_rows(METHOD_DEF, shape.token & 0x00FF_FFFF, 5, PARAM) {
                if other.has_attribute(param << 5 | 4, "System.Runtime.CompilerServices", "RequiresLocationAttribute") {
                    found.extend((other.cell(PARAM, param, 1) as usize).checked_sub(1));
                }
            }
        }
        found
    }

    /// 型 `namespace.name` が値型（構造体か列挙型）か。見つからなければ `None`。
    pub fn is_value_type(&self, assembly: &str, namespace: &str, name: &str) -> Option<bool> {
        let (other, row) = self.find_type(assembly, namespace, name, 0)?;
        let (base_namespace, base) = base_name(&other, row)?;
        Some(base_namespace == "System" && (base == "ValueType" || base == "Enum") && !(namespace == "System" && name == "Enum"))
    }

    /// 型 `namespace.name`（と基底の型）が `IDisposable` か `IAsyncDisposable` を実装しているか。見つからなければ `None`。
    pub fn is_disposable(&self, assembly: &str, namespace: &str, name: &str) -> Option<bool> {
        const INTERFACE_IMPL: usize = 0x09;
        let (other, row) = self.find_type(assembly, namespace, name, 0)?;
        let mut current = row;
        for _ in 0..16 {
            for implemented in (1..=other.rows(INTERFACE_IMPL)).filter(|&i| other.cell(INTERFACE_IMPL, i, 0) == current) {
                if matches!(coded_type_name(&other, other.cell(INTERFACE_IMPL, implemented, 1)), Some((_, "IDisposable" | "IAsyncDisposable"))) {
                    return Some(true);
                }
            }
            let base = other.cell(TYPE_DEF, current, 3);
            if base & 3 != 0 || base >> 2 == 0 {
                break;
            }
            current = base >> 2;
        }
        Some(false)
    }

    /// 見えるアセンブリのうち、public な型を定義するものが 2 つ以上ある型（名前空間、名前）。名前空間を付けても決まらない（CS0433）。
    pub fn duplicated_types(&self, md: &Metadata) -> std::collections::HashSet<(String, String)> {
        let mut seen = std::collections::HashSet::new();
        let mut duplicated = std::collections::HashSet::new();
        for name in self.visible_assemblies(md) {
            let Some(other) = self.open(&name) else { continue };
            for row in (1..=other.rows(TYPE_DEF)).filter(|&row| other.cell(TYPE_DEF, row, 0) & VISIBILITY_MASK == PUBLIC) {
                let key = (other.string(other.cell(TYPE_DEF, row, 2)).to_string(), other.string(other.cell(TYPE_DEF, row, 1)).to_string());
                if !seen.insert(key.clone()) {
                    duplicated.insert(key);
                }
            }
        }
        duplicated
    }

    /// 型の、名前が `method` の呼べるメソッドのシグネチャと、そのメタデータ。
    pub fn method_blobs(&self, assembly: &str, namespace: &str, name: &str, method: &str) -> Option<(Rc<Metadata>, Vec<Vec<u8>>)> {
        let (other, _) = self.find_type(assembly, namespace, name, 0)?;
        Some((other, self.method_signatures(assembly, namespace, name, method)))
    }
}

/// TypeDefOrRef の型の名前空間と名前（TypeSpec は `None`）。
fn coded_type_name(md: &Metadata, coded: u32) -> Option<(&str, &str)> {
    const TYPE_REF: usize = 0x01;
    let table = match coded & 3 {
        0 => TYPE_DEF,
        1 => TYPE_REF,
        _ => return None,
    };
    (coded >> 2 != 0).then(|| (md.string(md.cell(table, coded >> 2, 2)), md.string(md.cell(table, coded >> 2, 1))))
}

/// 型の基底の型の名前空間と名前。
fn base_name(md: &Metadata, row: u32) -> Option<(&str, &str)> {
    coded_type_name(md, md.cell(TYPE_DEF, row, 3))
}

/// AssemblyRef の単純名（表の順）。
fn assembly_ref_names(md: &Metadata) -> Vec<String> {
    (1..=md.rows(ASSEMBLY_REF)).map(|row| md.string(md.cell(ASSEMBLY_REF, row, 6)).to_string()).collect()
}

/// .NET の共有フレームワークのフォルダー（入っている場所ごとに、いちばん新しい版）。WindowsDesktop と AspNetCore も。
fn shared_frameworks(major: Option<u64>) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> =
        ["DOTNET_ROOT", "ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"].iter().filter_map(|var| std::env::var_os(var).map(PathBuf::from)).map(|base| if base.join("shared").is_dir() { base } else { base.join("dotnet") }).collect();
    roots.dedup();
    let mut out = Vec::new();
    for root in roots {
        for framework in ["Microsoft.NETCore.App", "Microsoft.WindowsDesktop.App", "Microsoft.AspNetCore.App"] {
            let folder = root.join("shared").join(framework);
            if let Some(newest) = major.and_then(|major| newest_of(&folder, Some(major))).or_else(|| newest_version(&folder)) {
                out.push(newest);
            }
        }
    }
    out
}

/// フォルダーの下の、版の名前（`10.0.5`）のうち、いちばん新しいもの。
fn newest_version(folder: &Path) -> Option<PathBuf> {
    newest_of(folder, None)
}

/// `newest_version` と同じで、`major` があれば、版の頭がそれのものだけ。
fn newest_of(folder: &Path, major: Option<u64>) -> Option<PathBuf> {
    let entries = std::fs::read_dir(folder).ok()?;
    entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let version: Vec<u64> = name.split(['.', '-']).map_while(|part| part.parse().ok()).collect();
            (!version.is_empty() && major.is_none_or(|m| version[0] == m)).then(|| (version, e.path()))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, path)| path)
}

/// 64 ビットの FNV-1a（キャッシュの印。暗号ではない）。
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, b| (hash ^ *b as u64).wrapping_mul(0x0100_0000_01b3))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_version_folder_wins() {
        let root = std::env::temp_dir().join(format!("netdbg-refs-{}", std::process::id()));
        for name in ["8.0.11", "10.0.5", "10.0.12", "9.0.0-preview.1", "notes"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        assert_eq!(newest_version(&root), Some(root.join("10.0.12")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn earlier_folders_win_and_exe_is_found_too() {
        let root = std::env::temp_dir().join(format!("netdbg-refs-folders-{}", std::process::id()));
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        std::fs::write(root.join("a").join("Lib.dll"), b"").unwrap();
        std::fs::write(root.join("b").join("Lib.dll"), b"").unwrap();
        std::fs::write(root.join("b").join("Tool.exe"), b"").unwrap();
        let references = References { folders: vec![root.join("a"), root.join("b")], packages: HashMap::new(), whole: false, own: String::new(), opened: RefCell::default() };
        assert_eq!(references.locate("Lib"), Some(root.join("a").join("Lib.dll")));
        assert_eq!(references.locate("Tool"), Some(root.join("b").join("Tool.exe")));
        assert_eq!(references.locate("Missing"), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// out の印は参照先の Param から読む。System.Runtime の facade から CoreLib へ転送をたどる。多重定義で同じ答えなら
    /// 1 つにし（`int.TryParse(string, out int)` と `(ReadOnlySpan<char>, out int)`）、ByRef の位置に合わない候補は除く。
    #[test]
    fn out_parameters_are_read_from_the_referenced_assembly() {
        let references = References { folders: shared_frameworks(None), packages: HashMap::new(), whole: false, own: String::new(), opened: RefCell::default() };
        assert!(references.locate("System.Runtime").is_some(), ".NET の共有フレームワークが見つかりません");
        assert_eq!(references.out_parameters("System.Runtime", "System", "Math", "DivRem", 3, &[2]), Some(vec![2]));
        assert_eq!(references.out_parameters("System.Runtime", "System", "Int32", "TryParse", 2, &[1]), Some(vec![1]));
        assert_eq!(references.out_parameters("System.Runtime", "System", "Math", "DivRem", 3, &[]), None);
        assert_eq!(references.out_parameters("System.Runtime", "System", "NoSuchType", "DivRem", 3, &[2]), None);
    }
}
