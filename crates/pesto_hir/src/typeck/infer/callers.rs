//! Discover same-file calls for both named parameters and **kwargs. This walk
//! resolves names only. Consumers collect expression IDs before inferring types.

use either::Either;
use pesto_common::File;
use pesto_common::InFile;

use crate::Db;
use crate::Name;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::Module;
use crate::def::Stmt;
use crate::def::StmtId;
use crate::def::resolver::Resolver;
use crate::def::scope::FunctionDef;
use crate::def::scope::ScopeDef;
use crate::def::scope::ScopeHirId;
use crate::typeck::TyContext;

impl TyContext<'_> {
    pub(super) fn for_each_caller(
        &self,
        file: File,
        module: &Module,
        definition: StmtId,
        mut visit: impl FnMut(&[Argument]),
    ) {
        let Stmt::Def { func, .. } = &module[definition] else {
            return;
        };
        let name = func.name(self.db);
        if name.is_missing() {
            return;
        }
        CallerSearch {
            db: self.db,
            module,
            definition: InFile {
                file,
                value: definition,
            },
            name,
            visit: &mut visit,
        }
        .statements(&module.top_level);
    }
}

struct CallerSearch<'a> {
    db: &'a dyn Db,
    module: &'a Module,
    definition: InFile<StmtId>,
    name: Name,
    visit: &'a mut dyn FnMut(&[Argument]),
}

impl CallerSearch<'_> {
    fn statements(&mut self, stmts: &[StmtId]) {
        for &stmt in stmts {
            // Recursive calls cannot provide independent evidence.
            if stmt == self.definition.value {
                continue;
            }
            match &self.module[stmt] {
                Stmt::Def { stmts, .. } => self.statements(stmts),
                Stmt::If {
                    test,
                    if_stmts,
                    elif_or_else_stmts,
                } => {
                    self.expression(*test);
                    self.statements(if_stmts);
                    match elif_or_else_stmts {
                        Some(Either::Left(elif)) => self.statements(&[*elif]),
                        Some(Either::Right(otherwise)) => self.statements(otherwise),
                        None => {}
                    }
                }
                Stmt::For {
                    iterable, stmts, ..
                } => {
                    self.expression(*iterable);
                    self.statements(stmts);
                }
                Stmt::Assign { rhs: expr, .. }
                | Stmt::Expr { expr }
                | Stmt::Return { expr: Some(expr) } => self.expression(*expr),
                _ => {}
            }
        }
    }

    fn expression(&mut self, expr: ExprId) {
        if let Expr::Call { callee, args } = &self.module[expr]
            && let Expr::Name { name } = &self.module[*callee]
            && name == &self.name
            && self.resolves_to_definition(*callee)
        {
            (self.visit)(args);
        }
        self.module[expr].walk_child_exprs(|child| self.expression(child));
    }

    fn resolves_to_definition(&self, callee: ExprId) -> bool {
        let scope = ScopeHirId::Expr(callee);
        let resolver = Resolver::new_for_hir_execution_scope(self.db, self.definition.file, scope);
        let current = resolver.scope_for_hir_id(scope);
        let Some((_, mut defs)) = resolver.resolve_name(&self.name) else {
            return false;
        };
        // A nearer binding shadows the function even if it is not callable.
        let visible = defs.find(|def| current.is_none_or(|s| def.scope <= s));
        matches!(
            visible.map(|def| def.def),
            Some(ScopeDef::Function(FunctionDef::Def { func })) if func.def_stmt(self.db) == self.definition
        )
    }
}
