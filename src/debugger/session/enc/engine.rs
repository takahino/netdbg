//! 差分をエンジンで作って当てる道（D-113）。補助（tools/encdelta）が無いときと、試験用の指定（環境変数
//! `NETDBG_ENC_ENGINE`）があるときだけ使う。
//!
//! 流れ: 基準のソースと書き換えたソースを比べ（`source.rs`）、書き換えた本体ごとにメタデータから `Scope` を作って
//! コンパイルし（`compile.rs`）、IL とメタデータの差分を組み立てて（`delta_writer.rs`）`ApplyChanges` で当てる。当てたら、
//! 自前のメタデータに差分を重ね、PDB に新しい版を足し（`Pdb::add_revision`）、行のずれと乗り換えの行の対応を覚え、
//! 基準のソースを新しいソースにする。確かでないものは、どこで見つけても理由を付けて断り、何も当てない。

use super::compile::{compile, CompileError, Field, Method, Scope, Type};
use super::delta_writer::DeltaWriter;
use super::lines::LineMap;
use super::slots::{local_signature, split_local_signature, PreviousSlot};
use super::source::compare;
use super::*;
use crate::debugger::metadata::{DeltaBase, Reader, MEMBER_REF, METHOD_DEF, STAND_ALONE_SIG, TYPE_DEF, TYPE_REF};
use crate::debugger::pdb::{LocalVariable, SequencePoint};

/// 環境変数 `NETDBG_ENC_ENGINE` があれば、補助があってもエンジンの道を使う（スモーク試験 `Test-EncRust` が使う）。
pub(super) fn forced() -> bool {
    std::env::var_os("NETDBG_ENC_ENGINE").is_some()
}

/// メソッドの署名（ECMA-335 II.23.2.1）のうち、この道で扱う形: 既定の呼び出し規約で、型が int / bool / string / void
/// だけのもの。（インスタンスか、引数の型、戻り値の型）。
fn simple_signature(blob: &[u8]) -> Option<(bool, Vec<Type>, Type)> {
    let mut r = Reader::new(blob);
    let convention = r.u8().ok()?;
    // 下位 4 ビットは既定（0）だけ。0x10 はジェネリック、0x40 は explicit this。
    if convention & !0x20 != 0 {
        return None;
    }
    let count = r.unsigned().ok()?;
    let returns = Type::from_element(r.u8().ok()?)?;
    let mut parameters = Vec::with_capacity(count as usize);
    for _ in 0..count {
        parameters.push(Type::from_element(r.u8().ok()?).filter(|t| *t != Type::Void)?);
    }
    r.at_end().then_some((convention & 0x20 != 0, parameters, returns))
}

/// TypeRef の完全な名前（入れ子の型の参照は `None`）。
fn type_ref_name(md: &Metadata, row: u32) -> Option<String> {
    // ResolutionScope の下位 2 ビットが 3 なら、外側の型（TypeRef）。
    if md.cell(TYPE_REF, row, 0) & 3 == 3 {
        return None;
    }
    let (name, namespace) = (md.string(md.cell(TYPE_REF, row, 1)), md.string(md.cell(TYPE_REF, row, 2)));
    Some(if namespace.is_empty() { name.to_string() } else { format!("{namespace}.{name}") })
}

