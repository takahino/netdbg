//! 引数なしでコンソールを開いたときの入口。何を始めるかを選び、選んだあとは `--ui` と同じ道に入る。
//!
//! 画面の移り変わりはコンソールを使わずに試す。描画とキーの読み取りだけが Win32 を使う。

use super::ui::{files, processes, relaunch};
use crate::debugger::target::Bits;
use crate::win32::{self, INPUT_RECORD, KEY_EVENT_RECORD};
use serde_json::Value;
use std::path::Path;

/// メニューで決めた、`--ui` に渡すもの。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Chosen {
    /// プログラムを起動する。`args` は空白で分けたもの。
    Launch { program: String, args: Vec<String> },
    /// 動いているプロセスにつなぐ。
    Attach(u32),
    /// 画面だけ開く。
    Screen,
}

/// コンソールの標準入力と標準出力の両方があるとき。パイプでは DAP のままにする。
pub fn on_console() -> bool {
    unsafe {
        let input = win32::GetStdHandle(win32::STD_INPUT_HANDLE);
        let output = win32::GetStdHandle(win32::STD_OUTPUT_HANDLE);
        let mut mode = 0u32;
        !input.is_null() && !output.is_null() && win32::GetConsoleMode(input, &mut mode) != 0 && win32::GetConsoleMode(output, &mut mode) != 0
    }
}

/// メニューを出し、選ばせる。終了（Esc や「終了」）なら `None`。
pub fn choose() -> Option<Chosen> {
    let screen = Console::enter()?;
    let mut app = App::new();
    loop {
        screen.paint(&app);
        match screen.read_key() {
            Some(Key::Interrupt) => return None,
            Some(key) => match app.press(key) {
                Step::Stay => {}
                Step::Help => {
                    if let Err(error) = open_help() {
                        app.set_note(error);
                    }
                }
                Step::Quit => return None,
                Step::Start(chosen) => return Some(chosen),
            },
            None => {}
        }
    }
}

/// 使い方の HTML を一時フォルダに書き、既定のブラウザで開く。
fn open_help() -> Result<(), String> {
    let page = help_html(env!("CARGO_PKG_VERSION"), &tr!("{n}-bit", n = usize::BITS));
    let path = std::env::temp_dir().join("netdbg-help.html");
    std::fs::write(&path, page).map_err(|e| tr!("Cannot write {path}: {error}", path = path.display(), error = e))?;
    super::ui::open_browser(&path.display().to_string())
}

