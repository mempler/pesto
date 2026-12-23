//! Narrow a name on one side of a condition using its incoming type.
//! The flow graph owns traversal and caching. Recursive tests share the
//! lowered module and never evaluate arbitrary expressions for evidence.

use pesto_syntax::ast;
use pesto_syntax::ast::BinaryOp;
use pesto_syntax::ast::CmpOp;
use pesto_syntax::ast::LogicOp;
use pesto_syntax::ast::MemberOp;
use pesto_syntax::ast::UnaryOp;

use crate::Name;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::Literal;
use crate::def::Module;
use crate::typeck::Protocol;
use crate::typeck::Provider;
use crate::typeck::RuleKind;
use crate::typeck::Tuple;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;
use crate::typeck::builtins::builtin_types;

impl TyContext<'_> {
    pub(in crate::typeck::infer) fn strip_falsy_ty(&self, ty: &Ty) -> Ty {
        self.narrow_by_truthiness(ty, true)
    }

    fn narrow_by_truthiness(&self, ty: &Ty, is_true: bool) -> Ty {
        // Keep values of unknown truthiness on both branches.
        let possible = |t: &Ty| match t.kind() {
            TyKind::None => !is_true,
            TyKind::Bool(Some(value)) => *value == is_true,
            TyKind::Int(Some(value)) => (*value != 0) == is_true,
            TyKind::String(Some(s)) => s.value(self.db).is_empty() != is_true,
            TyKind::Tuple(Tuple::Simple(items)) => items.is_empty() != is_true,
            TyKind::Function(_)
            | TyKind::BuiltinFunction(_)
            | TyKind::IntrinsicFunction(_, _)
            | TyKind::Rule(_)
            | TyKind::Macro(_)
            | TyKind::Subrule(_)
            | TyKind::Provider(_)
            | TyKind::ProviderRawConstructor(_, _)
            | TyKind::Tag(_)
            | TyKind::ModuleExtension(_)
            | TyKind::Struct(_) => is_true,
            _ => true,
        };
        match ty.kind() {
            TyKind::Union(tys) => Ty::union(tys.iter().filter(|t| possible(t)).cloned()),
            _ if possible(ty) => ty.clone(),
            _ => Ty::never(),
        }
    }

    pub(in crate::typeck::infer) fn unwrap_paren_expr(
        file_module: &Module,
        mut expr: ExprId,
    ) -> ExprId {
        while let Expr::Paren { expr: inner } = &file_module[expr] {
            expr = *inner;
        }
        expr
    }

    fn expr_as_target_name(file_module: &Module, expr: ExprId, target_name: &Name) -> bool {
        matches!(
            &file_module[Self::unwrap_paren_expr(file_module, expr)],
            Expr::Name { name } if name == target_name
        )
    }

    fn type_argument(file_module: &Module, expr: ExprId) -> Option<ExprId> {
        let Expr::Call { callee, args } = &file_module[Self::unwrap_paren_expr(file_module, expr)]
        else {
            return None;
        };
        let Expr::Name { name } = &file_module[Self::unwrap_paren_expr(file_module, *callee)]
        else {
            return None;
        };
        let [Argument::Simple { expr }] = args.as_ref() else {
            return None;
        };
        (name.as_str() == "type").then_some(*expr)
    }

    fn expr_as_type_call_target(file_module: &Module, expr: ExprId, target_name: &Name) -> bool {
        Self::type_argument(file_module, expr)
            .is_some_and(|argument| Self::expr_as_target_name(file_module, argument, target_name))
    }

    fn type_name_from_expr(&self, file_module: &Module, expr: ExprId) -> Option<String> {
        let expr = Self::unwrap_paren_expr(file_module, expr);
        match &file_module[expr] {
            Expr::Literal {
                literal: Literal::String(s),
            } => Some(s.value(self.db).to_string()),
            Expr::Call { .. } => {
                let argument = Self::type_argument(file_module, expr)?;
                let inner = Self::unwrap_paren_expr(file_module, argument);
                let type_name = match &file_module[inner] {
                    Expr::Tuple { .. } => "tuple",
                    Expr::List { .. } => "list",
                    Expr::Dict { .. } => "dict",
                    Expr::Literal {
                        literal: Literal::String(_),
                    } => "string",
                    Expr::Literal {
                        literal: Literal::Int(_),
                    } => "int",
                    Expr::Literal {
                        literal: Literal::Bool(_),
                    } => "bool",
                    Expr::Literal {
                        literal: Literal::Float,
                    } => "float",
                    Expr::Literal {
                        literal: Literal::None,
                    } => "NoneType",
                    Expr::Literal {
                        literal: Literal::Bytes,
                    } => "bytes",
                    _ => return None,
                };
                Some(type_name.to_string())
            }
            _ => None,
        }
    }

    fn literal_expr_to_ty(&self, file_module: &Module, expr: ExprId) -> Option<Ty> {
        let expr = Self::unwrap_paren_expr(file_module, expr);
        match &file_module[expr] {
            Expr::Literal {
                literal: Literal::None,
            } => Some(self.none_ty()),
            Expr::Name { name } if name.as_str() == "None" => Some(self.none_ty()),
            Expr::Literal {
                literal: Literal::Bool(b),
            } => Some(TyKind::Bool(Some(*b)).intern()),
            Expr::Literal {
                literal: Literal::Int(i),
            } => i64::try_from(*i)
                .ok()
                .map(|v| TyKind::Int(Some(v)).intern()),
            Expr::Literal {
                literal: Literal::String(s),
            } => Some(TyKind::String(Some(*s)).intern()),
            Expr::Unary {
                op: Some(UnaryOp::Arith(ast::UnaryArithOp::Sub)),
                expr: inner,
            } => match &file_module[Self::unwrap_paren_expr(file_module, *inner)] {
                Expr::Literal {
                    literal: Literal::Int(i),
                } => i64::try_from(*i)
                    .ok()
                    .and_then(i64::checked_neg)
                    .map(|v| TyKind::Int(Some(v)).intern()),
                _ => None,
            },
            _ => None,
        }
    }

    fn literal_string_expr(&self, file_module: &Module, expr: ExprId) -> Option<String> {
        match &file_module[Self::unwrap_paren_expr(file_module, expr)] {
            Expr::Literal {
                literal: Literal::String(s),
            } => Some(s.value(self.db).to_string()),
            _ => None,
        }
    }

    fn narrow_ty_eq_literal(ty: &Ty, lit_ty: &Ty) -> Ty {
        let matches_lit = |t: &Ty| match (t.kind(), lit_ty.kind()) {
            (TyKind::Any | TyKind::Unknown, _) => true,
            (TyKind::None, TyKind::None) => true,
            (TyKind::Bool(None), TyKind::Bool(_)) => true,
            (TyKind::Bool(Some(a)), TyKind::Bool(Some(b))) => a == b,
            (TyKind::Int(None), TyKind::Int(_)) => true,
            (TyKind::Int(Some(a)), TyKind::Int(Some(b))) => a == b,
            (TyKind::String(None), TyKind::String(_)) => true,
            (TyKind::String(Some(a)), TyKind::String(Some(b))) => a == b,
            _ => false,
        };
        match ty.kind() {
            TyKind::Union(tys) => {
                if tys.iter().any(matches_lit) {
                    lit_ty.clone()
                } else {
                    Ty::never()
                }
            }
            _ if matches_lit(ty) => lit_ty.clone(),
            _ => Ty::never(),
        }
    }

    fn narrow_ty_ne_literal(ty: &Ty, lit_ty: &Ty) -> Ty {
        let subtract_from = |t: &Ty| -> Ty {
            match (t.kind(), lit_ty.kind()) {
                (TyKind::None, TyKind::None) => Ty::never(),
                (TyKind::Bool(None), TyKind::Bool(Some(b))) => TyKind::Bool(Some(!b)).intern(),
                (TyKind::Bool(Some(a)), TyKind::Bool(Some(b))) if a == b => Ty::never(),
                (TyKind::Int(Some(a)), TyKind::Int(Some(b))) if a == b => Ty::never(),
                (TyKind::String(Some(a)), TyKind::String(Some(b))) if a == b => Ty::never(),
                _ => t.clone(),
            }
        };
        match ty.kind() {
            TyKind::Union(tys) => Ty::union(tys.iter().map(subtract_from)),
            _ => subtract_from(ty),
        }
    }

    fn ty_matches_type_name(&self, ty: &Ty, type_name: &str) -> Option<bool> {
        Some(match type_name {
            "string" => matches!(ty.kind(), TyKind::String(_)),
            "int" => matches!(ty.kind(), TyKind::Int(_)),
            "float" => matches!(ty.kind(), TyKind::Float),
            "bool" => matches!(ty.kind(), TyKind::Bool(_)),
            "NoneType" => matches!(ty.kind(), TyKind::None),
            "list" => matches!(ty.kind(), TyKind::List(_)),
            "dict" => matches!(ty.kind(), TyKind::Dict(_, _, _)),
            "tuple" => matches!(ty.kind(), TyKind::Tuple(_)),
            "depset" => matches!(ty.kind(), TyKind::Depset(_)),
            "function" => matches!(ty.kind(), TyKind::Function(_)),
            "builtin_function_or_method" => matches!(
                ty.kind(),
                TyKind::BuiltinFunction(_) | TyKind::IntrinsicFunction(_, _)
            ),
            "struct" => matches!(ty.kind(), TyKind::Struct(_)),
            "range" => matches!(ty.kind(), TyKind::Range),
            "bytes" => matches!(ty.kind(), TyKind::Bytes),
            "Target" => matches!(ty.kind(), TyKind::Target),
            "rule" => matches!(ty.kind(), TyKind::Rule(_)),
            "provider" => matches!(ty.kind(), TyKind::Provider(_)),
            other => match ty.kind() {
                TyKind::BuiltinType(b, _) => b.name(self.db).as_str() == other,
                TyKind::ProviderInstance(Provider::Builtin(p)) => p.name(self.db).as_str() == other,
                _ if builtin_types(self.db).types(self.db).contains_key(other) => false,
                _ => return None,
            },
        })
    }

    fn concrete_ty_for_type_name(&self, type_name: &str) -> Option<Ty> {
        Some(match type_name {
            "string" => self.string_ty(),
            "int" => self.int_ty(),
            "float" => self.float_ty(),
            "bool" => self.bool_ty(),
            "NoneType" => self.none_ty(),
            "list" => Ty::list(self.unknown_ty()),
            "dict" => Ty::dict(self.unknown_ty(), self.unknown_ty(), None),
            "tuple" => TyKind::Tuple(Tuple::Variable(self.unknown_ty())).intern(),
            "depset" => TyKind::Depset(self.unknown_ty()).intern(),
            "function" | "builtin_function_or_method" => {
                TyKind::Protocol(Protocol::Callable).intern()
            }
            "struct" => TyKind::Struct(None).intern(),
            "range" => TyKind::Range.intern(),
            "bytes" => self.bytes_ty(),
            "Target" => TyKind::Target.intern(),
            "rule" => TyKind::Rule(crate::typeck::Rule {
                kind: RuleKind::Build,
                doc: None,
                attrs: None,
            })
            .intern(),
            "provider" => self.unknown_ty(),
            other => builtin_types(self.db).types(self.db).get(other)?.clone(),
        })
    }

    fn narrow_ty_by_type_name(&self, ty: &Ty, type_name: &str, positive: bool) -> Ty {
        let Some(concrete) = self.concrete_ty_for_type_name(type_name) else {
            return ty.clone();
        };
        if positive {
            match ty.kind() {
                TyKind::Any | TyKind::Unknown => concrete,
                TyKind::Union(tys) => {
                    let mut matched = Vec::new();
                    let mut has_dynamic = false;
                    for variant in tys {
                        match variant.kind() {
                            TyKind::Any | TyKind::Unknown => has_dynamic = true,
                            _ if self.ty_matches_type_name(variant, type_name) == Some(true) => {
                                matched.push(variant.clone());
                            }
                            _ => {}
                        }
                    }
                    if !matched.is_empty() {
                        Ty::union(matched.into_iter())
                    } else if has_dynamic {
                        concrete
                    } else {
                        Ty::never()
                    }
                }
                _ if self.ty_matches_type_name(ty, type_name) == Some(true) => ty.clone(),
                _ => Ty::never(),
            }
        } else {
            match ty.kind() {
                TyKind::Union(tys) => Ty::union(
                    tys.iter()
                        .filter(|variant| {
                            self.ty_matches_type_name(variant, type_name) != Some(true)
                        })
                        .cloned(),
                ),
                _ if self.ty_matches_type_name(ty, type_name) == Some(true) => Ty::never(),
                _ => ty.clone(),
            }
        }
    }

    pub(super) fn narrow_ty_by_condition(
        &self,
        file_module: &Module,
        target_name: &Name,
        ty: &Ty,
        cond: ExprId,
        is_true: bool,
    ) -> Ty {
        if matches!(ty.kind(), TyKind::Never | TyKind::Unbound) {
            return ty.clone();
        }
        let narrow = |incoming: &Ty, expr, branch| {
            self.narrow_ty_by_condition(file_module, target_name, incoming, expr, branch)
        };
        let cond = Self::unwrap_paren_expr(file_module, cond);
        match &file_module[cond] {
            Expr::Unary {
                op: Some(UnaryOp::Not),
                expr: inner,
            } => narrow(ty, *inner, !is_true),
            Expr::Binary {
                lhs,
                rhs,
                op: Some(BinaryOp::Logic(op)),
            } => match (op, is_true) {
                // Both operands must agree for a true AND or a false OR.
                (LogicOp::And, true) | (LogicOp::Or, false) => {
                    let after_lhs = narrow(ty, *lhs, is_true);
                    narrow(&after_lhs, *rhs, is_true)
                }
                // Otherwise the left operand can short-circuit. The right
                // operand only sees values from the opposite branch.
                (LogicOp::And, false) | (LogicOp::Or, true) => {
                    let short_circuit = narrow(ty, *lhs, is_true);
                    let continued = narrow(ty, *lhs, !is_true);
                    let after_rhs = narrow(&continued, *rhs, is_true);
                    Ty::union([short_circuit, after_rhs].into_iter())
                }
            },
            Expr::Name { name } if name == target_name => self.narrow_by_truthiness(ty, is_true),
            Expr::Binary {
                lhs,
                rhs,
                op: Some(BinaryOp::Cmp(op @ (CmpOp::Eq | CmpOp::Ne))),
            } => {
                let effective_eq = (*op == CmpOp::Eq) == is_true;
                // Handle `type(x) == "..."` / `type(x) == type(())` (either operand order).
                let type_name_opt =
                    if Self::expr_as_type_call_target(file_module, *lhs, target_name) {
                        self.type_name_from_expr(file_module, *rhs)
                    } else if Self::expr_as_type_call_target(file_module, *rhs, target_name) {
                        self.type_name_from_expr(file_module, *lhs)
                    } else {
                        None
                    };
                if let Some(type_name) = type_name_opt {
                    return self.narrow_ty_by_type_name(ty, &type_name, effective_eq);
                }

                // The literal decoder also handles None and parenthesized values.
                let lit_ty_opt = if Self::expr_as_target_name(file_module, *lhs, target_name) {
                    self.literal_expr_to_ty(file_module, *rhs)
                } else if Self::expr_as_target_name(file_module, *rhs, target_name) {
                    self.literal_expr_to_ty(file_module, *lhs)
                } else {
                    None
                };
                if let Some(lit_ty) = lit_ty_opt {
                    return if effective_eq {
                        Self::narrow_ty_eq_literal(ty, &lit_ty)
                    } else {
                        Self::narrow_ty_ne_literal(ty, &lit_ty)
                    };
                }

                ty.clone()
            }
            Expr::Binary {
                lhs,
                rhs,
                op: Some(BinaryOp::MemberOp(op @ (MemberOp::In | MemberOp::NotIn))),
            } => {
                let effective_in = (*op == MemberOp::In) == is_true;
                let rhs_unwrapped = Self::unwrap_paren_expr(file_module, *rhs);
                let (Expr::Tuple { exprs: elems } | Expr::List { exprs: elems }) =
                    &file_module[rhs_unwrapped]
                else {
                    return ty.clone();
                };
                if Self::expr_as_type_call_target(file_module, *lhs, target_name) {
                    let Some(names) = elems
                        .iter()
                        .map(|e| self.literal_string_expr(file_module, *e))
                        .collect::<Option<Vec<_>>>()
                    else {
                        return ty.clone();
                    };
                    if effective_in {
                        Ty::union(
                            names
                                .iter()
                                .map(|n| self.narrow_ty_by_type_name(ty, n, true)),
                        )
                    } else {
                        names.iter().fold(ty.clone(), |acc, n| {
                            self.narrow_ty_by_type_name(&acc, n, false)
                        })
                    }
                } else if Self::expr_as_target_name(file_module, *lhs, target_name) {
                    let Some(lit_tys) = elems
                        .iter()
                        .map(|e| self.literal_expr_to_ty(file_module, *e))
                        .collect::<Option<Vec<_>>>()
                    else {
                        return ty.clone();
                    };
                    if effective_in {
                        Ty::union(lit_tys.iter().map(|l| Self::narrow_ty_eq_literal(ty, l)))
                    } else {
                        lit_tys
                            .iter()
                            .fold(ty.clone(), |acc, l| Self::narrow_ty_ne_literal(&acc, l))
                    }
                } else {
                    ty.clone()
                }
            }
            _ => ty.clone(),
        }
    }
}
