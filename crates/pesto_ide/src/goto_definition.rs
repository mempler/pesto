use pesto_common::Db;
use pesto_common::File;
use pesto_common::InFile;
use pesto_hir::LoadItem;
use pesto_hir::Name;
use pesto_hir::ScopeDef;
use pesto_hir::Semantics;
use pesto_syntax::SyntaxToken;
use pesto_syntax::T;
use pesto_syntax::TextRange;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_syntax::match_ast;

use crate::Database;
use crate::FilePosition;
use crate::LocationLink;
use crate::ResolvedPath;
use crate::TextSize;
use crate::util::pick_best_token;

struct GotoDefinitionHandler<'a> {
    db: &'a Database,
    sema: Semantics<'a>,
    file: File,
    token: SyntaxToken,
    skip_re_exports: bool,
}

impl<'a> GotoDefinitionHandler<'a> {
    fn new(
        db: &'a Database,
        FilePosition { file_id, pos }: FilePosition,
        skip_re_exports: bool,
    ) -> Option<Self> {
        let sema = Semantics::new(db);
        let file = db.get_file(file_id)?;
        if !file.api_context(db).is_starlark() {
            return None;
        }
        let parse = sema.parse(file);
        let token = pick_best_token(parse.syntax(db).token_at_offset(pos), |kind| match kind {
            T![ident] => 2,
            T!['('] | T![')'] | T!['['] | T![']'] | T!['{'] | T!['}'] => 0,
            kind if kind.is_trivia_token() => 0,
            _ => 1,
        })?;

        Some(Self {
            db,
            sema,
            file,
            token,
            skip_re_exports,
        })
    }

    fn handle_goto_definition(&self) -> Option<Vec<LocationLink>> {
        let parent = self.token.parent()?;

        match_ast! {
            match parent {
                ast::NameRef(name_ref) => self.handle_name_ref(name_ref, self.skip_re_exports),
                ast::Name(name) => {
                    let parent = name.syntax().parent()?;
                    match_ast! {
                        match parent {
                            ast::DotExpr(dot_expr) => self.handle_dot_expr(dot_expr),
                            ast::KeywordArgument(arg) => self.handle_keyword_argument(arg),
                            _ => None
                        }
                    }
                },
                ast::PathSegment(segment) => self.handle_path_segment(segment),
                ast::LoadModule(load_module) => self.handle_load_module(load_module),
                ast::LoadItem(load_item) => self.handle_load_item(load_item, self.skip_re_exports),
                ast::LiteralExpr(lit) => self.handle_literal_expr(lit),
                _ => None
            }
        }
    }

    fn handle_name_ref(
        &self,
        name_ref: ast::NameRef,
        skip_re_exports: bool,
    ) -> Option<Vec<LocationLink>> {
        let name = Name::from_ast_name_ref(name_ref.clone());
        let scope = self.sema.scope_for_expr(
            self.file,
            &ast::Expression::cast(name_ref.syntax().clone())?,
        )?;
        let mut out = Vec::new();
        for def in scope.resolve_name(&name) {
            match def {
                ScopeDef::LoadItem(load_item) => {
                    let loc = if skip_re_exports {
                        self.try_resolve_re_export(&load_item)
                    } else {
                        let def = self.sema.def_for_load_item(&load_item)?;
                        self.def_to_location_link(def)
                    };
                    if let Some(loc) = loc {
                        out.push(loc);
                    }
                }
                other => {
                    if let Some(loc) = self.def_to_location_link(other.clone()) {
                        out.push(loc);
                    } else if let Some(target) =
                        other.builtin_target(self.db, self.file, name.as_str())
                        && let Some(locs) = crate::builtin_stubs::resolve_builtin_target(
                            self.db,
                            target,
                            Some(self.token.text_range()),
                        )
                    {
                        out.extend(locs);
                    }
                }
            }
        }
        Some(out)
    }

    // Re-exporting symbols is a common pattern in Starlark, but the default
    // behavior in this scenario isn't ideal from a UX perspective - the user
    // might need to issue multiple "Go to Definition" commands to get to
    // the actual definition of a re-exported symbol.
    fn try_resolve_re_export(&self, load_item: &LoadItem) -> Option<LocationLink> {
        let def = self.sema.def_for_load_item(load_item)?;
        self.try_resolve_assign_from_load_item(&def)
            .and_then(|load_item| self.try_resolve_re_export(&load_item))
            .or_else(|| self.def_to_location_link(def))
    }

    fn try_resolve_assign_from_load_item(&self, def: &ScopeDef) -> Option<LoadItem> {
        let InFile { file, value: ptr } = def.syntax_node_ptr(self.sema.db)?;
        let syntax = ptr.try_to_node(&self.sema.parse(file).syntax(self.sema.db))?;
        if !ast::NameRef::can_cast(syntax.kind()) {
            return None;
        }
        let assign_stmt = ast::AssignStmt::cast(syntax.parent()?)?;
        let ast::Expression::Name(name_ref) = assign_stmt.rhs()? else {
            return None;
        };
        let name = Name::from_ast_name_ref(name_ref.clone());
        let scope = self
            .sema
            .scope_for_expr(file, &ast::Expression::cast(name_ref.syntax().clone())?)?;
        scope
            .resolve_name(&name)
            .into_iter()
            .find_map(|def| match def {
                ScopeDef::LoadItem(load_item) => Some(load_item),
                _ => None,
            })
    }

    fn handle_dot_expr(&self, dot_expr: ast::DotExpr) -> Option<Vec<LocationLink>> {
        let ty = self.sema.type_of_expr(self.file, &dot_expr.expr()?)?;

        if let Some(strukt) = ty.try_as_inline_struct() {
            // Check for struct field definition.
            let struct_call_expr = strukt.call_expr(self.sema.db)?;
            struct_call_expr
                .value
                .arguments()
                .into_iter()
                .flat_map(|args| args.arguments())
                .find_map(|arg| match arg {
                    ast::Argument::Keyword(kwarg) => {
                        let name = kwarg.name()?;
                        (name.name()?.text() == self.token.text()).then(|| {
                            let range = name.syntax().text_range();
                            vec![LocationLink::Local {
                                origin_selection_range: Some(self.token.text_range()),
                                target_range: range,
                                target_selection_range: range,
                                target_file_id: struct_call_expr.file.id(self.sema.db),
                            }]
                        })
                    }
                    _ => None,
                })
        } else if let Some(provider_fields) = ty.provider_fields_source(self.sema.db) {
            // Check for provider field definition. This only handles the case where the provider
            // fields are specified in a dictionary literal.
            self.find_name_in_dict_expr(provider_fields)
        } else if let Some(tags_dict) = ty.module_extension_tags_source(self.sema.db) {
            self.find_name_in_dict_expr(tags_dict)
        } else {
            if let Some(InFile { file, value: ptr }) =
                ty.rule_attr_source(self.db, self.token.text())
            {
                let range = ptr.text_range();
                return Some(vec![LocationLink::Local {
                    origin_selection_range: Some(self.token.text_range()),
                    target_range: range,
                    target_selection_range: range,
                    target_file_id: file.id(self.db),
                }]);
            }
            if let Some(attrs_dict) = ty.rule_attrs_source(self.db)
                && let Some(locs) = self.find_name_in_dict_expr(attrs_dict)
            {
                return Some(locs);
            }
            if let Some(ast::Expression::Dot(inner_dot)) = dot_expr.expr()
                && inner_dot.field().and_then(|f| f.name()).is_some_and(|n| {
                    matches!(n.text(), "file" | "files" | "executable" | "outputs")
                })
                && let Some(ctx_expr) = inner_dot.expr()
                && let Some(ctx_ty) = self.sema.type_of_expr(self.file, &ctx_expr)
                && let Some(InFile { file, value: ptr }) =
                    ctx_ty.ctx_rule_attr_source(self.db, self.token.text())
            {
                let range = ptr.text_range();
                return Some(vec![LocationLink::Local {
                    origin_selection_range: Some(self.token.text_range()),
                    target_range: range,
                    target_selection_range: range,
                    target_file_id: file.id(self.db),
                }]);
            }
            let target = ty.builtin_member_target(self.db, self.token.text())?;
            crate::builtin_stubs::resolve_builtin_target(
                self.db,
                target,
                Some(self.token.text_range()),
            )
        }
    }

