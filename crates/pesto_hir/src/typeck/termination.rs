//! Prove non-returning calls without inferring the callee. Inferring a name
//! here walks back through all earlier calls in the same flow graph. During
//! loop convergence those walks cannot use the usual expression cache.

use either::Either;
use pesto_common::File;
use pesto_common::InFile;
use pesto_common::parse;
use pesto_syntax::ast::AssignOp;
use pesto_syntax::ast::AssignStmt;
use pesto_syntax::ast::AstNode;

use super::FileExprId;
use super::FileLoadStmt;
use super::FileParamId;
use super::Ty;
use super::TyContext;
use super::TyKind;
use super::resolve_builtin_type_ref;
use crate::Name;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::LoadItem;
use crate::def::Stmt;
use crate::def::StmtId;
use crate::def::resolver::Export;
use crate::def::resolver::Resolver;
use crate::def::scope::FunctionDef;
use crate::def::scope::ScopeDef;
use crate::module;
use crate::source_map;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Key {
    Call(FileExprId),
    // A recursive invocation of the same definition may bind different values.
    SpecializedCall(FileExprId),
    Definition(InFile<StmtId>),
}

const MAX_STEPS: usize = 256;
const MAX_DEPTH: usize = 32;

// The cache belongs to one InferenceContext, hence one revision and
// specialization. Unknown answers are local to this proof.
pub(super) fn returns_never(tcx: &mut TyContext<'_>, file: File, call: ExprId) -> bool {
    let mut proof = Proof {
        tcx,
        remaining: MAX_STEPS,
    };
    let id = FileExprId::new(file, call);
    let key = if proof.tcx.cx.specialized_params.is_empty() {
        Key::Call(id)
    } else {
        Key::SpecializedCall(id)
    };
    proof.check(key, 0) == Some(true)
}

struct Proof<'a, 'db> {
    tcx: &'a mut TyContext<'db>,
    remaining: usize,
}

#[derive(PartialEq, Eq)]
enum Exit {
    FallsThrough,
    CanReturn,
    Never,
}

impl Proof<'_, '_> {
    fn step(&mut self, depth: usize) -> Option<()> {
        self.tcx.unwind_if_cancelled();
        if self.remaining == 0 || depth >= MAX_DEPTH {
            return None;
        }
        self.remaining -= 1;
        Some(())
    }

    fn check(&mut self, key: Key, depth: usize) -> Option<bool> {
        let file = match key {
            Key::Call(id) | Key::SpecializedCall(id) => id.file,
            Key::Definition(stmt) => stmt.file,
        };
        if let Some(value) = self.tcx.cx.memo.file(file).termination.get(&key) {
            return Some(*value);
        }
        self.step(depth)?;
        if !self.tcx.cx.active_termination.insert(key) {
            return None;
        }
        let result = self.compute(key, depth);
        self.tcx.cx.active_termination.remove(&key);
        if let Some(value) = result {
            self.tcx
                .cx
                .memo
                .file_mut(file)
                .termination
                .insert(key, value);
        }
        result
    }

    fn compute(&mut self, key: Key, depth: usize) -> Option<bool> {
        match key {
            Key::Call(FileExprId { file, expr })
            | Key::SpecializedCall(FileExprId { file, expr }) => {
                let Expr::Call { callee, .. } = module(self.tcx.db, file)[expr] else {
                    return None;
                };
                self.callee(file, callee, depth)
            }
            Key::Definition(stmt) => {
                let Stmt::Def { stmts, .. } = &module(self.tcx.db, stmt.file)[stmt.value] else {
                    return None;
                };
                Some(self.block(stmt.file, stmts, depth)? == Exit::Never)
            }
        }
    }

    fn callee(&mut self, file: File, expr: ExprId, depth: usize) -> Option<bool> {
        self.step(depth)?;
        let db = self.tcx.db;
        let name = match &module(db, file)[expr] {
            Expr::Paren { expr } => return self.callee(file, *expr, depth + 1),
            Expr::Lambda { body, .. } => {
                return self.check(Key::Call(FileExprId::new(file, *body)), depth + 1);
            }
            Expr::Name { name } => name,
            _ => return None,
        };
        let resolver = Resolver::new_for_hir_execution_scope(db, file, expr);
        let def = if let Some((_, mut defs)) = resolver.resolve_name(name) {
            let symbol = defs.next()?;
            // A shadowed or reassigned name needs full flow analysis. Never
            // assume it denotes the builtin or an earlier definition.
            if defs.next().is_some() || symbol.scope > resolver.scope_for_hir_id(expr)? {
                return None;
            }
            symbol.def.clone()
        } else {
            resolver.resolve_name_in_prelude_or_builtins(name)?
        };
        self.definition(def, depth)
    }

