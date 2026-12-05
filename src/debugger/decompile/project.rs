//! exe / dll を、ビルドできる C# のプロジェクトに書き戻す（D-112。初版はコマンドラインの `--decompile-project` だけ）。
//!
//! 書くもの:
//! - ソース: `--decompile` と同じ（名前空間のフォルダーに型ごとの .cs）。
//! - SDK 形式の `<アセンブリ名>.csproj`: 対象のフレームワークは `TargetFrameworkAttribute`、exe か dll かは入口のメソッドと
//!   Subsystem、x86 かは CLR ヘッダーの 32BITREQUIRED、WinForms / WPF は参照から決める。
//! - 参照: フレームワークの部品は、.NET Framework なら `Reference`（名前だけ）、.NET なら書かない（暗黙）。それ以外は
//!   `references.rs` で探し、`lib\` に写して `HintPath` にする。見つからなければ報告に書く。`PackageReference` は推測しない。
//! - リソース: 埋め込みのリソースを `.resources` などのまま `Resources\` に書き、`EmbeddedResource` の `LogicalName` で
//!   同じ名前にする（`.resx` には戻さない）。
//! - `decompile-report.txt`: 戻せなかったもの（IL のまま残したメソッド、WPF の BAML、見つからない参照、厳密名の署名）。
//!
//! 混在モード（ILONLY でない。C++/CLI）は、ネイティブのコードを C# に戻せないので、入口で断る。

use super::{module_with, write, Decompiled};
use crate::debugger::metadata::{Metadata, MEMBER_REF, METHOD_DEF, TYPE_DEF, TYPE_REF};
use crate::debugger::references::References;
use crate::debugger::target;
use std::fmt::Write as _;
use std::path::Path;

const ASSEMBLY: usize = 0x20;
const ASSEMBLY_REF: usize = 0x23;
const CUSTOM_ATTRIBUTE: usize = 0x0C;
const MANIFEST_RESOURCE: usize = 0x28;
const ILONLY: u32 = 0x1;
const REQUIRES_32BIT: u32 = 0x2;
const STRONG_NAME_SIGNED: u32 = 0x8;
const PREFERS_32BIT: u32 = 0x2_0000;
/// 元のアセンブリの公開鍵（`sn -p` と同じ形）。公開署名に使う。
const KEY_FILE: &str = "key.snk";

