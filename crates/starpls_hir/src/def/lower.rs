use either::Either;
use starpls_common::line_index;
use starpls_common::Diagnostic;
use starpls_common::Diagnostics;
use starpls_common::File;
use starpls_common::FileRange;
use starpls_common::Severity;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstPtr;
use starpls_syntax::ast::AstToken;
use starpls_syntax::ast::SyntaxNodePtr;
use starpls_syntax::ast::{self};
use starpls_syntax::SyntaxNode;
use starpls_syntax::SyntaxToken;
use starpls_syntax::TextRange;

use crate::def::Argument;
use crate::def::CompClause;
use crate::def::DictEntry;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::ExprPtr;
use crate::def::Function;
use crate::def::Literal;
use crate::def::LoadItem;
use crate::def::LoadItemId;
use crate::def::LoadItemPtr;
use crate::def::LoadStmt;
use crate::def::Module;
use crate::def::ModuleSourceMap;
use crate::def::Name;
use crate::def::Param;
use crate::def::ParamId;
use crate::def::ParamPtr;
use crate::def::Stmt;
use crate::def::StmtId;
use crate::def::StmtPtr;
use crate::typeck::FunctionTypeRef;
use crate::Db;
use crate::TypeRef;

pub(super) fn lower_module(
    db: &dyn Db,
    file: File,
    syntax: ast::Module,
) -> (Module, ModuleSourceMap) {
    let root = AstPtr::new(&syntax);
    LoweringContext {
        db,
        file,
        module: Default::default(),
        source_map: ModuleSourceMap {
            root,
            expr_map: Default::default(),
            expr_map_back: Default::default(),
            stmt_map: Default::default(),
            stmt_map_back: Default::default(),
            param_map: Default::default(),
            param_map_back: Default::default(),
            load_item_map: Default::default(),
            load_item_map_back: Default::default(),
        },
    }
    .lower(syntax)
}

struct LoweringContext<'a> {
    db: &'a dyn Db,
    file: File,
    module: Module,
    source_map: ModuleSourceMap,
}

impl<'a> LoweringContext<'a> {
    fn lower(mut self, syntax: ast::Module) -> (Module, ModuleSourceMap) {
        let line_index = line_index(self.db, self.file);
        self.module.type_ignore_comment_lines = syntax
            .type_ignore_comment_positions()
            .map(|pos| line_index.line_col(pos).line)
            .collect();

        let mut top_level = Vec::new();
        for statement in syntax.statements() {
            let stmt = self.lower_stmt(statement.clone());
            top_level.push(stmt);
            match &self.module.stmts[stmt] {
                Stmt::If { .. } => self.add_error_diagnostic(
                    "Starlark does not allow top-level if statements",
                    statement.syntax(),
                ),
                Stmt::For { .. } => self.add_error_diagnostic(
                    "Starlark does not allow top-level for statements",
                    statement.syntax(),
                ),
                _ => {}
            }
        }
        self.module.top_level = top_level.into_boxed_slice();
        (self.module, self.source_map)
    }