fn help_html(version: &str, bits: &str) -> String {
    let title = tr!("How to use netdbg");
    let paragraphs = [
        tr!("netdbg debugs .NET and .NET Framework programs."),
        tr!("Opening netdbg with no arguments on a console asks what to start."),
        tr!("You can launch a program, attach to a running process, or open the debugger screen and choose the program there."),
        tr!("netdbg-x86.exe and netdbg-x64.exe are in the same folder. A target with the other bitness is opened by the other one."),
        tr!("VS Code and other DAP clients start netdbg with --interpreter=vscode, so this screen does not appear."),
    ];
    let mut body = String::new();
    for paragraph in paragraphs {
        body.push_str("<p>");
        body.push_str(&escape(&paragraph));
        body.push_str("</p>\n");
    }
    format!(
        "<!DOCTYPE html>\n<html lang=\"{}\">\n<meta charset=\"utf-8\">\n<title>{}</title>\n<style>body{{font:16px/1.5 sans-serif;max-width:40em;margin:2rem auto;padding:0 1rem}}h1{{font-size:1.4rem}}</style>\n<h1>{} {} ({})</h1>\n{}\n",
        crate::i18n::tag(),
        escape(&title),
        escape(&title),
        escape(version),
        escape(bits),
        body
    )
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

enum Key {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Esc,
    Backspace,
    Delete,
    Home,
    End,
    Char(char),
    /// Ctrl+C。メニューを終える。
    Interrupt,
}

enum Step {
    Stay,
    Help,
    Quit,
    Start(Chosen),
}

struct App {
    page: Page,
}

enum Page {
    Home { index: usize, note: String },
    Browse(Browse),
    Args { back: Browse, program: String, text: Text, note: String },
    Attach(Attach),
}

struct Browse {
    folder: String,
    entries: Vec<Entry>,
    index: usize,
    path: Text,
    /// 上下で選んだ行をパス欄へ写したあと。初めは写さない（欄は開いているフォルダのまま）。
    follow: bool,
    error: bool,
    note: String,
}

struct Entry {
    name: String,
    fill: String,
    kind: Kind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Up,
    Dir,
    File,
}

struct Text {
    value: String,
    cursor: usize,
}

struct Attach {
    /// 絞り込みの前の、全部のプロセス。
    all: Vec<Proc>,
    rows: Vec<Row>,
    selectable: Vec<usize>,
    index: usize,
    filter: Text,
    note: String,
    only_native: bool,
    empty: bool,
}

#[derive(Clone)]
struct Proc {
    pid: u32,
    name: String,
    bits: Bits,
    managed: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Band {
    Here,
    Other,
    Native,
}

enum Row {
    Head(String),
    Item { proc: Proc, band: Band },
}

const HOME_COUNT: usize = 5;

impl App {
    fn new() -> App {
        App { page: Page::Home { index: 0, note: String::new() } }
    }

    fn set_note(&mut self, note: String) {
        if let Page::Home { note: slot, .. } = &mut self.page {
            *slot = note;
        }
    }

    fn press(&mut self, key: Key) -> Step {
        if matches!(key, Key::Interrupt) {
            return Step::Quit;
        }
        match &self.page {
            Page::Home { .. } => self.home_key(key),
            Page::Browse(_) => self.browse_key(key),
            Page::Args { .. } => self.args_key(key),
            Page::Attach(_) => self.attach_key(key),
        }
    }

    fn home_key(&mut self, key: Key) -> Step {
        let chosen = match &mut self.page {
            Page::Home { index, note } => match key {
                Key::Up => {
                    *index = (*index + HOME_COUNT - 1) % HOME_COUNT;
                    note.clear();
                    return Step::Stay;
                }
                Key::Down => {
                    *index = (*index + 1) % HOME_COUNT;
                    note.clear();
                    return Step::Stay;
                }
                Key::Esc => return Step::Quit,
                Key::Enter => *index,
                _ => return Step::Stay,
            },
            _ => return Step::Stay,
        };
        match chosen {
            0 => {
                let folder = std::env::current_dir().map(|path| path.display().to_string()).unwrap_or_default();
                self.page = Page::Browse(Browse::open(&folder));
                Step::Stay
            }
            1 => {
                self.page = Page::Attach(Attach::load());
                Step::Stay
            }
            2 => Step::Start(Chosen::Screen),
            3 => Step::Help,
            _ => Step::Quit,
        }
    }

    fn browse_key(&mut self, key: Key) -> Step {
        let outcome = if let Page::Browse(browse) = &mut self.page { browse.key(key) } else { BrowseOut::Stay };
        match outcome {
            BrowseOut::Stay => Step::Stay,
            BrowseOut::Back => {
                self.page = Page::Home { index: 0, note: String::new() };
                Step::Stay
            }
            BrowseOut::Args(program) => {
                let back = match std::mem::replace(&mut self.page, Page::Home { index: 0, note: String::new() }) {
                    Page::Browse(browse) => browse,
                    other => {
                        self.page = other;
                        return Step::Stay;
                    }
                };
                self.page = Page::Args { back, program, text: Text::new(), note: String::new() };
                Step::Stay
            }
        }
    }

    fn attach_key(&mut self, key: Key) -> Step {
        let outcome = if let Page::Attach(attach) = &mut self.page { attach.key(key) } else { AttachOut::Stay };
        match outcome {
            AttachOut::Stay => Step::Stay,
            AttachOut::Back => {
                self.page = Page::Home { index: 1, note: String::new() };
                Step::Stay
            }
            AttachOut::Start(pid) => Step::Start(Chosen::Attach(pid)),
        }
    }

    fn args_key(&mut self, key: Key) -> Step {
        let page = std::mem::replace(&mut self.page, Page::Home { index: 0, note: String::new() });
        let Page::Args { back, program, mut text, mut note } = page else {
            return Step::Stay;
        };
        let step = match key {
            Key::Left => {
                text.left();
                Step::Stay
            }
            Key::Right => {
                text.right();
                Step::Stay
            }
            Key::Home => {
                text.home();
                Step::Stay
            }
            Key::End => {
                text.end();
                Step::Stay
            }
            Key::Backspace => {
                text.backspace();
                Step::Stay
            }
            Key::Delete => {
                text.delete();
                Step::Stay
            }
            Key::Char(ch) => {
                text.insert(ch);
                Step::Stay
            }
            Key::Esc => {
                self.page = Page::Browse(back);
                return Step::Stay;
            }
            Key::Enter => match engine_for_program(&program) {
                Ok(()) => return Step::Start(Chosen::Launch { program, args: split_args(&text.value) }),
                Err(error) => {
                    note = error;
                    Step::Stay
                }
            },
            _ => Step::Stay,
        };
        self.page = Page::Args { back, program, text, note };
        step
    }
}

fn engine_for_program(program: &str) -> Result<(), String> {
    let Some(bits) = relaunch::target_bits(Some(program), None) else {
        return Ok(());
    };
    if bits == Bits::of_this_process() {
        return Ok(());
    }
    relaunch::sibling_engine(bits).map(|_| ())
}

fn engine_for_process(pid: u32) -> Result<(), String> {
    let Some(bits) = relaunch::target_bits(None, Some(pid)) else {
        return Ok(());
    };
    if bits == Bits::of_this_process() {
        return Ok(());
    }
    relaunch::sibling_engine(bits).map(|_| ())
}

fn split_args(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_string).collect()
}

impl Browse {
    fn open(folder: &str) -> Browse {
        let mut browse = Browse { folder: String::new(), entries: Vec::new(), index: 0, path: Text::new(), follow: false, error: false, note: String::new() };
        browse.load(folder);
        browse
    }

    fn load(&mut self, folder: &str) {
        self.folder = normalize_folder(folder);
        self.index = 0;
        self.follow = false;
        self.error = false;
        self.path.set(if self.folder.is_empty() { String::new() } else { with_slash(&self.folder) });
        match files::list(&self.folder) {
            Ok(listed) => {
                self.entries = entries_of(&self.folder, &listed);
                self.sync_note();
            }
            Err(error) => {
                self.entries.clear();
                self.error = true;
                self.note = error;
            }
        }
    }

    fn key(&mut self, key: Key) -> BrowseOut {
        match key {
            Key::Up => self.move_selection(-1),
            Key::Down => self.move_selection(1),
            Key::Left => self.path.left(),
            Key::Right => self.path.right(),
            Key::Home => self.path.home(),
            Key::End => self.path.end(),
            Key::Backspace => {
                self.path.backspace();
                self.edited();
            }
            Key::Delete => {
                self.path.delete();
                self.edited();
            }
            Key::Char(ch) => {
                self.path.insert(ch);
                self.edited();
            }
            Key::Esc => return BrowseOut::Back,
            Key::Enter => return self.enter(),
            Key::Interrupt => {}
        }
        BrowseOut::Stay
    }

    fn edited(&mut self) {
        self.follow = false;
        self.error = false;
        self.sync_note();
    }

    fn move_selection(&mut self, delta: isize) {
        if self.entries.is_empty() {
            return;
        }
        let count = self.entries.len() as isize;
        self.index = (self.index as isize + delta).rem_euclid(count) as usize;
        self.follow = true;
        self.error = false;
        self.path.set(self.entries[self.index].fill.clone());
        self.sync_note();
    }

    fn enter(&mut self) -> BrowseOut {
        let raw = self.path.value.trim().to_string();
        if raw.is_empty() {
            self.load("");
            return BrowseOut::Stay;
        }
        let path = Path::new(&raw);
        if path.is_dir() {
            self.load(&raw);
            return BrowseOut::Stay;
        }
        if path.is_file() && is_program(&raw) {
            return BrowseOut::Args(raw);
        }
        self.error = true;
        self.note = if path.is_file() { tr!("Choose an exe or a dll.") } else { tr!("Cannot find {path}.", path = raw) };
        BrowseOut::Stay
    }

    fn sync_note(&mut self) {
        if self.error {
            return;
        }
        let bits = bitness_note(&self.path.value);
        if !bits.is_empty() {
            self.note = bits;
            return;
        }
        if !self.folder.is_empty() && !self.entries.iter().any(|entry| entry.kind == Kind::File) {
            self.note = tr!("This folder has no exe or dll.");
            return;
        }
        self.note.clear();
    }
}

enum BrowseOut {
    Stay,
    Back,
    Args(String),
}

fn entries_of(folder: &str, listed: &Value) -> Vec<Entry> {
    let mut entries = Vec::new();
    if !folder.is_empty() {
        entries.push(Entry { name: "..".into(), fill: parent_fill(folder), kind: Kind::Up });
    }
    let Some(items) = listed["entries"].as_array() else {
        return entries;
    };
    for item in items {
        let name = item["name"].as_str().unwrap_or("").to_string();
        if name.is_empty() {
            continue;
        }
        match item["kind"].as_str().unwrap_or("") {
            "dir" => {
                let fill = if folder.is_empty() { name.clone() } else { join_folder(folder, &name) };
                entries.push(Entry { name, fill: with_slash(&fill), kind: Kind::Dir });
            }
            "exe" | "dll" => entries.push(Entry { name: name.clone(), fill: join_folder(folder, &name), kind: Kind::File }),
            _ => {}
        }
    }
    entries
}

fn parent_fill(folder: &str) -> String {
    match Path::new(folder).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => with_slash(&parent.display().to_string()),
        _ => String::new(),
    }
}

