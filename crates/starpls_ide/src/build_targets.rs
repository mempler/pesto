use starpls_bazel::APIContext;
use starpls_common::parse;
use starpls_common::Db as _;
use starpls_common::FileId;
use starpls_common::FileInfo;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstToken;
use starpls_syntax::ast::{self};
use starpls_syntax::TextRange;
use starpls_syntax::TextSize;
use starpls_syntax::T;

use crate::util::pick_best_token;
use crate::Database;
use crate::FilePosition;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BuildTargetInfo {
    pub(crate) file_id: FileId,
    pub(crate) package: String,
    pub(crate) name: String,
    pub(crate) rule_kind: String,
    #[allow(dead_code)]
    pub(crate) call_range: TextRange,
    pub(crate) name_range: TextRange,
    pub(crate) name_literal_range: TextRange,
    pub(crate) visibility: Option<Vec<String>>,
    pub(crate) leading_doc: Option<String>,
    pub(crate) srcs_count: Option<usize>,
    pub(crate) deps_count: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct BuildFileTargets {
    pub(crate) default_visibility: Vec<String>,
    pub(crate) targets: Vec<BuildTargetInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TargetRefKind {
    DeclarationName,
    ColonRelative,
    ExplicitPackage { pkg: String },
    ImplicitPackage { pkg: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TargetReference {
    pub(crate) file_id: FileId,
    pub(crate) range: TextRange,
    pub(crate) kind: TargetRefKind,
}

fn inner_string_range(tok: &ast::String, value: &str, offset: u32) -> TextRange {
    let start = tok.syntax().text_range().start() + TextSize::from(offset);
    let end = start + TextSize::from(value.len() as u32);
    TextRange::new(start, end)
}

fn string_list_values(expr: &ast::Expression) -> Option<Vec<String>> {
    let ast::Expression::List(list) = expr else {
        return None;
    };
    let mut out = Vec::new();
    for elem in list.elements() {
        let ast::Expression::Literal(lit) = elem else {
            return None;
        };
        let ast::LiteralKind::String(s) = lit.kind() else {
            return None;
        };
        out.push(s.value()?.to_string());
    }
    Some(out)
}

fn list_len(expr: &ast::Expression) -> Option<usize> {
    let ast::Expression::List(list) = expr else {
        return None;
    };
    Some(list.elements().count())
}

fn leading_comment_doc(source: &str, stmt_start: TextSize) -> Option<String> {
    let start_idx: usize = stmt_start.into();
    let prefix = &source[..start_idx];
    let mut lines: Vec<&str> = Vec::new();
    for line in prefix.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if lines.is_empty() {
                continue;
            }
            break;
        }
        if let Some(comment) = trimmed.strip_prefix('#') {
            lines.push(comment.trim_start());
        } else {
            break;
        }
    }
    if lines.is_empty() {
        None
    } else {
        lines.reverse();
        Some(lines.join("\n"))
    }
}

pub(crate) fn targets_in_build_file(db: &Database, file_id: FileId) -> Option<BuildFileTargets> {
    let file = db.get_file(file_id)?;
    if !matches!(
        file.info(db),
        Some(FileInfo::Bazel {
            api_context: APIContext::Build,
            is_external: false,
        })
    ) {
        return None;
    }

    let package = db.resolve_build_file(file_id).unwrap_or_default();
    let source = file.contents(db);
    let root = parse(db, file).syntax(db);
    let module = ast::Module::cast(root)?;
    let mut result = BuildFileTargets::default();

    for stmt in module.statements() {
        let ast::Statement::Expr(ast::Expression::Call(call)) = stmt else {
            continue;
        };
        let Some(ast::Expression::Name(callee)) = call.callee() else {
            continue;
        };
        let Some(rule_name_tok) = callee.name() else {
            continue;
        };
        let rule_kind = rule_name_tok.text();
        let Some(args) = call.arguments() else {
            continue;
        };

        if rule_kind == "package" {
            for arg in args.arguments() {
                if let ast::Argument::Keyword(kw) = arg {
                    if kw
                        .name()
                        .and_then(|n| n.name())
                        .is_some_and(|t| t.text() == "default_visibility")
                    {
                        if let Some(expr) = kw.expr() {
                            if let Some(vis) = string_list_values(&expr) {
                                result.default_visibility = vis;
                            }
                        }
                    }
                }
            }
            continue;
        }

        if rule_kind == "exports_files" {
            let mut visibility = None;
            let mut files_list: Option<ast::ListExpr> = None;
            let mut pos_idx = 0usize;
            for arg in args.arguments() {
                match arg {
                    ast::Argument::Simple(s) => {
                        if pos_idx == 0 {
                            if let Some(ast::Expression::List(list)) = s.expr() {
                                files_list = Some(list);
                            }
                        }
                        pos_idx += 1;
                    }
                    ast::Argument::Keyword(kw) => {
                        let Some(kw_name) = kw.name().and_then(|n| n.name()) else {
                            continue;
                        };
                        if kw_name.text() == "visibility" {
                            if let Some(expr) = kw.expr() {
                                visibility = string_list_values(&expr);
                            }
                        } else if kw_name.text() == "srcs" {
                            if let Some(ast::Expression::List(list)) = kw.expr() {
                                files_list = Some(list);
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some(list) = files_list {
                let doc = leading_comment_doc(source, call.syntax().text_range().start());
                for elem in list.elements() {
                    if let ast::Expression::Literal(lit) = elem {
                        if let ast::LiteralKind::String(s) = lit.kind() {
                            if let Some((val, offset)) = s.value_and_offset() {
                                result.targets.push(BuildTargetInfo {
                                    file_id,
                                    package: package.clone(),
                                    name: val.to_string(),
                                    rule_kind: "exports_files".to_string(),
                                    call_range: call.syntax().text_range(),
                                    name_range: inner_string_range(&s, &val, offset),
                                    name_literal_range: s.syntax().text_range(),
                                    visibility: visibility.clone(),
                                    leading_doc: doc.clone(),
                                    srcs_count: None,
                                    deps_count: None,
                                });
                            }
                        }
                    }
                }
            }
            continue;
        }

        let mut target_name: Option<(String, TextRange, TextRange)> = None;
        let mut visibility: Option<Vec<String>> = None;
        let mut srcs_count: Option<usize> = None;
        let mut deps_count: Option<usize> = None;

        for arg in args.arguments() {
            let ast::Argument::Keyword(kw) = arg else {
                continue;
            };
            let Some(kw_name_tok) = kw.name().and_then(|n| n.name()) else {
                continue;
            };
            let Some(expr) = kw.expr() else {
                continue;
            };
            match kw_name_tok.text() {
                "name" => {
                    if let ast::Expression::Literal(lit) = expr {
                        if let ast::LiteralKind::String(s) = lit.kind() {
                            if let Some((val, offset)) = s.value_and_offset() {
                                target_name = Some((
                                    val.to_string(),
                                    inner_string_range(&s, &val, offset),
                                    s.syntax().text_range(),
                                ));
                            }
                        }
                    }
                }
                "visibility" => {
                    visibility = string_list_values(&expr);
                }
                "srcs" => {
                    srcs_count = list_len(&expr);
                }
                "deps" => {
                    deps_count = list_len(&expr);
                }
                _ => {}
            }
        }

        if let Some((name, name_range, name_literal_range)) = target_name {
            let leading_doc = leading_comment_doc(source, call.syntax().text_range().start());
            result.targets.push(BuildTargetInfo {
                file_id,
                package: package.clone(),
                name,
                rule_kind: rule_kind.to_string(),
                call_range: call.syntax().text_range(),
                name_range,
                name_literal_range,
                visibility,
                leading_doc,
                srcs_count,
                deps_count,
            });
        }
    }

    Some(result)
}

pub(crate) fn parse_workspace_label(raw: &str, current_package: &str) -> Option<(String, String)> {
    if raw.is_empty() || raw.starts_with('@') {
        return None;
    }
    if let Some(target) = raw.strip_prefix(':') {
        if target.is_empty() || target.contains(':') {
            return None;
        }
        return Some((current_package.to_string(), target.to_string()));
    }
    if let Some(rest) = raw.strip_prefix("//") {
        if let Some((pkg, target)) = rest.split_once(':') {
            if target.is_empty() || target.contains(':') {
                return None;
            }
            return Some((pkg.to_string(), target.to_string()));
        }
        if rest.is_empty() {
            return None;
        }
        let target = rest.rsplit('/').next()?;
        if target.is_empty() {
            return None;
        }
        return Some((rest.to_string(), target.to_string()));
    }
    None
}

pub(crate) fn effective_visibility<'a>(
    target: &'a BuildTargetInfo,
    default_visibility: &'a [String],
) -> &'a [String] {
    target.visibility.as_deref().unwrap_or(default_visibility)
}

pub(crate) fn is_visible_to(target_pkg: &str, visibility: &[String], consumer_pkg: &str) -> bool {
    if target_pkg == consumer_pkg {
        return true;
    }
    if visibility.is_empty() {
        return false;
    }
    for spec in visibility {
        if spec == "//visibility:public" {
            return true;
        }
        if spec == "//visibility:private" {
            continue;
        }
        if let Some(pkg) = spec
            .strip_prefix("//")
            .and_then(|s| s.strip_suffix(":__pkg__"))
        {
            if consumer_pkg == pkg {
                return true;
            }
            continue;
        }
        if let Some(pkg) = spec
            .strip_prefix("//")
            .and_then(|s| s.strip_suffix(":__subpackages__"))
        {
            if pkg.is_empty()
                || consumer_pkg == pkg
                || consumer_pkg.starts_with(&format!("{}/", pkg))
            {
                return true;
            }
            continue;
        }
        // Conservative for package_group or unknown specs to avoid false positives.
        return true;
    }
    false
}

pub(crate) fn find_target_in_workspace(
    db: &Database,
    pkg: &str,
    name: &str,
) -> Option<(BuildTargetInfo, Vec<String>)> {
    let file_ids: Vec<FileId> = db.files.iter().map(|entry| *entry.key()).collect();
    for fid in file_ids {
        let Some(file) = db.get_file(fid) else {
            continue;
        };
        if !matches!(
            file.info(db),
            Some(FileInfo::Bazel {
                api_context: APIContext::Build,
                is_external: false,
            })
        ) {
            continue;
        }
        if db.resolve_build_file(fid).as_deref() != Some(pkg) {
            continue;
        }
        let Some(bf) = targets_in_build_file(db, fid) else {
            continue;
        };
        if let Some(target) = bf.targets.iter().find(|t| t.name == name) {
            let vis = effective_visibility(target, &bf.default_visibility).to_vec();
            return Some((target.clone(), vis));
        }
    }
    None
}

pub(crate) fn all_indexed_targets(db: &Database) -> Vec<BuildTargetInfo> {
    let file_ids: Vec<FileId> = db.files.iter().map(|entry| *entry.key()).collect();
    let mut out = Vec::new();
    for fid in file_ids {
        if let Some(bf) = targets_in_build_file(db, fid) {
            out.extend(bf.targets);
        }
    }
    out
}

pub(crate) fn target_at_position(
    db: &Database,
    FilePosition { file_id, pos }: FilePosition,
) -> Option<(String, String, TextRange)> {
    let file = db.get_file(file_id)?;
    let root = parse(db, file).syntax(db);
    let token = pick_best_token(root.token_at_offset(pos), |kind| match kind {
        T![ident] => 2,
        T!['('] | T![')'] | T!['['] | T![']'] | T!['{'] | T!['}'] => 0,
        kind if kind.is_trivia_token() => 0,
        _ => 1,
    })?;
    let lit = ast::LiteralExpr::cast(token.parent()?)?;
    let ast::LiteralKind::String(str_tok) = lit.kind() else {
        return None;
    };
    let (value, offset) = str_tok.value_and_offset()?;
    let inner_range = inner_string_range(&str_tok, &value, offset);
    let current_pkg = db.resolve_build_file(file_id).unwrap_or_default();

    // Case 1: cursor is on `name = "<target>"` in a top-level BUILD target call.
    if let Some(kw) = lit.syntax().parent().and_then(ast::KeywordArgument::cast) {
        if kw
            .name()
            .and_then(|n| n.name())
            .is_some_and(|t| t.text() == "name")
            && matches!(
                file.info(db),
                Some(FileInfo::Bazel {
                    api_context: APIContext::Build,
                    is_external: false,
                })
            )
        {
            if let Some(bf) = targets_in_build_file(db, file_id) {
                if bf.targets.iter().any(|t| t.name == value.as_ref()) {
                    return Some((current_pkg, value.to_string(), inner_range));
                }
            }
        }
    }

    // Case 2: cursor is on a workspace label string literal referencing an indexed target.
    let (pkg, name) = parse_workspace_label(&value, &current_pkg)?;
    find_target_in_workspace(db, &pkg, &name)?;
    Some((pkg, name, inner_range))
}

pub(crate) fn find_target_references(
    db: &Database,
    target_pkg: &str,
    target_name: &str,
) -> Vec<TargetReference> {
    let file_ids: Vec<FileId> = db.files.iter().map(|entry| *entry.key()).collect();
    let mut refs = Vec::new();

    for fid in file_ids {
        let Some(file) = db.get_file(fid) else {
            continue;
        };
        let Some(FileInfo::Bazel {
            api_context,
            is_external: false,
        }) = file.info(db)
        else {
            continue;
        };
        let is_build = api_context == APIContext::Build;
        if !is_build && !matches!(api_context, APIContext::Bzl | APIContext::Scl) {
            continue;
        }
        let current_pkg = if is_build {
            db.resolve_build_file(fid).unwrap_or_default()
        } else {
            String::new()
        };

        if is_build && current_pkg == target_pkg {
            if let Some(bf) = targets_in_build_file(db, fid) {
                for t in bf.targets {
                    if t.name == target_name {
                        refs.push(TargetReference {
                            file_id: fid,
                            range: t.name_range,
                            kind: TargetRefKind::DeclarationName,
                        });
                    }
                }
            }
        }

        let root = parse(db, file).syntax(db);
        for node in root.descendants() {
            let Some(lit) = ast::LiteralExpr::cast(node) else {
                continue;
            };
            let ast::LiteralKind::String(str_tok) = lit.kind() else {
                continue;
            };
            let Some((val, offset)) = str_tok.value_and_offset() else {
                continue;
            };
            if !is_build && !val.starts_with("//") {
                continue;
            }
            let Some((pkg, name)) = parse_workspace_label(&val, &current_pkg) else {
                continue;
            };
            if pkg != target_pkg || name != target_name {
                continue;
            }
            let kind = if val.starts_with(':') {
                TargetRefKind::ColonRelative
            } else if val.contains(':') {
                TargetRefKind::ExplicitPackage { pkg }
            } else {
                TargetRefKind::ImplicitPackage { pkg }
            };
            refs.push(TargetReference {
                file_id: fid,
                range: inner_string_range(&str_tok, &val, offset),
                kind,
            });
        }
    }

    refs.sort_by_key(|r| (r.file_id, r.range.start(), r.range.end()));
    refs.dedup_by(|a, b| a.file_id == b.file_id && a.range == b.range);
    refs
}

#[cfg(test)]
mod tests {
    use starpls_bazel::APIContext;
    use starpls_common::Dialect;
    use starpls_common::FileInfo;
    use starpls_hir::Fixture;

    use super::*;
    use crate::Analysis;

    #[test]
    fn test_parse_workspace_label() {
        assert_eq!(
            parse_workspace_label(":foo", "a/b"),
            Some(("a/b".to_string(), "foo".to_string()))
        );
        assert_eq!(
            parse_workspace_label("//pkg:bar", "other"),
            Some(("pkg".to_string(), "bar".to_string()))
        );
        assert_eq!(
            parse_workspace_label("//:root", "other"),
            Some(("".to_string(), "root".to_string()))
        );
        assert_eq!(
            parse_workspace_label("//pkg/sub", "other"),
            Some(("pkg/sub".to_string(), "sub".to_string()))
        );
        assert_eq!(parse_workspace_label("@ext//pkg:foo", "a"), None);
        assert_eq!(parse_workspace_label("plain.rs", "a"), None);
    }

    #[test]
    fn test_is_visible_to() {
        assert!(is_visible_to("a", &[], "a"));
        assert!(!is_visible_to("a", &[], "b"));
        assert!(is_visible_to(
            "a",
            &["//visibility:public".to_string()],
            "x/y"
        ));
        assert!(!is_visible_to(
            "a",
            &["//visibility:private".to_string()],
            "b"
        ));
        assert!(is_visible_to("a", &["//b:__pkg__".to_string()], "b"));
        assert!(!is_visible_to("a", &["//b:__pkg__".to_string()], "b/c"));
        assert!(is_visible_to(
            "a",
            &["//b:__subpackages__".to_string()],
            "b/c/d"
        ));
        assert!(!is_visible_to(
            "a",
            &["//b:__subpackages__".to_string()],
            "bc"
        ));
        // package_group conservative fallback
        assert!(is_visible_to("a", &["//pkg:friends".to_string()], "z"));
    }

    #[test]
    fn test_targets_and_references() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let lib_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//lib:BUILD.bazel",
            r#"
package(default_visibility = ["//visibility:public"])

# Core helper library.
rust_library(
    name = "lib",
    srcs = ["a.rs", "b.rs"],
    deps = [":other"],
)

rust_library(name = "other")
"#,
            Dialect::Bazel,
            Some(FileInfo::Bazel {
                api_context: APIContext::Build,
                is_external: false,
            }),
        );
        let app_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//app:BUILD.bazel",
            r#"
rust_binary(
    name = "app",
    deps = ["//lib", "//lib:lib"],
)
"#,
            Dialect::Bazel,
            Some(FileInfo::Bazel {
                api_context: APIContext::Build,
                is_external: false,
            }),
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);

        let bf = targets_in_build_file(&analysis.db, lib_id).unwrap();
        assert_eq!(bf.default_visibility, vec!["//visibility:public"]);
        let t = bf.targets.iter().find(|t| t.name == "lib").unwrap();
        assert_eq!(t.rule_kind, "rust_library");
        assert_eq!(t.leading_doc.as_deref(), Some("Core helper library."));
        assert_eq!(t.srcs_count, Some(2));
        assert_eq!(t.deps_count, Some(1));

        let refs = find_target_references(&analysis.db, "lib", "lib");
        assert_eq!(refs.len(), 3);
        assert!(refs
            .iter()
            .any(|r| r.file_id == lib_id && r.kind == TargetRefKind::DeclarationName));
        assert!(refs.iter().any(|r| r.file_id == app_id
            && r.kind
                == TargetRefKind::ImplicitPackage {
                    pkg: "lib".to_string()
                }));
        assert!(refs.iter().any(|r| r.file_id == app_id
            && r.kind
                == TargetRefKind::ExplicitPackage {
                    pkg: "lib".to_string()
                }));
    }
}
