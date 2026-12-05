//! 代入より前に読むかもしれない変数（C# の「確実な代入」を、控えめにまねる）。
//!
//! IL のローカル変数は 0 で初期化されるので、代入より前に読む形も IL では書ける（`uint num; if (s != null) { num = …; }
//! return num;`）。C# は、それを未割り当ての変数の使用（CS0165）として断る。本体の頭で宣言する変数のうち、ここで
//! 見つかったものだけを `= default` で宣言する（IL と同じ意味）。
//!
//! 判定は C# より控えめに倒す（代入したと分からなければ、代入していないとみなす）。余分な `= default` は書いても
//! 意味が変わらないが、足りないとコンパイルできないため。goto のある本体は、呼び出し側がすべて `= default` にする。

use super::ast::{Expr, Stmt, StmtKind};
use std::collections::HashSet;

/// ローカル変数か一時変数。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Var {
    Local(u16),
    Temp(u32),
}

/// その場所で、確実に代入してある変数。`None` は、届かない場所（return のあと）。
type State = Option<HashSet<Var>>;

/// 代入より前に読むかもしれない変数。
/// `outs` は、メソッドの `out` の引数の位置（分からなければ `None`。アドレスの引数はすべて代入とみなす）。
pub fn read_before_assigned(body: &[Stmt], outs: &dyn Fn(u32) -> Option<Vec<usize>>) -> HashSet<Var> {
    let mut walker = Walker { found: HashSet::new(), breaks: Vec::new(), outs };
    let mut state = Some(HashSet::new());
    walker.block(body, &mut state);
    walker.found
}

fn var(expr: &Expr) -> Option<Var> {
    match expr {
        Expr::Local(local) => Some(Var::Local(*local)),
        Expr::Temp(temp) => Some(Var::Temp(*temp)),
        _ => None,
    }
}

/// 両方の道を通ったあと（どちらかが届かなければ、もう一方）。
fn meet(a: State, b: State) -> State {
    match (a, b) {
        (None, other) | (other, None) => other,
        (Some(a), Some(b)) => Some(a.intersection(&b).copied().collect()),
    }
}

fn assign(state: &mut State, var: Var) {
    if let Some(set) = state {
        set.insert(var);
    }
}

struct Walker<'a> {
    outs: &'a dyn Fn(u32) -> Option<Vec<usize>>,
    found: HashSet<Var>,
    /// いちばん内側の switch の、break した所の状態（ループの break は集めない。ループのあとは、条件を見た直後の状態）。
    breaks: Vec<Vec<State>>,
}