fn join_folder(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        return name.to_string();
    }
    let mut joined = folder.to_string();
    if !joined.ends_with(['\\', '/']) {
        joined.push('\\');
    }
    joined.push_str(name);
    joined
}

fn with_slash(folder: &str) -> String {
    if folder.is_empty() || folder.ends_with(['\\', '/']) {
        folder.to_string()
    } else {
        format!("{folder}\\")
    }
}

fn normalize_folder(folder: &str) -> String {
    let folder = folder.trim();
    if folder.is_empty() {
        return String::new();
    }
    let bytes = folder.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes.len() <= 3 {
        let letter = folder.chars().next().unwrap_or('C').to_ascii_uppercase();
        return format!("{letter}:\\");
    }
    folder.trim_end_matches(['\\', '/']).to_string()
}

fn is_program(path: &str) -> bool {
    matches!(Path::new(path).extension().and_then(|ext| ext.to_str()).map(|ext| ext.to_ascii_lowercase()).as_deref(), Some("exe" | "dll"))
}

fn bitness_note(path: &str) -> String {
    if !is_program(path) || !Path::new(path).is_file() {
        return String::new();
    }
    let Some(bits) = relaunch::target_bits(Some(path), None) else {
        return String::new();
    };
    if bits == Bits::of_this_process() {
        return String::new();
    }
    tr!("The {n}-bit engine next to this one will open it.", n = if bits == Bits::X64 { 64 } else { 32 })
}

impl Attach {
    fn load() -> Attach {
        Attach::from_procs(read_procs())
    }

