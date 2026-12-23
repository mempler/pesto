use std::sync::Arc;

use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_common::FileId;
#[cfg(test)]
use pesto_common::FileInfo;
use pesto_common::parse;
use pesto_syntax::TextRange;
use pesto_syntax::TextSize;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::AstToken;

use crate::Database;

mod attributes;
pub(crate) mod index;
mod navigation;

use attributes::LabelPosition;
use attributes::LabelUse;
pub(crate) use attributes::is_non_label_literal;
pub(crate) use navigation::Destination;
pub(crate) use navigation::destination;
pub(crate) use navigation::label_package;
pub(crate) use navigation::target_at_position;
pub(crate) use navigation::target_for_literal;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BuildTargetInfo {
    pub(crate) file_id: FileId,
    pub(crate) package: String,
    pub(crate) name: String,
    pub(crate) rule_kind: String,
    pub(crate) call_range: TextRange,
    pub(crate) callee_range: TextRange,
    pub(crate) name_range: TextRange,
    pub(crate) name_literal_range: TextRange,
    pub(crate) visibility: Visibility,
    pub(crate) leading_doc: Option<String>,
    pub(crate) srcs_count: Option<usize>,
    pub(crate) deps_count: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct BuildFileTargets {
    pub(crate) default_visibility: Visibility,
    pub(crate) targets: Vec<BuildTargetInfo>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Visibility {
    #[default]
    Default,
    Explicit(Vec<String>),
    Computed,
}

impl Visibility {
    fn from_expr(expr: &ast::Expression) -> Self {
        string_list_values(expr).map_or(Self::Computed, Self::Explicit)
    }

    // Absent package defaults are private. A computed value overrides any
    // default, but cannot prove a visibility violation.
    pub(crate) fn labels(&self) -> Option<&[String]> {
        match self {
            Self::Default => Some(&[]),
            Self::Explicit(labels) => Some(labels),
            Self::Computed => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TargetRefKind {
    DeclarationName,
    BareRelative,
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
        let Some(comment) = trimmed.strip_prefix('#') else {
            break;
        };
        lines.push(comment.trim_start());
    }
    if lines.is_empty() {
        None
    } else {
        lines.reverse();
        Some(lines.join("\n"))
    }
}

pub(crate) fn targets_in_build_file(
    db: &Database,
    file_id: FileId,
) -> Option<Arc<BuildFileTargets>> {
    db.workspace_index.build(db, file_id)
}

fn parse_targets(
    db: &Database,
    file_id: FileId,
    package: &str,
    incomplete: &mut bool,
) -> Option<BuildFileTargets> {
    let file = db.get_file(file_id)?;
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
                if let ast::Argument::Keyword(kw) = arg
                    && kw
                        .name()
                        .and_then(|n| n.name())
                        .is_some_and(|t| t.text() == "default_visibility")
                    && let Some(expr) = kw.expr()
                {
                    result.default_visibility = Visibility::from_expr(&expr);
                }
            }
            continue;
        }

        if rule_kind == "exports_files" {
            // Explicit exports are public unless this call specifies a visibility.
            // package(default_visibility = ...) applies to rules, not these files.
            let mut visibility = Visibility::Explicit(vec!["//visibility:public".to_owned()]);
            let mut files_list: Option<ast::ListExpr> = None;
            let mut pos_idx = 0usize;
            for arg in args.arguments() {
                match arg {
                    ast::Argument::Simple(s) => {
                        if pos_idx == 0
                            && let Some(ast::Expression::List(list)) = s.expr()
                        {
                            files_list = Some(list);
                        }
                        if pos_idx == 1 {
                            visibility = s
                                .expr()
                                .as_ref()
                                .map_or(Visibility::Computed, Visibility::from_expr);
                        }
                        pos_idx += 1;
                    }
                    ast::Argument::Keyword(kw) => {
                        let Some(kw_name) = kw.name().and_then(|n| n.name()) else {
                            continue;
                        };
                        if kw_name.text() == "visibility" {
                            if let Some(expr) = kw.expr() {
                                visibility = Visibility::from_expr(&expr);
                            }
                        } else if kw_name.text() == "srcs"
                            && let Some(ast::Expression::List(list)) = kw.expr()
                        {
                            files_list = Some(list);
                        }
                    }
                    _ => {}
                }
            }
            if let Some(list) = files_list {
                let doc = leading_comment_doc(source, call.syntax().text_range().start());
                for elem in list.elements() {
                    if let ast::Expression::Literal(lit) = elem
                        && let ast::LiteralKind::String(s) = lit.kind()
                        && let Some((val, name_range)) = s.value_and_range()
                    {
                        result.targets.push(BuildTargetInfo {
                            file_id,
                            package: package.to_owned(),
                            name: val.to_string(),
                            rule_kind: "exports_files".to_string(),
                            call_range: call.syntax().text_range(),
                            callee_range: callee.syntax().text_range(),
                            name_range,
                            name_literal_range: s.syntax().text_range(),
                            visibility: visibility.clone(),
                            leading_doc: doc.clone(),
                            srcs_count: None,
                            deps_count: None,
                        });
                    } else {
                        *incomplete = true;
                    }
                }
            } else {
                *incomplete = true;
            }
            continue;
        }

        let mut target_name: Option<(String, TextRange, TextRange)> = None;
        let mut visibility = Visibility::Default;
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
                    if let ast::Expression::Literal(lit) = expr
                        && let ast::LiteralKind::String(s) = lit.kind()
                        && let Some((val, name_range)) = s.value_and_range()
                    {
                        target_name = Some((val.to_string(), name_range, s.syntax().text_range()));
                    } else {
                        *incomplete = true;
                    }
                }
                "visibility" => visibility = Visibility::from_expr(&expr),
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
                package: package.to_owned(),
                name,
                rule_kind: rule_kind.to_string(),
                call_range: call.syntax().text_range(),
                callee_range: callee.syntax().text_range(),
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
    default_visibility: &'a Visibility,
) -> &'a Visibility {
    match target.visibility {
        Visibility::Default => default_visibility,
        _ => &target.visibility,
    }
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
            if pkg.is_empty() || consumer_pkg == pkg || consumer_pkg.starts_with(&format!("{pkg}/"))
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
    from: FileId,
    pkg: &str,
    name: &str,
) -> Option<(BuildTargetInfo, Visibility)> {
    db.workspace_index.find(db, from, pkg, name)
}

