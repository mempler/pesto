//! Workspace labels, declaration lookup and navigation. Only an explicit
//! request for a destination may fall back to resolving files outside the index.

use std::path::PathBuf;

use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_common::File;
use pesto_common::FileId;
use pesto_common::ResolvedPath;
use pesto_common::parse;
use pesto_syntax::T;
use pesto_syntax::TextRange;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;

use super::BuildTargetInfo;
use super::Visibility;
use super::attributes;
use super::attributes::LabelPosition;
use super::attributes::LabelUse;
use super::find_target_in_workspace;
use super::label_in_build;
use super::parse_workspace_label;
use super::target_in_build_file;
use super::targets_in_build_file;
use crate::Database;
use crate::FilePosition;
use crate::util::pick_best_token;

/// An unknown origin must not silently resolve to the root package.
pub(crate) fn label_package(db: &Database, file: File) -> Option<String> {
    let id = file.id(db);
    if file.api_context(db) == APIContext::Build {
        return db.resolve_build_file(id);
    }
    let label = db.resolve_file_label(id)?;
    Some(parse_workspace_label(&label, "")?.0)
}

/// Read-only label features also understand list expressions and dictionary
/// keys. Rename requires the stricter direct-value check in `attributes`.
pub(crate) fn target_for_literal(
    db: &Database,
    file: File,
    lit: &ast::LiteralExpr,
    value: &str,
) -> Option<(BuildTargetInfo, Visibility)> {
    let (pkg, name) = if value.starts_with("//") {
        parse_workspace_label(value, "")?
    } else {
        if value.starts_with('@')
            || (!value.starts_with(':') && file.api_context(db) != APIContext::Build)
        {
            return None;
        }
        label_in_build(value, &label_package(db, file)?)?
    };
    let id = file.id(db);
    let found = find_target_in_workspace(db, id, &pkg, &name)?;
    let target = &found.0;
    if target.file_id == id && target.name_literal_range == lit.syntax().text_range() {
        return Some(found);
    }
    match attributes::classify(db, file, lit, LabelUse::Navigate) {
        LabelPosition::Label => Some(found),
        LabelPosition::Ambiguous if value.starts_with(':') || value.starts_with("//") => {
            Some(found)
        }
        _ => None,
    }
}

pub(crate) fn target_at_position(
    db: &Database,
    pos: FilePosition,
) -> Option<(String, String, TextRange)> {
    let (pkg, name, range) = label_at_position(db, pos, LabelUse::Edit)?;
    // Editing always requires a source declaration. A query-only macro output
    // can still be selected for a Build, Test or Debug action.
    let (target, _) = find_target_in_workspace(db, pos.file_id, &pkg, &name)?;
    (target.rule_kind != "exports_files").then_some((pkg, name, range))
}

pub(super) fn label_at_position(
    db: &Database,
    FilePosition { file_id, pos }: FilePosition,
    usage: LabelUse,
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
    let (value, inner_range) = str_tok.value_and_range()?;
    let current_pkg = db.resolve_build_file(file_id)?;

    // Declarations must be the exact name literal of a top-level rule.
    if file.api_context(db) == APIContext::Build
        && let Some(bf) = targets_in_build_file(db, file_id)
        && bf
            .targets
            .iter()
            .any(|t| t.name_range == inner_range && t.rule_kind != "exports_files")
    {
        return Some((current_pkg, value.to_string(), inner_range));
    }

    if file.api_context(db) != APIContext::Build
        || file.info(db).is_external
        || attributes::classify(db, file, &lit, usage) != LabelPosition::Label
    {
        return None;
    }
    let (pkg, name) = label_in_build(&value, &current_pkg)?;
    Some((pkg, name, inner_range))
}

pub(crate) enum Destination {
    Source(PathBuf),
    Rule {
        file_id: FileId,
        call_range: TextRange,
        name_range: TextRange,
    },
}

/// A declared rule wins over a same-named source file. An `exports_files`
/// declaration only changes visibility, so follow the source path instead.
pub(crate) fn destination(
    db: &Database,
    file: File,
    lit: &ast::LiteralExpr,
    value: &str,
) -> Option<Destination> {
    let rule = |target: BuildTargetInfo| Destination::Rule {
        file_id: target.file_id,
        call_range: target.call_range,
        name_range: target.name_range,
    };
    if let Some((target, _)) = target_for_literal(db, file, lit, value)
        && target.rule_kind != "exports_files"
    {
        return Some(rule(target));
    }
    if attributes::is_non_label_literal(db, file, lit) {
        return None;
    }
    match db.resolve_path(value, file.id(db)).ok()?? {
        ResolvedPath::Source { path } => Some(Destination::Source(path)),
        ResolvedPath::BuildTarget {
            build_file, target, ..
        } => target_in_build_file(db, build_file, &target).map(rule),
    }
}
