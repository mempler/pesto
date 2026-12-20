use std::fs;
use std::path::Path;
use std::path::PathBuf;

use log::warn;
use starpls_bazel::builtin::ApiContext;
use starpls_bazel::builtin::Callable;
use starpls_bazel::builtin::Param;
use starpls_bazel::builtin::Value;
use starpls_bazel::Builtins;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::{self};

pub(crate) fn load_stub_builtins(paths: &[PathBuf]) -> Builtins {
    let mut builtins = Builtins::default();
    for path in paths {
        if path.is_dir() {
            for entry in walkdir::WalkDir::new(path).into_iter().flatten() {
                if entry.file_type().is_file() && is_stub_file(entry.path()) {
                    load_stub_file(entry.path(), &mut builtins);
                }
            }
        } else if path.is_file() {
            load_stub_file(path, &mut builtins);
        } else {
            warn!("stub path does not exist: {:?}", path);
        }
    }
    builtins
}

pub(crate) fn merge_builtins(base: &mut Builtins, extra: Builtins) {
    base.r#type.extend(extra.r#type);
    base.global.extend(extra.global);
}

fn is_stub_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("bzl" | "star" | "pyi")
    )
}

fn load_stub_file(path: &Path, builtins: &mut Builtins) {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) => {
            warn!("failed to read stub file {:?}: {}", path, err);
            return;
        }
    };
    parse_stub_source(&contents, builtins);
}

fn parse_stub_source(contents: &str, builtins: &mut Builtins) {
    let parse = starpls_syntax::parse_module(contents, &mut |_| {});
    let Some(module) = ast::Module::cast(parse.syntax()) else {
        return;
    };
    for stmt in module.statements() {
        match stmt {
            ast::Statement::Def(def_stmt) => {
                if let Some(value) = value_from_def(&def_stmt) {
                    builtins.global.push(value);
                }
            }
            ast::Statement::Assign(assign_stmt) => {
                if let Some(value) = value_from_assign(&assign_stmt) {
                    builtins.global.push(value);
                }
            }
            _ => {}
        }
    }
}

fn value_from_def(def_stmt: &ast::DefStmt) -> Option<Value> {
    let name = def_stmt.name()?.name()?.text().to_string();
    let doc = def_stmt
        .doc()
        .and_then(|s| s.value())
        .map(|s| s.to_string())
        .unwrap_or_default();
    let spec = def_stmt.spec();
    let spec_params: Vec<String> = spec
        .as_ref()
        .and_then(|s| s.parameter_types())
        .map(|pt| {
            pt.types()
                .map(|p| {
                    p.type_()
                        .map(|t| t.syntax().text().to_string().trim().to_string())
                        .unwrap_or_default()
                })
                .collect()
        })
        .unwrap_or_default();
    let return_type = def_stmt
        .return_type_annotation()
        .map(|t| t.syntax().text().to_string().trim().to_string())
        .or_else(|| {
            spec.as_ref()
                .and_then(|s| s.ret_type())
                .map(|t| t.syntax().text().to_string().trim().to_string())
        })
        .unwrap_or_default();

    let mut params = Vec::new();
    let mut spec_index = 0usize;
    for param in def_stmt
        .parameters()
        .into_iter()
        .flat_map(|ps| ps.parameters())
    {
        let is_bare_star = matches!(&param, ast::Parameter::ArgsList(p) if p.name().is_none());
        let ty = param
            .type_annotation()
            .map(|t| t.syntax().text().to_string().trim().to_string())
            .or_else(|| {
                param
                    .type_comment()
                    .and_then(|tc| tc.type_())
                    .map(|t| t.syntax().text().to_string().trim().to_string())
            })
            .or_else(|| {
                if is_bare_star {
                    None
                } else {
                    spec_params.get(spec_index).cloned()
                }
            })
            .unwrap_or_default();
        if !is_bare_star {
            spec_index += 1;
        }
        match param {
            ast::Parameter::Simple(p) => {
                let Some(pname) = p
                    .name()
                    .and_then(|n| n.name())
                    .map(|t| t.text().to_string())
                else {
                    continue;
                };
                let default_value = p
                    .default()
                    .map(|d| d.syntax().text().to_string().trim().to_string())
                    .unwrap_or_default();
                let is_mandatory = default_value.is_empty();
                params.push(Param {
                    name: pname,
                    r#type: ty,
                    doc: String::new(),
                    default_value,
                    is_mandatory,
                    is_star_arg: false,
                    is_star_star_arg: false,
                });
            }
            ast::Parameter::ArgsList(p) => {
                let pname = p
                    .name()
                    .and_then(|n| n.name())
                    .map(|t| t.text().to_string())
                    .unwrap_or_default();
                params.push(Param {
                    name: pname,
                    r#type: ty,
                    doc: String::new(),
                    default_value: String::new(),
                    is_mandatory: false,
                    is_star_arg: true,
                    is_star_star_arg: false,
                });
            }
            ast::Parameter::KwargsDict(p) => {
                let pname = p
                    .name()
                    .and_then(|n| n.name())
                    .map(|t| t.text().to_string())
                    .unwrap_or_default();
                params.push(Param {
                    name: pname,
                    r#type: ty,
                    doc: String::new(),
                    default_value: String::new(),
                    is_mandatory: false,
                    is_star_arg: false,
                    is_star_star_arg: true,
                });
            }
        }
    }

    Some(Value {
        name,
        r#type: "function".to_string(),
        callable: Some(Callable {
            param: params,
            return_type,
        }),
        doc,
        api_context: ApiContext::All as i32,
    })
}