    fn lower_stmt(&mut self, stmt: ast::Statement) -> StmtId {
        let ptr = AstPtr::new(&stmt);
        let statement = match stmt {
            ast::Statement::Def(node) => {
                let name = self.lower_name_opt(node.name());
                let spec = self.lower_func_type_opt(node.spec());
                let doc = node.doc().and_then(|doc| doc.value());
                let params = self.lower_params_opt(
                    node.parameters(),
                    spec.as_ref().map(|spec| &spec.0[..]).unwrap_or(&[]),
                    &doc,
                );
                let ret_type_ref = node
                    .return_type_annotation()
                    .map(Self::lower_type)
                    .or_else(|| spec.map(|spec| spec.1));
                let stmts = self.lower_suite_opt(node.suite());
                let func = Function::new(
                    self.db,
                    self.file,
                    name,
                    ret_type_ref,
                    doc,
                    ptr.syntax_node_ptr(),
                    params,
                );
                let stmt = self.alloc_stmt(Stmt::Def { func, stmts }, ptr);
                for (i, param) in func.params(self.db).iter().enumerate() {
                    self.module.param_to_def_stmt.insert(*param, (stmt, i));
                }
                return stmt;
            }
            ast::Statement::If(stmt) => {
                let test = self.lower_expr_opt(stmt.test());
                let if_stmts = self.lower_suite_opt(stmt.if_suite());
                let mut elif_or_else_stmts = None;
                if let Some(elif_stmt) = stmt.elif_stmt() {
                    elif_or_else_stmts =
                        Some(Either::Left(self.lower_stmt(ast::Statement::If(elif_stmt))));
                } else if let Some(suite) = stmt.else_suite() {
                    elif_or_else_stmts = Some(Either::Right(self.lower_suite_opt(Some(suite))));
                }

                Stmt::If {
                    test,
                    if_stmts,
                    elif_or_else_stmts,
                }
            }
            ast::Statement::For(syntax) => {
                let iterable = self.lower_expr_opt(syntax.iterable());
                let targets = self.lower_loop_variables_opt(syntax.targets());
                let stmts = self.lower_suite_opt(syntax.suite());
                Stmt::For {
                    iterable,
                    targets,
                    stmts,
                }
            }
            ast::Statement::Return(syntax) => {
                let expr = self.lower_expr_maybe(syntax.expr());
                Stmt::Return { expr }
            }
            ast::Statement::Break(_) => Stmt::Break,
            ast::Statement::Continue(_) => Stmt::Continue,
            ast::Statement::Pass(_) => Stmt::Pass,
            ast::Statement::Assign(stmt) => {
                let lhs = self.lower_expr_opt(stmt.lhs());
                let rhs = self.lower_expr_opt(stmt.rhs());
                let op = stmt.assign_op_info().map(|info| info.1);
                let type_ref = stmt
                    .type_annotation()
                    .map(|ty| {
                        let range = ty.syntax().text_range();
                        (Self::lower_type(ty), range)
                    })
                    .or_else(|| self.lower_type_comment_opt(stmt.type_comment()));
                Stmt::Assign {
                    lhs,
                    rhs,
                    op,
                    type_ref,
                }
            }
            ast::Statement::Load(stmt) => {
                let ptr = SyntaxNodePtr::new(stmt.syntax());
                let module = self.lower_string_opt(stmt.module().and_then(|module| module.name()));
                let load_stmt = LoadStmt::new(self.db, module, ptr);
                let items = self.lower_load_items(load_stmt, stmt.items());
                Stmt::Load { load_stmt, items }
            }
            ast::Statement::Expr(stmt) => {
                let expr = self.lower_expr(stmt);
                Stmt::Expr { expr }
            }
        };
        self.alloc_stmt(statement, ptr)
    }

    fn lower_expr_opt(&mut self, syntax: Option<ast::Expression>) -> ExprId {
        match syntax {
            Some(syntax) => self.lower_expr(syntax),
            None => self.lower_expr_missing(),
        }
    }

    fn lower_expr_maybe(&mut self, syntax: Option<ast::Expression>) -> Option<ExprId> {
        syntax.map(|syntax| self.lower_expr(syntax))
    }

    fn lower_expr_missing(&mut self) -> ExprId {
        self.module.exprs.alloc(Expr::Missing)
    }