/// External BUILD files are loaded on demand and don't participate in the
/// workspace index. Parse those using the same declaration rules.
fn target_in_build_file(db: &Database, file_id: FileId, name: &str) -> Option<BuildTargetInfo> {
    if let Some(build) = targets_in_build_file(db, file_id) {
        return build.targets.iter().find(|t| t.name == name).cloned();
    }
    let package = db.resolve_build_file(file_id).unwrap_or_default();
    let mut incomplete = false;
    parse_targets(db, file_id, &package, &mut incomplete)?
        .targets
        .into_iter()
        .find(|t| t.name == name)
}

// These labels cannot be replaced by editing the entire string. Refuse an
// incomplete rename until we can map the embedded label back to raw bytes.
fn indirect_references(value: &str) -> Vec<&str> {
    let mut references = Vec::new();
    if value.starts_with('@') {
        references.push(value);
    }
    for part in value.split("$(").skip(1) {
        let Some((args, _)) = part.split_once(')') else {
            continue;
        };
        let mut words = args.split_whitespace();
        if matches!(
            words.next(),
            Some(
                "location"
                    | "locations"
                    | "rootpath"
                    | "rootpaths"
                    | "execpath"
                    | "execpaths"
                    | "rlocationpath"
                    | "rlocationpaths"
            )
        ) {
            references.extend(words);
        }
    }
    references
}

fn label_in_build(value: &str, package: &str) -> Option<(String, String)> {
    if !value.starts_with(['@', '/', ':']) && !value.is_empty() && !value.contains(':') {
        return Some((package.to_owned(), value.to_owned()));
    }
    parse_workspace_label(value, package)
}