impl Walker<'_> {
    fn read(&mut self, state: &State, var: Var) {
        if state.as_ref().is_some_and(|set| !set.contains(&var)) {
            self.found.insert(var);
        }
    }

    fn block(&mut self, body: &[Stmt], state: &mut State) {
        for stmt in body {
            self.stmt(stmt, state);
        }
    }

    /// ループの本体。本体で代入したものは、ループのあとには数えない（一度も回らないことがある）。
    fn loop_body(&mut self, body: &[Stmt], state: &State) -> State {
        let mut inner = state.clone();
        // ループの break は、ループのあとの状態に使わない（集めた分は捨てる）。
        self.breaks.push(Vec::new());
        self.block(body, &mut inner);
        self.breaks.pop();
        inner
    }

    fn stmt(&mut self, stmt: &Stmt, state: &mut State) {
        match &stmt.kind {
            StmtKind::Expr(e) => self.expr(e, state),
            StmtKind::Assign(target, value) => {
                if var(target).is_none() {
                    self.expr(target, state);
                }
                self.expr(value, state);
                if let Some(v) = var(target) {
                    assign(state, v);
                }
            }
            StmtKind::Declare { local, value } => {
                self.expr(value, state);
                assign(state, Var::Local(*local));
            }
            StmtKind::Compound { target, value, .. } => {
                self.expr(target, state);
                self.expr(value, state);
            }
            StmtKind::Increment { target, .. } => self.expr(target, state),
            StmtKind::Return(value) | StmtKind::Throw(value) => {
                if let Some(value) = value {
                    self.expr(value, state);
                }
                *state = None;
            }
            StmtKind::Break => {
                if let Some(breaks) = self.breaks.last_mut() {
                    breaks.push(state.clone());
                }
                *state = None;
            }
            StmtKind::Continue | StmtKind::Goto(_) => *state = None,
            // goto のある本体は判定しない（呼び出し側）。ラベルの先は、どこからでも来られるとみなすことになる。
            StmtKind::Label(_) => {}
            // ローカル関数の宣言は、捕まえた変数を読む所とみなす（読む前に代入が無ければ `= default` で宣言する。表示用のクラスの
            // フィールドは 0 から始まるので、動きは同じ）。
            StmtKind::LocalFunction { captures, .. } => captures.iter().for_each(|e| self.expr(e, state)),
            StmtKind::If { condition, then, otherwise } => {
                self.expr(condition, state);
                let (mut a, mut b) = (state.clone(), state.clone());
                self.block(then, &mut a);
                self.block(otherwise, &mut b);
                *state = meet(a, b);
            }
            StmtKind::While { condition, body } => {
                self.expr(condition, state);
                self.loop_body(body, state);
            }
            StmtKind::DoWhile { body, condition } => {
                // 本体は少なくとも一度は回る。ただし continue があると、本体の途中から条件へ来る。
                let mut continues = false;
                super::ast::visit(body, &mut |s| continues |= matches!(s.kind, StmtKind::Continue));
                let after = self.loop_body(body, state);
                if !continues && after.is_some() {
                    *state = after;
                }
                self.expr(condition, state);
            }
            StmtKind::For { init, condition, step, body } => {
                if let Some(init) = init {
                    self.stmt(init, state);
                }
                self.expr(condition, state);
                let mut inner = self.loop_body(body, state);
                if let Some(step) = step {
                    self.stmt(step, &mut inner);
                }
            }
            StmtKind::Foreach { local, collection, body, parts } => {
                self.expr(collection, state);
                let mut inner = state.clone();
                assign(&mut inner, Var::Local(*local));
                for part in parts.iter().flatten() {
                    assign(&mut inner, Var::Local(*part));
                }
                self.loop_body(body, &inner);
            }
            StmtKind::Using { local, resource, body } => {
                self.expr(resource, state);
                if let Some(local) = local {
                    assign(state, Var::Local(*local));
                }
                self.block(body, state);
            }
            StmtKind::Lock { target, body } => {
                self.expr(target, state);
                self.block(body, state);
            }
            StmtKind::Fixed { local, init, body, .. } => {
                self.expr(init, state);
                assign(state, Var::Local(*local));
                self.block(body, state);
            }
            StmtKind::Try { body, catches, finally, fault } => {
                // catch と finally は、try の頭の状態から（try の途中のどこで例外が出るか分からない）。
                let before = state.clone();
                let mut after = before.clone();
                self.block(body, &mut after);
                for catch in catches {
                    let mut handler = before.clone();
                    if let Some(filter) = &catch.filter {
                        self.expr(filter, &mut handler);
                    }
                    self.block(&catch.body, &mut handler);
                    after = meet(after, handler);
                }
                for handler in finally.iter().chain(fault) {
                    let mut inner = before.clone();
                    self.block(handler, &mut inner);
                }
                *state = after;
            }
            StmtKind::Switch { value, .. } => {
                self.expr(value, state);
                *state = None;
            }
            StmtKind::SwitchBlock { value, sections, .. } => {
                self.expr(value, state);
                self.breaks.push(Vec::new());
                let mut after: State = None;
                for section in sections {
                    let mut inner = state.clone();
                    self.block(&section.body, &mut inner);
                    after = meet(after, inner);
                }
                for at_break in self.breaks.pop().unwrap_or_default() {
                    after = meet(after, at_break);
                }
                // default が無ければ、どの case にも合わずに抜ける道がある。
                if !sections.iter().any(|s| s.default) {
                    after = meet(after, state.clone());
                }
                *state = after;
            }
        }
    }

    /// 式を評価の順にたどる。`&&`、`||`、`?:`、`??` の後ろ側は、評価しないことがあるので、そこでの代入は数えない。
    fn expr(&mut self, expr: &Expr, state: &mut State) {
        match expr {
            Expr::Local(_) | Expr::Temp(_) => {
                if let Some(v) = var(expr) {
                    self.read(state, v);
                }
            }
            Expr::Assign(target, value) => {
                if var(target).is_none() {
                    self.expr(target, state);
                }
                self.expr(value, state);
                if let Some(v) = var(target) {
                    assign(state, v);
                }
            }
            Expr::AndAlso(a, b) | Expr::OrElse(a, b) | Expr::Coalesce(a, b) => {
                self.expr(a, state);
                let mut maybe = state.clone();
                self.expr(b, &mut maybe);
            }
            Expr::Conditional(c, a, b) => {
                self.expr(c, state);
                let (mut x, mut y) = (state.clone(), state.clone());
                self.expr(a, &mut x);
                self.expr(b, &mut y);
                *state = meet(x, y);
            }
            // 呼び出しの引数のアドレス（`out x`、`ref x`）は代入とみなす。受け手のアドレス（`num.ToString()`）は読み。
            Expr::Call { target, args, method, .. } | Expr::Property { target, args, method } => {
                if let Some(target) = target {
                    self.address_or_value(target, state);
                }
                self.arguments(args, *method, state);
            }
            Expr::New { args, method } => self.arguments(args, *method, state),
            Expr::AddressOf(inner) => self.address_or_value(inner, state),
            other => other.for_each_child(&mut |child| self.expr(child, state)),
        }
    }

    fn address_or_value(&mut self, expr: &Expr, state: &mut State) {
        match expr {
            Expr::AddressOf(inner) => self.address_or_value(inner, state),
            other => self.expr(other, state),
        }
    }

    fn arguments(&mut self, args: &[Expr], method: u32, state: &mut State) {
        let outs = if args.iter().any(|a| matches!(a, Expr::AddressOf(_))) { (self.outs)(method) } else { None };
        for (index, arg) in args.iter().enumerate() {
            match arg {
                Expr::AddressOf(inner) => match var(inner) {
                    // `ref` で渡す所は、先に代入が要る。
                    Some(v) if outs.as_ref().is_some_and(|outs| !outs.contains(&index)) => {
                        self.read(state, v);
                        assign(state, v);
                    }
                    Some(v) => assign(state, v),
                    None => self.expr(inner, state),
                },
                other => self.expr(other, state),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stmt(kind: StmtKind) -> Stmt {
        Stmt::new(kind, None)
    }

    /// `if (s != null) { num = 1; } return num;` の num は、代入より前に読むかもしれない。
    #[test]
    fn a_variable_assigned_only_inside_an_if_is_reported() {
        let body = vec![stmt(StmtKind::If { condition: Expr::Arg(0), then: vec![stmt(StmtKind::Assign(Expr::Local(0), Expr::Int(1)))], otherwise: vec![] }), stmt(StmtKind::Return(Some(Expr::Local(0))))];
        assert_eq!(read_before_assigned(&body, &|_| None), HashSet::from([Var::Local(0)]));
    }

    /// 両側で代入するか、片側が抜けるなら、代入してある。
    #[test]
    fn both_branches_or_a_leaving_branch_count_as_assigned() {
        let assign = |n| stmt(StmtKind::Assign(Expr::Local(0), Expr::Int(n)));
        let both = vec![stmt(StmtKind::If { condition: Expr::Arg(0), then: vec![assign(1)], otherwise: vec![assign(2)] }), stmt(StmtKind::Return(Some(Expr::Local(0))))];
        assert!(read_before_assigned(&both, &|_| None).is_empty());
        let leaving = vec![stmt(StmtKind::If { condition: Expr::Arg(0), then: vec![assign(1)], otherwise: vec![stmt(StmtKind::Throw(None))] }), stmt(StmtKind::Return(Some(Expr::Local(0))))];
        assert!(read_before_assigned(&leaving, &|_| None).is_empty());
    }

    /// ループの本体の代入は、ループのあとには数えない。while の条件の代入は数える。
    #[test]
    fn loop_bodies_do_not_assign_but_conditions_do() {
        let body = vec![stmt(StmtKind::While { condition: Expr::Arg(0), body: vec![stmt(StmtKind::Assign(Expr::Local(0), Expr::Int(1)))] }), stmt(StmtKind::Return(Some(Expr::Local(0))))];
        assert_eq!(read_before_assigned(&body, &|_| None), HashSet::from([Var::Local(0)]));
        let condition = Expr::Compare(super::super::ast::CmpOp::Ne, Expr::Assign(Expr::Local(1).boxed(), Expr::Arg(0).boxed()).boxed(), Expr::Null.boxed());
        let body = vec![stmt(StmtKind::While { condition, body: vec![stmt(StmtKind::Expr(Expr::Local(1)))] }), stmt(StmtKind::Return(Some(Expr::Local(1))))];
        assert!(read_before_assigned(&body, &|_| None).is_empty());
    }
}
