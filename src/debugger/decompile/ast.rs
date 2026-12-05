//! 段階 2 の逆コンパイルの、文と式の木。
//!
//! IL から作った直後は「ラベルと goto」の平らな形（`build.rs`）。`structure.rs` が if や while に組み直し、`csharp.rs` が
//! C# として書く。文は、系列点を打つ IL オフセット（評価スタックが空の位置）を持てる。

use super::sig::Ty;
use std::collections::{HashMap, HashSet};

/// 二項演算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    And,
    Or,
    Xor,
    Shl,
    Shr,
}

impl BinOp {
    pub fn symbol(self) -> &'static str {
        match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Rem => "%",
            BinOp::And => "&",
            BinOp::Or => "|",
            BinOp::Xor => "^",
            BinOp::Shl => "<<",
            BinOp::Shr => ">>",
        }
    }
}

/// 比べる演算（結果は bool）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    pub fn symbol(self) -> &'static str {
        match self {
            CmpOp::Eq => "==",
            CmpOp::Ne => "!=",
            CmpOp::Lt => "<",
            CmpOp::Le => "<=",
            CmpOp::Gt => ">",
            CmpOp::Ge => ">=",
        }
    }

    /// 否定（`!(a < b)` を `a >= b` にする）。浮動小数点数の NaN では成り立たないので、整数と参照の比較だけに使う。
    pub fn negate(self) -> CmpOp {
        match self {
            CmpOp::Eq => CmpOp::Ne,
            CmpOp::Ne => CmpOp::Eq,
            CmpOp::Lt => CmpOp::Ge,
            CmpOp::Le => CmpOp::Gt,
            CmpOp::Gt => CmpOp::Le,
            CmpOp::Ge => CmpOp::Lt,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// ローカル変数（番号）。
    Local(u16),
    /// 引数（`ldarg` の番号。インスタンスメソッドでは 0 が `this`）。
    Arg(u16),
    /// 一時変数（ブロックの境で残った評価スタックの値、`dup` の受け渡し）。
    Temp(u32),
    /// catch のハンドラーの入り口で積まれている例外。
    Exception,
    Int(i64),
    /// 64 ビットの整数（`ldc.i8`）。
    Long(i64),
    Float(f64),
    Double(f64),
    Str(String),
    Null,
    Bool(bool),
    Char(u16),
    /// 型を指定した既定値（`default(T)`）。
    Default(Ty),
    /// 代入先の型に合わせて直した定数（列挙型、符号なし整数）を、そのまま書く。
    Literal(String),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    /// `checked` の演算（`add.ovf` など）。
    Checked(BinOp, Box<Expr>, Box<Expr>),
    Neg(Box<Expr>),
    /// ビットの否定（`~`）。
    BitNot(Box<Expr>),
    /// 論理の否定（`!`）。
    Not(Box<Expr>),
    Compare(CmpOp, Box<Expr>, Box<Expr>),
    /// 数値の型の変換（`(int)x`）。`checked` なら桁あふれで例外。
    Convert {
        to: Ty,
        checked: bool,
        value: Box<Expr>,
    },
    /// フィールド。`target` が無ければ静的フィールド。
    Field {
        target: Option<Box<Expr>>,
        token: u32,
    },
    /// プロパティ（`get_X()` の呼び出しを書き直したもの）。
    Property {
        target: Option<Box<Expr>>,
        method: u32,
        args: Vec<Expr>,
    },
    /// アドレス（`ldloca`、`ldflda`、`ldelema`）。呼び出しの `this` や `ref` の引数になる。
    AddressOf(Box<Expr>),
    /// アドレスの指す先（`ldind`、`ldobj`）。
    Deref(Box<Expr>),
    /// ポインターとしてのアドレス（`&x`。`ldloca x; conv.u`）。
    PointerTo(Box<Expr>),
    /// ポインターの指す先（`*p`）。フィールドとメソッドの受け手なら `p->X`。
    Indirect(Box<Expr>),
    /// 基底の呼び出しの受け手（`base.X()`、`base.P`）。仮想メソッドを仮想でなく呼ぶもの。`this` と書くと自分に戻る。
    Base,
    Call {
        method: u32,
        target: Option<Box<Expr>>,
        args: Vec<Expr>,
        virtual_call: bool,
    },
    New {
        method: u32,
        args: Vec<Expr>,
    },
    /// デリゲートの作成（`newobj D::.ctor(object, IntPtr)` と `ldftn`）。
    NewDelegate {
        ty: u32,
        target: Option<Box<Expr>>,
        method: u32,
    },
    NewArray {
        element: u32,
        size: Box<Expr>,
    },
    /// 配列の初期化子（`new int[] { 1, 2 }`。データは PE の像から）。
    ArrayInit {
        element: u32,
        values: Vec<Expr>,
    },
    /// 要素の型をシグネチャの型で持つ配列の初期化子（`RuntimeHelpers.CreateSpan<int>` の元の `new int[] { 1, 2 }`）。
    TypedArrayInit {
        element: Ty,
        values: Vec<Expr>,
    },
    /// 多次元の配列の初期化子（`new int[2, 3] { { 1, 2, 3 }, { 4, 5, 6 } }`）。`method` は配列の型のコンストラクター
    /// （`int[,]::.ctor(int, int)`）、`sizes` は各次元の大きさ、`values` は行の順に並べた値。
    MultiArrayInit {
        method: u32,
        sizes: Vec<usize>,
        values: Vec<Expr>,
    },
    Element {
        array: Box<Expr>,
        index: Box<Expr>,
    },
    /// 多次元の配列の要素（`a[i, j]`。IL では配列の型の `Get` / `Set` / `Address` の呼び出し）。
    Elements {
        array: Box<Expr>,
        indices: Vec<Expr>,
    },
    /// `stackalloc T[count]`（`localloc`）。組み立ての途中では `element` が無く、`count` はバイト数（受け取る側の
    /// `Span<T>` の作成か `T*` の変数への代入で、要素の型と数に直す）。`span` は `Span<T>` の作成から戻したもの。
    /// `init` は初期化子の値（`stackalloc int[2] { 1, 2 }`。要素の順。無ければ空）。
    StackAlloc {
        element: Option<Ty>,
        count: Box<Expr>,
        span: bool,
        init: Vec<Expr>,
    },
    Length(Box<Expr>),
    /// `(T)x`（`castclass`、`unbox.any`）。
    Cast {
        ty: u32,
        value: Box<Expr>,
    },
    /// `x as T`（`isinst`）。
    As {
        ty: u32,
        value: Box<Expr>,
    },
    /// `(object)x`（`box`）。
    Box {
        ty: u32,
        value: Box<Expr>,
    },
    /// `typeof(T)`（`ldtoken` と `Type.GetTypeFromHandle`）。
    TypeOf(u32),
    /// `ldtoken` そのもの（型のハンドル）。
    Token(u32),
    SizeOf(u32),
    /// `ldftn`（デリゲートにしなかったもの）。
    FunctionPointer(u32),
    /// 代入の式（`dup` で値を使い回すもの、`x = y = 0`）。
    Assign(Box<Expr>, Box<Expr>),
    /// 三項演算子（`c ? a : b`）。
    Conditional(Box<Expr>, Box<Expr>, Box<Expr>),
    /// `a ?? b`。
    Coalesce(Box<Expr>, Box<Expr>),
    /// `a && b`（短絡。左が偽なら右は評価しない）。
    AndAlso(Box<Expr>, Box<Expr>),
    /// `a || b`（短絡。左が真なら右は評価しない）。
    OrElse(Box<Expr>, Box<Expr>),
    /// `source with { X = 1 }`（record の写しか、構造体の値）。
    With {
        source: Box<Expr>,
        members: Vec<(String, Expr)>,
    },
    /// 初期化子つきの `new`（`new List<int> { 1, 2 }`、`new Thread(…) { Name = "x" }`）。`items` は、コレクションなら
    /// `Add` の引数の並び、オブジェクトなら「メンバーの名前、値」。
    Initializer {
        new: Box<Expr>,
        collection: Vec<Vec<Expr>>,
        members: Vec<(String, Expr)>,
    },
    /// `x?`（`x?.Method()` の受け手）。呼び出しの `target` に置く。
    NullConditional(Box<Expr>),
    /// `await value`（async メソッドの状態機械から戻したもの。`asyncs.rs`）。`get_result` は awaiter の `GetResult` のメソッドの
    /// トークン（式の型は、その戻り値）。
    Await {
        value: Box<Expr>,
        get_result: u32,
    },
    /// 文字列の補間（`$"{name} has {count}"`）。
    Interpolated(Vec<Part>),
    /// 式木のラムダ（`Expression.Lambda<D>(本体, new[] { p, … })` の組み立てから戻したもの。D-125）。`parameters` は引数の番号と
    /// 名前（`Expression.Parameter` の文字列）、`lambda` は `Expression.Lambda<D>` の呼び出しのトークン（D を書くとき）。
    /// `sealed` の間は、書き換えのたどり方（`for_each_child_mut`）が本体へ降りない（書き方を戻す変換が `?.` などの式木に
    /// 書けない形にしないように。読むだけのたどり方はいつも降りる）。
    ExprLambda {
        parameters: Vec<(u32, String)>,
        body: Box<Expr>,
        lambda: u32,
        sealed: bool,
    },
    /// 型のトークンで書く `new T(…)`（式木の中の、実体化したジェネリックな型のコンストラクター。`GetMethodFromHandle(ctor,
    /// typeof(T).TypeHandle)` の T。匿名型 `__f__AnonymousType0<Guid, string>` など）。
    NewOf {
        ty: u32,
        args: Vec<Expr>,
    },
    /// C# 12 のコレクション式 `[a, b]`（スパンを受ける所へのインライン配列から戻したもの。`inline_arrays.rs`）。
    Collection(Vec<Expr>),
    /// 式木のラムダの引数（`ExprLambda::parameters` の番号）。
    LambdaParameter {
        id: u32,
        name: String,
    },
}

/// 文字列の補間の部分: 文字列そのものか、`{値,幅:書式}`。
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    Text(String),
    Hole { value: Expr, alignment: Option<i64>, format: Option<String> },
}