/// `--decompile-project`: アセンブリを逆コンパイルし、プロジェクトとして `output` に書く。要約を返す。
pub fn to_project(assembly: &Path, output: &Path) -> Result<String, String> {
    let image = std::fs::read(assembly).map_err(|e| tr!("Cannot read {path}: {error}", path = assembly.display(), error = e))?;
    let md = Metadata::from_pe(&image)?;
    let clr = target::clr_image(&image).ok_or_else(|| tr!("{path} is not a .NET assembly", path = assembly.display()))?;
    if clr.flags & ILONLY == 0 {
        return Err(tr!("{path} contains native code (mixed mode), which cannot be written back as C#", path = assembly.display()));
    }
    let references = References::for_module(&md, Some(assembly), None).with_whole_framework();
    let decompiled = module_with(&md, &image, &references);
    write(&decompiled, output).map_err(|e| tr!("Cannot write {path}: {error}", path = output.display(), error = e))?;

    let name = md.string(md.cell(ASSEMBLY, 1, 7)).to_string();
    let name = if name.is_empty() { assembly.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Decompiled".into()) } else { name };
    let mut report: Vec<String> = Vec::new();
    let framework = target_framework(&md);
    let refs = assembly_refs(&md);
    let is_framework = is_framework_moniker(&framework);
    let forms = refs.iter().any(|r| r.eq_ignore_ascii_case("System.Windows.Forms"));
    let wpf = refs.iter().any(|r| r.eq_ignore_ascii_case("PresentationFramework"));

    let mut items = String::new();
    std::fs::create_dir_all(output).map_err(|e| e.to_string())?;
    for reference in &refs {
        if super::is_platform_assembly(reference) || reference.eq_ignore_ascii_case("mscorlib") {
            if is_framework && !reference.eq_ignore_ascii_case("mscorlib") {
                let _ = writeln!(items, "    <Reference Include=\"{}\" />", xml(reference));
            }
            continue;
        }
        match references.locate(reference) {
            Some(path) => {
                let file = path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                std::fs::create_dir_all(output.join("lib")).map_err(|e| e.to_string())?;
                std::fs::copy(&path, output.join("lib").join(&file)).map_err(|e| tr!("Cannot write {path}: {error}", path = output.join("lib").join(&file).display(), error = e))?;
                let _ = writeln!(items, "    <Reference Include=\"{}\">\n      <HintPath>lib\\{}</HintPath>\n    </Reference>", xml(reference), xml(&file));
            }
            None => report.push(tr!("The referenced assembly {name} was not found next to the program; add it to the project", name = reference)),
        }
    }
    for (resource, data) in embedded_resources(&md, &image, clr.resources.as_ref()) {
        let file = safe_file_name(&resource);
        std::fs::create_dir_all(output.join("Resources")).map_err(|e| e.to_string())?;
        std::fs::write(output.join("Resources").join(&file), data).map_err(|e| e.to_string())?;
        let _ = writeln!(items, "    <EmbeddedResource Include=\"Resources\\{}\" LogicalName=\"{}\" />", xml(&file), xml(&resource));
        if wpf && resource.ends_with(".g.resources") {
            report.push(tr!("{name} holds compiled XAML (BAML), which is copied as it is and not turned back into XAML", name = resource));
        }
    }
    let il = il_methods(&decompiled);
    if il > 0 {
        report.push(tr!("{count} methods could not be turned back into C# and are left as IL comments; the project does not build until they are written", count = il));
    }
    // 公開鍵があれば（遅延署名で STRONG_NAME_SIGNED が立っていないものも）、同じ公開鍵で公開署名にする。秘密鍵は無いので
    // 署名そのものは作れないが、アセンブリの名前（公開キー トークン）と、ほかのアセンブリの InternalsVisibleTo が元と合う。
    let public_key = md.blob(md.cell(ASSEMBLY, 1, 6)).ok().filter(|key| !key.is_empty()).map(|key| key.to_vec());
    if let Some(key) = &public_key {
        std::fs::write(output.join(KEY_FILE), key).map_err(|e| tr!("Cannot write {path}: {error}", path = output.join(KEY_FILE).display(), error = e))?;
        if clr.flags & STRONG_NAME_SIGNED != 0 {
            report.push(tr!("The original assembly is signed with a strong name; the rebuilt one has the same public key but is only public-signed, so .NET Framework may refuse to load it where strong-name signatures are verified"));
        }
    }

    let output_type = match (target::entry_point(&image), clr.subsystem) {
        (None, _) => "Library",
        (Some(_), 2) => "WinExe",
        _ => "Exe",
    };
    let platform = if clr.flags & REQUIRES_32BIT != 0 { "x86" } else { "AnyCPU" };
    // `-windows` は .NET 5 から。.NET Core 3.x は付けずに UseWindowsForms / UseWPF だけ。
    let target_framework = if (forms || wpf) && !is_framework && !framework.contains("-windows") && framework.starts_with("net") && !framework.starts_with("netstandard") && !framework.starts_with("netcoreapp") {
        format!("{framework}-windows")
    } else {
        framework.clone()
    };
    let startup = startup_object(&md, target::entry_point(&image));
    let mut project = String::new();
    let _ = writeln!(project, "<Project Sdk=\"Microsoft.NET.Sdk\">");
    let _ = writeln!(project, "  <!-- netdbg が逆コンパイルして書いたプロジェクト。 -->");
    let _ = writeln!(project, "  <PropertyGroup>");
    let _ = writeln!(project, "    <OutputType>{output_type}</OutputType>");
    let _ = writeln!(project, "    <TargetFramework>{}</TargetFramework>", xml(&target_framework));
    if let Some(startup) = startup {
        let _ = writeln!(project, "    <StartupObject>{}</StartupObject>", xml(&startup));
    }
    let _ = writeln!(project, "    <AssemblyName>{}</AssemblyName>", xml(&name));
    let _ = writeln!(project, "    <RootNamespace>{}</RootNamespace>", xml(&name));
    let _ = writeln!(project, "    <PlatformTarget>{platform}</PlatformTarget>");
    if clr.flags & PREFERS_32BIT != 0 {
        let _ = writeln!(project, "    <Prefer32Bit>true</Prefer32Bit>");
    }
    let _ = writeln!(project, "    <LangVersion>latest</LangVersion>");
    let _ = writeln!(project, "    <Nullable>disable</Nullable>");
    let _ = writeln!(project, "    <ImplicitUsings>disable</ImplicitUsings>");
    let _ = writeln!(project, "    <AllowUnsafeBlocks>true</AllowUnsafeBlocks>");
    let _ = writeln!(project, "    <GenerateAssemblyInfo>false</GenerateAssemblyInfo>");
    let _ = writeln!(project, "    <EnableDefaultEmbeddedResourceItems>false</EnableDefaultEmbeddedResourceItems>");
    let experimental: String = experimental_ids(&md, &refs, &references).iter().map(|id| format!(";{}", xml(id))).collect();
    let _ = writeln!(project, "    <NoWarn>CS0162;CS0164;CS0168;CS0219;CS0414;CS0649;CS8321{experimental}</NoWarn>");
    if forms && !is_framework {
        let _ = writeln!(project, "    <UseWindowsForms>true</UseWindowsForms>");
    }
    if wpf && !is_framework {
        let _ = writeln!(project, "    <UseWPF>true</UseWPF>");
    }
    if public_key.is_some() {
        let _ = writeln!(project, "    <SignAssembly>true</SignAssembly>");
        let _ = writeln!(project, "    <PublicSign>true</PublicSign>");
        let _ = writeln!(project, "    <AssemblyOriginatorKeyFile>{KEY_FILE}</AssemblyOriginatorKeyFile>");
    }
    let _ = writeln!(project, "  </PropertyGroup>");
    if !items.is_empty() {
        let _ = write!(project, "  <ItemGroup>\n{items}  </ItemGroup>\n");
    }
    let _ = writeln!(project, "</Project>");
    let project_path = output.join(format!("{}.csproj", safe_file_name(&name)));
    std::fs::write(&project_path, project).map_err(|e| tr!("Cannot write {path}: {error}", path = project_path.display(), error = e))?;
    let report_path = output.join("decompile-report.txt");
    let text = if report.is_empty() { tr!("Nothing was left out.") } else { report.join("\n") };
    std::fs::write(&report_path, text + "\n").map_err(|e| e.to_string())?;
    Ok(tr!("{project}: {files} files, {framework}, {notes} notes in decompile-report.txt", project = project_path.display(), files = decompiled.documents.len(), framework = target_framework, notes = report.len()))
}

/// AssemblyRef の単純名（表の順。重なりは除く）。
fn assembly_refs(md: &Metadata) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for row in 1..=md.rows(ASSEMBLY_REF) {
        let name = md.string(md.cell(ASSEMBLY_REF, row, 6)).to_string();
        if !names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            names.push(name);
        }
    }
    names
}

