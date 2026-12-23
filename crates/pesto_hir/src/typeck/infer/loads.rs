//! Resolve imports and re-exports. Track modules on the current load path to diagnose
//! cycles.

use pesto_common::File;
use pesto_common::Severity;

use crate::Name;
use crate::def::LoadItem;
use crate::def::LoadItemId;
use crate::def::LoadStmt;
use crate::def::resolver::Export;
use crate::def::resolver::Resolver;
use crate::module;
use crate::source_map;
use crate::typeck::FileLoadItemId;
use crate::typeck::FileLoadStmt;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;

impl TyContext<'_> {
    /// Reuse completed public values and function handles without forcing a
    /// body or another import. Missing entries retain lazy load resolution.
    pub(super) fn export_summary(&self, file: File) -> rustc_hash::FxHashMap<Name, Ty> {
        let resolver = Resolver::new_for_module(self.db, file);
        let memo = &self.cx.memo;
        let exprs = &memo.file(file).type_of_expr;
        resolver
            .exports()
            .filter_map(|(name, export)| {
                let ty = match export {
                    Export::Variable(def) => exprs.get(&def.expr)?.clone(),
                    Export::Function(def) => TyKind::Function(def).intern(),
                    Export::LoadItem(item) => memo
                        .type_of_load_item
                        .get(&FileLoadItemId::new(file, item.load_item))?
                        .clone(),
                };
                Some((name, ty))
            })
            .collect()
    }

    pub fn infer_load_item(&mut self, file: File, load_item: LoadItemId) -> Ty {
        if let Some(ty) = self
            .cx
            .memo
            .type_of_load_item
            .get(&FileLoadItemId::new(file, load_item))
        {
            return ty.clone();
        }

        let db = self.db;
        let range = || {
            let ptr = source_map(db, file)
                .load_item_map_back
                .get(&load_item)
                .unwrap();
            ptr.syntax_node_ptr().text_range()
        };

        let ty = match &module(db, file).load_items[load_item] {
            LoadItem::Direct { name, load_stmt }
            | LoadItem::Aliased {
                name, load_stmt, ..
            } => {
                if let Some(loaded_file) = self.resolve_load_stmt(file, *load_stmt) {
                    // Check for potential circular imports, including importing the current file.
                    if file == loaded_file {
                        self.add_diagnostic_for_range(
                            file,
                            Severity::Warning,
                            range(),
                            None,
                            "Cannot load the current file",
                        );
                        self.unknown_ty()
                    } else if self
                        .cx
                        .load_resolution_stack
                        .iter()
                        .any(|(entry_file, _)| loaded_file == *entry_file)
                    {
                        let mut message = String::from("Detected circular import\n");
                        for (_, load_stmt) in &self.cx.load_resolution_stack {
                            message.push_str("- ");
                            message.push_str(load_stmt.module(db));
                            message.push('\n');
                        }
                        message.push_str("- ");
                        message.push_str(load_stmt.module(db));
                        message.push('\n');

                        // Use a range here to avoid having to allocate.
                        self.retry_cycle(file);
                        for i in 0..self.cx.load_resolution_stack.len() {
                            let (file, load_stmt) = self.cx.load_resolution_stack[i];
                            self.add_diagnostic_for_range(
                                file,
                                Severity::Warning,
                                load_stmt.ptr(db).text_range(),
                                None,
                                message.clone(),
                            );
                        }

                        // Also add the current (importing) file.
                        self.add_diagnostic_for_range(
                            file,
                            Severity::Warning,
                            load_stmt.ptr(db).text_range(),
                            None,
                            message,
                        );

                        self.unknown_ty()
                    } else {
                        // Add the current file to the load resolution stack.
                        let symbol = Name::from_str(name);
                        let result = self.push_load_resolution(file, *load_stmt, |tcx| {
                            if let Some(ty) = tcx
                                .cx
                                .memo
                                .files
                                .get(&loaded_file)
                                .and_then(|result| result.exports.as_ref())
                                .and_then(|exports| exports.get(&symbol))
                            {
                                tcx.cx.stats.export_hits += 1;
                                return ty.clone();
                            }
                            tcx.cx.stats.export_misses += 1;
                            match Resolver::resolve_export_in_file(db, loaded_file, &symbol) {
                                Some(Export::Variable(expr)) => {
                                    tcx.infer_expr(loaded_file, expr.expr)
                                }
                                Some(Export::Function(def)) => TyKind::Function(def).intern(),
                                Some(Export::LoadItem(item)) => {
                                    tcx.infer_load_item(loaded_file, item.load_item)
                                }
                                None => {
                                    tcx.add_diagnostic_for_range(
                                        file,
                                        Severity::Warning,
                                        range(),
                                        None,
                                        format!(
                                            "Could not resolve symbol \"{}\" in module \"{}\"",
                                            name,
                                            load_stmt.module(db)
                                        ),
                                    );
                                    tcx.unknown_ty()
                                }
                            }
                        });
                        self.record_symbol(file, loaded_file, symbol, &result);
                        result
                    }
                } else {
                    self.unknown_ty()
                }
            }
        };

        self.cx
            .memo
            .type_of_load_item
            .insert(FileLoadItemId::new(file, load_item), ty.clone());
        ty
    }

    pub fn resolve_load_stmt(&mut self, file: File, load_stmt: LoadStmt) -> Option<File> {
        let id = FileLoadStmt::new(file, load_stmt);

        if let Some(loaded_file) = self.cx.memo.resolved_load_stmts.get(&id) {
            return *loaded_file;
        }

        let module = load_stmt.module(self.db);
        let res = match self.load_module(file, module) {
            Ok(Some(loaded_file)) => Some(loaded_file),
            Ok(None) => return None,
            Err(err) => {
                self.add_diagnostic_for_range(
                    file,
                    Severity::Warning,
                    load_stmt.ptr(self.db).text_range(),
                    None,
                    format!(
                        "Could not resolve module \"{}\": {}",
                        load_stmt.module(self.db),
                        err
                    ),
                );
                None
            }
        };

        self.cx.memo.resolved_load_stmts.insert(id, res);
        res
    }

    fn push_load_resolution<F, T>(&mut self, file: File, load_stmt: LoadStmt, f: F) -> T
    where
        F: FnOnce(&mut Self) -> T,
    {
        self.cx.load_resolution_stack.push((file, load_stmt));
        let res = f(self);
        self.cx.load_resolution_stack.pop();
        res
    }
}