fn value_from_assign(assign_stmt: &ast::AssignStmt) -> Option<Value> {
    let lhs = assign_stmt.lhs()?;
    let ast::Expression::Name(name_ref) = lhs else {
        return None;
    };
    let name = name_ref.name()?.text().to_string();
    let ty = assign_stmt
        .type_annotation()
        .map(|t| t.syntax().text().to_string().trim().to_string())
        .or_else(|| {
            assign_stmt
                .type_comment()
                .and_then(|tc| tc.type_())
                .map(|t| t.syntax().text().to_string().trim().to_string())
        })?;
    Some(Value {
        name,
        r#type: ty,
        callable: None,
        doc: String::new(),
        api_context: ApiContext::All as i32,
    })
}

#[cfg(test)]
mod tests {
    use starpls_bazel::Builtins;

    use super::parse_stub_source;

    #[test]
    fn test_load_stub_builtins() {
        let src = r#"
def custom_rule(name: str, srcs: list[str] = [], *args: int, **kwargs: Any) -> None:
    """A custom stub rule."""
    pass

CUSTOM_FLAG: bool = True
CUSTOM_CONST = 42  # type: int
UNANNOTATED = "skip"
"#;
        let mut builtins = Builtins::default();
        parse_stub_source(src, &mut builtins);
        assert_eq!(builtins.global.len(), 3);

        let func = &builtins.global[0];
        assert_eq!(func.name, "custom_rule");
        assert_eq!(func.doc, "A custom stub rule.");
        let callable = func.callable.as_ref().unwrap();
        assert_eq!(callable.return_type, "None");
        assert_eq!(callable.param.len(), 4);
        assert_eq!(callable.param[0].name, "name");
        assert_eq!(callable.param[0].r#type, "str");
        assert!(callable.param[0].is_mandatory);
        assert_eq!(callable.param[1].name, "srcs");
        assert_eq!(callable.param[1].r#type, "list[str]");
        assert_eq!(callable.param[1].default_value, "[]");
        assert!(!callable.param[1].is_mandatory);
        assert!(callable.param[2].is_star_arg);
        assert_eq!(callable.param[2].r#type, "int");
        assert!(callable.param[3].is_star_star_arg);

        assert_eq!(builtins.global[1].name, "CUSTOM_FLAG");
        assert_eq!(builtins.global[1].r#type, "bool");
        assert_eq!(builtins.global[2].name, "CUSTOM_CONST");
        assert_eq!(builtins.global[2].r#type, "int");
    }
}