/// アセンブリの `TargetFrameworkAttribute` から、SDK の TargetFramework（`net10.0`、`net48`、`netstandard2.0`）。
/// 属性が無ければ、mscorlib を参照していれば `net48`、そうでなければ `net8.0`。
fn target_framework(md: &Metadata) -> String {
    // HasCustomAttribute の Assembly は 14 番（下位 5 ビット）、CustomAttributeType の MemberRef は 3 番（下位 3 ビット）。
    let parent = (1 << 5) | 14;
    for row in 1..=md.rows(CUSTOM_ATTRIBUTE) {
        if md.cell(CUSTOM_ATTRIBUTE, row, 0) != parent {
            continue;
        }
        let Ok(blob) = md.blob(md.cell(CUSTOM_ATTRIBUTE, row, 2)) else { continue };
        // 値: 0x0001、文字列（長さの数 1 バイト + UTF-8）。
        let Some(text) = blob.get(2..).and_then(|rest| rest.split_first()).and_then(|(len, rest)| rest.get(..*len as usize)).and_then(|b| std::str::from_utf8(b).ok()) else { continue };
        if let Some(tfm) = framework_moniker(text) {
            return tfm;
        }
    }
    if assembly_refs(md).iter().any(|n| n.eq_ignore_ascii_case("mscorlib")) {
        "net48".into()
    } else {
        "net8.0".into()
    }
}