impl Expr {
    /// 副作用が無く、二度書いてもよい式（`dup` を一時変数にしなくてよいもの）。
    pub fn is_simple(&self) -> bool {
        match self {
            Expr::Local(_) | Expr::Arg(_) | Expr::Base | Expr::Temp(_) | Expr::Int(_) | Expr::Long(_) | Expr::Float(_) | Expr::Double(_) | Expr::Str(_) | Expr::Null | Expr::Bool(_) | Expr::Char(_) | Expr::Literal(_) => true,
            Expr::AddressOf(inner) => inner.is_simple(),
            _ => false,
        }
    }

    /// 文として書ける式（呼び出し、代入、`new`）。ほかは `_ = …;` にする。
    pub fn is_statement(&self) -> bool {
        matches!(self, Expr::Call { .. } | Expr::New { .. } | Expr::Assign(..))
    }

    pub fn boxed(self) -> Box<Expr> {
        Box::new(self)
    }
}

/// ラベル（IL オフセット）。
pub type Label = u32;

#[derive(Debug, Clone, PartialEq)]
pub struct Catch {
    /// 捕まえる型のトークン（`catch when` のフィルターでは 0 = すべて）。
    pub ty: u32,
    /// 例外を入れる変数の名前（使わなければ `None`）。
    pub variable: Option<String>,
    pub filter: Option<Expr>,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StmtKind {
    Expr(Expr),
    Assign(Expr, Expr),
    Return(Option<Expr>),
    /// `throw x;`。`None` は `throw;`（`rethrow`）。
    Throw(Option<Expr>),
    If {
        condition: Expr,
        then: Vec<Stmt>,
        otherwise: Vec<Stmt>,
    },
    While {
        condition: Expr,
        body: Vec<Stmt>,
    },
    DoWhile {
        body: Vec<Stmt>,
        condition: Expr,
    },
    Break,
    Continue,
    Goto(Label),
    Label(Label),
    /// `switch (value) { case 0: goto L; … }`。`targets` の添字が case の値。`ty` は値の型（列挙型なら case をキャストで書く）。
    Switch {
        value: Expr,
        targets: Vec<Label>,
        ty: Option<Ty>,
    },
    Try {
        body: Vec<Stmt>,
        catches: Vec<Catch>,
        finally: Option<Vec<Stmt>>,
        fault: Option<Vec<Stmt>>,
    },
    /// 複合代入（`x += v`。イベントの `+=` / `-=` も）。
    Compound {
        target: Expr,
        op: BinOp,
        value: Expr,
    },
    /// `x++` / `x--`。
    Increment {
        target: Expr,
        decrement: bool,
    },
    /// `for (初期化; 条件; 増分)`。初期化と増分は文 1 つ（無ければ `None`）。
    For {
        init: Option<Box<Stmt>>,
        condition: Expr,
        step: Option<Box<Stmt>>,
        body: Vec<Stmt>,
    },
    /// 宣言つきの代入（`int num = 0;`）。
    Declare {
        local: u16,
        value: Expr,
    },
    /// `foreach (T v in collection)`。`parts` が空でなければ、タプルの分解（`foreach (var (_, b) in collection)`。`parts` は
    /// Item1 から順のローカル変数で、`None` は捨てる `_`。`local` は、そのうちの 1 つ）。
    Foreach {
        local: u16,
        collection: Expr,
        body: Vec<Stmt>,
        parts: Vec<Option<u16>>,
    },
    /// `using (T r = resource)`。`local` が無ければ `using (resource)`。
    Using {
        local: Option<u16>,
        resource: Expr,
        body: Vec<Stmt>,
    },
    /// `lock (target)`。
    Lock {
        target: Expr,
        body: Vec<Stmt>,
    },
    /// `fixed (T* local = init)`。`pinned` は、C# のコンパイラが作った pinned のローカル変数（組み立ての途中で、
    /// 後片付けの代入 `pinned = null` と対にする。書くときは使わない）。
    Fixed {
        local: u16,
        pinned: u16,
        init: Expr,
        body: Vec<Stmt>,
    },
    /// case の中身のある `switch`。`cases` が空の節は `default`。
    SwitchBlock {
        value: Expr,
        sections: Vec<Section>,
        ty: Option<Ty>,
    },
    /// ローカル関数の宣言（D-123。`row` は関数のメソッドの行）。書き方を戻す変換のあとに、置くブロックの最後に入れる。
    /// `captures` は、関数が使う捕まえた変数（外のメソッドのローカル変数）。宣言の位置を決める数え方に入れ、関数より前で
    /// 宣言させる（CS0841）。
    LocalFunction {
        row: u32,
        captures: Vec<Expr>,
    },
}

/// `switch` の case の値。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Case {
    Int(i64),
    Char(u16),
    Str(String),
    /// 範囲（両端を含む。`None` は端が無い）: `case >= 0 and <= 5:`、`case <= 90:`（C# 9 の関係パターン）。
    Range {
        low: Option<i64>,
        high: Option<i64>,
    },
}

