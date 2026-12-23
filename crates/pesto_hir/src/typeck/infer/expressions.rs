//! Infer syntax and calls in the current file. Provisional flow and parameter results must
//! not escape their active evaluation.

use std::sync::Arc;

use pesto_common::File;
use pesto_common::InFile;
use pesto_common::parse;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::SyntaxNodePtr;

use crate::def::Expr;
use crate::def::ExprId;
use crate::def::Literal;
use crate::def::scope::FunctionDef;
use crate::module;
use crate::source_map;
use crate::typeck::DictLiteral;
use crate::typeck::Tuple;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;

mod access;
mod calls;
#[cfg(test)]
mod tests;

impl TyContext<'_> {
    pub(crate) fn infer_expr(&mut self, file: File, expr: ExprId) -> Ty {
        if let Some(ty) = self.cx.memo.file(file).type_of_expr.get(&expr).cloned() {
            self.cx.stats.expr_hits += 1;
            return ty;
        }
        self.cx.stats.expr_misses += 1;

        self.unwind_if_cancelled();

        let db = self.db;
        let curr_module = module(db, file);
        let ty = match &curr_module[expr] {
            Expr::Name { name } => {
                let ty = self
                    .infer_name(file, name, expr)
                    .unwrap_or_else(|| self.unbound_ty());

                // Report unbound and possibly unbound variables.
                if ty.is_unbound() {
                    self.add_expr_diagnostic_error(
                        file,
                        expr,
                        format!("\"{}\" is not defined", name.as_str()),
                    );
                } else if ty.is_possibly_unbound() {
                    self.add_expr_diagnostic_error(
                        file,
                        expr,
                        format!("\"{}\" is possibly unbound", name.as_str()),
                    );
                }
                ty
            }
            Expr::List { exprs } => {
                // Determine the full type of the list. If all of the specified elements are of the same type T, then
                // we assign the list the type `list[T]`. Otherwise, we assign it the type `list[Unknown]`.
                TyKind::List(self.get_common_type(file, exprs.iter().copied(), self.unknown_ty()))
                    .intern()
            }
            Expr::ListComp { expr, .. } => TyKind::List(self.infer_expr(file, *expr)).intern(),
            Expr::Dict { entries } => {
                // Determine the list of known string keys from the entries (up to 256 so large
                // rule `attrs = {...}` dicts still retain all attribute types).
                let known_keys = if entries.len() <= 256 {
                    let sm = source_map(self.db, file);
                    entries
                        .iter()
                        .filter_map(|entry| match &curr_module[entry.key] {
                            Expr::Literal {
                                literal: Literal::String(s),
                            } => {
                                let mut val_ty = self.infer_expr(file, entry.value);
                                if let Some(key_ptr) = sm.expr_map_back.get(&entry.key) {
                                    val_ty = with_attr_source(
                                        val_ty,
                                        InFile {
                                            file,
                                            value: key_ptr.syntax_node_ptr(),
                                        },
                                    );
                                }
                                Some((*s, val_ty))
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                } else {
                    Vec::new()
                };

                let (key_ty, value_ty) = if entries.is_empty() {
                    (Ty::unknown(), Ty::unknown())
                } else {
                    let all_string_keys = if entries.len() <= 256 {
                        known_keys.len() == entries.len()
                    } else {
                        entries.iter().all(|entry| {
                            matches!(
                                &curr_module[entry.key],
                                Expr::Literal {
                                    literal: Literal::String(_),
                                }
                            )
                        })
                    };
                    let key_ty = if all_string_keys {
                        self.string_ty()
                    } else if entries.len() <= 256 {
                        Ty::union(entries.iter().map(|entry| self.infer_expr(file, entry.key)))
                    } else {
                        self.get_common_type(
                            file,
                            entries.iter().map(|entry| entry.key),
                            self.unknown_ty(),
                        )
                    };
                    let value_ty = self.get_common_type(
                        file,
                        entries.iter().map(|entry| entry.value),
                        self.unknown_ty(),
                    );
                    (key_ty, value_ty)
                };

                let lit = if entries.len() <= 256 {
                    Some(Arc::new(DictLiteral {
                        expr: Some(InFile { file, value: expr }),
                        known_keys: known_keys.into_boxed_slice(),
                    }))
                } else {
                    None
                };

                TyKind::Dict(key_ty, value_ty, lit).intern()
            }
            Expr::DictComp { entry, .. } => {
                let key_ty = self.infer_expr(file, entry.key);
                let value_ty = self.infer_expr(file, entry.value);
                TyKind::Dict(key_ty, value_ty, None).intern()
            }
            Expr::Literal { literal } => match literal {
                Literal::Int(x) => TyKind::Int(i64::try_from(*x).ok()).intern(),
                Literal::Float => self.float_ty(),
                Literal::String(s) => TyKind::String(Some(*s)).intern(),
                Literal::Bytes => self.bytes_ty(),
                Literal::Bool(b) => TyKind::Bool(Some(*b)).intern(),
                Literal::None => self.none_ty(),
            },
            Expr::Unary {
                op,
                expr: unary_expr,
            } => {
                if let Some(op) = op {
                    self.infer_unary_expr(file, expr, *unary_expr, *op)
                } else {
                    self.unknown_ty()
                }
            }
            Expr::Binary { lhs, rhs, op } => {
                if let Some(op) = op {
                    self.infer_binary_expr(file, expr, *lhs, *rhs, op.clone())
                } else {
                    self.unknown_ty()
                }
            }
            Expr::Dot {
                expr: dot_expr,
                field,
            } => {
                let raw_receiver_ty = self.infer_expr(file, *dot_expr);
                // An incomplete access should not publish a result for the missing field.
                if field.is_missing() {
                    return self.unknown_ty();
                }

                self.infer_field_access(file, expr, raw_receiver_ty, field)
            }
            Expr::Index { lhs, index } => self.infer_index(file, expr, *lhs, *index),
            Expr::Call { callee, args } => self.infer_call(file, expr, *callee, args),
            Expr::Tuple { exprs } => TyKind::Tuple(Tuple::Simple(
                exprs
                    .iter()
                    .map(|expr| self.infer_expr(file, *expr))
                    .collect(),
            ))
            .intern(),
            Expr::If {
                if_expr,
                test,
                else_expr,
            } => {
                self.infer_expr(file, *test);
                let if_ty = self.infer_expr(file, *if_expr);
                let else_ty = self.infer_expr(file, *else_expr);
                match (if_ty.kind(), else_ty.kind()) {
                    (TyKind::List(t), TyKind::List(u)) if u.is_unknown() && !t.is_unknown() => {
                        Ty::list(t.clone())
                    }
                    (TyKind::List(u), TyKind::List(t)) if u.is_unknown() && !t.is_unknown() => {
                        Ty::list(t.clone())
                    }
                    (TyKind::Dict(k, v, _), TyKind::Dict(uk, uv, _))
                        if uk.is_unknown()
                            && uv.is_unknown()
                            && (!k.is_unknown() || !v.is_unknown()) =>
                    {
                        Ty::dict(k.clone(), v.clone(), None)
                    }
                    (TyKind::Dict(uk, uv, _), TyKind::Dict(k, v, _))
                        if uk.is_unknown()
                            && uv.is_unknown()
                            && (!k.is_unknown() || !v.is_unknown()) =>
                    {
                        Ty::dict(k.clone(), v.clone(), None)
                    }
                    _ => Ty::union([if_ty, else_ty].into_iter()),
                }
            }
            Expr::Slice {
                lhs,
                start,
                end,
                step,
            } => self.infer_slice(file, expr, *lhs, [*start, *end, *step]),
            Expr::Paren { expr } => self.infer_expr(file, *expr),
            Expr::Lambda { func, body } => TyKind::Function(FunctionDef::Lambda {
                func: *func,
                body: InFile { file, value: *body },
            })
            .intern(),
            Expr::Missing => self.unknown_ty(),
        };
        self.set_expr_type(file, expr, ty)
    }

    pub(super) fn set_expr_type(&mut self, file: File, expr: ExprId, ty: Ty) -> Ty {
        if self.cx.flow_node_in_progress.is_empty()
            && (self.cx.active_params.is_empty() || !ty.is_unknown())
        {
            self.cx
                .memo
                .file_mut(file)
                .type_of_expr
                .insert(expr, ty.clone());
        }
        ty
    }
}

pub(super) fn with_attr_source(ty: Ty, source: InFile<SyntaxNodePtr>) -> Ty {
    match ty.kind() {
        TyKind::Attribute(Some(attr)) => {
            let mut attr = attr.clone();
            attr.source = Some(source);
            TyKind::Attribute(Some(attr)).intern()
        }
        TyKind::Union(tys)
            if tys
                .iter()
                .any(|t| matches!(t.kind(), TyKind::Attribute(Some(_)))) =>
        {
            Ty::union(tys.iter().map(|t| match t.kind() {
                TyKind::Attribute(Some(attr)) => {
                    let mut attr = attr.clone();
                    attr.source = Some(source);
                    TyKind::Attribute(Some(attr)).intern()
                }
                _ => t.clone(),
            }))
        }
        _ => ty,
    }
}

pub(super) fn keyword_arg_name_ptr(
    db: &dyn crate::Db,
    file: File,
    expr: ExprId,
) -> Option<InFile<SyntaxNodePtr>> {
    let ptr = source_map(db, file).expr_map_back.get(&expr)?;
    let node = ptr
        .syntax_node_ptr()
        .try_to_node(&parse(db, file).syntax(db))?;
    let kw_arg = ast::KeywordArgument::cast(node.parent()?)?;
    let name = kw_arg.name()?;
    Some(InFile {
        file,
        value: SyntaxNodePtr::new(name.syntax()),
    })
}