    fn lower_expr(&mut self, expr: ast::Expression) -> ExprId {
        let ptr = AstPtr::new(&expr);
        let expr = match expr {
            ast::Expression::Name(node) => {
                let name = self.lower_name_ref_opt(Some(node));
                Expr::Name { name }
            }
            ast::Expression::Literal(node) => {
                let literal = Literal::from_ast_literal(self.db, &node.kind());
                Expr::Literal { literal }
            }
            ast::Expression::If(node) => {
                let if_expr = self.lower_expr_opt(node.if_expr());
                let test = self.lower_expr_opt(node.test());
                let else_expr = self.lower_expr_opt(node.else_expr());
                Expr::If {
                    if_expr,
                    test,
                    else_expr,
                }
            }
            ast::Expression::Unary(node) => {
                let expr = self.lower_expr_opt(node.expr());
                let op = node.unary_op_info().map(|info| info.1);
                Expr::Unary { expr, op }
            }
            ast::Expression::Binary(node) => {
                let lhs = self.lower_expr_opt(node.lhs());
                let rhs = self.lower_expr_opt(node.rhs());
                let op = node.binary_op_info().map(|info| info.1);
                Expr::Binary { lhs, rhs, op }
            }
            ast::Expression::Lambda(node) => {
                let params = self.lower_params_opt(node.parameters(), &[], &None);
                let func = Function::new(
                    self.db,
                    self.file,
                    Name::new_inline("lambda"),
                    None,
                    None,
                    ptr.syntax_node_ptr(),
                    params,
                );
                let body = self.lower_expr_opt(node.body());
                let expr = self.alloc_expr(Expr::Lambda { func, body }, ptr);
                for param in func.params(self.db).iter() {
                    self.module.param_to_lambda_expr.insert(*param, expr);
                }
                return expr;
            }
            ast::Expression::List(node) => {
                let exprs = node
                    .elements()
                    .map(|element| self.lower_expr(element))
                    .collect::<Vec<_>>()
                    .into_boxed_slice();
                Expr::List { exprs }
            }
            ast::Expression::ListComp(node) => {
                let expr = self.lower_expr_opt(node.expr());
                let comp_clauses = self.lower_comp_clauses(node.comp_clauses());
                Expr::ListComp { expr, comp_clauses }
            }
            ast::Expression::Dict(node) => {
                let entries = self.lower_entries(node.entries());
                Expr::Dict { entries }
            }
            ast::Expression::DictComp(node) => {
                let entry = node
                    .entry()
                    .map(|entry| {
                        let key = self.lower_expr_opt(entry.key());
                        let value = self.lower_expr_opt(entry.value());
                        DictEntry { key, value }
                    })
                    .unwrap_or_else(|| {
                        let key = self.lower_expr_missing();
                        let value = self.lower_expr_missing();
                        DictEntry { key, value }
                    });
                let comp_clauses = self.lower_comp_clauses(node.comp_clauses());
                Expr::DictComp {
                    entry,
                    comp_clauses,
                }
            }
            ast::Expression::Tuple(node) => {
                let exprs = node
                    .elements()
                    .map(|element| self.lower_expr(element))
                    .collect::<Vec<_>>()
                    .into_boxed_slice();
                Expr::Tuple { exprs }
            }
            ast::Expression::Paren(node) => {
                let expr = self.lower_expr_opt(node.expr());
                Expr::Paren { expr }
            }
            ast::Expression::Dot(node) => {
                let field = self.lower_name_opt(node.field());
                let expr = self.lower_expr_opt(node.expr());
                Expr::Dot { expr, field }
            }
            ast::Expression::Call(node) => {
                let callee = self.lower_expr_opt(node.callee());
                let args = self.lower_args_opt(node.arguments());
                let impl_fn_name = args
                    .iter()
                    .find_map(|arg| match arg {
                        Argument::Keyword { name, expr } if name.as_str() == "implementation" => {
                            match &self.module.exprs[*expr] {
                                Expr::Name { name } => Some(name.clone()),
                                _ => None,
                            }
                        }
                        _ => None,
                    })
                    .or_else(|| {
                        if matches!(
                            &self.module.exprs[callee],
                            Expr::Name { name }
                                if matches!(
                                    name.as_str(),
                                    "rule"
                                        | "repository_rule"
                                        | "aspect"
                                        | "module_extension"
                                        | "subrule"
                                        | "macro"
                                        | "transition"
                                )
                        ) {
                            match args.first() {
                                Some(Argument::Simple { expr }) => {
                                    match &self.module.exprs[*expr] {
                                        Expr::Name { name } => Some(name.clone()),
                                        _ => None,
                                    }
                                }
                                _ => None,
                            }
                        } else {
                            None
                        }
                    });
                let expr = self.alloc_expr(Expr::Call { callee, args }, ptr);
                if let Some(name) = impl_fn_name {
                    self.module.call_expr_with_impl_fn.insert(name, expr);
                }
                return expr;
            }
            ast::Expression::Index(node) => {
                let lhs = self.lower_expr_opt(node.lhs());
                let index = self.lower_expr_opt(node.index());
                Expr::Index { lhs, index }
            }
            ast::Expression::Slice(node) => {
                let lhs = self.lower_expr_opt(node.expr());
                let start = self.lower_expr_maybe(node.start());
                let end = self.lower_expr_maybe(node.end());
                let step = self.lower_expr_maybe(node.step());
                Expr::Slice {
                    lhs,
                    start,
                    end,
                    step,
                }
            }
        };
        self.alloc_expr(expr, ptr)
    }