    fn handle_keyword_argument(&self, arg: ast::KeywordArgument) -> Option<Vec<LocationLink>> {
        let call_expr = arg
            .syntax()
            .parent()
            .and_then(ast::Arguments::cast)
            .and_then(|args| args.syntax().parent())
            .and_then(ast::CallExpr::cast)?;
        let callable = self.sema.resolve_call_expr(self.file, &call_expr)?;

        let arg_name = arg.name().and_then(|name| name.name());
        let arg_name_text = arg_name.as_ref().map(SyntaxToken::text);

        let params = callable.params(self.sema.db);
        if let Some((param, _)) = params
            .iter()
            .find(|(param, _)| param.name(self.sema.db).as_ref().map(Name::as_str) == arg_name_text)
        {
            if let Some(InFile { file, value: ptr }) = param.syntax_node_ptr(self.sema.db) {
                let range = ptr.text_range();
                return Some(vec![LocationLink::Local {
                    origin_selection_range: Some(self.token.text_range()),
                    target_range: range,
                    target_selection_range: range,
                    target_file_id: file.id(self.sema.db),
                }]);
            }

            if let Some(attrs_expr) = callable.rule_attrs_source(self.sema.db)
                && let Some(locs) = self.find_name_in_dict_expr(attrs_expr)
            {
                return Some(locs);
            }

            if let Some(fields_expr) = callable.provider_fields_source(self.sema.db)
                && let Some(locs) = self.find_name_in_dict_expr(fields_expr)
            {
                return Some(locs);
            }

            if let Some(target) = param.builtin_target(self.db, self.file) {
                return crate::builtin_stubs::resolve_builtin_target(
                    self.db,
                    target,
                    Some(self.token.text_range()),
                );
            }
            return None;
        }

        // Fall back to rule/macro/tag attrs or provider fields dicts (e.g. when a dict entry's
        // value inferred as `Unknown`).
        if let Some(attrs_expr) = callable.rule_attrs_source(self.sema.db)
            && let Some(locs) = self.find_name_in_dict_expr(attrs_expr)
        {
            return Some(locs);
        }
        if let Some(fields_expr) = callable.provider_fields_source(self.sema.db)
            && let Some(locs) = self.find_name_in_dict_expr(fields_expr)
        {
            return Some(locs);
        }

        // Check forwarded **kwargs parameters.
        if let Some((param, _)) = callable
            .forwarded_kwargs_params(self.sema.db)
            .into_iter()
            .find(|(param, _)| param.name(self.sema.db).as_ref().map(Name::as_str) == arg_name_text)
        {
            if let Some(InFile { file, value: ptr }) = param.syntax_node_ptr(self.sema.db) {
                let range = ptr.text_range();
                return Some(vec![LocationLink::Local {
                    origin_selection_range: Some(self.token.text_range()),
                    target_range: range,
                    target_selection_range: range,
                    target_file_id: file.id(self.sema.db),
                }]);
            }

            for attrs_expr in callable.forwarded_rule_attrs_sources(self.sema.db) {
                if let Some(locs) = self.find_name_in_dict_expr(attrs_expr) {
                    return Some(locs);
                }
            }

            if let Some(target) = param.builtin_target(self.db, self.file) {
                return crate::builtin_stubs::resolve_builtin_target(
                    self.db,
                    target,
                    Some(self.token.text_range()),
                );
            }
        }

        // Check forwarded rule/macro/tag attribute dictionaries.
        for attrs_expr in callable.forwarded_rule_attrs_sources(self.sema.db) {
            if let Some(locs) = self.find_name_in_dict_expr(attrs_expr) {
                return Some(locs);
            }
        }

        // Fallback to the callable's own **kwargs parameter.
        let (kw_param, _) = params
            .iter()
            .find(|(param, _)| param.is_kwargs_dict(self.sema.db))?;
        let InFile { file, value: ptr } = kw_param.syntax_node_ptr(self.sema.db)?;
        let range = ptr.text_range();
        Some(vec![LocationLink::Local {
            origin_selection_range: Some(self.token.text_range()),
            target_range: range,
            target_selection_range: range,
            target_file_id: file.id(self.sema.db),
        }])
    }

    fn handle_path_segment(&self, segment: ast::PathSegment) -> Option<Vec<LocationLink>> {
        let path_ty = ast::PathType::cast(segment.syntax().parent()?)?;
        if let Some(ty) = self.sema.resolve_path_type(self.file, &path_ty) {
            if let Some(source) = ty.definition_source(self.db) {
                let target_root = self.sema.parse(source.file).syntax(self.db);
                let range = source
                    .value
                    .try_to_node(&target_root)
                    .map_or_else(|| source.value.text_range(), |n| n.text_range());
                return Some(vec![LocationLink::Local {
                    origin_selection_range: Some(self.token.text_range()),
                    target_range: range,
                    target_selection_range: range,
                    target_file_id: source.file.id(self.db),
                }]);
            }
            if let Some(target) = ty.builtin_type_target(self.db) {
                return crate::builtin_stubs::resolve_builtin_target(
                    self.db,
                    target,
                    Some(self.token.text_range()),
                );
            }
        }
        let target = self
            .sema
            .resolve_builtin_type_or_provider_target(self.token.text())?;
        crate::builtin_stubs::resolve_builtin_target(self.db, target, Some(self.token.text_range()))
    }

    fn handle_load_module(&self, load_module: ast::LoadModule) -> Option<Vec<LocationLink>> {
        let load_stmt = ast::LoadStmt::cast(load_module.syntax().parent()?)?;
        let file = self.sema.resolve_load_stmt(self.file, &load_stmt)?;
        Some(vec![LocationLink::Local {
            origin_selection_range: Some(self.token.text_range()),
            target_range: Default::default(),
            target_selection_range: Default::default(),
            target_file_id: file.id(self.sema.db),
        }])
    }

    fn handle_load_item(
        &self,
        load_item: ast::LoadItem,
        skip_re_exports: bool,
    ) -> Option<Vec<LocationLink>> {
        let load_item = self.sema.resolve_load_item(self.file, &load_item)?;
        if skip_re_exports {
            self.try_resolve_re_export(&load_item)
        } else {
            let def = self.sema.def_for_load_item(&load_item)?;
            self.def_to_location_link(def)
        }
        .map(|loc| vec![loc])
    }