/// `switch` の節 1 つ: case の値（空なら `default`）と中身。
#[derive(Debug, Clone, PartialEq)]
pub struct Section {
    pub cases: Vec<Case>,
    pub default: bool,
    pub body: Vec<Stmt>,
}

/// 文 1 つ。`il` は系列点を打つ IL オフセット（その文の評価が始まる、スタックが空の位置）。`merged` は、この文にまとめた
/// 文（`foreach` にまとめた `GetEnumerator` や `MoveNext` など）の系列点。同じ行に打つので、ブレークポイントとステップの
/// 位置は失われない。
#[derive(Debug, Clone, PartialEq)]
pub struct Stmt {
    pub kind: StmtKind,
    pub il: Option<u32>,
    pub merged: Vec<u32>,
}

impl Stmt {
    pub fn new(kind: StmtKind, il: Option<u32>) -> Stmt {
        Stmt { kind, il, merged: Vec::new() }
    }

    /// 別の文の系列点を、この文にまとめる（その文を消すとき）。
    pub fn absorb(&mut self, other: &Stmt) {
        for il in other.il.iter().chain(&other.merged) {
            if self.il.is_none() {
                self.il = Some(*il);
            } else if self.il != Some(*il) && !self.merged.contains(il) {
                self.merged.push(*il);
            }
        }
    }