/// 書き換えるメソッド（MethodDef の行 `row`）から見えるもの。扱えない形（ジェネリック、扱わない型の引数）なら理由。
pub(super) fn method_scope(md: &Metadata, row: u32, namespaces: &[String], previous: Vec<PreviousSlot>) -> Result<Scope, String> {
    let owner = md.declaring_type(row).ok_or_else(|| "no declaring type".to_string())?;
    if md.type_parameter_count(owner) > 0 {
        return Err("generic type".into());
    }
    let signature = md.blob(md.cell(METHOD_DEF, row, 4))?;
    let (has_this, parameter_types, returns) = simple_signature(signature).ok_or_else(|| "a parameter or return type other than int, bool, string".to_string())?;
    let names = md.parameter_names(row);
    if names.len() != parameter_types.len() {
        return Err("unnamed parameters".into());
    }
    let parameters = names.iter().map(|n| n.to_string()).zip(parameter_types).collect();
    let type_name = md.plain_name(owner);

    let mut member_names = Vec::new();
    let mut fields = Vec::new();
    for field in md.fields(owner) {
        member_names.push(field.name.to_string());
        let blob = md.blob(md.cell(crate::debugger::metadata::FIELD, field.token & 0x00FF_FFFF, 2)).unwrap_or_default();
        // 定数（const）は C# が値を埋め込むので、フィールドとしては読まない（読めば実体の無いフィールドを指す）。
        let ty = match blob {
            [0x06, element] if !field.is_literal => Type::from_element(*element).filter(|t| *t != Type::Void),
            _ => None,
        };
        if let Some(ty) = ty {
            fields.push(Field { name: field.name.to_string(), token: field.token, ty, is_static: field.is_static });
        }
    }
    member_names.extend(md.instance_properties(owner).into_iter().chain(md.static_properties(owner)).map(|(name, _)| name.to_string()));

    let mut methods = Vec::new();
    for method in md.child_rows(TYPE_DEF, owner, 5, METHOD_DEF) {
        let name = md.string(md.cell(METHOD_DEF, method, 3));
        member_names.push(name.to_string());
        if name.starts_with('.') {
            continue;
        }
        if let Some((this, parameters, returns)) = md.blob(md.cell(METHOD_DEF, method, 4)).ok().and_then(simple_signature) {
            methods.push(Method { type_name: type_name.clone(), name: name.to_string(), token: (METHOD_DEF as u32) << 24 | method, parameters, returns, is_static: !this });
        }
    }
    // モジュールがすでに参照しているメソッド（MemberRef の親が TypeRef のもの）。
    for reference in 1..=md.rows(MEMBER_REF) {
        let parent = md.cell(MEMBER_REF, reference, 0);
        // MemberRefParent の下位 3 ビットが 1 なら TypeRef。
        if parent & 7 != 1 {
            continue;
        }
        let Some(owner_name) = type_ref_name(md, parent >> 3) else { continue };
        let Some((this, parameters, returns)) = md.blob(md.cell(MEMBER_REF, reference, 2)).ok().and_then(simple_signature) else { continue };
        let name = md.string(md.cell(MEMBER_REF, reference, 1));
        if !name.starts_with('.') {
            methods.push(Method { type_name: owner_name, name: name.to_string(), token: (MEMBER_REF as u32) << 24 | reference, parameters, returns, is_static: !this });
        }
    }
    let module_types = (2..=md.rows(TYPE_DEF)).map(|t| md.plain_name(t)).filter(|n| !n.contains('<')).collect();
    Ok(Scope { type_name, is_static: !has_this, parameters, returns, fields, methods, namespaces: namespaces.to_vec(), member_names, module_types, previous })
}

/// 差分ごとに違う EncId（GUID）。乱数の crate を足さないので、MVID、世代、時刻、プロセスの番号のハッシュから作る。
fn new_enc_id(base: &DeltaBase) -> [u8; 16] {
    let mut seed = Vec::new();
    seed.extend_from_slice(&base.mvid);
    seed.extend_from_slice(&base.generation.to_le_bytes());
    seed.extend_from_slice(&std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()).to_le_bytes());
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    let mut id = [0u8; 16];
    id.copy_from_slice(&crate::sha::sha256(&seed)[..16]);
    // 版 4（乱数の GUID）の印。
    id[7] = (id[7] & 0x0F) | 0x40;
    id[8] = (id[8] & 0x3F) | 0x80;
    id
}

/// ソースの中身。UTF-8 の BOM は外す（列は BOM を数えない）。
fn decode(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)).ok()
}

/// 書き換えた本体 1 つを当てる準備。
struct Prepared {
    token: u32,
    old_version: u32,
    points: Vec<SequencePoint>,
    variables: Vec<LocalVariable>,
    map: LineMap,
}

/// 当てる準備の結果。
enum Plan {
    NoChanges,
    /// 断った（場所つきの知らせ）。
    Refused(Vec<Value>),
    Ready {
        metadata: Vec<u8>,
        il: Vec<u8>,
        bodies: Vec<Prepared>,
        shifts: Vec<(u32, i32)>,
        sources: Vec<(String, Vec<u8>)>,
    },
}

fn problem(file: &str, line: u32, message: String) -> Value {
    json!({ "file": file, "line": line, "column": 1, "message": message })
}