    fn from_procs(procs: Vec<Proc>) -> Attach {
        let mut attach = Attach { all: procs, rows: Vec::new(), selectable: Vec::new(), index: 0, filter: Text::new(), note: String::new(), only_native: false, empty: false };
        attach.rebuild();
        attach
    }

    fn rebuild(&mut self) {
        let filter = self.filter.value.trim().to_ascii_lowercase();
        let kept: Vec<Proc> = self.all.iter().filter(|proc| filter.is_empty() || proc.name.to_ascii_lowercase().contains(&filter) || proc.pid.to_string().contains(filter.trim())).cloned().collect();
        let (mut here, mut other, mut native) = (Vec::new(), Vec::new(), Vec::new());
        for proc in kept {
            if proc.bits != Bits::of_this_process() {
                other.push(proc);
            } else if proc.managed == Some(true) {
                here.push(proc);
            } else {
                native.push(proc);
            }
        }
        self.empty = here.is_empty() && other.is_empty() && native.is_empty();
        self.only_native = !self.empty && here.is_empty() && other.is_empty();
        self.rows.clear();
        push_band(&mut self.rows, &tr!("Attach with this {n}-bit engine", n = usize::BITS), here, Band::Here);
        let other_bits: u32 = if Bits::of_this_process() == Bits::X86 { 64 } else { 32 };
        push_band(&mut self.rows, &tr!("Attach with the {n}-bit engine", n = other_bits), other, Band::Other);
        push_band(&mut self.rows, &tr!("Not .NET, so it cannot be attached"), native, Band::Native);
        self.selectable = self.rows.iter().enumerate().filter_map(|(index, row)| matches!(row, Row::Item { band: Band::Here | Band::Other, .. }).then_some(index)).collect();
        if self.index >= self.selectable.len() {
            self.index = 0;
        }
        self.refresh();
    }

    fn refresh(&mut self) {
        self.note = if self.empty {
            tr!("There is no process to attach to.")
        } else if self.only_native && !self.filter.value.trim().is_empty() {
            tr!("It is not a .NET process, so it cannot be attached.")
        } else if let Some(Row::Item { proc, band: Band::Other }) = self.selected() {
            match relaunch::sibling_engine(proc.bits) {
                Ok(path) => tr!("Hand off to {command}", command = command_line(&path, &["--ui".into(), "--attach".into(), proc.pid.to_string()])),
                Err(error) => error,
            }
        } else {
            String::new()
        };
    }

    fn selected(&self) -> Option<&Row> {
        self.selectable.get(self.index).map(|index| &self.rows[*index])
    }

    fn key(&mut self, key: Key) -> AttachOut {
        match key {
            Key::Up => self.move_selection(-1),
            Key::Down => self.move_selection(1),
            Key::Left => self.filter.left(),
            Key::Right => self.filter.right(),
            Key::Home => self.filter.home(),
            Key::End => self.filter.end(),
            Key::Backspace => {
                self.filter.backspace();
                self.rebuild();
            }
            Key::Delete => {
                self.filter.delete();
                self.rebuild();
            }
            Key::Char(ch) => {
                self.filter.insert(ch);
                self.rebuild();
            }
            Key::Esc => return AttachOut::Back,
            Key::Enter => return self.enter(),
            Key::Interrupt => {}
        }
        AttachOut::Stay
    }

    fn move_selection(&mut self, delta: isize) {
        if self.selectable.is_empty() {
            return;
        }
        let count = self.selectable.len() as isize;
        self.index = (self.index as isize + delta).rem_euclid(count) as usize;
        self.refresh();
    }

    fn enter(&mut self) -> AttachOut {
        let Some(Row::Item { proc, band }) = self.selected() else {
            return AttachOut::Stay;
        };
        let pid = proc.pid;
        if matches!(band, Band::Other) {
            if let Err(error) = engine_for_process(pid) {
                self.note = error;
                return AttachOut::Stay;
            }
        }
        if matches!(band, Band::Native) {
            return AttachOut::Stay;
        }
        AttachOut::Start(pid)
    }
}

enum AttachOut {
    Stay,
    Back,
    Start(u32),
}

fn push_band(rows: &mut Vec<Row>, title: &str, procs: Vec<Proc>, band: Band) {
    if procs.is_empty() {
        return;
    }
    rows.push(Row::Head(title.to_string()));
    for proc in procs {
        rows.push(Row::Item { proc, band });
    }
}

fn read_procs() -> Vec<Proc> {
    processes::list()["processes"].as_array().into_iter().flatten().filter_map(parse_proc).collect()
}

fn parse_proc(value: &Value) -> Option<Proc> {
    let bits = match value["bits"].as_str()? {
        "x86" => Bits::X86,
        "x64" => Bits::X64,
        _ => return None,
    };
    Some(Proc {
        pid: u32::try_from(value["pid"].as_u64()?).ok()?,
        name: value["name"].as_str().unwrap_or("").to_string(),
        bits,
        managed: match &value["managed"] {
            Value::Bool(flag) => Some(*flag),
            _ => None,
        },
    })
}

fn command_line(engine: &Path, args: &[String]) -> String {
    std::iter::once(win32::quote_argument(&engine.display().to_string())).chain(args.iter().map(|arg| win32::quote_argument(arg))).collect::<Vec<_>>().join(" ")
}