    fn lower_params_opt(
        &mut self,
        syntax: Option<ast::Parameters>,
        spec_type_refs: &[TypeRef],
        doc: &Option<Box<str>>,
    ) -> Box<[ParamId]> {
        let mut params = Vec::new();

        // Support Google/Stardoc-style parameter documentation, e.g.
        //
        // Args:
        //     x: The first argument
        //     y (string): The second argument,
        //         spanning multiple lines.
        let param_docs = doc.as_deref().map(parse_stardoc_args).unwrap_or_default();
        let find_doc = |name: &str| {
            param_docs
                .get(name)
                .map(|(ty, desc)| (ty.clone(), Some(desc.clone().into_boxed_str())))
                .unwrap_or((None, None))
        };

        let mut saw_star_arg = false;
        let mut saw_star_star_arg = false;
        let mut saw_default_param = false;
        let mut saw_names = vec![];
        let mut check_duplicate_param = |cx: &mut Self, name: &Name, syntax: &SyntaxNode| {
            if !name.is_missing() && saw_names.contains(name) {
                cx.add_error_diagnostic(&format!("Duplicate parameter {}", name.as_str()), syntax);
            } else {
                saw_names.push(name.clone());
            }
        };

        // Tracks the index of the current parameter's type in the function type comment,
        // if one is present. A bare "*" parameter has no corresponding entry in the type
        // comment and thus doesn't advance this index.
        let mut spec_index = 0;
        for param in syntax.iter().flat_map(|params| params.parameters()) {
            let ptr = AstPtr::new(&param);
            let is_bare_star =
                matches!(&param, ast::Parameter::ArgsList(param) if param.name().is_none());
            let type_ref = param
                .type_annotation()
                .map(Self::lower_type)
                .or_else(|| {
                    self.lower_type_comment_opt(param.type_comment())
                        .map(|res| res.0)
                })
                .or_else(|| {
                    if is_bare_star {
                        None
                    } else {
                        spec_type_refs.get(spec_index).cloned()
                    }
                });
            if !is_bare_star {
                spec_index += 1;
            }
            let param = match param {
                ast::Parameter::Simple(param) => {
                    let name = self.lower_name_opt(param.name());
                    let (doc_type_ref, doc) = find_doc(name.as_str());
                    let default = self.lower_expr_maybe(param.default());

                    check_duplicate_param(self, &name, param.syntax());
                    if saw_default_param && !saw_star_arg && default.is_none() {
                        self.add_error_diagnostic(
                            "Non-default parameter cannot follow default parameter",
                            param.syntax(),
                        );
                    }
                    if default.is_some() {
                        saw_default_param = true;
                    }
                    if saw_star_star_arg {
                        self.add_error_diagnostic(
                            "Parameter cannot follow \"**\" parameter",
                            param.syntax(),
                        );
                    }

                    Param::Simple {
                        name,
                        default,
                        type_ref,
                        doc_type_ref,
                        doc,
                    }
                }
                ast::Parameter::ArgsList(param) => {
                    let name = self.lower_name_opt(param.name());
                    let (doc_type_ref, doc) = find_doc(name.as_str());

                    check_duplicate_param(self, &name, param.syntax());
                    if saw_star_arg {
                        self.add_error_diagnostic(
                            "Only one \"*\" parameter is allowed",
                            param.syntax(),
                        );
                    }
                    if saw_star_star_arg {
                        self.add_error_diagnostic(
                            "Parameter cannot follow \"**\" parameter",
                            param.syntax(),
                        );
                    }
                    saw_star_arg = true;

                    Param::ArgsList {
                        name,
                        type_ref,
                        doc_type_ref,
                        doc,
                    }
                }
                ast::Parameter::KwargsDict(param) => {
                    let name = self.lower_name_opt(param.name());
                    let (doc_type_ref, doc) = find_doc(name.as_str());

                    check_duplicate_param(self, &name, param.syntax());
                    if saw_star_star_arg {
                        self.add_error_diagnostic(
                            "Only one \"**\" parameter is allowed",
                            param.syntax(),
                        );
                    }
                    saw_star_star_arg = true;

                    Param::KwargsDict {
                        name,
                        type_ref,
                        doc_type_ref,
                        doc,
                    }
                }
            };

            params.push(self.alloc_param(param, ptr));
        }
        params.into_boxed_slice()
    }

