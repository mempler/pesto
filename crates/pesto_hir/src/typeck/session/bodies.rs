//! A body depends on its captured values and callees. When parameter
//! inference uses same-file calls, the dependency also runs in reverse.

use pesto_common::File;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use super::FileInference;
use super::bindings::Alias;
use super::bindings::import_names;
use super::constants;
use super::inputs::Inputs;
use crate::Db;
use crate::Name;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::Function;
use crate::def::Module;
use crate::def::ParamId;
use crate::def::Stmt;
use crate::def::StmtId;
use crate::source_map;
use crate::typeck::Tuple;
use crate::typeck::Ty;
use crate::typeck::TyKind;

#[derive(PartialEq, Eq)]
enum Caller {
    Function(Name),
    Statement {
        source: Box<str>,
        inputs: Inputs,
        visible: Vec<usize>,
    },
}

pub(super) struct Body {
    functions: Vec<Definition>,
    source: Box<str>,
    inputs: Inputs,
    callers: Vec<Caller>,
    literals: Vec<ExprId>,
    pub(super) indirect: Vec<ExprId>,
}

struct Definition {
    func: Function,
    stmt: StmtId,
    params: Box<[ParamId]>,
}

impl Body {
    pub(super) fn collect(
        db: &dyn Db,
        module: &Module,
        func: Function,
        stmts: &[StmtId],
    ) -> Option<Self> {
        let body = Inputs::body(db, module, func, stmts)?;
        let functions = body
            .functions
            .into_iter()
            .map(|func| Definition {
                func,
                stmt: func.def_stmt(db).value,
                params: func.params(db).into(),
            })
            .collect();
        let ptr = func.syntax_node_ptr(db);
        let range = ptr.value.text_range();
        let source = ptr
            .file
            .contents(db)
            .get(usize::from(range.start())..usize::from(range.end()))?
            .into();
        Some(Self {
            functions,
            source,
            inputs: body.inputs,
            callers: Vec::new(),
            literals: body.literals,
            indirect: body.indirect,
        })
    }

    pub(super) fn handles(&self) -> impl Iterator<Item = Function> + '_ {
        self.functions.iter().map(|def| def.func)
    }

    pub(super) fn function(&self) -> Function {
        self.functions[0].func
    }

    fn has_params(&self) -> bool {
        !self.functions[0].params.is_empty()
    }

    // These intrinsics have no file-owned result. Classify them only once
    // all module bindings are known. Adding or removing a shadowing name
    // changes the remaining call list even if the body text did not change.
    pub(super) fn resolve_intrinsics(&mut self, bound: &FxHashMap<Name, usize>) {
        self.inputs
            .calls
            .retain(|name| !matches!(name.as_str(), "len" | "range") || bound.contains_key(name));
    }

    pub(super) fn same_definition(&self, next: &Self) -> bool {
        self.source == next.source
            && self.inputs == next.inputs
            && self.callers == next.callers
            && self.handles().eq(next.handles())
            && self.literals.len() == next.literals.len()
    }

    // Plain references also carry dependencies. A captured function value
    // can become an indirect call target or be passed to another definition.
    pub(super) fn dependencies(&self) -> FxHashSet<Name> {
        let mut deps = FxHashSet::default();
        for inputs in std::iter::once(&self.inputs).chain(self.callers.iter().filter_map(
            |caller| match caller {
                Caller::Function(_) => None,
                Caller::Statement { inputs, .. } => Some(inputs),
            },
        )) {
            deps.extend(inputs.globals.iter().chain(&inputs.calls).cloned());
        }
        for caller in &self.callers {
            if let Caller::Function(name) = caller {
                deps.insert(name.clone());
            }
        }
        deps
    }

    pub(super) fn reuse(&self, next: &Self, old: &FileInference, new: &mut FileInference) {
        for (prev, current) in self.functions.iter().zip(&next.functions) {
            prev.reuse(current, old, new);
        }
        // Literal expressions have no use, flow or diagnostic side effects.
        for (prev, &current) in self.literals.iter().zip(&next.literals) {
            if let Some(value) = old.type_of_expr.get(prev) {
                new.type_of_expr.insert(current, value.clone());
            }
        }
    }
}

impl Definition {
    fn reuse(&self, next: &Self, old: &FileInference, new: &mut FileInference) {
        if let Some(ty) = old.func_ret_ty.get(&self.stmt)
            && portable(ty)
        {
            new.func_ret_ty.insert(next.stmt, ty.clone());
        }
        for (prev, &current) in self.params.iter().zip(&next.params) {
            if let Some(ty) = old.type_of_param.get(prev)
                && portable(ty)
                && let Some(evidence) = old.param_evidence.get(prev)
                && evidence.all_types(portable)
            {
                new.type_of_param.insert(current, ty.clone());
                new.param_evidence.insert(current, evidence.clone());
            }
        }
    }
}