/// `.NETCoreApp,Version=v10.0` → `net10.0`、`.NETCoreApp,Version=v3.1` → `netcoreapp3.1`（5 より前は `netcoreapp`）、
/// `.NETFramework,Version=v4.7.2` → `net472`、`.NETStandard,Version=v2.0` → `netstandard2.0`。
fn framework_moniker(text: &str) -> Option<String> {
    let (family, version) = text.split_once(",Version=v")?;
    let version = version.split(',').next()?;
    match family {
        ".NETCoreApp" if version.split('.').next().and_then(|major| major.parse::<u32>().ok()).is_some_and(|major| major < 5) => Some(format!("netcoreapp{version}")),
        ".NETCoreApp" => Some(format!("net{version}")),
        ".NETStandard" => Some(format!("netstandard{version}")),
        ".NETFramework" => Some(format!("net{}", version.replace('.', ""))),
        _ => None,
    }
}

/// 入口になれる `Main` が 2 つ以上あるとき（WPF の `App.Main` と、自分で書いた `Program.Main`。CS0017）の、入口の型の名前。
fn startup_object(md: &Metadata, entry: Option<u32>) -> Option<String> {
    const STATIC: u32 = 0x10;
    let is_main = |row: u32| md.string(md.cell(METHOD_DEF, row, 3)) == "Main" && md.cell(METHOD_DEF, row, 2) & STATIC != 0;
    let row = entry? & 0x00FF_FFFF;
    if !is_main(row) || (1..=md.rows(METHOD_DEF)).filter(|&m| is_main(m)).count() < 2 {
        return None;
    }
    let owner = md.declaring_type(row)?;
    let (namespace, name) = (md.string(md.cell(TYPE_DEF, owner, 2)), md.string(md.cell(TYPE_DEF, owner, 1)));
    (md.enclosing_type(owner).is_none()).then(|| if namespace.is_empty() { name.to_string() } else { format!("{namespace}.{name}") })
}

/// .NET Framework の TargetFramework か（`net48`、`net35`。点が無い）。`net10.0`、`netcoreapp3.1`、`netstandard2.0` は違う。
fn is_framework_moniker(moniker: &str) -> bool {
    moniker.starts_with("net") && !moniker.contains('.')
}

/// このモジュールと参照先の `[Experimental("番号")]` の番号（重なりを除いて名前の順）。使う所は既定でエラーになり、元のソースは
/// `#pragma warning disable` か NoWarn で止めている。どちらも IL に残らないので、プロジェクトの NoWarn で止める。
fn experimental_ids(md: &Metadata, refs: &[String], references: &References) -> std::collections::BTreeSet<String> {
    let mut ids = std::collections::BTreeSet::new();
    collect_experimental_ids(md, &mut ids);
    for reference in refs {
        if let Some(other) = references.open(reference) {
            collect_experimental_ids(&other, &mut ids);
        }
    }
    ids
}