    fn lower_args_opt(&mut self, syntax: Option<ast::Arguments>) -> Box<[Argument]> {
        let args = syntax
            .iter()
            .flat_map(|arguments| arguments.arguments())
            .map(|argument| match argument {
                ast::Argument::Simple(arg) => {
                    let expr = self.lower_expr_opt(arg.expr());
                    Argument::Simple { expr }
                }
                ast::Argument::Keyword(arg) => {
                    let name = self.lower_name_opt(arg.name());
                    let expr = self.lower_expr_opt(arg.expr());
                    Argument::Keyword { name, expr }
                }
                ast::Argument::UnpackedList(arg) => {
                    let expr = self.lower_expr_opt(arg.expr());
                    Argument::UnpackedList { expr }
                }
                ast::Argument::UnpackedDict(arg) => {
                    let expr = self.lower_expr_opt(arg.expr());
                    Argument::UnpackedDict { expr }
                }
            })
            .collect::<Vec<_>>();
        args.into_boxed_slice()
    }

    fn lower_name_opt(&mut self, syntax: Option<ast::Name>) -> Name {
        syntax
            .and_then(|name| name.name())
            .as_ref()
            .map(|token| token.text())
            .map_or_else(Name::missing, Name::from_str)
    }

    fn lower_name_ref_opt(&mut self, syntax: Option<ast::NameRef>) -> Name {
        syntax
            .and_then(|name| name.name())
            .as_ref()
            .map(|token| token.text())
            .map_or_else(Name::missing, Name::from_str)
    }

    fn lower_suite_opt(&mut self, syntax: Option<ast::Suite>) -> Box<[StmtId]> {
        syntax
            .iter()
            .flat_map(|suite| suite.statements())
            .map(|statement| self.lower_stmt(statement))
            .collect::<Vec<_>>()
            .into_boxed_slice()
    }

    fn lower_comp_clauses(
        &mut self,
        comp_clauses: impl Iterator<Item = ast::CompClause>,
    ) -> Box<[CompClause]> {
        comp_clauses
            .map(|comp_clause| match comp_clause {
                ast::CompClause::For(comp_clause) => {
                    let iterable = self.lower_expr_opt(comp_clause.iterable());
                    let targets = self.lower_loop_variables_opt(comp_clause.targets());
                    CompClause::For { iterable, targets }
                }
                ast::CompClause::If(comp_clause) => {
                    let test = self.lower_expr_opt(comp_clause.test());
                    CompClause::If { test }
                }
            })
            .collect::<Vec<_>>()
            .into_boxed_slice()
    }

    fn lower_loop_variables_opt(
        &mut self,
        loop_variables: Option<ast::LoopVariables>,
    ) -> Box<[ExprId]> {
        loop_variables
            .iter()
            .flat_map(|loop_variables| loop_variables.exprs())
            .map(|expression| self.lower_expr(expression))
            .collect::<Vec<_>>()
            .into_boxed_slice()
    }

    fn lower_entries(&mut self, entries: impl Iterator<Item = ast::DictEntry>) -> Box<[DictEntry]> {
        entries
            .map(|entry| {
                let key = self.lower_expr_opt(entry.key());
                let value = self.lower_expr_opt(entry.value());
                DictEntry { key, value }
            })
            .collect::<Vec<_>>()
            .into_boxed_slice()
    }

