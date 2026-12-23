//! Collect lexical dependencies and identify calls needing a dispatch check.
//! Return `None` if any part of the input cannot be represented this way.

use either::Either;
use rustc_hash::FxHashMap;

use crate::Db;
use crate::Name;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::Function;
use crate::def::Module;
use crate::def::Param;
use crate::def::Stmt;
use crate::def::StmtId;

#[derive(Default, PartialEq, Eq)]
pub(super) struct Inputs {
    pub(super) globals: Vec<Name>,
    // Each call can contribute distinct parameter evidence.
    pub(super) calls: Vec<Name>,
}

#[derive(Clone, Copy)]
enum Local {
    Value,
    Function,
}

#[derive(Default)]
struct Scope {
    parent: Option<usize>,
    locals: FxHashMap<Name, Local>,
}

impl Scope {
    fn bind(&mut self, name: &Name, value: Local) -> Option<()> {
        // Keep local function handles inside one lexical owner. A name
        // shared with another local definition could escape as a value.
        let previous = self.locals.insert(name.clone(), value);
        match (previous, value) {
            (Some(Local::Function), _) | (Some(_), Local::Function) => None,
            _ => Some(()),
        }
    }

    fn lookup(scopes: &[Self], mut scope: usize, name: &Name) -> Option<Local> {
        loop {
            let frame = &scopes[scope];
            if let Some(&local) = frame.locals.get(name) {
                return Some(local);
            }
            scope = frame.parent?;
        }
    }

    fn scan<'m>(
        &mut self,
        db: &dyn Db,
        m: &'m Module,
        func: Function,
        stmts: &'m [StmtId],
        nested: &mut Vec<(Function, &'m [StmtId])>,
    ) -> Option<Vec<ExprId>> {
        if stmts.is_empty() {
            return None;
        }
        if func.ret_type_ref(db).is_some() || m.call_expr_with_impl_fn.contains_key(&func.name(db))
        {
            return None;
        }
        let mut roots = Vec::new();
        for &param in func.params(db) {
            let Param::Simple {
                name,
                default,
                type_ref: None,
                doc_type_ref: None,
                ..
            } = &m[param]
            else {
                return None;
            };
            if name.is_missing() || self.locals.insert(name.clone(), Local::Value).is_some() {
                return None;
            }
            if let Some(id) = *default {
                if !matches!(m[id], Expr::Literal { .. }) {
                    return None;
                }
                roots.push(id);
            }
        }

        // Bindings in either branch or a loop are local to the whole function.
        // Discover all of them before classifying any reads or callees.
        let mut pending = stmts.to_vec();
        while let Some(stmt) = pending.pop() {
            match &m[stmt] {
                Stmt::If {
                    test,
                    if_stmts,
                    elif_or_else_stmts,
                } if !if_stmts.is_empty() => {
                    roots.push(*test);
                    pending.extend_from_slice(if_stmts);
                    match elif_or_else_stmts {
                        Some(Either::Left(elif)) => pending.push(*elif),
                        Some(Either::Right(stmts)) if stmts.is_empty() => return None,
                        Some(Either::Right(stmts)) => pending.extend_from_slice(stmts),
                        None => {}
                    }
                }
                Stmt::For {
                    iterable,
                    targets,
                    stmts,
                } if !targets.is_empty() && !stmts.is_empty() => {
                    for &target in targets {
                        self.bind(simple_name(m, target)?, Local::Value)?;
                    }
                    roots.push(*iterable);
                    pending.extend_from_slice(stmts);
                }
                Stmt::Assign {
                    lhs,
                    rhs,
                    op: Some(_),
                    type_ref: None,
                } => {
                    self.bind(simple_name(m, *lhs)?, Local::Value)?;
                    roots.push(*rhs);
                }
                Stmt::Def { func, stmts } => {
                    let name = func.name(db);
                    if name.is_missing() {
                        return None;
                    }
                    self.bind(&name, Local::Function)?;
                    nested.push((*func, stmts));
                }
                Stmt::Expr { expr } => roots.push(*expr),
                Stmt::Return { expr } => roots.extend(*expr),
                Stmt::Break | Stmt::Continue | Stmt::Pass => {}
                _ => return None,
            }
        }
        Some(roots)
    }
}