impl Session {
    /// モジュール `index` の書き換えを、エンジンで差分にして当てる。
    pub(super) fn apply_with_engine(&mut self, index: usize, files: Option<&[String]>, outcome: &mut Outcome) {
        let name = Path::new(&self.modules[index].path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let plan = match self.engine_plan(index, files) {
            Ok(plan) => plan,
            Err(message) => {
                outcome.raise("failed");
                outcome.messages.push(format!("{name}: {message}"));
                return;
            }
        };
        match plan {
            Plan::NoChanges => outcome.raise("noChanges"),
            Plan::Refused(problems) => {
                outcome.raise("rude");
                outcome.problems.extend(problems);
            }
            Plan::Ready { metadata, il, bodies, shifts, sources } => match self.engine_apply(index, metadata, il, bodies, shifts, sources) {
                Ok(methods) => {
                    outcome.raise("applied");
                    outcome.applied.push(json!({ "module": name, "methods": methods }));
                }
                Err(message) => {
                    outcome.raise("failed");
                    outcome.messages.push(format!("{name}: {message}"));
                }
            },
        }
    }

    /// 書き換えを見つけ、コンパイルし、差分を組み立てる（まだ当てない）。
    fn engine_plan(&self, index: usize, files: Option<&[String]>) -> Result<Plan, String> {
        let module = &self.modules[index];
        let pdb = module.pdb.as_ref().ok_or_else(|| tr!("There are no symbols"))?;
        let md = module.metadata().ok_or_else(|| tr!("Cannot read the metadata."))?;
        let first = !self.enc.engine_applied.contains(&module.path);
        let mut edits = Vec::new();
        for (row, path) in pdb.documents.iter().enumerate() {
            if files.is_some_and(|files| !files.iter().any(|f| pdb.find_document(f) == Some(row as u32 + 1))) {
                continue;
            }
            let Some(baseline) = self.enc.baselines.get(&(module.path.clone(), path.clone())) else { continue };
            let Ok(current) = std::fs::read(path) else { continue };
            if current == *baseline {
                continue;
            }
            // 1 回目は、基準がビルドしたときのソースかを PDB のハッシュで確かめる（2 回目からの基準は、当てたソース）。
            if first {
                if let Err(message) = checked_baseline(pdb, path, Some(baseline)) {
                    return Ok(Plan::Refused(vec![problem(path, 1, message)]));
                }
            }
            let (Some(old), Some(new)) = (decode(baseline), decode(&current)) else {
                return Ok(Plan::Refused(vec![problem(path, 1, CompileError { line: 1, detail: "UTF-8".into() }.message())]));
            };
            let changes = match compare(path, old, new) {
                Ok(changes) => changes,
                Err(refusal) => return Ok(Plan::Refused(vec![problem(path, refusal.line, refusal.message())])),
            };
            edits.push((row as u32 + 1, path.clone(), old.to_string(), new.to_string(), changes, current));
        }
        if edits.is_empty() {
            return Ok(Plan::NoChanges);
        }

        let mut writer = DeltaWriter::new(md.delta_base());
        // IL の差分は、先頭の 4 バイトを空ける（RVA 0 は「本体が無い」の意味。Roslyn の差分も、最初の本体は 4 から）。
        let mut il = vec![0u8; 4];
        let mut bodies = Vec::new();
        let mut shifts = Vec::new();
        let mut sources = Vec::new();
        for (document, path, old, new, changes, current) in edits {
            let refuse = |line: u32, detail: String| Ok(Plan::Refused(vec![problem(&path, line, CompileError { line, detail }.message())]));
            let mut updated = Vec::new();
            for change in &changes.bodies {
                let methods = pdb.methods_between(document, change.old_lines.0, change.old_lines.1);
                let [token] = methods[..] else {
                    // 同じ行に 2 つのメソッド（get / set）、または系列点の無いメソッド。
                    return refuse(change.new_lines.0, format!("{} methods", methods.len()));
                };
                updated.push(token);
                let old_version = unsafe { current_version(&module.module, token) };
                let previous = match self.previous_slots(index, token, old_version) {
                    Some(previous) => previous,
                    None => return refuse(change.new_lines.0, "locals".into()),
                };
                let scope = match method_scope(md, token & 0x00FF_FFFF, pdb.namespaces(token, old_version), previous) {
                    Ok(scope) => scope,
                    Err(detail) => return refuse(change.new_lines.0, detail),
                };
                let compiled = match compile(&new, change.new_body.clone(), change.expression, &scope, &mut |text| writer.user_string(text)) {
                    Ok(compiled) => compiled,
                    Err(error) => return Ok(Plan::Refused(vec![problem(&path, error.line, error.message())])),
                };
                let signature = if compiled.locals.is_empty() {
                    0
                } else {
                    let blob = writer.blob(&local_signature(&compiled.locals));
                    (STAND_ALONE_SIG as u32) << 24 | writer.add(STAND_ALONE_SIG, vec![blob])?
                };
                let body = compiled.il.finish(signature)?;
                // fat のヘッダーは 4 バイトにそろえる。
                if body[0] & 3 == 3 {
                    il.resize(il.len().next_multiple_of(4), 0);
                }
                let row = token & 0x00FF_FFFF;
                let mut cells: Vec<u32> = (0..6).map(|column| md.cell(METHOD_DEF, row, column)).collect();
                cells[0] = il.len() as u32;
                il.extend_from_slice(&body);
                writer.update(METHOD_DEF, row, cells)?;
                let points = compiled.points.into_iter().map(|p| SequencePoint { document, ..p }).collect();
                let variables = compiled.variables.into_iter().map(|(index, name)| LocalVariable { index, name, tuple_names: Vec::new() }).collect();
                bodies.push(Prepared { token, old_version, points, variables, map: change.line_map(&path, &old, &new) });
            }
            for update in &changes.line_updates {
                for method in pdb.methods_between(document, update.start_line, update.end_line) {
                    if !updated.contains(&method) {
                        shifts.push((method, update.delta));
                    }
                }
            }
            sources.push((path, current));
        }
        let base = md.delta_base();
        let metadata = writer.finish(new_enc_id(&base));
        Ok(Plan::Ready { metadata, il, bodies, shifts, sources })
    }

    /// メソッドのいまの版のスロット: 型はローカル変数の署名（ランタイムに聞いたトークン）から、名前は PDB から。
    /// 署名を読めなければ `None`。
    fn previous_slots(&self, index: usize, token: u32, version: u32) -> Option<Vec<PreviousSlot>> {
        let module = &self.modules[index];
        let function = unsafe { take::<ICorDebugFunction>("GetFunctionFromToken", |out| module.module.GetFunctionFromToken(token, out)) }.ok()?;
        let mut signature = 0u32;
        unsafe { function.GetLocalVarSigToken(&mut signature) }.ok().ok()?;
        if signature & 0x00FF_FFFF == 0 {
            return Some(Vec::new());
        }
        let md = module.metadata()?;
        let types = split_local_signature(md.blob(md.cell(STAND_ALONE_SIG, signature & 0x00FF_FFFF, 0)).ok()?)?;
        let names = module.pdb.as_ref().map(|pdb| pdb.variables(token, version)).unwrap_or_default();
        Some(types.into_iter().enumerate().map(|(slot, ty)| PreviousSlot { name: names.iter().find(|v| v.index == slot as u32).map(|v| v.name.clone()), ty }).collect())
    }

    /// 差分を当て、自前のメタデータと PDB、行のずれ、乗り換えの対応、基準のソースを新しい版にする。変えたメソッドの数を返す。
    fn engine_apply(&mut self, index: usize, mut metadata: Vec<u8>, mut il: Vec<u8>, bodies: Vec<Prepared>, shifts: Vec<(u32, i32)>, sources: Vec<(String, Vec<u8>)>) -> Result<usize, String> {
        let module = self.modules[index].module.clone();
        let module_path = self.modules[index].path.clone();
        let module2 = module.cast::<ICorDebugModule2>().map_err(|hr| failed(tr_str!("Getting ICorDebugModule2"), hr))?;
        // SAFETY: 差分の配列は、呼び出しの間だけ生きていればよい（ランタイムが写しを取る）。
        let hr = unsafe { module2.ApplyChanges(metadata.len() as u32, metadata.as_mut_ptr(), il.len() as u32, il.as_mut_ptr()) };
        crate::log!("ApplyChanges (engine) {module_path}: {hr} (metadata {} bytes, il {} bytes)", metadata.len(), il.len());
        if !hr.is_ok() {
            return Err(tr!("The runtime did not accept the changes ({code}). Restart debugging.", code = hr));
        }
        self.touched_target = true;
        self.enc.engine_applied.insert(module_path.clone());
        let entry = &mut self.modules[index];
        if let Some(Some(meta)) = entry.metadata.get_mut() {
            if let Err(e) = meta.apply_delta(metadata) {
                crate::log!("metadata delta {module_path}: {e}");
            }
        }
        let mut changed = HashSet::new();
        if let Some(pdb) = entry.pdb.as_mut() {
            for body in &bodies {
                let version = unsafe { current_version(&module, body.token) };
                pdb.add_revision(body.token, version, body.points.clone(), body.variables.clone());
                changed.insert(body.token);
            }
            for (method, delta) in &shifts {
                pdb.shift_lines(*method, *delta);
            }
        }
        for body in bodies {
            self.enc.remaps.insert((module_path.clone(), body.token, body.old_version), body.map.lines);
        }
        for (path, bytes) in sources {
            self.enc.baselines.insert((module_path.clone(), path), bytes);
        }
        let count = changed.len();
        self.rebind_after_changes(index, &changed);
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_signatures_are_read_and_others_refused() {
        // static int F(int, string)、instance void G()、static T H<T>()、static void I(long)。
        assert_eq!(simple_signature(&[0x00, 2, 0x08, 0x08, 0x0E]), Some((false, vec![Type::Int, Type::String], Type::Int)));
        assert_eq!(simple_signature(&[0x20, 0, 0x01]), Some((true, vec![], Type::Void)));
        assert_eq!(simple_signature(&[0x10, 1, 0, 0x1E, 0]), None);
        assert_eq!(simple_signature(&[0x00, 1, 0x01, 0x0A]), None);
        assert_eq!(simple_signature(&[0x00, 1, 0x01, 0x01]), None, "void の引数");
    }

    /// Roslyn の試験の見本（EncTarget.dll）の Compute から見えるもの: 引数 x、Program のメソッド、参照済みの Console.WriteLine。
    #[test]
    fn the_scope_of_a_fixture_method_is_read_from_metadata() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/enc");
        let md = Metadata::from_pe(&std::fs::read(dir.join("EncTarget.dll")).unwrap()).unwrap();
        let program = md.find_type("Program").unwrap();
        let compute = md.find_method(program, "Compute", true, 1).unwrap() & 0x00FF_FFFF;
        let scope = method_scope(&md, compute, &["System".into()], Vec::new()).unwrap();
        assert_eq!(scope.type_name, "Program");
        assert!(scope.is_static);
        assert_eq!(scope.parameters, [("x".to_string(), Type::Int)]);
        assert_eq!(scope.returns, Type::Int);
        let names: Vec<(&str, &str)> = scope.methods.iter().map(|m| (m.type_name.as_str(), m.name.as_str())).collect();
        assert!(names.contains(&("Program", "Compute")), "{names:?}");
        assert!(names.contains(&("System.Console", "WriteLine")), "{names:?}");
        assert!(scope.module_types.contains(&"Program".to_string()));
        // Main（引数なし、void）も読める。
        let main = md.find_method(program, "Main", true, 0).unwrap() & 0x00FF_FFFF;
        assert_eq!(method_scope(&md, main, &[], Vec::new()).unwrap().returns, Type::Void);
    }

    /// エンジンがコンパイルした本体を、差分ごとメタデータに重ね、自前の逆コンパイラで C# に戻すと、元の文と同じ書き方になる
    /// （D-113 の確かめ方）。ローカル変数の名前は PDB が無いので逆コンパイラが付けるが、文の形は同じ。
    #[test]
    fn a_compiled_body_decompiles_to_the_same_statements() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/enc");
        let image = std::fs::read(dir.join("EncTarget.dll")).unwrap();
        let mut md = Metadata::from_pe(&image).unwrap();
        let program = md.find_type("Program").unwrap();
        let compute = md.find_method(program, "Compute", true, 1).unwrap() & 0x00FF_FFFF;
        let scope = method_scope(&md, compute, &["System".into()], Vec::new()).unwrap();
        let source = "static int Compute(int x)\n{\n    int y = x * 3;\n    if (y > 10 && x != 4)\n    {\n        Console.WriteLine(\"big\");\n    }\n    else\n    {\n        y = y + 1;\n    }\n    while (y < 5 || x == 2)\n    {\n        y = Compute(y);\n    }\n    return -y + 1;\n}";
        let mut writer = DeltaWriter::new(md.delta_base());
        let compiled = compile(source, source.find('{').unwrap()..source.len(), false, &scope, &mut |text| writer.user_string(text)).unwrap();
        let blob = writer.blob(&local_signature(&compiled.locals));
        let signature = (STAND_ALONE_SIG as u32) << 24 | writer.add(STAND_ALONE_SIG, vec![blob]).unwrap();
        let body = compiled.il.finish(signature).unwrap();
        md.apply_delta(writer.finish([3; 16])).unwrap();
        let lines = crate::debugger::decompile::replaced_body_lines(&md, &image, compute, &body).unwrap();
        // 元のソースと同じ書き方に戻る（ローカル変数の名前は、PDB が無いので逆コンパイラが付ける）。条件の `!(a <= b)` は整数なら
        // `a > b` に（`build::simplify_negations`）、`while (true) { if (!c) break; … }` は `while (c)` に戻す（`top_tested_loops`）。
        let expected = ["{", "int num = x * 3;", "if (num > 10 && x != 4)", "{", "Console.WriteLine(\"big\");", "}", "else", "{", "num++;", "}", "while (num < 5 || x == 2)", "{", "num = Compute(num);", "}", "return -num + 1;"];
        assert_eq!(lines, expected);
    }