    fn lower_load_items(
        &mut self,
        load_stmt: LoadStmt,
        load_items: impl Iterator<Item = ast::LoadItem>,
    ) -> Box<[LoadItemId]> {
        load_items
            .map(|load_item| {
                let ptr = AstPtr::new(&load_item);
                let load_item = match load_item {
                    ast::LoadItem::Direct(item) => LoadItem::Direct {
                        name: self.lower_string_opt(item.name()),
                        load_stmt,
                    },
                    ast::LoadItem::Aliased(item) => {
                        let alias = self.lower_name_opt(item.alias());
                        LoadItem::Aliased {
                            alias,
                            name: self.lower_string_opt(item.name()),
                            load_stmt,
                        }
                    }
                };
                self.alloc_load_item(load_item, ptr)
            })
            .collect::<Vec<_>>()
            .into_boxed_slice()
    }

    fn lower_string_opt(&self, syntax: Option<SyntaxToken>) -> Box<str> {
        syntax
            .and_then(ast::String::cast)
            .and_then(|name| name.value())
            .unwrap_or_else(|| String::new().into_boxed_str())
    }

    fn lower_type_comment_opt(
        &self,
        node: Option<ast::TypeComment>,
    ) -> Option<(TypeRef, TextRange)> {
        node.map(|node| {
            let range = node.syntax().text_range();
            (self.lower_type_comment(node), range)
        })
    }

    fn lower_type_comment(&self, node: ast::TypeComment) -> TypeRef {
        node.type_()
            .map(Self::lower_type)
            .unwrap_or_else(|| TypeRef::Unknown)
    }

    fn lower_func_type_opt(&self, node: Option<ast::FunctionType>) -> Option<FunctionTypeRef> {
        node.map(|func_type| {
            let params = match func_type.parameter_types() {
                Some(params) => params
                    .types()
                    .map(|param| self.lower_type_opt(param.type_()))
                    .collect(),
                None => vec![],
            };
            let ret_type_ref = func_type
                .ret_type()
                .map(Self::lower_type)
                .unwrap_or(TypeRef::Unknown);
            FunctionTypeRef(params, ret_type_ref)
        })
    }

    fn lower_type(node: ast::Type) -> TypeRef {
        match node {
            ast::Type::PathType(node) => {
                let segments = node
                    .segments()
                    .flat_map(|segment| segment.value())
                    .map(|token| Name::from_str(token.text()))
                    .collect();
                Some(TypeRef::Path(
                    segments,
                    node.generic_arguments().map(|args| {
                        let args = args.types().map(Self::lower_type);
                        args.collect::<Vec<_>>().into_boxed_slice()
                    }),
                ))
            }
            ast::Type::UnionType(node) => {
                Some(TypeRef::Union(node.types().map(Self::lower_type).collect()))
            }
            ast::Type::NoneType(_) => Some(TypeRef::Name(Name::new_inline("None"), None)),
            ast::Type::EllipsisType(_) => Some(TypeRef::Ellipsis),
        }
        .unwrap_or_else(|| TypeRef::Unknown)
    }

    fn lower_type_opt(&self, node: Option<ast::Type>) -> TypeRef {
        node.map(Self::lower_type).unwrap_or(TypeRef::Unknown)
    }

    fn alloc_stmt(&mut self, stmt: Stmt, ptr: StmtPtr) -> StmtId {
        let id = self.module.stmts.alloc(stmt);
        self.source_map.stmt_map.insert(ptr.clone(), id);
        self.source_map.stmt_map_back.insert(id, ptr);
        id
    }

    fn alloc_expr(&mut self, expr: Expr, ptr: ExprPtr) -> ExprId {
        let id = self.module.exprs.alloc(expr);
        self.source_map.expr_map.insert(ptr.clone(), id);
        self.source_map.expr_map_back.insert(id, ptr);
        id
    }

    fn alloc_param(&mut self, param: Param, ptr: ParamPtr) -> ParamId {
        let id = self.module.params.alloc(param);
        self.source_map.param_map.insert(ptr.clone(), id);
        self.source_map.param_map_back.insert(id, ptr.clone());
        id
    }

    fn alloc_load_item(&mut self, load_item: LoadItem, ptr: LoadItemPtr) -> LoadItemId {
        let id = self.module.load_items.alloc(load_item);
        self.source_map.load_item_map.insert(ptr.clone(), id);
        self.source_map.load_item_map_back.insert(id, ptr.clone());
        id
    }