fn collect_experimental_ids(md: &Metadata, ids: &mut std::collections::BTreeSet<String>) {
    let is_experimental = |table: usize, row: u32| md.string(md.cell(table, row, 2)) == "System.Diagnostics.CodeAnalysis" && md.string(md.cell(table, row, 1)) == "ExperimentalAttribute";
    // 属性の型が自分の中にある（.NET 8 より前のための写し）ときのコンストラクター。
    let own: Vec<u32> = (1..=md.rows(TYPE_DEF)).filter(|&row| is_experimental(TYPE_DEF, row)).flat_map(|row| md.child_rows(TYPE_DEF, row, 5, METHOD_DEF)).collect();
    for row in 1..=md.rows(CUSTOM_ATTRIBUTE) {
        // CustomAttributeType: 下位 3 ビットが 2 なら MethodDef、3 なら MemberRef。MemberRefParent: 下位 3 ビットが 1 なら TypeRef。
        let constructor = md.cell(CUSTOM_ATTRIBUTE, row, 1);
        let found = match constructor & 7 {
            2 => own.contains(&(constructor >> 3)),
            3 => {
                let parent = md.cell(MEMBER_REF, constructor >> 3, 0);
                parent & 7 == 1 && is_experimental(TYPE_REF, parent >> 3)
            }
            _ => false,
        };
        if !found {
            continue;
        }
        let Ok(blob) = md.blob(md.cell(CUSTOM_ATTRIBUTE, row, 2)) else { continue };
        // 値: 0x0001、文字列（長さの数 1 バイト + UTF-8）。番号は識別子の形だけを書く（NoWarn の区切りを壊さない）。
        let text = blob.get(2..).and_then(|rest| rest.split_first()).and_then(|(len, rest)| rest.get(..*len as usize)).and_then(|b| std::str::from_utf8(b).ok());
        if let Some(id) = text.filter(|id| !id.is_empty() && id.chars().all(|c| c.is_alphanumeric() || c == '_')) {
            ids.insert(id.to_string());
        }
    }
}

/// 埋め込みのリソース（このファイルの中にあるもの）の名前と中身。
fn embedded_resources(md: &Metadata, image: &[u8], resources: Option<&std::ops::Range<usize>>) -> Vec<(String, Vec<u8>)> {
    let Some(range) = resources else { return Vec::new() };
    let mut out = Vec::new();
    for row in 1..=md.rows(MANIFEST_RESOURCE) {
        // Implementation が 0 なら、このファイルの中（File や AssemblyRef ではない）。
        if md.cell(MANIFEST_RESOURCE, row, 3) != 0 {
            continue;
        }
        let at = range.start + md.cell(MANIFEST_RESOURCE, row, 0) as usize;
        let Some(len) = image.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize) else { continue };
        let Some(data) = image.get(at + 4..at + 4 + len).filter(|_| at + 4 + len <= range.end) else { continue };
        out.push((md.string(md.cell(MANIFEST_RESOURCE, row, 2)).to_string(), data.to_vec()));
    }
    out
}

/// IL のまま残したメソッドの数（本体の注釈の目印を数える。英語と日本語のどちらの表示でも）。
fn il_methods(decompiled: &Decompiled) -> usize {
    decompiled.documents.iter().map(|d| d.text.matches("cannot be turned back into C#").count() + d.text.matches("C# に戻せないので").count()).sum()
}

fn safe_file_name(name: &str) -> String {
    name.chars().map(|c| if matches!(c, '<' | '>' | '|' | ':' | '*' | '?' | '"' | '/' | '\\') { '_' } else { c }).collect()
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::{framework_moniker, is_framework_moniker};

    #[test]
    fn target_framework_attributes_become_monikers() {
        assert_eq!(framework_moniker(".NETCoreApp,Version=v10.0").as_deref(), Some("net10.0"));
        assert_eq!(framework_moniker(".NETCoreApp,Version=v5.0").as_deref(), Some("net5.0"));
        assert_eq!(framework_moniker(".NETCoreApp,Version=v3.1").as_deref(), Some("netcoreapp3.1"));
        assert_eq!(framework_moniker(".NETCoreApp,Version=v2.1").as_deref(), Some("netcoreapp2.1"));
        assert_eq!(framework_moniker(".NETFramework,Version=v4.7.2").as_deref(), Some("net472"));
        assert_eq!(framework_moniker(".NETStandard,Version=v2.0").as_deref(), Some("netstandard2.0"));
        assert_eq!(framework_moniker("Unity,Version=v1"), None);
    }

    #[test]
    fn only_dotless_monikers_are_net_framework() {
        assert!(is_framework_moniker("net48"));
        assert!(is_framework_moniker("net35"));
        assert!(!is_framework_moniker("net10.0"));
        assert!(!is_framework_moniker("net20.0"));
        assert!(!is_framework_moniker("netcoreapp3.1"));
        assert!(!is_framework_moniker("netstandard2.0"));
    }
}