    /// ループの文か。
    pub fn is_loop(&self) -> bool {
        matches!(self.kind, StmtKind::While { .. } | StmtKind::DoWhile { .. } | StmtKind::For { .. } | StmtKind::Foreach { .. })
    }

    /// この文のあとに、次の文へ進まない（戻る、投げる、飛ぶ）。
    pub fn ends_flow(&self) -> bool {
        match &self.kind {
            StmtKind::Return(_) | StmtKind::Throw(_) | StmtKind::Goto(_) | StmtKind::Break | StmtKind::Continue => true,
            // どの節も return / throw / goto で終わる switch は、その先へ落ちない。break は switch のうしろへ戻るので、ここでは終わったことにしない。
            StmtKind::SwitchBlock { sections, .. } => sections.iter().all(|section| section.body.last().is_some_and(|stmt| matches!(stmt.kind, StmtKind::Return(_) | StmtKind::Throw(_) | StmtKind::Goto(_)))),
            _ => false,
        }
    }
}

impl Expr {
    /// 式の子を、読む順に `f` に渡す。木をたどるたびに一覧を作らないため（`children` は一覧を作る）。
    pub fn for_each_child<'a>(&'a self, f: &mut impl FnMut(&'a Expr)) {
        match self {
            Expr::Binary(_, a, b) | Expr::Checked(_, a, b) | Expr::Compare(_, a, b) | Expr::Assign(a, b) | Expr::Coalesce(a, b) | Expr::AndAlso(a, b) | Expr::OrElse(a, b) | Expr::Element { array: a, index: b } => {
                f(a);
                f(b);
            }
            Expr::Conditional(c, a, b) => {
                f(c);
                f(a);
                f(b);
            }
            Expr::Neg(e) | Expr::BitNot(e) | Expr::Not(e) | Expr::AddressOf(e) | Expr::Deref(e) | Expr::PointerTo(e) | Expr::Indirect(e) | Expr::Length(e) | Expr::NullConditional(e) | Expr::Await { value: e, .. } => f(e),
            Expr::Convert { value: e, .. } | Expr::Cast { value: e, .. } | Expr::As { value: e, .. } | Expr::Box { value: e, .. } | Expr::NewArray { size: e, .. } => f(e),
            Expr::Elements { array, indices } => {
                f(array);
                indices.iter().for_each(&mut *f);
            }
            Expr::StackAlloc { count, init, .. } => {
                f(count);
                init.iter().for_each(f);
            }
            Expr::Field { target, .. } | Expr::NewDelegate { target, .. } => {
                if let Some(t) = target {
                    f(t);
                }
            }
            Expr::Property { target, args, .. } | Expr::Call { target, args, .. } => {
                if let Some(t) = target {
                    f(t);
                }
                args.iter().for_each(f);
            }
            Expr::New { args, .. } | Expr::NewOf { args, .. } | Expr::Collection(args) | Expr::ArrayInit { values: args, .. } | Expr::TypedArrayInit { values: args, .. } | Expr::MultiArrayInit { values: args, .. } => args.iter().for_each(f),
            Expr::With { source, members } => {
                f(source);
                members.iter().for_each(|(_, v)| f(v));
            }
            Expr::Initializer { new, collection, members } => {
                f(new);
                collection.iter().flatten().for_each(&mut *f);
                members.iter().for_each(|(_, v)| f(v));
            }
            Expr::Interpolated(parts) => parts.iter().for_each(|part| {
                if let Part::Hole { value, .. } = part {
                    f(value);
                }
            }),
            Expr::ExprLambda { body, .. } => f(body),
            _ => {}
        }
    }