impl Text {
    fn new() -> Text {
        Text { value: String::new(), cursor: 0 }
    }

    fn set(&mut self, value: String) {
        self.cursor = value.chars().count();
        self.value = value;
    }

    fn insert(&mut self, ch: char) {
        let at = self.byte_at(self.cursor);
        self.value.insert(at, ch);
        self.cursor += 1;
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.cursor -= 1;
        let at = self.byte_at(self.cursor);
        self.value.remove(at);
    }

    fn delete(&mut self) {
        if self.cursor >= self.value.chars().count() {
            return;
        }
        let at = self.byte_at(self.cursor);
        self.value.remove(at);
    }

    fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    fn right(&mut self) {
        if self.cursor < self.value.chars().count() {
            self.cursor += 1;
        }
    }

    fn home(&mut self) {
        self.cursor = 0;
    }

    fn end(&mut self) {
        self.cursor = self.value.chars().count();
    }

    fn byte_at(&self, cursor: usize) -> usize {
        self.value.chars().take(cursor).map(char::len_utf8).sum()
    }
}

fn home_label(index: usize) -> String {
    match index {
        0 => tr!("Launch a program"),
        1 => tr!("Attach to a running process"),
        2 => tr!("Open the debugger screen"),
        3 => tr!("How to use"),
        _ => tr!("Quit"),
    }
}

fn footer(page: &Page) -> String {
    match page {
        Page::Home { .. } => tr!("Up and down move. Enter selects. Esc quits."),
        Page::Browse(_) => tr!("Up and down move in the list. Left and right edit the path. Enter opens. Esc goes back."),
        Page::Args { .. } => tr!("Enter starts. Esc goes back."),
        Page::Attach(_) => tr!("Up and down move. Enter attaches. Esc goes back."),
    }
}

struct Line {
    text: String,
    style: Style,
    /// この行の文字入力の、カーソルまでのセル数。
    cursor: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    Plain,
    Dim,
    Inverse,
    Bold,
}

impl App {
    fn frame(&self, width: usize, height: usize) -> (Vec<String>, Option<(usize, usize)>) {
        let width = width.max(20);
        let height = height.max(6);
        let mut body = self.body();
        let room = height.saturating_sub(3);
        let focus = body.iter().position(|line| line.style == Style::Inverse).unwrap_or(0);
        if body.len() > room {
            let start = focus.saturating_sub(room / 2).min(body.len().saturating_sub(room));
            body = body.into_iter().skip(start).take(room).collect();
        }
        let mut lines = Vec::with_capacity(height);
        lines.push(styled(&fit(&spread(&format!(" netdbg  {}", env!("CARGO_PKG_VERSION")), &tr!("{n}-bit", n = usize::BITS), width), width), Style::Bold));
        lines.push(styled(&fit("", width), Style::Plain));
        let mut cursor = None;
        for line in body.iter().take(room) {
            let (shown, col) = match line.cursor {
                Some(col) => window_cursor(&line.text, col, width),
                None => (fit(&line.text, width), None),
            };
            if let Some(col) = col {
                cursor = Some((lines.len() + 1, col + 1));
            }
            lines.push(styled(&shown, line.style));
        }
        while lines.len() + 1 < height {
            lines.push(styled(&fit("", width), Style::Plain));
        }
        lines.push(styled(&fit(&footer(&self.page), width), Style::Dim));
        (lines, cursor)
    }