// Types such as providers, dictionaries and structs can contain arena IDs.
fn portable(ty: &Ty) -> bool {
    match ty.kind() {
        TyKind::Int(_)
        | TyKind::String(_)
        | TyKind::Bool(_)
        | TyKind::None
        | TyKind::Float
        | TyKind::Bytes
        | TyKind::Unknown
        | TyKind::Never => true,
        TyKind::List(item) | TyKind::Tuple(Tuple::Variable(item)) => portable(item),
        TyKind::Tuple(Tuple::Simple(items)) => items.iter().all(portable),
        TyKind::Union(items) => items.iter().all(portable),
        _ => false,
    }
}

pub(super) type Bodies = FxHashMap<Name, Body>;

/// Group references by the function behind each module alias. This is a
/// conservative dependency, not an extra source of parameter evidence.
pub(super) fn collect_callers(
    db: &dyn Db,
    file: File,
    m: &Module,
    aliases: &FxHashMap<Name, Alias>,
    bodies: &mut Bodies,
) {
    if !bodies.values().any(Body::has_params) {
        return;
    }
    let target = |name: &Name| {
        aliases
            .get(name)
            .map_or_else(|| name.clone(), |alias| alias.target.clone())
    };
    // Exclude the two names in each alias declaration. All uses through
    // the alias, including chains, still count toward the original function.
    let mut declarations = FxHashSet::default();
    if !aliases.is_empty() {
        for &stmt in &m.top_level {
            if let Stmt::Assign { lhs, rhs, .. } = m[stmt]
                && let Expr::Name { name } = &m[lhs]
                && aliases.contains_key(name)
            {
                declarations.extend([lhs, rhs]);
            }
        }
    }
    let mut mentions = FxHashMap::<Name, usize>::default();
    for (id, expr) in &m.exprs {
        if let Expr::Name { name } = expr
            && !declarations.contains(&id)
        {
            *mentions.entry(target(name)).or_default() += 1;
        }
    }
    let mut callers = FxHashMap::<Name, Vec<Caller>>::default();
    let mut defined = FxHashMap::<Name, usize>::default();
    for &stmt in &m.top_level {
        match &m[stmt] {
            Stmt::Def { func, .. } => {
                let owner = func.name(db);
                *defined.entry(owner.clone()).or_default() += 1;
                if let Some(body) = bodies.get(&owner) {
                    for name in body.inputs.calls.iter().chain(&body.inputs.globals) {
                        let name = target(name);
                        if bodies.get(&name).is_some_and(Body::has_params) {
                            callers
                                .entry(name)
                                .or_default()
                                .push(Caller::Function(owner.clone()));
                        }
                    }
                }
            }
            Stmt::Assign { rhs: expr, .. } | Stmt::Expr { expr } => {
                if let Expr::Call { callee, .. } = &m[*expr]
                    && let Expr::Name { name } = &m[*callee]
                    && let callee=target(name)
                    && bodies.get(&callee).is_some_and(Body::has_params)
                    && let Some(inputs) = Inputs::expression(m, *expr)
                    && inputs.calls.len() == 1
                    // A call moved across a rebinding can change evidence
                    // even if the statement and all assignments are identical.
                    && let Some(visible)=inputs.globals.iter().chain(&inputs.calls)
                        .map(|n|defined.get(n).copied()).collect::<Option<Vec<_>>>()
                    && let Some(ptr) = source_map(db, file).stmt_map_back.get(&stmt)
                {
                    let range = ptr.syntax_node_ptr().text_range();
                    if let Some(source) = file
                        .contents(db)
                        .get(usize::from(range.start())..usize::from(range.end()))
                    {
                        callers.entry(callee).or_default().push(Caller::Statement {
                            source: source.into(),
                            inputs,
                            visible,
                        });
                    }
                }
                if let Stmt::Assign { lhs, .. } = m[stmt]
                    && let Some(names) = constants::targets(m, lhs)
                {
                    for name in names {
                        *defined.entry(name).or_default() += 1;
                    }
                }
            }
            Stmt::Load { items, .. } => {
                for &item in items {
                    *defined.entry(import_names(&m[item]).0).or_default() += 1;
                }
            }
            _ => {}
        }
    }
    bodies.retain(|name, body| {
        if !body.has_params() {
            return true;
        }
        body.callers = callers.remove(name).unwrap_or_default();
        body.callers.len() == mentions.get(name).copied().unwrap_or_default()
    });
}