    fn handle_literal_expr(&self, lit: ast::LiteralExpr) -> Option<Vec<LocationLink>> {
        let ast::LiteralKind::String(s) = lit.kind() else {
            return None;
        };
        let value = s.value()?;

        if let Some(locs) = self.try_goto_use_extension_or_repo_rule_symbol(&lit, &value) {
            return Some(locs);
        }

        if let Some(locs) = self.try_goto_use_repo(&lit) {
            return Some(locs);
        }

        if let Some(locs) = self.try_goto_bazel_dep(&lit) {
            return Some(locs);
        }

        let resolved_path = self
            .sema
            .db
            .resolve_path(&value, self.file.id(self.sema.db))
            .ok()??;

        match resolved_path {
            ResolvedPath::Source { path } => path.try_exists().ok()?.then(|| {
                vec![LocationLink::External {
                    origin_selection_range: Some(self.token.text_range()),
                    target_path: path,
                }]
            }),
            ResolvedPath::BuildTarget {
                build_file: build_file_id,
                target,
                ..
            } => {
                let build_file = self.sema.db.get_file(build_file_id)?;
                let parse = self.sema.parse(build_file).syntax(self.sema.db);
                let optional_call_expr =
                    parse
                        .children()
                        .filter_map(ast::CallExpr::cast)
                        .find(|expr| {
                            expr.arguments()
                                .into_iter()
                                .flat_map(|args| args.arguments())
                                .any(|arg| match arg {
                                    ast::Argument::Keyword(arg) => {
                                        arg.name()
                                            .and_then(|name| name.name())
                                            .is_some_and(|name| name.text() == "name")
                                            && arg
                                                .expr()
                                                .and_then(|expr| match expr {
                                                    ast::Expression::Literal(expr) => Some(expr),
                                                    _ => None,
                                                })
                                                .and_then(|expr| match expr.kind() {
                                                    ast::LiteralKind::String(s) => {
                                                        s.value().map(|value| *value == target)
                                                    }
                                                    _ => None,
                                                })
                                                .unwrap_or_default()
                                    }
                                    _ => false,
                                })
                        });
                let range = match optional_call_expr {
                    Some(call_expr) => call_expr.syntax().text_range(),
                    None => TextRange::new(TextSize::new(0), TextSize::new(0)),
                };

                Some(vec![LocationLink::Local {
                    origin_selection_range: Some(self.token.text_range()),
                    target_range: range,
                    target_selection_range: range,
                    target_file_id: build_file_id,
                }])
            }
        }
    }

    fn try_goto_bazel_dep(&self, lit: &ast::LiteralExpr) -> Option<Vec<LocationLink>> {
        let arg_node = lit.syntax().parent()?;
        let args = arg_node
            .parent()
            .and_then(ast::Arguments::cast)
            .or_else(|| ast::Arguments::cast(arg_node.clone()))?;
        let call_expr = args.syntax().parent().and_then(ast::CallExpr::cast)?;
        let ast::Expression::Name(name_ref) = call_expr.callee()? else {
            return None;
        };
        let callee_name = name_ref.name()?.text().to_string();
        let is_override = matches!(
            callee_name.as_str(),
            "single_version_override"
                | "multiple_version_override"
                | "archive_override"
                | "git_override"
                | "local_path_override"
        );
        if callee_name != "bazel_dep" && !is_override {
            return None;
        }
        let target_kw = if is_override { "module_name" } else { "name" };

        let mut dep_name = None;
        let mut repo_name = None;
        let mut is_target_arg = false;
        let mut positional_idx = 0usize;
        for arg in args.arguments() {
            match arg {
                ast::Argument::Simple(simple) => {
                    if let Some(expr) = simple.expr()
                        && positional_idx == 0
                    {
                        if let ast::Expression::Literal(l) = &expr
                            && let ast::LiteralKind::String(s) = l.kind()
                        {
                            dep_name = s.value();
                        }
                        if expr.syntax() == lit.syntax() {
                            is_target_arg = true;
                        }
                    }
                    positional_idx += 1;
                }
                ast::Argument::Keyword(kw) => {
                    let kw_name = kw.name()?.name()?;
                    let expr = kw.expr()?;
                    if kw_name.text() == target_kw {
                        if let ast::Expression::Literal(l) = &expr
                            && let ast::LiteralKind::String(s) = l.kind()
                        {
                            dep_name = s.value();
                        }
                        if expr.syntax() == lit.syntax() {
                            is_target_arg = true;
                        }
                    } else if !is_override && kw_name.text() == "repo_name" {
                        if let ast::Expression::Literal(l) = &expr
                            && let ast::LiteralKind::String(s) = l.kind()
                        {
                            repo_name = s.value();
                        }
                        if expr.syntax() == lit.syntax() {
                            is_target_arg = true;
                        }
                    }
                }
                _ => {}
            }
        }

        if !is_target_arg {
            return None;
        }
        let repo = repo_name.or(dep_name)?;
        let label = format!("@{repo}//:MODULE.bazel");
        let file_id = self.file.id(self.sema.db);
        if let Ok(Some(ResolvedPath::Source { path })) = self.sema.db.resolve_path(&label, file_id)
            && path.try_exists().ok().unwrap_or(false)
        {
            return Some(vec![LocationLink::External {
                origin_selection_range: Some(self.token.text_range()),
                target_path: path,
            }]);
        }
        let loaded = self.sema.db.load_file(&label, file_id).ok()??;
        let range = TextRange::new(TextSize::new(0), TextSize::new(0));
        Some(vec![LocationLink::Local {
            origin_selection_range: Some(self.token.text_range()),
            target_range: range,
            target_selection_range: range,
            target_file_id: loaded.id(self.sema.db),
        }])
    }

    fn try_goto_use_repo(&self, lit: &ast::LiteralExpr) -> Option<Vec<LocationLink>> {
        let root = self.sema.parse(self.file).syntax(self.sema.db);
        let lit_range = lit.syntax().text_range();
        let calls = crate::bzlmod::extract_use_repo_calls(&root);
        let (call, entry) = calls.iter().find_map(|c| {
            c.repos
                .iter()
                .find(|r| r.range == lit_range)
                .map(|r| (c, r))
        })?;
        let file_id = self.file.id(self.sema.db);
        let lookup_repo = if call.directive == "use_repo" {
            &entry.local_name
        } else {
            &entry.original_name
        };
        for file_name in ["BUILD.bazel", "BUILD", "REPO.bazel"] {
            let label = format!("@{lookup_repo}//:{file_name}");
            if let Ok(Some(ResolvedPath::Source { path })) =
                self.sema.db.resolve_path(&label, file_id)
                && path.try_exists().ok().unwrap_or(false)
            {
                return Some(vec![LocationLink::External {
                    origin_selection_range: Some(self.token.text_range()),
                    target_path: path,
                }]);
            }
        }
        let tag_repos = crate::bzlmod::extract_tag_declared_repos(&root, &call.proxy_name);
        if let Some((_, tag_range)) = tag_repos.iter().find(|(n, _)| n == &entry.original_name) {
            return Some(vec![LocationLink::Local {
                origin_selection_range: Some(self.token.text_range()),
                target_range: *tag_range,
                target_selection_range: *tag_range,
                target_file_id: file_id,
            }]);
        }
        None
    }