    fn body(&self) -> Vec<Line> {
        match &self.page {
            Page::Home { index, note } => {
                let mut lines = vec![Line::plain(tr!("What do you want to start?")), Line::plain("")];
                for item in 0..HOME_COUNT {
                    let mark = if item == *index { " › " } else { "   " };
                    let style = if item == *index { Style::Inverse } else { Style::Plain };
                    lines.push(Line { text: format!("{mark}{}", home_label(item)), style, cursor: None });
                }
                if !note.is_empty() {
                    lines.push(Line::plain(""));
                    lines.push(Line::plain(note.clone()));
                }
                lines
            }
            Page::Browse(browse) => {
                let mut lines = vec![Line::plain(tr!("Launch a program")), Line::plain(if browse.folder.is_empty() { tr!("Drives") } else { format!(" {}", browse.folder) }), Line::plain("")];
                for (index, entry) in browse.entries.iter().enumerate() {
                    let mark = if index == browse.index { " › " } else { "   " };
                    let style = if index == browse.index { Style::Inverse } else { Style::Plain };
                    let suffix = match entry.kind {
                        Kind::File => format!("  {}", Path::new(&entry.name).extension().and_then(|ext| ext.to_str()).unwrap_or("")),
                        _ => String::new(),
                    };
                    lines.push(Line { text: format!("{mark}{}{suffix}", entry.name), style, cursor: None });
                }
                lines.push(Line::plain(""));
                let label = tr!("Program path");
                let field = format!(" {label}  {}", browse.path.value);
                let cursor = cells(&format!(" {label}  ")) + cells(&browse.path.value.chars().take(browse.path.cursor).collect::<String>());
                lines.push(Line { text: field, style: Style::Plain, cursor: Some(cursor) });
                if !browse.note.is_empty() {
                    lines.push(Line::plain(browse.note.clone()));
                }
                lines
            }
            Page::Args { program, text, note, .. } => {
                let label = tr!("Arguments (you can leave this empty)");
                let mut lines = vec![Line::plain(tr!("Launch a program")), Line::plain(format!(" {program}")), Line::plain(""), Line::plain(label.clone())];
                let field = format!(" {}", text.value);
                lines.push(Line { text: field, style: Style::Plain, cursor: Some(1 + cells(&text.value.chars().take(text.cursor).collect::<String>())) });
                if !note.is_empty() {
                    lines.push(Line::plain(note.clone()));
                }
                lines
            }
            Page::Attach(attach) => {
                let mut lines = vec![Line::plain(tr!("Attach to a running process")), Line::plain("")];
                let selected = attach.selectable.get(attach.index).copied();
                for (index, row) in attach.rows.iter().enumerate() {
                    match row {
                        Row::Head(title) => lines.push(Line { text: format!(" {title}"), style: Style::Dim, cursor: None }),
                        Row::Item { proc, band } => {
                            let detail = match (band, proc.managed) {
                                (_, Some(true)) => tr!(".NET"),
                                (Band::Other, None) => tr!("The other engine checks for .NET"),
                                _ => {
                                    tr!("{n}-bit", n = if proc.bits == Bits::X64 { 64 } else { 32 })
                                }
                            };
                            let on = selected == Some(index);
                            let mark = if on { " › " } else { "   " };
                            let style = if on {
                                Style::Inverse
                            } else if *band == Band::Native {
                                Style::Dim
                            } else {
                                Style::Plain
                            };
                            lines.push(Line { text: format!("{mark}{:<6} {:<24} {detail}", proc.pid, proc.name), style, cursor: None });
                        }
                    }
                }
                lines.push(Line::plain(""));
                let label = tr!("Filter");
                lines.push(Line { text: format!(" {label}  {}", attach.filter.value), style: Style::Plain, cursor: Some(cells(&format!(" {label}  ")) + cells(&attach.filter.value.chars().take(attach.filter.cursor).collect::<String>())) });
                if !attach.note.is_empty() {
                    lines.push(Line::plain(attach.note.clone()));
                }
                lines
            }
        }
    }
}

impl Line {
    fn plain(text: impl Into<String>) -> Line {
        Line { text: text.into(), style: Style::Plain, cursor: None }
    }
}

fn cell_width(ch: char) -> usize {
    if (ch as u32) < 0x80 {
        1
    } else {
        2
    }
}

fn cells(text: &str) -> usize {
    text.chars().map(cell_width).sum()
}

fn pad(text: &str, width: usize) -> String {
    format!("{text}{}", " ".repeat(width.saturating_sub(cells(text))))
}

fn spread(left: &str, right: &str, width: usize) -> String {
    let (left_w, right_w) = (cells(left), cells(right));
    if left_w + right_w + 1 > width {
        return format!("{left} {right}");
    }
    format!("{left}{}{right}", " ".repeat(width - left_w - right_w))
}

fn styled(text: &str, style: Style) -> String {
    match style {
        Style::Plain => text.to_string(),
        Style::Dim => format!("\u{1b}[2m{text}\u{1b}[0m"),
        Style::Inverse => format!("\u{1b}[7m{text}\u{1b}[0m"),
        Style::Bold => format!("\u{1b}[1m{text}\u{1b}[0m"),
    }
}

fn take_prefix(text: &str, max_cells: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let width = cell_width(ch);
        if used + width > max_cells {
            break;
        }
        out.push(ch);
        used += width;
    }
    out
}

fn take_suffix(text: &str, max_cells: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut used = 0;
    let mut start = chars.len();
    for ch in chars.iter().rev() {
        let width = cell_width(*ch);
        if used + width > max_cells {
            break;
        }
        used += width;
        start -= 1;
    }
    chars[start..].iter().collect()
}

fn skip_cells(text: &str, skip: usize) -> String {
    let mut used = 0;
    for (index, ch) in text.char_indices() {
        if used >= skip {
            return text[index..].to_string();
        }
        used += cell_width(ch);
    }
    String::new()
}

/// 長い行は右を切る。パスは中央を `…` にする。
fn fit(text: &str, width: usize) -> String {
    if cells(text) <= width {
        return pad(text, width);
    }
    if width < 4 {
        return " ".repeat(width);
    }
    if text.contains('\\') || text.contains('/') {
        let left = take_prefix(text, (width - 2) / 2);
        let right = take_suffix(text, width - 2 - cells(&left));
        return pad(&format!("{left}…{right}"), width);
    }
    pad(&format!("{}…", take_prefix(text, width - 2)), width)
}

/// 文字を打つ欄は、カーソルが見えるところまでずらす。返す列は 0 始まり。
fn window_cursor(text: &str, cursor: usize, width: usize) -> (String, Option<usize>) {
    let cursor = cursor.min(cells(text));
    if cells(text) <= width {
        return (pad(text, width), Some(cursor));
    }
    if width < 4 {
        return (pad(&take_prefix(text, width), width), Some(0));
    }
    if cursor < width {
        return (pad(&format!("{}…", take_prefix(text, width - 2)), width), Some(cursor));
    }
    let skip = (cursor + 1 + 2).saturating_sub(width);
    let body = take_prefix(&skip_cells(text, skip), width - 2);
    let column = (2 + cursor - skip).min(width - 1);
    (pad(&format!("…{body}"), width), Some(column))
}

