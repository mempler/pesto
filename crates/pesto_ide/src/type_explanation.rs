//! Both type requests select the same expression. Only explanations resolve
//! declarations and render the constraints recorded by the inference engine.
use pesto_common::Db as _;
use pesto_common::File;
use pesto_hir::ConstraintSource;
use pesto_hir::DisplayWithDb;
use pesto_hir::Name;
use pesto_hir::Param;
use pesto_hir::ScopeDef;
use pesto_hir::Semantics;
use pesto_hir::Type;
use pesto_syntax::T;
use pesto_syntax::TextRange;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;

use crate::Database;
use crate::FilePosition;
use crate::Location;
use crate::LocationLink;
use crate::goto_definition;
use crate::util::pick_best_token;

#[derive(Debug, Default)]
pub struct TypeExplanation {
    pub inferred_type: String,
    pub declaration: Option<Location>,
    pub evidence: Vec<String>,
    pub unknown_reason: Option<String>,
}

enum Subject {
    Parameter(Param),
    Function(TextRange),
    Expression(ast::Expression),
}

fn subject(
    db: &Database,
    FilePosition { file_id, pos }: FilePosition,
) -> Option<(File, Type, Subject)> {
    let file = db.get_file(file_id)?;
    if !file.api_context(db).is_starlark() {
        return None;
    }
    let sema = Semantics::new(db);
    let root = sema.parse(file).syntax(db);
    let token = pick_best_token(root.token_at_offset(pos), |kind| match kind {
        T![ident] => 2,
        kind if kind.is_trivia_token() => 0,
        _ => 1,
    })?;
    let node = token.parent()?;
    let expr = if let Some(name) = ast::Name::cast(node.clone())
        && let Some(parent) = name.syntax().parent()
    {
        if let Some(param) = ast::Parameter::cast(parent.clone()) {
            let (param, ty) = sema.resolve_param(file, &param)?;
            return Some((file, ty, Subject::Parameter(param)));
        }
        if let Some(stmt) = ast::DefStmt::cast(parent.clone()) {
            let ty = sema.callable_for_def(file, stmt)?.ty(db);
            return Some((file, ty, Subject::Function(name.syntax().text_range())));
        }
        ast::Expression::cast(parent)?
    } else {
        node.ancestors().find_map(ast::Expression::cast)?
    };
    Some((
        file,
        sema.type_of_expr(file, &expr)?,
        Subject::Expression(expr),
    ))
}

pub(crate) fn inferred_type(db: &Database, pos: FilePosition) -> Option<String> {
    let (_, ty, _) = subject(db, pos)?;
    Some(ty.display(db).to_string())
}

pub(crate) fn explain_type(db: &Database, pos: FilePosition) -> Option<TypeExplanation> {
    let (file, ty, subject) = subject(db, pos)?;
    let mut info = TypeExplanation {
        inferred_type: ty.display(db).to_string(),
        ..TypeExplanation::default()
    };
    match subject {
        Subject::Parameter(param) => info.parameter(db, &param, &ty),
        Subject::Function(range) => {
            info.declaration = Some(Location {
                file_id: pos.file_id,
                range,
            });
            info.evidence
                .push("This is the function definition.".into());
        }
        Subject::Expression(expr) => info.expression(db, file, pos, &expr, &ty),
    }
    if ty.is_unknown() && info.unknown_reason.is_none() {
        info.unknown_reason =
            Some("Inference could not determine a concrete type for this expression.".into());
    }
    Some(info)
}

impl TypeExplanation {
    fn parameter(&mut self, db: &Database, param: &Param, ty: &Type) {
        self.declaration = param.syntax_node_ptr(db).map(|ptr| Location {
            file_id: ptr.file.id(db),
            range: ptr.value.text_range(),
        });
        let Some((declared, constraints)) = param.inference_evidence(db) else {
            return;
        };
        for (source, constraint) in constraints {
            let hint = constraint.display(db);
            self.evidence.push(match source {
                ConstraintSource::Annotation => {
                    if ty.is_unknown() && constraint.is_unknown() {
                        self.unknown_reason =
                            Some("The parameter annotation does not specify a known type.".into());
                    }
                    format!("The annotation resolves to {hint}.")
                }
                ConstraintSource::Rule => format!("The rule binds this parameter to {hint}."),
                ConstraintSource::Docstring => format!("The docstring specifies {hint}."),
                ConstraintSource::Default => format!("The default value has type {hint}."),
                ConstraintSource::Body => format!("Use in the function body suggests {hint}."),
                ConstraintSource::Caller => format!("A caller supplies {hint}."),
            });
        }
        if ty.is_narrowed_union_of(&declared) {
            self.evidence.push(format!(
                "Control flow narrows {} to {} here.",
                declared.display(db),
                self.inferred_type
            ));
        }
        if ty.is_unknown() && self.unknown_reason.is_none() {
            self.unknown_reason =
                Some("The available constraints do not determine the parameter type.".into());
        }
    }