    /// `for_each_child` の書き換えられる版。
    pub fn for_each_child_mut<'a>(&'a mut self, f: &mut impl FnMut(&'a mut Expr)) {
        match self {
            Expr::Binary(_, a, b) | Expr::Checked(_, a, b) | Expr::Compare(_, a, b) | Expr::Assign(a, b) | Expr::Coalesce(a, b) | Expr::AndAlso(a, b) | Expr::OrElse(a, b) | Expr::Element { array: a, index: b } => {
                f(a);
                f(b);
            }
            Expr::Conditional(c, a, b) => {
                f(c);
                f(a);
                f(b);
            }
            Expr::Neg(e) | Expr::BitNot(e) | Expr::Not(e) | Expr::AddressOf(e) | Expr::Deref(e) | Expr::PointerTo(e) | Expr::Indirect(e) | Expr::Length(e) | Expr::NullConditional(e) | Expr::Await { value: e, .. } => f(e),
            Expr::Convert { value: e, .. } | Expr::Cast { value: e, .. } | Expr::As { value: e, .. } | Expr::Box { value: e, .. } | Expr::NewArray { size: e, .. } => f(e),
            Expr::Elements { array, indices } => {
                f(array);
                indices.iter_mut().for_each(&mut *f);
            }
            Expr::StackAlloc { count, init, .. } => {
                f(count);
                init.iter_mut().for_each(f);
            }
            Expr::Field { target, .. } | Expr::NewDelegate { target, .. } => {
                if let Some(t) = target {
                    f(t);
                }
            }
            Expr::Property { target, args, .. } | Expr::Call { target, args, .. } => {
                if let Some(t) = target {
                    f(t);
                }
                args.iter_mut().for_each(f);
            }
            Expr::New { args, .. } | Expr::NewOf { args, .. } | Expr::Collection(args) | Expr::ArrayInit { values: args, .. } | Expr::TypedArrayInit { values: args, .. } | Expr::MultiArrayInit { values: args, .. } => args.iter_mut().for_each(f),
            Expr::With { source, members } => {
                f(source);
                members.iter_mut().for_each(|(_, v)| f(v));
            }
            Expr::Initializer { new, collection, members } => {
                f(new);
                collection.iter_mut().flatten().for_each(&mut *f);
                members.iter_mut().for_each(|(_, v)| f(v));
            }
            Expr::Interpolated(parts) => parts.iter_mut().for_each(|part| {
                if let Part::Hole { value, .. } = part {
                    f(value);
                }
            }),
            Expr::ExprLambda { body, sealed: false, .. } => f(body),
            _ => {}
        }
    }