    fn definition(&mut self, def: ScopeDef, depth: usize) -> Option<bool> {
        self.step(depth)?;
        let db = self.tcx.db;
        match def {
            ScopeDef::IntrinsicFunction(func) => Some(func.ret_ty(db) == Ty::never()),
            ScopeDef::BuiltinFunction(func) => {
                Some(resolve_builtin_type_ref(db, func.ret_type_ref(db)).0 == Ty::never())
            }
            ScopeDef::Function(FunctionDef::Def { func }) => {
                self.check(Key::Definition(func.def_stmt(db)), depth + 1)
            }
            ScopeDef::Function(FunctionDef::Lambda { body, .. }) => {
                self.check(Key::Call(FileExprId::new(body.file, body.value)), depth + 1)
            }
            // Only use the argument binding for this invocation. In particular,
            // do not consult inferred or provisional parameter types when
            // walking the body of another function.
            ScopeDef::Parameter(param) if depth == 0 => {
                let key = FileParamId::new(param.func.file(db), param.func.params(db)[param.index]);
                if !self.tcx.cx.specialized_params.contains(&key) {
                    return None;
                }
                let bound = match self
                    .tcx
                    .cx
                    .memo
                    .file(key.file)
                    .type_of_param
                    .get(&key.param)?
                    .kind()
                {
                    TyKind::Function(def) => ScopeDef::Function(def.clone()),
                    TyKind::BuiltinFunction(func) => ScopeDef::BuiltinFunction(*func),
                    TyKind::IntrinsicFunction(func, _) => ScopeDef::IntrinsicFunction(*func),
                    _ => return None,
                };
                self.definition(bound, depth + 1)
            }
            ScopeDef::LoadItem(item) => {
                let (LoadItem::Direct { name, load_stmt }
                | LoadItem::Aliased {
                    name, load_stmt, ..
                }) = &module(db, item.file)[item.load_item];
                let key = FileLoadStmt::new(item.file, *load_stmt);
                let loaded = match self.tcx.cx.memo.resolved_load_stmts.get(&key) {
                    Some(file) => (*file)?,
                    // External macros (for example generated package linkers)
                    // can call into hundreds of other repositories. A speculative
                    // control-flow proof must not load that graph. Normal analysis
                    // still resolves imports when a symbol is actually requested.
                    None if item.file.is_external(db) => return None,
                    None => self
                        .tcx
                        .load_module(item.file, load_stmt.module(db))
                        .ok()??,
                };
                let name = Name::from_str(name);
                let exported = Resolver::resolve_export_in_file(db, loaded, &name);
                if let Some(Export::Function(FunctionDef::Def { func })) = &exported {
                    self.tcx.record_function(item.file, loaded, name, *func);
                } else if matches!(exported, Some(Export::Variable(_))) {
                    self.tcx.record_variable(item.file, loaded, name);
                } else if matches!(exported, Some(Export::LoadItem(_))) {
                    self.tcx.record_reexport(item.file, loaded, name);
                } else {
                    self.tcx.depend_on_file(item.file, loaded);
                }
                self.definition(exported?.into(), depth + 1)
            }
            ScopeDef::Variable(var) => {
                let source = var.source?;
                // Exclude loop bindings, unpacking and augmented assignments.
                let ptr = source_map(db, var.file).expr_map_back.get(&var.expr)?;
                let target = ptr.to_node(&parse(db, var.file).syntax(db));
                let assignment = AssignStmt::cast(target.syntax().parent()?)?;
                if assignment.assign_op_info()?.1 != AssignOp::Normal {
                    return None;
                }
                self.callee(var.file, source, depth + 1)
            }
            _ => None,
        }
    }

    fn block(&mut self, file: File, stmts: &[StmtId], depth: usize) -> Option<Exit> {
        let body = module(self.tcx.db, file);
        let mut uncertain = false;
        for id in stmts {
            self.step(depth)?;
            match &body[*id] {
                Stmt::Return { expr } => {
                    if let Some(call) = expr
                        && matches!(body[*call], Expr::Call { .. })
                        && self.check(Key::Call(FileExprId::new(file, *call)), depth + 1)?
                    {
                        return Some(Exit::Never);
                    }
                    return Some(Exit::CanReturn);
                }
                Stmt::Expr { expr } if matches!(body[*expr], Expr::Call { .. }) => {
                    match self.check(Key::Call(FileExprId::new(file, *expr)), depth + 1) {
                        Some(true) => return Some(Exit::Never),
                        Some(false) => {}
                        // A callback might return. A later unconditional fail()
                        // still proves that the wrapper cannot return.
                        None => uncertain = true,
                    }
                }
                Stmt::If {
                    if_stmts,
                    elif_or_else_stmts,
                    ..
                } => {
                    let then = self.block(file, if_stmts, depth + 1)?;
                    let otherwise = match elif_or_else_stmts {
                        None => Exit::FallsThrough,
                        Some(Either::Left(id)) => self.block(file, &[*id], depth + 1)?,
                        Some(Either::Right(stmts)) => self.block(file, stmts, depth + 1)?,
                    };
                    if then == Exit::CanReturn || otherwise == Exit::CanReturn {
                        return Some(Exit::CanReturn);
                    }
                    if then == Exit::Never && otherwise == Exit::Never {
                        return Some(Exit::Never);
                    }
                }
                // A loop may execute zero times, or return from the function.
                Stmt::For { stmts, .. }
                    if self.block(file, stmts, depth + 1)? == Exit::CanReturn =>
                {
                    return Some(Exit::CanReturn);
                }
                Stmt::Break | Stmt::Continue => return None,
                _ => {}
            }
        }
        (!uncertain).then_some(Exit::FallsThrough)
    }
}