    fn try_goto_use_extension_or_repo_rule_symbol(
        &self,
        lit: &ast::LiteralExpr,
        symbol_name: &str,
    ) -> Option<Vec<LocationLink>> {
        let arg_node = lit.syntax().parent()?;
        let args = arg_node
            .parent()
            .and_then(ast::Arguments::cast)
            .or_else(|| ast::Arguments::cast(arg_node.clone()))?;
        let call_expr = args.syntax().parent().and_then(ast::CallExpr::cast)?;
        let ast::Expression::Name(name_ref) = call_expr.callee()? else {
            return None;
        };
        let callee_name = name_ref.name()?.text().to_string();
        let (file_kw, sym_kw) = match callee_name.as_str() {
            "use_extension" => ("extension_bzl_file", "extension_name"),
            "use_repo_rule" => ("repo_rule_bzl_file", "repo_rule_name"),
            _ => return None,
        };

        let mut bzl_path = None;
        let mut is_symbol_arg = false;
        let mut positional_idx = 0usize;
        for arg in args.arguments() {
            match arg {
                ast::Argument::Simple(simple) => {
                    let expr = simple.expr()?;
                    if positional_idx == 0 {
                        if let ast::Expression::Literal(l) = &expr
                            && let ast::LiteralKind::String(s) = l.kind()
                        {
                            bzl_path = s.value();
                        }
                    } else if positional_idx == 1 && expr.syntax() == lit.syntax() {
                        is_symbol_arg = true;
                    }
                    positional_idx += 1;
                }
                ast::Argument::Keyword(kw) => {
                    let kw_name = kw.name()?.name()?;
                    let expr = kw.expr()?;
                    if kw_name.text() == file_kw {
                        if let ast::Expression::Literal(l) = &expr
                            && let ast::LiteralKind::String(s) = l.kind()
                        {
                            bzl_path = s.value();
                        }
                    } else if kw_name.text() == sym_kw && expr.syntax() == lit.syntax() {
                        is_symbol_arg = true;
                    }
                }
                _ => {}
            }
        }

        if !is_symbol_arg {
            return None;
        }
        let bzl_path = bzl_path?;
        let loaded_file = self
            .sema
            .db
            .load_file(&bzl_path, self.file.id(self.sema.db))
            .ok()??;
        let (_, def) = self
            .sema
            .scope_for_module(loaded_file)
            .exports()
            .find(|(n, _)| n.as_str() == symbol_name)?;
        self.def_to_location_link(def).map(|loc| vec![loc])
    }

    fn find_name_in_dict_expr(
        &self,
        dict_expr: InFile<ast::DictExpr>,
    ) -> Option<Vec<LocationLink>> {
        dict_expr.value.entries().find_map(|entry| {
            entry
                .key()
                .as_ref()
                .and_then(|entry| match entry {
                    ast::Expression::Literal(lit) => Some((lit.syntax(), lit.kind())),
                    _ => None,
                })
                .and_then(|(syntax, kind)| match kind {
                    ast::LiteralKind::String(s)
                        if s.value().as_deref() == Some(self.token.text()) =>
                    {
                        Some(vec![LocationLink::Local {
                            origin_selection_range: Some(self.token.text_range()),
                            target_range: syntax.text_range(),
                            target_selection_range: syntax.text_range(),
                            target_file_id: dict_expr.file.id(self.sema.db),
                        }])
                    }
                    _ => None,
                })
        })
    }

    fn def_to_location_link(&self, def: ScopeDef) -> Option<LocationLink> {
        let InFile { file, value: ptr } = def.syntax_node_ptr(self.sema.db)?;
        let range = if let ScopeDef::Callable(_) = def {
            let def_stmt = ptr
                .try_to_node(&self.sema.parse(file).syntax(self.sema.db))
                .and_then(ast::DefStmt::cast)?;
            def_stmt.name()?.syntax().text_range()
        } else {
            ptr.text_range()
        };
        let location = LocationLink::Local {
            origin_selection_range: None,
            target_range: range,
            target_selection_range: range,
            target_file_id: file.id(self.sema.db),
        };
        Some(location)
    }
}

pub(crate) fn goto_definition(
    db: &Database,
    pos: FilePosition,
    skip_re_exports: bool,
) -> Option<Vec<LocationLink>> {
    if let Some(file) = db.get_file(pos.file_id) {
        match file.api_context(db) {
            pesto_bazel::APIContext::Bazelrc => return crate::bazelrc::goto_definition(db, pos),
            pesto_bazel::APIContext::Bazeliskrc => {
                return crate::bazeliskrc::goto_definition(db, pos);
            }
            _ => {}
        }
    }
    GotoDefinitionHandler::new(db, pos, skip_re_exports)?.handle_goto_definition()
}

#[cfg(test)]
mod tests {
    use pesto_bazel::APIContext;
    use pesto_common::FileInfo;
    use pesto_hir::Fixture;

    use crate::Analysis;
    use crate::FilePosition;
    use crate::LocationLink;

    fn check_goto_definition(fixture: &str) {
        let (analysis, fixture) = Analysis::from_single_file_fixture(fixture);
        check_goto_definition_from_fixture(analysis, fixture, false);
    }

    fn check_goto_definition_with_builtins(src: &str) {
        let (mut analysis, _) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        analysis.set_builtin_defs(make_test_builtins(), pesto_bazel::Builtins::default());
        fixture.add_file(&mut analysis.db, "test.bzl", src);
        check_goto_definition_from_fixture(analysis, fixture, false);
    }