struct Console {
    input: win32::HANDLE,
    output: win32::HANDLE,
    input_mode: u32,
    output_mode: u32,
}

impl Console {
    fn enter() -> Option<Console> {
        unsafe {
            let input = win32::GetStdHandle(win32::STD_INPUT_HANDLE);
            let output = win32::GetStdHandle(win32::STD_OUTPUT_HANDLE);
            let mut input_mode = 0u32;
            let mut output_mode = 0u32;
            if win32::GetConsoleMode(input, &mut input_mode) == 0 || win32::GetConsoleMode(output, &mut output_mode) == 0 {
                return None;
            }
            let output_next = output_mode | win32::ENABLE_PROCESSED_OUTPUT | win32::ENABLE_WRAP_AT_EOL_OUTPUT | win32::ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            let _ = win32::SetConsoleMode(output, output_next);
            let _ = win32::SetConsoleMode(input, input_mode & !win32::ENABLE_PROCESSED_INPUT);
            write_console(output, "\u{1b}[?1049h\u{1b}[?25l");
            Some(Console { input, output, input_mode, output_mode })
        }
    }

    fn size(&self) -> (usize, usize) {
        let mut info = unsafe { std::mem::zeroed::<win32::CONSOLE_SCREEN_BUFFER_INFO>() };
        if unsafe { win32::GetConsoleScreenBufferInfo(self.output, &mut info) } == 0 {
            return (80, 24);
        }
        let width = (info.window.right - info.window.left + 1).max(20) as usize;
        let height = (info.window.bottom - info.window.top + 1).max(6) as usize;
        (width, height)
    }

    fn paint(&self, app: &App) {
        let (width, height) = self.size();
        let (lines, cursor) = app.frame(width, height);
        let mut frame = String::from("\u{1b}[?25l");
        for (index, line) in lines.iter().enumerate() {
            frame.push_str(&format!("\u{1b}[{};1H{}\u{1b}[K", index + 1, line));
        }
        match cursor {
            Some((row, col)) => frame.push_str(&format!("\u{1b}[?25h\u{1b}[{row};{col}H")),
            None => {}
        }
        write_console(self.output, &frame);
    }

    fn read_key(&self) -> Option<Key> {
        loop {
            let mut record = unsafe { std::mem::zeroed::<INPUT_RECORD>() };
            let mut read = 0u32;
            if unsafe { win32::ReadConsoleInputW(self.input, &mut record, 1, &mut read) } == 0 || read == 0 {
                return Some(Key::Interrupt);
            }
            if record.event_type == win32::WINDOW_BUFFER_SIZE_EVENT {
                return None;
            }
            if record.event_type != win32::KEY_EVENT {
                continue;
            }
            let key = unsafe { record.event.key };
            if key.key_down == 0 {
                continue;
            }
            if let Some(mapped) = map_key(&key) {
                return Some(mapped);
            }
        }
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        write_console(self.output, "\u{1b}[?25h\u{1b}[?1049l");
        unsafe {
            let _ = win32::SetConsoleMode(self.input, self.input_mode);
            let _ = win32::SetConsoleMode(self.output, self.output_mode);
        }
    }
}

fn write_console(output: win32::HANDLE, text: &str) {
    let wide = win32::wide(text);
    let chars = wide.len().saturating_sub(1) as u32;
    let mut written = 0u32;
    unsafe { win32::WriteConsoleW(output, wide.as_ptr(), chars, &mut written, std::ptr::null_mut()) };
}