    /// 式の子（読む順）の一覧。途中で抜けたいときに使う。並びは `for_each_child` が決める（腕を二重に書かない）。
    pub fn children(&self) -> Vec<&Expr> {
        let mut list = Vec::new();
        self.for_each_child(&mut |child| list.push(child));
        list
    }

    pub fn children_mut(&mut self) -> Vec<&mut Expr> {
        let mut list = Vec::new();
        self.for_each_child_mut(&mut |child| list.push(child));
        list
    }

    /// この式と、その中の式すべてをたどる。
    pub fn walk<'a>(&'a self, f: &mut impl FnMut(&'a Expr)) {
        f(self);
        self.for_each_child(&mut |child| child.walk(f));
    }

    /// この式と、その中の式すべてを、書き換えながらたどる（親が先）。
    pub fn walk_mut(&mut self, f: &mut impl FnMut(&mut Expr)) {
        f(self);
        self.for_each_child_mut(&mut |child| child.walk_mut(f));
    }

    /// 副作用のある式（呼び出し、`new`、プロパティ、代入）を含むか。
    pub fn has_side_effects(&self) -> bool {
        let mut found = false;
        self.walk(&mut |e| found |= matches!(e, Expr::Call { .. } | Expr::New { .. } | Expr::Property { .. } | Expr::Assign(..) | Expr::NewDelegate { .. } | Expr::StackAlloc { .. } | Expr::Await { .. }));
        found
    }
}

impl Stmt {
    /// 文の中のブロックを `f` に渡す（`blocks` と同じ順。一覧を作らない）。
    pub fn for_each_block<'a>(&'a self, f: &mut impl FnMut(&'a Vec<Stmt>)) {
        match &self.kind {
            StmtKind::If { then, otherwise, .. } => {
                f(then);
                f(otherwise);
            }
            StmtKind::While { body, .. } | StmtKind::DoWhile { body, .. } | StmtKind::Foreach { body, .. } | StmtKind::Using { body, .. } | StmtKind::Lock { body, .. } | StmtKind::Fixed { body, .. } | StmtKind::For { body, .. } => f(body),
            StmtKind::SwitchBlock { sections, .. } => sections.iter().for_each(|s| f(&s.body)),
            StmtKind::Try { body, catches, finally, fault } => {
                f(body);
                catches.iter().for_each(|c| f(&c.body));
                finally.iter().chain(fault.iter()).for_each(f);
            }
            _ => {}
        }
    }

    /// `for_each_block` の書き換えられる版。
    pub fn for_each_block_mut<'a>(&'a mut self, f: &mut impl FnMut(&'a mut Vec<Stmt>)) {
        match &mut self.kind {
            StmtKind::If { then, otherwise, .. } => {
                f(then);
                f(otherwise);
            }
            StmtKind::While { body, .. } | StmtKind::DoWhile { body, .. } | StmtKind::Foreach { body, .. } | StmtKind::Using { body, .. } | StmtKind::Lock { body, .. } | StmtKind::Fixed { body, .. } | StmtKind::For { body, .. } => f(body),
            StmtKind::SwitchBlock { sections, .. } => sections.iter_mut().for_each(|s| f(&mut s.body)),
            StmtKind::Try { body, catches, finally, fault } => {
                f(body);
                catches.iter_mut().for_each(|c| f(&mut c.body));
                finally.iter_mut().chain(fault.iter_mut()).for_each(f);
            }
            _ => {}
        }
    }

    /// `for_each_expression` の書き換えられる版。
    pub fn for_each_expression_mut<'a>(&'a mut self, f: &mut impl FnMut(&'a mut Expr)) {
        match &mut self.kind {
            StmtKind::Expr(e) | StmtKind::Return(Some(e)) | StmtKind::Throw(Some(e)) | StmtKind::Declare { value: e, .. } | StmtKind::Increment { target: e, .. } => f(e),
            StmtKind::Assign(a, b) | StmtKind::Compound { target: a, value: b, .. } => {
                f(a);
                f(b);
            }
            StmtKind::If { condition: e, .. } | StmtKind::While { condition: e, .. } | StmtKind::DoWhile { condition: e, .. } => f(e),
            StmtKind::Switch { value: e, .. } | StmtKind::SwitchBlock { value: e, .. } => f(e),
            StmtKind::Foreach { collection: e, .. } | StmtKind::Using { resource: e, .. } | StmtKind::Lock { target: e, .. } | StmtKind::Fixed { init: e, .. } => f(e),
            StmtKind::LocalFunction { captures, .. } => captures.iter_mut().for_each(f),
            // catch when の条件（try の本体のあとで評価する）。
            StmtKind::Try { catches, .. } => catches.iter_mut().filter_map(|c| c.filter.as_mut()).for_each(f),
            StmtKind::For { init, condition, step, .. } => {
                if let Some(init) = init {
                    init.for_each_expression_mut(f);
                }
                f(condition);
                if let Some(step) = step {
                    step.for_each_expression_mut(f);
                }
            }
            _ => {}
        }
    }