    /// for、break、continue、並んだ 2 つの `for (int i …)` も、Roslyn の Debug でビルドして戻したものと同じ行に戻る。
    #[test]
    fn a_compiled_for_loop_decompiles_like_roslyn_debug() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/enc");
        let image = std::fs::read(dir.join("EncTarget.dll")).unwrap();
        let mut md = Metadata::from_pe(&image).unwrap();
        let program = md.find_type("Program").unwrap();
        let compute = md.find_method(program, "Compute", true, 1).unwrap() & 0x00FF_FFFF;
        let scope = method_scope(&md, compute, &["System".into()], Vec::new()).unwrap();
        let source = "static int Compute(int x)\n{\n    int total = 0;\n    for (int i = 0; i < x; i++)\n    {\n        if (i == 2)\n        {\n            continue;\n        }\n        if (total > 100)\n        {\n            break;\n        }\n        total = total + i;\n    }\n    for (int i = 0; i < 2; i++)\n    {\n        total = total + Compute(i);\n    }\n    return total;\n}";
        let mut writer = DeltaWriter::new(md.delta_base());
        let compiled = compile(source, source.find('{').unwrap()..source.len(), false, &scope, &mut |text| writer.user_string(text)).unwrap();
        assert_eq!(compiled.variables.iter().map(|(slot, name)| (*slot, name.as_str())).collect::<Vec<_>>(), [(0, "total"), (1, "i"), (2, "i")], "並んだ i は別のスロット（Roslyn と同じ）");
        let blob = writer.blob(&local_signature(&compiled.locals));
        let signature = (STAND_ALONE_SIG as u32) << 24 | writer.add(STAND_ALONE_SIG, vec![blob]).unwrap();
        let body = compiled.il.finish(signature).unwrap();
        md.apply_delta(writer.finish([4; 16])).unwrap();
        let lines = crate::debugger::decompile::replaced_body_lines(&md, &image, compute, &body).unwrap();
        // 同じソース（メソッドの名前だけ違う）を Roslyn の Debug でビルドし、同じ逆コンパイラで戻したもの（2026-11-25）。
        // Roslyn の Debug は条件を名前の無い bool のローカル変数に入れてから分岐し、こちらは `cgt` のすぐあとで分岐するが、
        // どちらも `num > 100` に戻る。
        let expected = [
            "{",
            "int num = 0;",
            "for (int num2 = 0; num2 < x; num2++)",
            "{",
            "if (num2 != 2)",
            "{",
            "if (num > 100)",
            "{",
            "break;",
            "}",
            "num += num2;",
            "}",
            "}",
            "for (int num3 = 0; num3 < 2; num3++)",
            "{",
            "num += Compute(num3);",
            "}",
            "return num;",
        ];
        assert_eq!(lines, expected);
    }

    #[test]
    fn enc_ids_differ_between_generations() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/enc");
        let md = Metadata::from_pe(&std::fs::read(dir.join("EncTarget.dll")).unwrap()).unwrap();
        let mut base = md.delta_base();
        let first = new_enc_id(&base);
        base.generation += 1;
        assert_ne!(first, new_enc_id(&base));
        assert_eq!(first[7] >> 4, 4, "版 4 の GUID");
    }
}