    fn check_goto_definition_from_fixture(
        analysis: Analysis,
        fixture: Fixture,
        skip_re_exports: bool,
    ) {
        let actual = analysis
            .snapshot()
            .goto_definition(
                fixture
                    .cursor_pos
                    .map(|(file_id, pos)| FilePosition { file_id, pos })
                    .unwrap(),
                skip_re_exports,
            )
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|loc| match loc {
                LocationLink::Local {
                    target_range,
                    target_file_id,
                    ..
                } => (target_file_id, target_range),
                LocationLink::External { .. } | LocationLink::Virtual { .. } => {
                    panic!("expected local location")
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(fixture.selected_ranges, actual);
    }

    #[test]
    fn test_simple() {
        check_goto_definition(
            r#"
foo = 1
#^^
f$0oo
"#,
        );
    }

    #[test]
    fn test_global_variable() {
        check_goto_definition(
            r#"
GLOBAL_LIST = [1, 2, 3]
#^^^^^^^^^^
def f():
    print(GLOBAL$0_LIST)
"#,
        );
    }

    #[test]
    fn test_function() {
        check_goto_definition(
            r#"
def foo():
    #^^
    pass

f$0oo()
"#,
        );
    }

    #[test]
    fn test_param() {
        check_goto_definition(
            r#"
def f(abc):
      #^^
      a$0bc
"#,
        );
    }

    #[test]
    fn test_lambda_param() {
        check_goto_definition(
            r#"
lambda abc: print(a$0bc)
       #^^
"#,
        );
    }

    #[test]
    fn test_keyword_argument() {
        check_goto_definition(
            r#"
def foo(abc):
        #^^
        print(abc)

foo(a$0bc = 123)
"#,
        );
    }

    #[test]
    fn test_rule_attribute() {
        check_goto_definition(
            r#"
def _foo_impl(ctx):
    pass

foo = rule(
    implementation = _foo_impl,
    attrs = {
        "bar": attr.string(),
        #^^^^
    },
)

foo(
    name = "foo",
    b$0ar = "baz",
)
"#,
        );
    }

    #[test]
    fn test_struct_field() {
        check_goto_definition(
            r#"
s = struct(foo = "bar")
           #^^

s.f$0oo
"#,
        );
    }

    #[test]
    fn test_provider_field() {
        check_goto_definition(
            r#"
GoInfo = provider(
    fields = {
        "foo": "The foo field",
        #^^^^
    },
)
info = GoInfo(foo = 123)
info.fo$0o
"#,
        );
    }

    #[test]
    fn test_load_stmt() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file(
            &mut analysis.db,
            "//:foo.bzl",
            r#"
def foo():
    #^^
    pass
"#,
        );
        fixture.add_file(
            &mut analysis.db,
            "//:bar.bzl",
            r#"
load("//:foo.bzl", "foo")

f$0oo()
"#,
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        check_goto_definition_from_fixture(analysis, fixture, false);
    }

    #[test]
    fn test_load_stmt_re_export() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file(
            &mut analysis.db,
            "//:foo.bzl",
            r#"
foo = 123
#^^
"#,
        );
        fixture.add_file(
            &mut analysis.db,
            "//:bar.bzl",
            r#"
load("//:foo.bzl", _foo = "foo")

foo = _foo
"#,
        );
        fixture.add_file(
            &mut analysis.db,
            "//:baz.bzl",
            r#"
load("//:bar.bzl", "foo")

f$0oo
"#,
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        check_goto_definition_from_fixture(analysis, fixture, true);
    }

    #[test]
    fn test_load_stmt_re_export_load_item() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file(
            &mut analysis.db,
            "//:foo.bzl",
            r#"
foo = 123
#^^
"#,
        );
        fixture.add_file(
            &mut analysis.db,
            "//:bar.bzl",
            r#"
load("//:foo.bzl", _foo = "foo")

foo = _foo
"#,
        );
        fixture.add_file(
            &mut analysis.db,
            "//:baz.bzl",
            r#"
load("//:bar.bzl", "f$0oo")
"#,
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        check_goto_definition_from_fixture(analysis, fixture, true);
    }

    #[test]
    fn test_load_stmt_re_export_short_circuit() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file(
            &mut analysis.db,
            "//:foo.bzl",
            r#"
foo = 123
"#,
        );
        fixture.add_file(
            &mut analysis.db,
            "//:bar.bzl",
            r#"
load("//:foo.bzl", _foo = "bar")

foo = _foo
#^^
"#,
        );
        fixture.add_file(
            &mut analysis.db,
            "//:baz.bzl",
            r#"
load("//:bar.bzl", "foo")

f$0oo
"#,
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        check_goto_definition_from_fixture(analysis, fixture, true);
    }

    #[test]
    fn test_prelude_variable() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_prelude_file(
            &mut analysis.db,
            r#"
FOO = 123
#^^
"#,
        );
        fixture.add_file_with_options(
            &mut analysis.db,
            "BUILD.bazel",
            r#"
F$0OO
"#,
            FileInfo {
                api_context: APIContext::Build,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        check_goto_definition_from_fixture(analysis, fixture, false);
    }

    #[test]
    fn test_prelude_function_definition() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_prelude_file(
            &mut analysis.db,
            r#"
def foo():
    #^^
    pass
"#,
        );
        fixture.add_file_with_options(
            &mut analysis.db,
            "BUILD.bazel",
            r#"
f$0oo()
"#,
            FileInfo {
                api_context: APIContext::Build,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        check_goto_definition_from_fixture(analysis, fixture, false);
    }

    #[test]
    fn test_prelude_load_stmt() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_prelude_file(
            &mut analysis.db,
            r#"
load("//:defs.bzl", "java_library")
"#,
        );
        fixture.add_file(
            &mut analysis.db,
            "//:defs.bzl",
            r#"
def java_library():
    #^^^^^^^^^^^
    pass
"#,
        );
        fixture.add_file_with_options(
            &mut analysis.db,
            "BUILD.bazel",
            r#"
j$0ava_library()
"#,
            FileInfo {
                api_context: APIContext::Build,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        check_goto_definition_from_fixture(analysis, fixture, false);
    }

    #[test]
    fn test_use_extension_symbol() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file(
            &mut analysis.db,
            "//:ext.bzl",
            r#"
my_ext = module_extension(implementation = lambda mctx: None)
#^^^^^
"#,
        );
        fixture.add_file_with_options(
            &mut analysis.db,
            "MODULE.bazel",
            r#"
ext = use_extension("//:ext.bzl", "my_$0ext")
"#,
            FileInfo {
                api_context: APIContext::Module,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        check_goto_definition_from_fixture(analysis, fixture, false);
    }

    #[test]
    fn test_use_extension_keyword_symbol() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file(
            &mut analysis.db,
            "//:ext.bzl",
            r#"
my_ext = module_extension(implementation = lambda mctx: None)
#^^^^^
"#,
        );
        fixture.add_file_with_options(
            &mut analysis.db,
            "MODULE.bazel",
            r#"
ext = use_extension(extension_bzl_file = "//:ext.bzl", extension_name = "my_$0ext")
"#,
            FileInfo {
                api_context: APIContext::Module,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        check_goto_definition_from_fixture(analysis, fixture, false);
    }

    #[test]
    fn test_bazel_dep_goto_definition() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file_with_options(
            &mut analysis.db,
            "@my_dep//:MODULE.bazel",
            r#"module(name = "my_dep", version = "1.0.0")"#,
            FileInfo {
                api_context: APIContext::Module,
                is_external: true,
            },
        );
        fixture.add_file_with_options(
            &mut analysis.db,
            "MODULE.bazel",
            r#"bazel_dep(name = "my_$0dep", version = "1.0.0")"#,
            FileInfo {
                api_context: APIContext::Module,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let res = analysis
            .snapshot()
            .goto_definition(pos, false)
            .unwrap()
            .expect("expected bazel_dep goto_definition");
        assert_eq!(res.len(), 1);
        match &res[0] {
            LocationLink::Local { target_file_id, .. } => {
                assert_eq!(
                    *target_file_id,
                    *fixture
                        .path_to_file_id
                        .get(&std::path::PathBuf::from("@my_dep//:MODULE.bazel"))
                        .unwrap()
                );
            }
            other @ (LocationLink::External { .. } | LocationLink::Virtual { .. }) => {
                panic!("expected Local link, got {other:?}")
            }
        }
    }

    #[test]
    fn test_use_repo_goto_tag_declaration() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let file_id = fixture.add_file_with_options(
            &mut analysis.db,
            "MODULE.bazel",
            r#"
rust = use_extension("@rules_rust//rust:extensions.bzl", "rust")
rust.toolchain(name = "my_tc")
use_repo(rust, "my_$0tc")
"#,
            FileInfo {
                api_context: APIContext::Module,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let res = analysis
            .snapshot()
            .goto_definition(pos, false)
            .unwrap()
            .expect("expected use_repo goto_definition");
        assert_eq!(res.len(), 1);
        match &res[0] {
            LocationLink::Local {
                target_file_id,
                target_range,
                ..
            } => {
                assert_eq!(*target_file_id, file_id);
                assert!(target_range.start() < pos.pos);
            }
            other @ (LocationLink::External { .. } | LocationLink::Virtual { .. }) => {
                panic!("expected Local link, got {other:?}")
            }
        }
    }

    #[test]
    fn test_bzlmod_extension_tag_class() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);

        fixture.add_file_with_options(
            &mut analysis.db,
            "MODULE.bazel",
            r#"
go_deps = use_extension("@bazel_gazelle//:extensions.bzl", "go_deps")
go_deps.con$0fig(check_direct_dependencies = "error")
"#,
            FileInfo {
                api_context: APIContext::Module,
                is_external: false,
            },
        );

        fixture.add_file_with_options(
            &mut analysis.db,
            "@bazel_gazelle//:extensions.bzl",
            r#"
go_deps = module_extension(
    _go_deps_impl,
    tag_classes = {
        "config": _config_tag,
        #^^^^^^^
    },
)
"#,
            FileInfo {
                api_context: APIContext::Bzl,
                is_external: true,
            },
        );

        loader.add_files_from_fixture(&analysis.db, &fixture);
        check_goto_definition_from_fixture(analysis, fixture, false);
    }

    #[test]
    fn test_tag_class_attr_goto_definition() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);

        fixture.add_file_with_options(
            &mut analysis.db,
            "MODULE.bazel",
            r#"
ext = use_extension("@ext//:extensions.bzl", "ext")
ext.my_tag(my_$0attr = "val")
"#,
            FileInfo {
                api_context: APIContext::Module,
                is_external: false,
            },
        );

        fixture.add_file_with_options(
            &mut analysis.db,
            "@ext//:extensions.bzl",
            r#"
_my_tag = tag_class(
    attrs = {
        "my_attr": attr.string(),
        #^^^^^^^^
    },
)
ext = module_extension(
    _ext_impl,
    tag_classes = {
        "my_tag": _my_tag,
    },
)
"#,
            FileInfo {
                api_context: APIContext::Bzl,
                is_external: true,
            },
        );

        loader.add_files_from_fixture(&analysis.db, &fixture);
        check_goto_definition_from_fixture(analysis, fixture, false);
    }

    fn make_test_builtins() -> pesto_bazel::Builtins {
        use pesto_bazel::Builtins;
        use pesto_bazel::builtin::Callable;
        use pesto_bazel::builtin::Param;
        use pesto_bazel::builtin::Type;
        use pesto_bazel::builtin::Value;

        Builtins {
            r#type: vec![
                Type {
                    name: "attr".to_string(),
                    doc: "Attribute builders.".to_string(),
                    field: vec![
                        Value {
                            name: "string".to_string(),
                            r#type: "Attribute".to_string(),
                            doc: "Creates a string attr.".to_string(),
                            callable: Some(Callable {
                                param: vec![Param {
                                    name: "mandatory".to_string(),
                                    r#type: "bool".to_string(),
                                    doc: "Whether required.".to_string(),
                                    default_value: "False".to_string(),
                                    is_mandatory: false,
                                    is_star_arg: false,
                                    is_star_star_arg: false,
                                }],
                                return_type: "Attribute".to_string(),
                            }),
                            api_context: 0,
                        },
                        Value {
                            name: "bool".to_string(),
                            r#type: "Attribute".to_string(),
                            doc: "Creates a bool attr.".to_string(),
                            callable: Some(Callable {
                                param: vec![],
                                return_type: "Attribute".to_string(),
                            }),
                            api_context: 0,
                        },
                        Value {
                            name: "int".to_string(),
                            r#type: "Attribute".to_string(),
                            doc: "Creates an int attr.".to_string(),
                            callable: Some(Callable {
                                param: vec![],
                                return_type: "Attribute".to_string(),
                            }),
                            api_context: 0,
                        },
                        Value {
                            name: "label_list".to_string(),
                            r#type: "Attribute".to_string(),
                            doc: "Creates a label_list attr.".to_string(),
                            callable: Some(Callable {
                                param: vec![],
                                return_type: "Attribute".to_string(),
                            }),
                            api_context: 0,
                        },
                    ],
                },
                Type {
                    name: "ctx".to_string(),
                    doc: "Rule context.".to_string(),
                    field: vec![
                        Value {
                            name: "actions".to_string(),
                            r#type: "actions".to_string(),
                            doc: "Action factory.".to_string(),
                            callable: None,
                            api_context: 0,
                        },
                        Value {
                            name: "attr".to_string(),
                            r#type: "struct".to_string(),
                            doc: "Rule attributes.".to_string(),
                            callable: None,
                            api_context: 0,
                        },
                        Value {
                            name: "files".to_string(),
                            r#type: "struct".to_string(),
                            doc: "Rule attribute files.".to_string(),
                            callable: None,
                            api_context: 0,
                        },
                    ],
                },
                Type {
                    name: "actions".to_string(),
                    doc: "Actions API.".to_string(),
                    field: vec![Value {
                        name: "run".to_string(),
                        r#type: "None".to_string(),
                        doc: "Runs an action.".to_string(),
                        callable: Some(Callable {
                            param: vec![Param {
                                name: "outputs".to_string(),
                                r#type: "list of Files".to_string(),
                                doc: "Outputs.".to_string(),
                                default_value: String::new(),
                                is_mandatory: true,
                                is_star_arg: false,
                                is_star_star_arg: false,
                            }],
                            return_type: "None".to_string(),
                        }),
                        api_context: 0,
                    }],
                },
                Type {
                    name: "File".to_string(),
                    doc: "A file.".to_string(),
                    field: vec![Value {
                        name: "path".to_string(),
                        r#type: "string".to_string(),
                        doc: "Execution path.".to_string(),
                        callable: None,
                        api_context: 0,
                    }],
                },
                Type {
                    name: "DefaultInfo".to_string(),
                    doc: "Default outputs provider.".to_string(),
                    field: vec![Value {
                        name: "files".to_string(),
                        r#type: "depset of Files".to_string(),
                        doc: "Default files.".to_string(),
                        callable: None,
                        api_context: 0,
                    }],
                },
            ],
            global: vec![
                Value {
                    name: "attr".to_string(),
                    r#type: "attr".to_string(),
                    doc: "Attribute module.".to_string(),
                    callable: None,
                    api_context: 0,
                },
                Value {
                    name: "macro".to_string(),
                    r#type: "macro".to_string(),
                    doc: "Defines a symbolic macro.".to_string(),
                    callable: Some(Callable {
                        param: vec![
                            Param {
                                name: "implementation".to_string(),
                                r#type: "function".to_string(),
                                doc: "Macro implementation.".to_string(),
                                default_value: String::new(),
                                is_mandatory: true,
                                is_star_arg: false,
                                is_star_star_arg: false,
                            },
                            Param {
                                name: "inherit_attrs".to_string(),
                                r#type: "rule".to_string(),
                                doc: "Inherit attrs from rule/macro.".to_string(),
                                default_value: "None".to_string(),
                                is_mandatory: false,
                                is_star_arg: false,
                                is_star_star_arg: false,
                            },
                            Param {
                                name: "attrs".to_string(),
                                r#type: "dict".to_string(),
                                doc: "Macro attributes.".to_string(),
                                default_value: "{}".to_string(),
                                is_mandatory: false,
                                is_star_arg: false,
                                is_star_star_arg: false,
                            },
                        ],
                        return_type: "macro".to_string(),
                    }),
                    api_context: 0,
                },
                Value {
                    name: "struct".to_string(),
                    r#type: "struct".to_string(),
                    doc: "Creates a struct.".to_string(),
                    callable: Some(Callable {
                        param: vec![Param {
                            name: "kwargs".to_string(),
                            r#type: "dict".to_string(),
                            doc: "Struct fields.".to_string(),
                            default_value: String::new(),
                            is_mandatory: false,
                            is_star_arg: false,
                            is_star_star_arg: true,
                        }],
                        return_type: "struct".to_string(),
                    }),
                    api_context: 0,
                },
                Value {
                    name: "rule".to_string(),
                    r#type: "rule".to_string(),
                    doc: "Defines a build rule.".to_string(),
                    callable: Some(Callable {
                        param: vec![
                            Param {
                                name: "implementation".to_string(),
                                r#type: "function".to_string(),
                                doc: "Rule implementation.".to_string(),
                                default_value: String::new(),
                                is_mandatory: true,
                                is_star_arg: false,
                                is_star_star_arg: false,
                            },
                            Param {
                                name: "attrs".to_string(),
                                r#type: "dict".to_string(),
                                doc: "Rule attributes.".to_string(),
                                default_value: "{}".to_string(),
                                is_mandatory: false,
                                is_star_arg: false,
                                is_star_star_arg: false,
                            },
                        ],
                        return_type: "rule".to_string(),
                    }),
                    api_context: 0,
                },
                Value {
                    name: "depset".to_string(),
                    r#type: "depset".to_string(),
                    doc: "Creates a depset.".to_string(),
                    callable: Some(Callable {
                        param: vec![Param {
                            name: "direct".to_string(),
                            r#type: "list".to_string(),
                            doc: "Direct items.".to_string(),
                            default_value: "[]".to_string(),
                            is_mandatory: false,
                            is_star_arg: false,
                            is_star_star_arg: false,
                        }],
                        return_type: "depset".to_string(),
                    }),
                    api_context: 0,
                },
                Value {
                    name: "glob".to_string(),
                    r#type: "list of strings".to_string(),
                    doc: "Matches files in the package.".to_string(),
                    callable: Some(Callable {
                        param: vec![Param {
                            name: "include".to_string(),
                            r#type: "Sequence of strings".to_string(),
                            doc: "Patterns to include.".to_string(),
                            default_value: String::new(),
                            is_mandatory: true,
                            is_star_arg: false,
                            is_star_star_arg: false,
                        }],
                        return_type: "list of strings".to_string(),
                    }),
                    api_context: 0,
                },
                Value {
                    name: "DefaultInfo".to_string(),
                    r#type: "DefaultInfo".to_string(),
                    doc: "DefaultInfo ctor.".to_string(),
                    callable: Some(Callable {
                        param: vec![Param {
                            name: "files".to_string(),
                            r#type: "depset of Files".to_string(),
                            doc: "Files.".to_string(),
                            default_value: "None".to_string(),
                            is_mandatory: false,
                            is_star_arg: false,
                            is_star_star_arg: false,
                        }],
                        return_type: "DefaultInfo".to_string(),
                    }),
                    api_context: 0,
                },
            ],
        }
    }

    fn assert_virtual_goto(
        src: &str,
        api_context: APIContext,
        expected_path: &str,
        expected_sel: &str,
    ) {
        let (mut analysis, _) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        // Set builtins AFTER `Fixture::new`, which otherwise overwrites them with minimal defaults.
        analysis.set_builtin_defs(make_test_builtins(), pesto_bazel::Builtins::default());
        fixture.add_file_with_options(
            &mut analysis.db,
            "test.bzl",
            src,
            FileInfo {
                api_context,
                is_external: false,
            },
        );
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let snap = analysis.snapshot();
        let links = snap
            .goto_definition(pos, false)
            .unwrap()
            .unwrap_or_else(|| panic!("expected goto_definition for:\n{src}"));
        assert_eq!(links.len(), 1, "expected 1 link for:\n{src}");
        let LocationLink::Virtual {
            virtual_path,
            target_selection_range,
            ..
        } = &links[0]
        else {
            panic!("expected Virtual link for:\n{src}, got {:?}", links[0]);
        };
        assert_eq!(virtual_path, expected_path, "for:\n{src}");
        let content = snap.virtual_document(virtual_path).unwrap().unwrap();
        let start: usize = target_selection_range.start().into();
        let end: usize = target_selection_range.end().into();
        assert_eq!(&content[start..end], expected_sel, "for:\n{src}");
    }

    #[test]
    fn test_builtin_globals_intrinsics_and_namespaces() {
        assert_virtual_goto(
            "ru$0le(implementation = lambda c: None)",
            APIContext::Bzl,
            "globals/bzl.bzl",
            "rule",
        );
        assert_virtual_goto(
            "gl$0ob([\"*.rs\"])",
            APIContext::Build,
            "globals/bzl.bzl",
            "glob",
        );
        assert_virtual_goto(
            "bazel_$0dep(name = \"foo\", version = \"1.0\")",
            APIContext::Module,
            "globals/module_bazel.bzl",
            "bazel_dep",
        );
        assert_virtual_goto(
            "re$0po(default_visibility = [])",
            APIContext::Repo,
            "globals/repo.bzl",
            "repo",
        );
        assert_virtual_goto(
            "l$0en([1, 2])",
            APIContext::Bzl,
            "globals/intrinsics.bzl",
            "len",
        );
        assert_virtual_goto(
            "so$0rted([1, 2])",
            APIContext::Bzl,
            "globals/intrinsics.bzl",
            "sorted",
        );
        assert_virtual_goto(
            "at$0tr.string()",
            APIContext::Bzl,
            "types/attr.bzl",
            "# Builtin Bazel type: attr",
        );
    }

    #[test]
    fn test_builtin_members_and_intrinsic_methods() {
        assert_virtual_goto(
            "attr.str$0ing()",
            APIContext::Bzl,
            "types/attr.bzl",
            "string",
        );
        assert_virtual_goto(
            "def f(c: ctx):\n    c.act$0ions",
            APIContext::Bzl,
            "types/ctx.bzl",
            "actions",
        );
        assert_virtual_goto(
            "def f(c: ctx):\n    c.actions.r$0un(outputs = [])",
            APIContext::Bzl,
            "types/actions.bzl",
            "run",
        );
        assert_virtual_goto(
            "def f(fl: File):\n    fl.pa$0th",
            APIContext::Bzl,
            "types/File.bzl",
            "path",
        );
        assert_virtual_goto(
            "def f(info: DefaultInfo):\n    info.fi$0les",
            APIContext::Bzl,
            "providers/DefaultInfo.bzl",
            "files",
        );
        assert_virtual_goto(
            "\"a\".sp$0lit(\",\")",
            APIContext::Bzl,
            "types/string.bzl",
            "split",
        );
        assert_virtual_goto(
            "[].app$0end(1)",
            APIContext::Bzl,
            "types/list.bzl",
            "append",
        );
        assert_virtual_goto("{}.g$0et(\"k\")", APIContext::Bzl, "types/dict.bzl", "get");
        assert_virtual_goto(
            "depset([]).to_$0list()",
            APIContext::Bzl,
            "types/depset.bzl",
            "to_list",
        );
    }

    #[test]
    fn test_builtin_keyword_args_and_common_rule_attrs() {
        assert_virtual_goto(
            "rule(implem$0entation = lambda c: None)",
            APIContext::Bzl,
            "globals/bzl.bzl",
            "implementation",
        );
        assert_virtual_goto(
            "bazel_dep(name = \"foo\", ver$0sion = \"1.0\")",
            APIContext::Module,
            "globals/module_bazel.bzl",
            "version",
        );
        assert_virtual_goto(
            "attr.string(manda$0tory = True)",
            APIContext::Bzl,
            "types/attr.bzl",
            "mandatory",
        );
        assert_virtual_goto(
            "DefaultInfo(fi$0les = depset([]))",
            APIContext::Bzl,
            "providers/DefaultInfo.bzl",
            "files",
        );
        assert_virtual_goto(
            "sorted([1, 2], rev$0erse = True)",
            APIContext::Bzl,
            "globals/intrinsics.bzl",
            "reverse",
        );
        assert_virtual_goto(
            "my_rule = rule(implementation = lambda c: None, attrs = {\"x\": attr.string()})\nmy_rule(name = \"a\", visi$0bility = [])",
            APIContext::Bzl,
            "types/common_attrs_build.bzl",
            "visibility",
        );
    }

    #[test]
    fn test_builtin_type_annotations_and_comments() {
        assert_virtual_goto(
            "def f(c: c$0tx):\n    pass",
            APIContext::Bzl,
            "types/ctx.bzl",
            "# Builtin Bazel type: ctx",
        );
        assert_virtual_goto(
            "def f(c) -> list[Default$0Info]:\n    pass",
            APIContext::Bzl,
            "providers/DefaultInfo.bzl",
            "DefaultInfo",
        );
        assert_virtual_goto(
            "def f(x):\n    # type: (Fi$0le) -> None\n    pass",
            APIContext::Bzl,
            "types/File.bzl",
            "# Builtin Bazel type: File",
        );
    }

    #[test]
    fn test_rule_attribute_merged_dicts() {
        check_goto_definition_with_builtins(
            r#"
_COMMON = {
    "shared": attr.string(),
    #^^^^^^^
    "overridden": attr.string(),
}
_EXTRA = {
    "extra": attr.bool(),
}
r = rule(implementation = lambda c: None, attrs = _COMMON | _EXTRA)
r(name = "r", sha$0red = "x")
"#,
        );
        check_goto_definition_with_builtins(
            r#"
_COMMON = {
    "shared": attr.string(),
    "overridden": attr.string(),
}
_EXTRA = {
    "overridden": attr.int(),
    #^^^^^^^^^^^
    "extra": attr.bool(),
}
r = rule(implementation = lambda c: None, attrs = _COMMON | _EXTRA)
r(name = "r", over$0ridden = 1)
"#,
        );
        check_goto_definition_with_builtins(
            r#"
_COMMON = {
    "shared": attr.string(),
}
_EXTRA = {
    "extra": attr.bool(),
    #^^^^^^
}
r = rule(implementation = lambda c: None, attrs = _COMMON | _EXTRA)
r(name = "r", ex$0tra = True)
"#,
        );
    }

    #[test]
    fn test_rule_attribute_dict_constructor() {
        check_goto_definition(
            r#"
_COMMON = {
    "common_attr": attr.string(),
    #^^^^^^^^^^^^
}
r = rule(implementation = lambda c: None, attrs = dict(_COMMON, extra = attr.string()))
r(name = "r", common_$0attr = "a")
"#,
        );
        check_goto_definition(
            r#"
_COMMON = {
    "common_attr": attr.string(),
}
r = rule(implementation = lambda c: None, attrs = dict(_COMMON, extra = attr.string()))
                                                                #^^^^
r(name = "r", ex$0tra = "a")
"#,
        );
    }

    #[test]
    fn test_rule_attribute_dicts_add() {
        check_goto_definition_with_builtins(
            r#"
def _add(*dictionaries, **kwargs):
    """Merges dictionaries."""
    result = {}
    for d in dictionaries:
        result.update(d)
    result.update(kwargs)
    return result

dicts = struct(add = _add)
_A = {
    "alpha": attr.string(),
    #^^^^^^
}
_B = {
    "beta": attr.int(),
}
r = rule(implementation = lambda c: None, attrs = dicts.add(_A, _B, gamma = attr.bool()))
r(name = "r", al$0pha = "x")
"#,
        );
        check_goto_definition_with_builtins(
            r#"
def _add(*dictionaries, **kwargs):
    """Merges dictionaries."""
    result = {}
    for d in dictionaries:
        result.update(d)
    result.update(kwargs)
    return result

dicts = struct(add = _add)
_A = {
    "alpha": attr.string(),
}
_B = {
    "beta": attr.int(),
}
r = rule(implementation = lambda c: None, attrs = dicts.add(_A, _B, gamma = attr.bool()))
                                                                    #^^^^
r(name = "r", ga$0mma = True)
"#,
        );
    }

    #[test]
    fn test_rule_attribute_cross_file_merged() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file(
            &mut analysis.db,
            "//:common.bzl",
            r#"
COMMON_ATTRS = {
    "shared": attr.string(),
    #^^^^^^^
}
"#,
        );
        fixture.add_file(
            &mut analysis.db,
            "//:defs.bzl",
            r#"
load("//:common.bzl", "COMMON_ATTRS")

my_rule = rule(
    implementation = lambda c: None,
    attrs = COMMON_ATTRS | {"local": attr.bool()},
)
"#,
        );
        fixture.add_file(
            &mut analysis.db,
            "//:BUILD.bazel",
            r#"
load("//:defs.bzl", "my_rule")

my_rule(
    name = "x",
    sha$0red = "hi",
)
"#,
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        check_goto_definition_from_fixture(analysis, fixture, false);
    }

    #[test]
    fn test_ctx_attr_and_ctx_files_merged_dicts() {
        check_goto_definition_with_builtins(
            r#"
_A = {
    "foo": attr.string(),
    #^^^^
}
_B = {
    "srcs": attr.label_list(),
}
def _impl(ctx):
    _ = ctx.attr.fo$0o

r = rule(implementation = _impl, attrs = _A | _B)
"#,
        );
        check_goto_definition_with_builtins(
            r#"
_A = {
    "foo": attr.string(),
}
_B = {
    "srcs": attr.label_list(),
    #^^^^^
}
def _impl(ctx):
    _ = ctx.files.sr$0cs

r = rule(implementation = _impl, attrs = _A | _B)
"#,
        );
    }

    #[test]
    fn test_tag_class_merged_attrs() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file_with_options(
            &mut analysis.db,
            "MODULE.bazel",
            r#"
ext = use_extension("@ext//:extensions.bzl", "ext")
ext.my_tag(fir$0st = "val")
"#,
            FileInfo {
                api_context: APIContext::Module,
                is_external: false,
            },
        );
        fixture.add_file_with_options(
            &mut analysis.db,
            "@ext//:extensions.bzl",
            r#"
_A = {
    "first": attr.string(),
    #^^^^^^
}
_B = {
    "second": attr.int(),
}
_my_tag = tag_class(attrs = _A | _B)
ext = module_extension(_ext_impl, tag_classes = {"my_tag": _my_tag})
"#,
            FileInfo {
                api_context: APIContext::Bzl,
                is_external: true,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        check_goto_definition_from_fixture(analysis, fixture, false);
    }

    #[test]
    fn test_macro_inherited_and_common_attrs() {
        let (mut analysis, _) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        analysis.set_builtin_defs(make_test_builtins(), pesto_bazel::Builtins::default());
        fixture.add_file(
            &mut analysis.db,
            "test.bzl",
            r#"
my_rule = rule(
    implementation = lambda c: None,
    attrs = {
        "inherited": attr.string(),
        #^^^^^^^^^^
    },
)
my_macro = macro(
    implementation = lambda name, visibility, inherited: None,
    inherit_attrs = my_rule,
    attrs = {"own": attr.bool()},
)
my_macro(name = "m", inher$0ited = "x")
"#,
        );
        check_goto_definition_from_fixture(analysis, fixture, false);
        assert_virtual_goto(
            r#"
my_rule = rule(
    implementation = lambda c: None,
    attrs = {"inherited": attr.string()},
)
my_macro = macro(
    implementation = lambda name, visibility, inherited: None,
    inherit_attrs = my_rule,
    attrs = {"own": attr.bool()},
)
my_macro(name = "m", visi$0bility = [])
"#,
            APIContext::Bzl,
            "types/common_attrs_build.bzl",
            "visibility",
        );
    }

    #[test]
    fn test_custom_provider_keyword_arg() {
        check_goto_definition(
            r#"
MyInfo = provider(
    fields = {
        "foo": "The foo field",
        #^^^^
    },
)
MyInfo(fo$0o = 123)
"#,
        );
    }
}