    /// 文の中のブロック（if の両側、ループの本体、try の各部分）の一覧。並びは `for_each_block` が決める。
    pub fn blocks(&self) -> Vec<&Vec<Stmt>> {
        let mut list = Vec::new();
        self.for_each_block(&mut |block| list.push(block));
        list
    }

    pub fn blocks_mut(&mut self) -> Vec<&mut Vec<Stmt>> {
        let mut list = Vec::new();
        self.for_each_block_mut(&mut |block| list.push(block));
        list
    }

    /// 文そのものの式を `f` に渡す（`expressions` と同じ順。一覧を作らない）。
    pub fn for_each_expression<'a>(&'a self, f: &mut impl FnMut(&'a Expr)) {
        match &self.kind {
            StmtKind::Expr(e) | StmtKind::Return(Some(e)) | StmtKind::Throw(Some(e)) | StmtKind::Declare { value: e, .. } | StmtKind::Increment { target: e, .. } => f(e),
            StmtKind::Assign(a, b) | StmtKind::Compound { target: a, value: b, .. } => {
                f(a);
                f(b);
            }
            StmtKind::If { condition: e, .. } | StmtKind::While { condition: e, .. } | StmtKind::DoWhile { condition: e, .. } => f(e),
            StmtKind::Switch { value: e, .. } | StmtKind::SwitchBlock { value: e, .. } => f(e),
            StmtKind::Foreach { collection: e, .. } | StmtKind::Using { resource: e, .. } | StmtKind::Lock { target: e, .. } | StmtKind::Fixed { init: e, .. } => f(e),
            StmtKind::LocalFunction { captures, .. } => captures.iter().for_each(f),
            StmtKind::Try { catches, .. } => catches.iter().filter_map(|c| c.filter.as_ref()).for_each(f),
            StmtKind::For { init, condition, step, .. } => {
                if let Some(init) = init {
                    init.for_each_expression(f);
                }
                f(condition);
                if let Some(step) = step {
                    step.for_each_expression(f);
                }
            }
            _ => {}
        }
    }

    /// 文そのものの式（入れ子のブロックの中は含まない。代入先も含む）の一覧。並びは `for_each_expression` が決める。
    pub fn expressions(&self) -> Vec<&Expr> {
        let mut list = Vec::new();
        self.for_each_expression(&mut |e| list.push(e));
        list
    }

    pub fn expressions_mut(&mut self) -> Vec<&mut Expr> {
        let mut list = Vec::new();
        self.for_each_expression_mut(&mut |e| list.push(e));
        list
    }
}

/// 文と、その中の文すべてをたどる。
pub fn visit<'a>(body: &'a [Stmt], f: &mut impl FnMut(&'a Stmt)) {
    for stmt in body {
        f(stmt);
        stmt.for_each_block(&mut |inner| visit(inner, f));
    }
}

/// 文と、その中の文すべてを、書き換えながらたどる。
pub fn visit_mut(body: &mut [Stmt], f: &mut impl FnMut(&mut Stmt)) {
    for stmt in body {
        f(stmt);
        stmt.for_each_block_mut(&mut |inner| visit_mut(inner, f));
    }
}

/// `holds` に合う、いちばん内側のブロック（`body` 自身も）。
pub fn innermost_block<'a>(body: &'a [Stmt], holds: &mut impl FnMut(&[Stmt]) -> bool) -> Option<&'a [Stmt]> {
    if !holds(body) {
        return None;
    }
    for stmt in body {
        for inner in stmt.blocks() {
            if let Some(found) = innermost_block(inner, holds) {
                return Some(found);
            }
        }
    }
    Some(body)
}

/// ブロックの文（入れ子も）の IL オフセット。
pub fn offsets(body: &[Stmt]) -> Vec<u32> {
    let mut found = Vec::new();
    visit(body, &mut |s| found.extend(s.il.iter().chain(&s.merged).copied()));
    found
}

/// 文の中の式すべて（入れ子の式も）を、書き換えながらたどる。
pub fn visit_expressions_mut(body: &mut [Stmt], f: &mut impl FnMut(&mut Expr)) {
    visit_mut(body, &mut |s| s.for_each_expression_mut(&mut |e| e.walk_mut(f)));
}