fn map_key(key: &KEY_EVENT_RECORD) -> Option<Key> {
    const CTRL: u32 = 0x0004 | 0x0008;
    if key.control & CTRL != 0 && key.virtual_key == b'C' as u16 {
        return Some(Key::Interrupt);
    }
    Some(match key.virtual_key {
        0x26 => Key::Up,
        0x28 => Key::Down,
        0x25 => Key::Left,
        0x27 => Key::Right,
        0x0D => Key::Enter,
        0x1B => Key::Esc,
        0x08 => Key::Backspace,
        0x2E => Key::Delete,
        0x24 => Key::Home,
        0x23 => Key::End,
        _ if key.unicode >= 32 => Key::Char(char::from_u32(u32::from(key.unicode)).unwrap_or('\u{FFFD}')),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_tree(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("netdbg-cli-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("App.exe"), b"MZ").unwrap();
        root
    }

    #[test]
    fn arrows_move_the_home_list_and_esc_quits() {
        let mut app = App::new();
        assert!(matches!(app.press(Key::Down), Step::Stay));
        assert!(matches!(app.page, Page::Home { index: 1, .. }));
        assert!(matches!(app.press(Key::Up), Step::Stay));
        assert!(matches!(app.page, Page::Home { index: 0, .. }));
        assert!(matches!(app.press(Key::Esc), Step::Quit));
    }

    #[test]
    fn usage_stays_on_the_menu_and_quit_ends_it() {
        let mut app = App::new();
        app.press(Key::Down);
        app.press(Key::Down);
        app.press(Key::Down);
        assert!(matches!(app.press(Key::Enter), Step::Help));
        assert!(matches!(app.page, Page::Home { index: 3, .. }));
        app.press(Key::Down);
        assert!(matches!(app.press(Key::Enter), Step::Quit));
    }

    #[test]
    fn screen_only_is_a_start_without_a_program() {
        let mut app = App::new();
        app.press(Key::Down);
        app.press(Key::Down);
        assert!(matches!(app.press(Key::Enter), Step::Start(Chosen::Screen)));
    }

    #[test]
    fn typing_a_program_path_reaches_its_arguments() {
        let root = temp_tree("type");
        let mut app = App::new();
        app.page = Page::Browse(Browse::open(&root.display().to_string()));
        let Page::Browse(browse) = &mut app.page else { panic!("browse") };
        for ch in "App.exe".chars() {
            browse.key(Key::Char(ch));
        }
        assert!(browse.path.value.ends_with("App.exe"));
        assert!(matches!(browse.key(Key::Enter), BrowseOut::Args(_)));
        let mut app = App::new();
        app.page = Page::Browse(Browse::open(&root.display().to_string()));
        let typed = format!("{}App.exe", with_slash(&normalize_folder(&root.display().to_string())));
        // パス欄はフォルダで始まるので、ファイル名を足して Enter する。
        if let Page::Browse(browse) = &mut app.page {
            browse.path.set(typed.clone());
        }
        assert!(matches!(app.press(Key::Enter), Step::Stay));
        assert!(matches!(app.page, Page::Args { .. }));
        if let Page::Args { text, .. } = &mut app.page {
            text.set("--verbose input.txt".into());
        }
        match app.press(Key::Enter) {
            Step::Start(Chosen::Launch { program, args }) => {
                assert!(program.ends_with("App.exe"));
                assert_eq!(args, vec!["--verbose".to_string(), "input.txt".to_string()]);
            }
            _ => panic!("expected a launch"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn esc_from_arguments_returns_to_the_folder() {
        let root = temp_tree("esc");
        let mut app = App::new();
        let program = root.join("App.exe");
        app.page = Page::Args { back: Browse::open(&root.display().to_string()), program: program.display().to_string(), text: Text::new(), note: String::new() };
        assert!(matches!(app.press(Key::Esc), Step::Stay));
        assert!(matches!(app.page, Page::Browse(_)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn moving_in_the_folder_writes_that_path() {
        let root = temp_tree("move");
        let mut browse = Browse::open(&root.display().to_string());
        assert_eq!(browse.entries[0].name, "..");
        browse.key(Key::Down);
        assert!(browse.path.value.ends_with("sub\\") || browse.path.value.ends_with("App.exe"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn attach_skips_processes_that_are_not_dotnet() {
        let engine = Bits::of_this_process();
        let other = if engine == Bits::X86 { Bits::X64 } else { Bits::X86 };
        let procs =
            vec![Proc { pid: 1, name: "App.exe".into(), bits: engine, managed: Some(true) }, Proc { pid: 2, name: "Host.exe".into(), bits: other, managed: None }, Proc { pid: 3, name: "notepad.exe".into(), bits: engine, managed: Some(false) }];
        let mut attach = Attach::from_procs(procs);
        assert_eq!(attach.selectable.len(), 2);
        let Row::Item { proc, .. } = attach.selected().unwrap() else { panic!("row") };
        assert_eq!(proc.pid, 1);
        attach.key(Key::Down);
        let Row::Item { proc, band } = attach.selected().unwrap() else { panic!("row") };
        assert_eq!(proc.pid, 2);
        assert!(matches!(band, Band::Other));
        attach.key(Key::Down);
        let Row::Item { proc, .. } = attach.selected().unwrap() else { panic!("row") };
        assert_eq!(proc.pid, 1, "the non-.NET row is not a stop");
    }

    #[test]
    fn filtering_to_a_native_process_says_why() {
        crate::i18n::with_lang("en", || {
            let engine = Bits::of_this_process();
            let mut attach = Attach::from_procs(vec![Proc { pid: 9, name: "notepad.exe".into(), bits: engine, managed: Some(false) }]);
            attach.filter.set("note".into());
            attach.rebuild();
            assert!(attach.note.contains("not a .NET"));
        });
    }

    #[test]
    fn a_long_path_keeps_both_ends_and_the_cursor() {
        let path = format!(r"C:\work\{}\App.exe", "folder\\".repeat(12));
        let fitted = fit(&path, 24);
        assert!(fitted.contains('…'));
        assert!(fitted.trim_end().starts_with("C:"));
        assert!(fitted.contains("App.exe"));
        let field = format!(" {path}");
        let (shown, column) = window_cursor(&field, cells(&field), 20);
        assert!(shown.starts_with('…') || shown.starts_with(' '));
        assert!(column.unwrap() < 20);
        assert!(cells(shown.trim_end()) <= 20);
    }

    #[test]
    fn console_records_match_the_win32_layout() {
        assert_eq!(std::mem::size_of::<KEY_EVENT_RECORD>(), 16);
        assert_eq!(std::mem::size_of::<INPUT_RECORD>(), 20);
        assert_eq!(std::mem::size_of::<win32::CONSOLE_SCREEN_BUFFER_INFO>(), 22);
    }
}