    fn expression(
        &mut self,
        db: &Database,
        file: File,
        pos: FilePosition,
        expr: &ast::Expression,
        ty: &Type,
    ) {
        let sema = Semantics::new(db);
        match expr {
            ast::Expression::Name(name) => {
                let name = Name::from_ast_name_ref(name.clone());
                let def = sema
                    .scope_for_expr(file, expr)
                    .and_then(|scope| scope.resolve_name(&name).into_iter().next());
                match def {
                    Some(ScopeDef::Parameter(param)) => return self.parameter(db, &param, ty),
                    Some(ScopeDef::LoadItem(item)) => {
                        if let Some(label) = item.module_label(db) {
                            self.evidence.push(format!(
                                "The load statement imports {} from {label}.",
                                item.name(db).as_str()
                            ));
                            if ty.is_unknown() {
                                self.unknown_reason = Some(
                                    if sema.def_for_load_item(&item).is_none() {
                                        format!(
                                            "The imported definition could not be resolved in {label}."
                                        )
                                    } else {
                                        format!("The definition in {label} has no known type.")
                                    },
                                );
                            }
                        }
                    }
                    Some(ScopeDef::Callable(func)) => {
                        let origin = if func.is_user_defined() {
                            "function"
                        } else {
                            "built-in"
                        };
                        self.evidence.push(format!(
                            "{} resolves to a {origin} declaration.",
                            name.as_str()
                        ));
                    }
                    Some(def) => {
                        let declared = def.ty(db);
                        if !declared.is_unknown() {
                            self.evidence.push(format!(
                                "{} is bound to {}.",
                                name.as_str(),
                                declared.display(db)
                            ));
                            if ty.is_narrowed_union_of(&declared) {
                                self.evidence.push(format!(
                                    "Control flow narrows it to {} here.",
                                    self.inferred_type
                                ));
                            }
                        }
                    }
                    None if ty.is_unknown() => {
                        self.unknown_reason = Some(format!(
                            "No binding for {} was resolved in this scope.",
                            name.as_str()
                        ));
                    }
                    None => {}
                }
            }
            ast::Expression::Dot(dot) => {
                if let Some(receiver) = dot.expr().and_then(|expr| sema.type_of_expr(file, &expr))
                    && let Some(field) = dot.field().and_then(|name| name.name())
                {
                    let name = field.text();
                    if let Some((view, input)) = receiver.attribute_input(db, name) {
                        self.evidence.push(format!(
                            "The attribute {name} accepts {}. This access uses the {view} view.",
                            input.display(db)
                        ));
                        if ty.is_unknown() {
                            self.unknown_reason = Some(format!(
                                "The declaration does not establish a type for {name} in the {view} view."
                            ));
                        }
                    } else {
                        self.evidence.push(format!(
                            "The receiver of {name} has type {}.",
                            receiver.display(db)
                        ));
                        if ty.is_unknown() {
                            self.unknown_reason = Some(format!(
                                "The receiver does not establish a type for {name}."
                            ));
                        }
                    }
                }
            }
            ast::Expression::Call(call) => {
                if let Some(callable) = sema.resolve_call_expr(file, call) {
                    self.evidence.push(format!(
                        "This is the result of calling {}.",
                        callable.name(db).as_str()
                    ));
                } else if ty.is_unknown() {
                    self.unknown_reason = Some("The call target could not be resolved.".into());
                }
                return;
            }
            ast::Expression::Literal(_) => {
                self.evidence
                    .push("The literal determines its type.".into());
                return;
            }
            _ => return,
        }
        self.declaration = goto_definition::goto_definition(db, pos, false)
            .into_iter()
            .flatten()
            .find_map(|link| match link {
                LocationLink::Local {
                    target_selection_range,
                    target_file_id,
                    ..
                } => Some(Location {
                    file_id: target_file_id,
                    range: target_selection_range,
                }),
                _ => None,
            });
    }
}