/// 文の中の式すべて（入れ子の式も）をたどる。
pub fn visit_expressions<'a>(body: &'a [Stmt], f: &mut impl FnMut(&'a Expr)) {
    visit(body, &mut |s| s.for_each_expression(&mut |e| e.walk(f)));
}

/// 文の中（入れ子も）に、`pred` に合う文があるか。
pub fn any_stmt(body: &[Stmt], pred: impl Fn(&Stmt) -> bool) -> bool {
    let mut found = false;
    visit(body, &mut |s| found |= pred(s));
    found
}

/// 文の中（入れ子も）の式に、`target` が出てくるか。
pub fn mentions_in(body: &[Stmt], target: &Expr) -> bool {
    let mut found = false;
    visit_expressions(body, &mut |e| found |= e == target);
    found
}

/// 式の中に `target` が出てくるか（式そのものも含む）。
pub fn mentions(expr: &Expr, target: &Expr) -> bool {
    let mut found = false;
    expr.walk(&mut |e| found |= e == target);
    found
}

/// goto と switch が、ラベルごとに飛ぶ数（入れ子の中も含む）。
pub fn label_counts(body: &[Stmt]) -> HashMap<Label, usize> {
    let mut counts = HashMap::new();
    visit(body, &mut |s| match &s.kind {
        StmtKind::Goto(l) => *counts.entry(*l).or_insert(0) += 1,
        StmtKind::Switch { targets, .. } => {
            for l in targets {
                *counts.entry(*l).or_insert(0) += 1;
            }
        }
        _ => {}
    });
    counts
}

/// `label` への goto の数（switch の飛び先は数えない）。
pub fn goto_count(body: &[Stmt], label: Label) -> usize {
    let mut count = 0;
    visit(body, &mut |s| count += matches!(s.kind, StmtKind::Goto(found) if found == label) as usize);
    count
}

/// ローカル変数ごとの、読まれる数。代入先そのもの（`v = …` の v）は読みではない（`v.f = …` の v は読み）。
pub fn local_reads(body: &[Stmt]) -> HashMap<u16, usize> {
    let mut reads = HashMap::new();
    visit(body, &mut |s| {
        let skip_target = matches!(&s.kind, StmtKind::Assign(Expr::Local(_), _));
        let mut first = true;
        s.for_each_expression(&mut |e| {
            if !std::mem::take(&mut first) || !skip_target {
                e.walk(&mut |x| {
                    if let Expr::Local(l) = x {
                        *reads.entry(*l).or_insert(0) += 1;
                    }
                });
            }
        });
    });
    reads
}

/// 読まれる一時変数の番号。代入先そのもの（`t = …` の t）は読みではない。
pub fn temp_reads(body: &[Stmt]) -> HashSet<u32> {
    let mut reads = HashSet::new();
    visit(body, &mut |s| {
        let skip_target = matches!(&s.kind, StmtKind::Assign(Expr::Temp(_), _));
        let mut first = true;
        s.for_each_expression(&mut |e| {
            if !std::mem::take(&mut first) || !skip_target {
                collect_temps(e, &mut reads);
            }
        });
    });
    reads
}

/// 式の中の一時変数の番号を集める。
pub fn collect_temps(expr: &Expr, found: &mut HashSet<u32>) {
    expr.walk(&mut |e| {
        if let Expr::Temp(t) = e {
            found.insert(*t);
        }
    });
}

/// 条件が `x == null`（`null == x`）なら x。
pub fn is_null(condition: &Expr) -> Option<&Expr> {
    null_compared(condition, CmpOp::Eq)
}

/// 条件が `x != null`（`null != x`）なら x。
pub fn not_null(condition: &Expr) -> Option<&Expr> {
    null_compared(condition, CmpOp::Ne)
}

fn null_compared(condition: &Expr, op: CmpOp) -> Option<&Expr> {
    match condition {
        Expr::Compare(o, a, b) if *o == op && **b == Expr::Null => Some(a),
        Expr::Compare(o, a, b) if *o == op && **a == Expr::Null => Some(b),
        _ => None,
    }
}

/// `dest = source;` の代入をたどった並び（`expr` から始まり、最大で `limit` 個）。式は写さない。
pub fn assign_chain<'a>(stmts: &'a [Stmt], expr: &'a Expr, limit: usize) -> impl Iterator<Item = &'a Expr> + 'a {
    let mut current = Some(expr);
    let mut taken = 0;
    std::iter::from_fn(move || {
        let here = current.filter(|_| taken < limit)?;
        taken += 1;
        current = stmts.iter().find_map(|s| match &s.kind {
            StmtKind::Assign(dest, source) if dest == here => Some(source),
            _ => None,
        });
        Some(here)
    })
}