    fn add_error_diagnostic(&self, message: &str, syntax: &SyntaxNode) {
        Diagnostics::push(
            self.db,
            Diagnostic {
                message: message.into(),
                severity: Severity::Error,
                range: FileRange {
                    file_id: self.file.id(self.db),
                    range: syntax.text_range(),
                },
                tags: None,
            },
        );
    }
}

fn is_stardoc_section_header(line: &str) -> bool {
    matches!(
        line.trim(),
        "Args:"
            | "Arguments:"
            | "Attributes:"
            | "Returns:"
            | "Raises:"
            | "Examples:"
            | "Deprecated:"
    )
}

fn parse_stardoc_param_line(trimmed: &str) -> Option<(&str, Option<&str>, &str)> {
    let cleaned = trimmed.trim_start_matches('*');
    let (head, desc) = cleaned.split_once(':')?;
    let head = head.trim();
    let (name, type_text) = if let Some((n, rest)) = head.split_once('(') {
        let rest = rest.trim_end();
        let ty = rest.strip_suffix(')')?;
        (n.trim(), Some(ty.trim()))
    } else {
        (head, None)
    };
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some((name, type_text, desc.trim()))
}

fn split_top_level<'a>(s: &'a str, sep: &str) -> Vec<&'a str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let bytes = s.as_bytes();
    let sep_bytes = sep.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => depth += 1,
            b']' => depth = depth.saturating_sub(1),
            _ if depth == 0 && bytes[i..].starts_with(sep_bytes) => {
                parts.push(&s[start..i]);
                i += sep_bytes.len();
                start = i;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(&s[start..]);
    parts
}

fn map_stardoc_type_alias(name: &str) -> &str {
    match name {
        "str" | "string" | "String" => "string",
        "int" | "Int" | "integer" => "int",
        "bool" | "Bool" | "boolean" => "bool",
        "float" | "Float" => "float",
        "None" | "NoneType" => "None",
        "list" | "List" => "list",
        "dict" | "Dict" => "dict",
        "tuple" | "Tuple" => "tuple",
        "Iterable" | "iterable" => "Iterable",
        "Sequence" | "sequence" => "Sequence",
        "Label" | "label" => "Label",
        "File" => "File",
        "Target" => "Target",
        "depset" | "Depset" => "depset",
        "struct" | "Struct" => "struct",
        "Any" | "any" => "Any",
        other => other,
    }
}