pub(super) struct BodyInputs {
    pub(super) inputs: Inputs,
    pub(super) literals: Vec<ExprId>,
    pub(super) functions: Vec<Function>,
    pub(super) indirect: Vec<ExprId>,
}

impl Inputs {
    /// Each nested definition shares the enclosing source comparison. Resolve
    /// free names in the lexical parent, never in the scope of a sibling.
    pub(super) fn body(
        db: &dyn Db,
        m: &Module,
        func: Function,
        stmts: &[StmtId],
    ) -> Option<BodyInputs> {
        let mut inputs = Self::default();
        let mut scopes = Vec::new();
        let mut literals = Vec::new();
        let mut indirect = Vec::new();
        let mut functions = Vec::new();
        let mut todo = vec![(None, func, stmts)];
        while let Some((parent, func, stmts)) = todo.pop() {
            let mut scope = Scope {
                parent,
                ..Scope::default()
            };
            let mut nested = Vec::new();
            let roots = scope.scan(db, m, func, stmts, &mut nested)?;
            let index = scopes.len();
            scopes.push(scope);
            functions.push(func);
            inputs.collect(m, roots, &scopes, index, &mut indirect, |id| {
                literals.push(id);
            })?;
            todo.extend(nested.into_iter().map(|(f, block)| (Some(index), f, block)));
        }
        Some(BodyInputs {
            inputs,
            literals,
            functions,
            indirect,
        })
    }

    pub(super) fn expression(m: &Module, expr: ExprId) -> Option<Self> {
        let mut inputs = Self::default();
        inputs.collect(
            m,
            vec![expr],
            &[Scope::default()],
            0,
            &mut Vec::new(),
            |_| {},
        )?;
        Some(inputs)
    }

    fn collect(
        &mut self,
        m: &Module,
        mut pending: Vec<ExprId>,
        scopes: &[Scope],
        scope: usize,
        indirect: &mut Vec<ExprId>,
        mut literal: impl FnMut(ExprId),
    ) -> Option<()> {
        while let Some(id) = pending.pop() {
            match &m[id] {
                Expr::Literal { .. } => literal(id),
                Expr::Name { name } if !name.is_missing() => {
                    match Scope::lookup(scopes, scope, name) {
                        None => self.globals.push(name.clone()),
                        // Escaping closures require the lifetime of their environment.
                        Some(Local::Function) => return None,
                        _ => {}
                    }
                }
                Expr::Call { callee, args } => {
                    match &m[*callee] {
                        Expr::Name { name } if !name.is_missing() => {
                            match Scope::lookup(scopes, scope, name) {
                                None => self.calls.push(name.clone()),
                                Some(Local::Function) => {}
                                Some(Local::Value) => indirect.push(id),
                            }
                        }
                        // Follow every operand, including both alternatives of
                        // a conditional. The actual dispatch must also be safe.
                        _ => {
                            indirect.push(id);
                            pending.push(*callee);
                        }
                    }
                    for arg in args {
                        match arg {
                            Argument::Simple { expr } => pending.push(*expr),
                            Argument::Keyword { name, expr } if !name.is_missing() => {
                                pending.push(*expr);
                            }
                            _ => return None,
                        }
                    }
                }
                Expr::If { .. }
                | Expr::Unary { op: Some(_), .. }
                | Expr::Binary { op: Some(_), .. }
                | Expr::Paren { .. }
                | Expr::List { .. }
                | Expr::Tuple { .. }
                | Expr::Dot { .. }
                | Expr::Index { .. }
                | Expr::Slice { .. } => m[id].walk_child_exprs(|child| pending.push(child)),
                _ => return None,
            }
        }
        Some(())
    }
}

fn simple_name(m: &Module, id: ExprId) -> Option<&Name> {
    match &m[id] {
        Expr::Name { name } if !name.is_missing() => Some(name),
        _ => None,
    }
}