#[derive(Clone, Default)]
struct ReferenceScan {
    known: Vec<TargetReference>,
    ambiguous: bool,
}

pub(crate) fn find_target_references(
    db: &Database,
    from: FileId,
    target_pkg: &str,
    target_name: &str,
) -> Vec<TargetReference> {
    db.workspace_index
        .references(db, from, target_pkg, target_name)
        .known
}

pub(crate) fn references_for_rename(
    db: &Database,
    from: FileId,
    pkg: &str,
    name: &str,
    new_name: &str,
) -> Result<Vec<TargetReference>, String> {
    if name != new_name && db.workspace_index.contains(db, from, pkg, new_name) {
        return Err(format!("Target //{pkg}:{new_name} already exists"));
    }
    let scan = db.workspace_index.references(db, from, pkg, name);
    if scan
        .known
        .iter()
        .filter(|r| r.kind == TargetRefKind::DeclarationName)
        .count()
        != 1
    {
        return Err(format!("Expected one declaration for //{pkg}:{name}"));
    }
    if scan.ambiguous {
        return Err(format!(
            "Cannot safely classify every reference to //{pkg}:{name}"
        ));
    }
    Ok(scan.known)
}

impl ReferenceScan {
    fn classify(&mut self, db: &Database, reference: TargetReference) {
        let Some(file) = db.get_file(reference.file_id) else {
            self.ambiguous = true;
            return;
        };
        let root = parse(db, file).syntax(db);
        let Some(lit) = root
            .token_at_offset(reference.range.start())
            .right_biased()
            .and_then(|token| ast::LiteralExpr::cast(token.parent()?))
        else {
            self.ambiguous = true;
            return;
        };
        match attributes::classify(db, file, &lit, LabelUse::Edit) {
            LabelPosition::NonLabel => {}
            LabelPosition::Label if file.api_context(db) == APIContext::Build => {
                self.known.push(reference);
            }
            _ => {
                // Plain text in a docstring is not evidence of a reference.
                self.ambiguous |= reference.kind != TargetRefKind::BareRelative
                    || lit
                        .syntax()
                        .ancestors()
                        .any(|n| ast::KeywordArgument::can_cast(n.kind()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use pesto_hir::Fixture;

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
            Some((String::new(), "root".to_string()))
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
            FileInfo {
                api_context: APIContext::Build,
                is_external: false,
            },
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
            FileInfo {
                api_context: APIContext::Build,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);

        let bf = targets_in_build_file(&analysis.db, lib_id).unwrap();
        assert_eq!(
            bf.default_visibility.labels().unwrap(),
            ["//visibility:public"]
        );
        let t = bf.targets.iter().find(|t| t.name == "lib").unwrap();
        assert_eq!(t.rule_kind, "rust_library");
        assert_eq!(t.leading_doc.as_deref(), Some("Core helper library."));
        assert_eq!(t.srcs_count, Some(2));
        assert_eq!(t.deps_count, Some(1));

        let refs = find_target_references(&analysis.db, lib_id, "lib", "lib");
        assert_eq!(refs.len(), 3);
        assert!(
            refs.iter()
                .any(|r| r.file_id == lib_id && r.kind == TargetRefKind::DeclarationName)
        );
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

    #[test]
    fn exports_files_defaults_to_public_even_in_private_packages() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let id = fixture.add_file_with_options(
            &mut analysis.db,
            "//pkg:BUILD.bazel",
            r#"package(default_visibility = ["//visibility:private"])
exports_files(["public.cfg"])
exports_files(["private.cfg"], visibility = ["//visibility:private"])
filegroup(name = "ordinary")
"#,
            FileInfo {
                api_context: APIContext::Build,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let bf = targets_in_build_file(&analysis.db, id).unwrap();
        assert_eq!(bf.targets.len(), 3);
        for target in &bf.targets {
            let visibility = effective_visibility(target, &bf.default_visibility);
            assert_eq!(
                is_visible_to("pkg", visibility.labels().unwrap(), "tools"),
                target.name == "public.cfg",
                "{target:?}"
            );
        }
    }
}

#[cfg(test)]
mod index_tests;