fn is_valid_type_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn parse_stardoc_type_ref(raw: &str) -> Option<TypeRef> {
    let mut s = raw.trim();
    if s.is_empty() {
        return None;
    }

    // Strip trailing ", optional" or "optional" (case-insensitive).
    let lower = s.to_ascii_lowercase();
    let stripped_len = if let Some(prefix) = lower.strip_suffix(", optional") {
        Some(prefix.len())
    } else {
        lower.strip_suffix(" optional").map(|prefix| prefix.len())
    };
    if let Some(len) = stripped_len {
        s = s[..len].trim();
        if s.is_empty() {
            return None;
        }
    }

    // Split top-level `|` unions.
    let pipe_parts = split_top_level(s, "|");
    if pipe_parts.len() > 1 {
        let mut refs = Vec::with_capacity(pipe_parts.len());
        for part in pipe_parts {
            refs.push(parse_stardoc_type_ref(part)?);
        }
        return Some(TypeRef::Union(refs));
    }

    // Split top-level ` or ` unions.
    let or_parts = split_top_level(s, " or ");
    if or_parts.len() > 1 {
        let mut refs = Vec::with_capacity(or_parts.len());
        for part in or_parts {
            refs.push(parse_stardoc_type_ref(part)?);
        }
        return Some(TypeRef::Union(refs));
    }

    // Handle `list of T` / `List of T` and `dict of K to V` / `Dict of K to V`.
    if let Some(rest) = s
        .strip_prefix("list of ")
        .or_else(|| s.strip_prefix("List of "))
    {
        let elem = parse_stardoc_type_ref(rest)?;
        return Some(TypeRef::Name(
            Name::new_inline("list"),
            Some(vec![elem].into_boxed_slice()),
        ));
    }
    if let Some(rest) = s
        .strip_prefix("dict of ")
        .or_else(|| s.strip_prefix("Dict of "))
    {
        if let Some((k, v)) = rest.split_once(" to ") {
            let key_ty = parse_stardoc_type_ref(k)?;
            let val_ty = parse_stardoc_type_ref(v)?;
            return Some(TypeRef::Name(
                Name::new_inline("dict"),
                Some(vec![key_ty, val_ty].into_boxed_slice()),
            ));
        }
    }

    // Handle generic syntax `Name[Arg1, ...]`.
    if let Some(bracket_idx) = s.find('[') {
        if !s.ends_with(']') {
            return None;
        }
        let head = s[..bracket_idx].trim();
        let inner = &s[bracket_idx + 1..s.len() - 1];
        if !is_valid_type_ident(head) {
            return None;
        }
        let arg_parts = split_top_level(inner, ",");
        let mut args = Vec::with_capacity(arg_parts.len());
        for part in arg_parts {
            let part = part.trim();
            if part == "..." {
                args.push(TypeRef::Ellipsis);
            } else {
                args.push(parse_stardoc_type_ref(part)?);
            }
        }
        if head == "Optional" && args.len() == 1 {
            return Some(TypeRef::Union(vec![
                args.into_iter().next().unwrap(),
                TypeRef::Name(Name::new_inline("None"), None),
            ]));
        }
        let mapped = map_stardoc_type_alias(head);
        return Some(TypeRef::Path(
            smallvec::smallvec![Name::from_str(mapped)],
            Some(args.into_boxed_slice()),
        ));
    }

    if !is_valid_type_ident(s) {
        return None;
    }

    let mapped = map_stardoc_type_alias(s);
    Some(TypeRef::Path(
        smallvec::smallvec![Name::from_str(mapped)],
        None,
    ))
}

fn parse_stardoc_args(doc: &str) -> rustc_hash::FxHashMap<String, (Option<TypeRef>, String)> {
    let mut map: rustc_hash::FxHashMap<String, (Option<TypeRef>, String)> =
        rustc_hash::FxHashMap::default();
    let mut in_args_section = false;
    let mut saw_args_header = false;
    let mut current_param: Option<String> = None;
    let mut current_indent: usize = 0;

    for raw_line in doc.lines() {
        let trimmed = raw_line.trim();
        let indent = raw_line.chars().take_while(|c| c.is_whitespace()).count();

        if trimmed.is_empty() {
            if let Some(ref name) = current_param {
                if let Some((_, entry)) = map.get_mut(name) {
                    if !entry.is_empty() && !entry.ends_with('\n') {
                        entry.push('\n');
                    }
                }
            }
            continue;
        }

        if is_stardoc_section_header(trimmed) {
            current_param = None;
            if matches!(trimmed, "Args:" | "Arguments:" | "Attributes:") {
                in_args_section = true;
                saw_args_header = true;
            } else {
                in_args_section = false;
            }
            continue;
        }

        if in_args_section || !saw_args_header {
            if let Some((name, type_text, desc)) = parse_stardoc_param_line(trimmed) {
                let parsed_ty = type_text.and_then(parse_stardoc_type_ref);
                if !in_args_section {
                    // Outside explicit Args:, keep simple single-line fallback compatible.
                    map.entry(name.to_string())
                        .or_insert_with(|| (parsed_ty, desc.to_string()));
                    current_param = None;
                } else {
                    map.insert(name.to_string(), (parsed_ty, desc.to_string()));
                    current_param = Some(name.to_string());
                    current_indent = indent;
                }
                continue;
            }
        }

        if in_args_section {
            if let Some(ref name) = current_param {
                if indent > current_indent {
                    if let Some((_, entry)) = map.get_mut(name) {
                        if !entry.is_empty() && !entry.ends_with('\n') && !entry.ends_with(' ') {
                            entry.push(' ');
                        }
                        entry.push_str(trimmed);
                    }
                } else {
                    current_param = None;
                }
            }
        }
    }

    for (_, v) in map.values_mut() {
        let trimmed = v.trim().to_string();
        *v = trimmed;
    }

    map
}
