use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use pesto_bazel::APIContext;
use pesto_bazel::bazel_flags::BazelFlag;
use pesto_bazel::bazel_flags::FlagCatalog;
use pesto_bazel::bazel_flags::PLATFORM_CONFIGS;
use pesto_bazel::bazelrc::BazelrcArg;
use pesto_bazel::bazelrc::BazelrcArgKind;
use pesto_bazel::bazelrc::BazelrcFile;
use pesto_bazel::bazelrc::BazelrcItem;
use pesto_bazel::bazelrc::ImportKind;
use pesto_bazel::bazelrc::Span;
use pesto_bazel::bazelrc::parse_with_catalog;
use pesto_bazel::bazelrc::resolve_import_path;
use pesto_common::Db as _;
use pesto_common::Diagnostic;
use pesto_common::DiagnosticTag;
use pesto_common::FileId;
use pesto_common::FileRange;
use pesto_common::ResolvedPath;
use pesto_common::Severity;
use pesto_common::line_index;
use pesto_hir::Db as _;
use pesto_syntax::TextRange;
use pesto_syntax::TextSize;

use crate::CodeAction;
use crate::CodeActionKind;
use crate::CompletionItem;
use crate::CompletionItemKind;
use crate::CompletionMode;
use crate::Database;
use crate::DocumentHighlight;
use crate::DocumentHighlightKind;
use crate::DocumentLink;
use crate::DocumentLinkTarget;
use crate::DocumentSymbol;
use crate::Edit;
use crate::FileEdits;
use crate::FilePosition;
use crate::FoldingRange;
use crate::FoldingRangeKind;
use crate::Hover;
use crate::Location;
use crate::LocationLink;
use crate::Markup;
use crate::SelectionRange;
use crate::SemanticToken;
use crate::SemanticTokenType;
use crate::SymbolKind;
use crate::TextEdit;
use crate::completions::CompletionRelevance;
use crate::semantic_token_modifier;

fn to_text_range(span: Span) -> TextRange {
    TextRange::new(
        TextSize::from(span.start as u32),
        TextSize::from(span.end as u32),
    )
}

#[derive(Clone)]
struct ConfigDefSite {
    config: String,
    command: String,
    file_id: Option<FileId>,
    path: Option<PathBuf>,
    span: Span,
}

struct RcGraph {
    defined_configs: Vec<ConfigDefSite>,
    defined_config_names: HashSet<String>,
    platform_config_enabled: bool,
    has_missing_try_import: bool,
}

fn find_file_id_by_path(db: &Database, target: &Path) -> Option<FileId> {
    let target_canon = fs::canonicalize(target).ok();
    db.files.iter().find_map(|entry| {
        let fid = *entry.key();
        let path = db.loader.file_path(fid)?;
        if path == target {
            return Some(fid);
        }
        if let Some(canon) = &target_canon
            && fs::canonicalize(&path).ok().as_ref() == Some(canon)
        {
            return Some(fid);
        }
        None
    })
}

fn read_rc_source(db: &Database, path: &Path) -> Option<(Option<FileId>, String)> {
    if let Some(fid) = find_file_id_by_path(db, path)
        && let Some(file) = db.get_file(fid)
    {
        return Some((Some(fid), file.contents(db).clone()));
    }
    let contents = fs::read_to_string(path).ok()?;
    Some((None, contents))
}

fn collect_rc_graph(db: &Database, root_file_id: FileId) -> RcGraph {
    let mut visited = HashSet::new();
    let mut graph = RcGraph {
        defined_configs: Vec::new(),
        defined_config_names: HashSet::new(),
        platform_config_enabled: false,
        has_missing_try_import: false,
    };

    let root_path = db.loader.file_path(root_file_id);
    if let Some(p) = &root_path {
        let key = fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        visited.insert(key);
    }

    let Some(root_file) = db.get_file(root_file_id) else {
        return graph;
    };
    let root_parsed = parse_with_catalog(root_file.contents(db), &db.flag_catalog);
    visit_parsed(
        db,
        &root_parsed,
        Some(root_file_id),
        root_path.as_deref(),
        &mut visited,
        &mut graph,
    );
    graph
}

fn visit_parsed(
    db: &Database,
    parsed: &BazelrcFile,
    file_id: Option<FileId>,
    path: Option<&Path>,
    visited: &mut HashSet<PathBuf>,
    graph: &mut RcGraph,
) {
    if parsed.has_enable_platform_specific_config() {
        graph.platform_config_enabled = true;
    }

    let ws_root = db.loader.workspace_root();
    let cur_dir = path.and_then(Path::parent);

    for item in &parsed.items {
        match item {
            BazelrcItem::OptionLine(line) => {
                if let Some(cfg) = &line.config
                    && let Some(cfg_span) = line.config_span
                {
                    graph.defined_config_names.insert(cfg.clone());
                    graph.defined_configs.push(ConfigDefSite {
                        config: cfg.clone(),
                        command: line.command.clone(),
                        file_id,
                        path: path.map(Path::to_path_buf),
                        span: cfg_span,
                    });
                }
            }
            BazelrcItem::Import(imp) => {
                let Some(arg) = &imp.path else {
                    continue;
                };
                let Some(resolved) =
                    resolve_import_path(&arg.unquoted, ws_root.as_deref(), cur_dir)
                else {
                    if imp.kind == ImportKind::TryImport {
                        graph.has_missing_try_import = true;
                    }
                    continue;
                };
                let visit_key = fs::canonicalize(&resolved).unwrap_or_else(|_| resolved.clone());
                if !visited.insert(visit_key) {
                    continue;
                }
                if let Some((imp_fid, contents)) = read_rc_source(db, &resolved) {
                    let sub_parsed = parse_with_catalog(&contents, &db.flag_catalog);
                    visit_parsed(db, &sub_parsed, imp_fid, Some(&resolved), visited, graph);
                } else if imp.kind == ImportKind::TryImport {
                    graph.has_missing_try_import = true;
                }
            }
            _ => {}
        }
    }
}

fn format_flag_markdown(flag: &BazelFlag, negated: bool) -> String {
    let mut out = String::new();
    let _ = write!(out, "```text\n--");
    if negated {
        out.push_str("no");
    }
    out.push_str(&flag.name);
    if flag.has_negative_flag && !negated {
        let _ = write!(out, " / --no{}", flag.name);
    }
    if let Some(abbrev) = &flag.abbreviation {
        let _ = write!(out, " (-{abbrev})");
    }
    out.push_str("\n```\n");

    let mut meta = Vec::new();
    if let Some(ty) = &flag.type_converter {
        meta.push(format!("**Type:** `{ty}`"));
    }
    if let Some(default) = &flag.default_value {
        meta.push(format!("**Default:** `{default}`"));
    }
    if flag.allows_multiple {
        meta.push("**Repeatable:** yes".to_string());
    }
    if !meta.is_empty() {
        let _ = writeln!(out, "\n{}", meta.join(" · "));
    }

    if !flag.commands.is_empty() {
        let _ = writeln!(out, "\n**Commands:** `{}`", flag.commands.join("`, `"));
    }
    if !flag.enum_values.is_empty() {
        let _ = writeln!(out, "\n**Values:** `{}`", flag.enum_values.join("`, `"));
    }
    if let Some(dep) = &flag.deprecation_warning {
        let _ = writeln!(out, "\n**Deprecated:** {dep}");
    } else if flag.is_deprecated() {
        out.push_str("\n**Deprecated**\n");
    }
    if !flag.option_expansions.is_empty() {
        let _ = writeln!(
            out,
            "\n**Expands to:** `{}`",
            flag.option_expansions.join(" ")
        );
    }
    if !flag.documentation.is_empty() {
        let _ = writeln!(out, "\n{}", flag.documentation);
    }
    out
}

fn flag_detail(flag: &BazelFlag) -> String {
    let mut parts = Vec::new();
    if let Some(ty) = &flag.type_converter {
        parts.push(ty.clone());
    } else if flag.requires_value {
        parts.push("value".to_string());
    } else if flag.is_boolean() {
        parts.push("bool".to_string());
    }
    if let Some(def) = &flag.default_value {
        parts.push(format!("default={def}"));
    }
    if let Some(abbrev) = &flag.abbreviation {
        parts.push(format!("-{abbrev}"));
    }
    parts.join(" · ")
}

fn strip_aspect_suffix(raw: &str) -> &str {
    raw.split_once('%').map_or(raw, |(label, _)| label)
}

fn is_bazel_label_like(s: &str) -> bool {
    s.starts_with("//") || s.starts_with('@')
}

// A token like -O1 looks like a short flag until the option catalog tells us
// that the preceding flag takes an argument. Keep its original source span.
fn flag_argument<'a>(
    args: &'a [BazelrcArg],
    idx: &mut usize,
    inline: Option<&'a str>,
    span: Option<Span>,
    required: bool,
) -> (Option<&'a str>, Option<Span>) {
    if inline.is_some() || !required {
        return (inline, span);
    }
    if let Some(next) = args.get(*idx + 1)
        && matches!(next.kind, BazelrcArgKind::Value)
    {
        *idx += 1;
        return (Some(&next.unquoted), Some(next.span));
    }
    (None, None)
}

pub(crate) fn diagnostics(db: &Database, file_id: FileId) -> Vec<Diagnostic> {
    let Some(file) = db.get_file(file_id) else {
        return Vec::new();
    };
    let parsed = parse_with_catalog(file.contents(db), &db.flag_catalog);
    let catalog = &db.flag_catalog;
    let ws_root = db.loader.workspace_root();
    let cur_path = db.loader.file_path(file_id);
    let cur_dir = cur_path.as_deref().and_then(Path::parent);
    let graph = collect_rc_graph(db, file_id);

    let mut diags = Vec::new();

    for err in &parsed.errors {
        diags.push(Diagnostic {
            message: err.message.clone(),
            range: FileRange {
                file_id,
                range: to_text_range(err.span),
            },
            severity: Severity::Error,
            tags: None,
        });
    }

    for item in &parsed.items {
        match item {
            BazelrcItem::Import(imp) => {
                if imp.kind == ImportKind::Import
                    && let Some(arg) = &imp.path
                    && let Some(ws) = ws_root.as_deref()
                    && let Some(resolved) = resolve_import_path(&arg.unquoted, Some(ws), cur_dir)
                    && find_file_id_by_path(db, &resolved).is_none()
                    && !resolved.is_file()
                {
                    diags.push(Diagnostic {
                        message: format!("Imported file `{}` does not exist", arg.unquoted),
                        range: FileRange {
                            file_id,
                            range: to_text_range(arg.span),
                        },
                        severity: Severity::Error,
                        tags: None,
                    });
                }
            }
            BazelrcItem::OptionLine(line) => {
                let is_known_cmd = catalog.is_known_command(&line.command);
                if !FlagCatalog::command_allows_config(&line.command)
                    && let Some(cfg_span) = line.config_span
                {
                    let start = line.colon_span.map_or(cfg_span.start, |c| c.start);
                    diags.push(Diagnostic {
                        message: format!(
                            "`{}` options cannot be scoped to a `:config`",
                            line.command
                        ),
                        range: FileRange {
                            file_id,
                            range: to_text_range(Span::new(start, cfg_span.end)),
                        },
                        severity: Severity::Error,
                        tags: None,
                    });
                } else if !is_known_cmd {
                    let hint = catalog
                        .suggest_similar_command(&line.command)
                        .map_or_default(|s| format!("; did you mean `{s}`?"));
                    diags.push(Diagnostic {
                        message: format!("Unknown Bazel command `{}`{hint}", line.command),
                        range: FileRange {
                            file_id,
                            range: to_text_range(line.command_span),
                        },
                        severity: Severity::Warning,
                        tags: None,
                    });
                }

                let mut seen_single_flags: HashMap<String, Span> = HashMap::new();
                let mut idx = 0usize;
                while idx < line.args.len() {
                    let arg = &line.args[idx];
                    match &arg.kind {
                        BazelrcArgKind::StarlarkFlag { .. } | BazelrcArgKind::DoubleDash => {
                            if matches!(arg.kind, BazelrcArgKind::DoubleDash) {
                                break;
                            }
                        }
                        BazelrcArgKind::ShortFlag {
                            abbrev,
                            value,
                            value_span,
                            ..
                        } => {
                            if let Some(flag) = catalog.lookup_abbrev(abbrev) {
                                if !FlagCatalog::is_valid_for_command(flag, &line.command)
                                    && is_known_cmd
                                {
                                    diags.push(Diagnostic {
                                        message: format!(
                                            "Flag `-{abbrev}` (`--{}`) is not valid for command `{}`",
                                            flag.name, line.command
                                        ),
                                        range: FileRange {
                                            file_id,
                                            range: to_text_range(arg.span),
                                        },
                                        severity: Severity::Error,
                                        tags: None,
                                    });
                                }
                                let (eff_val, eff_val_span) = flag_argument(
                                    &line.args,
                                    &mut idx,
                                    value.as_deref(),
                                    *value_span,
                                    flag.requires_value,
                                );
                                if flag.requires_value && eff_val.is_none() {
                                    diags.push(Diagnostic {
                                        message: format!(
                                            "Flag `-{abbrev}` (`--{}`) requires a value",
                                            flag.name
                                        ),
                                        range: FileRange {
                                            file_id,
                                            range: to_text_range(arg.span),
                                        },
                                        severity: Severity::Error,
                                        tags: None,
                                    });
                                } else if !flag.enum_values.is_empty()
                                    && let (Some(v), Some(v_span)) = (eff_val, eff_val_span)
                                    && !flag.enum_values.iter().any(|ev| ev.eq_ignore_ascii_case(v))
                                {
                                    diags.push(Diagnostic {
                                        message: format!(
                                            "Invalid value `{v}` for `--{}`; expected one of: {}",
                                            flag.name,
                                            flag.enum_values.join(", ")
                                        ),
                                        range: FileRange {
                                            file_id,
                                            range: to_text_range(v_span),
                                        },
                                        severity: Severity::Error,
                                        tags: None,
                                    });
                                }
                            }
                        }
                        BazelrcArgKind::LongFlag {
                            name,
                            value,
                            value_span,
                            ..
                        } => {
                            let Some(matched) = catalog.lookup_flag(name) else {
                                if catalog.is_loaded && is_known_cmd {
                                    let suggestions =
                                        catalog.suggest_similar_flags(name, &line.command, 1);
                                    let hint = suggestions.first().map_or_default(|s| {
                                        format!("; did you mean `--{}`?", s.name)
                                    });
                                    diags.push(Diagnostic {
                                        message: format!("Unknown flag `--{name}`{hint}"),
                                        range: FileRange {
                                            file_id,
                                            range: to_text_range(arg.span),
                                        },
                                        severity: Severity::Warning,
                                        tags: None,
                                    });
                                }
                                idx += 1;
                                continue;
                            };
                            let flag = matched.flag;

                            if matched.invalid_negation {
                                diags.push(Diagnostic {
                                    message: format!(
                                        "Flag `--{}` cannot be negated with `--no{}`",
                                        flag.name, flag.name
                                    ),
                                    range: FileRange {
                                        file_id,
                                        range: to_text_range(arg.span),
                                    },
                                    severity: Severity::Error,
                                    tags: None,
                                });
                            }

                            if is_known_cmd
                                && !FlagCatalog::is_valid_for_command(flag, &line.command)
                            {
                                diags.push(Diagnostic {
                                    message: format!(
                                        "Flag `--{name}` is not valid for command `{}`",
                                        line.command
                                    ),
                                    range: FileRange {
                                        file_id,
                                        range: to_text_range(arg.span),
                                    },
                                    severity: Severity::Error,
                                    tags: None,
                                });
                            }

                            if matched.used_old_name {
                                diags.push(Diagnostic {
                                    message: format!(
                                        "Flag `--{name}` is a deprecated alias for `--{}`",
                                        flag.name
                                    ),
                                    range: FileRange {
                                        file_id,
                                        range: to_text_range(arg.span),
                                    },
                                    severity: Severity::Warning,
                                    tags: Some(vec![DiagnosticTag::Deprecated]),
                                });
                            } else if flag.is_deprecated() {
                                let msg = flag.deprecation_warning.as_deref().map_or_else(
                                    || format!("Flag `--{}` is deprecated", flag.name),
                                    |w| format!("Flag `--{}` is deprecated: {w}", flag.name),
                                );
                                diags.push(Diagnostic {
                                    message: msg,
                                    range: FileRange {
                                        file_id,
                                        range: to_text_range(arg.span),
                                    },
                                    severity: Severity::Warning,
                                    tags: Some(vec![DiagnosticTag::Deprecated]),
                                });
                            }

                            let (eff_val, eff_val_span) = flag_argument(
                                &line.args,
                                &mut idx,
                                value.as_deref(),
                                *value_span,
                                !matched.negated && flag.requires_value,
                            );

                            if !matched.negated && flag.requires_value && eff_val.is_none() {
                                diags.push(Diagnostic {
                                    message: format!("Flag `--{name}` requires a value"),
                                    range: FileRange {
                                        file_id,
                                        range: to_text_range(arg.span),
                                    },
                                    severity: Severity::Error,
                                    tags: None,
                                });
                            }

                            if !matched.negated
                                && !flag.enum_values.is_empty()
                                && let (Some(v), Some(v_span)) = (eff_val, eff_val_span)
                                && !flag.enum_values.iter().any(|ev| ev.eq_ignore_ascii_case(v))
                            {
                                diags.push(Diagnostic {
                                    message: format!(
                                        "Invalid value `{v}` for `--{}`; expected one of: {}",
                                        flag.name,
                                        flag.enum_values.join(", ")
                                    ),
                                    range: FileRange {
                                        file_id,
                                        range: to_text_range(v_span),
                                    },
                                    severity: Severity::Error,
                                    tags: None,
                                });
                            }

                            if !flag.allows_multiple {
                                if seen_single_flags.contains_key(&flag.name) {
                                    diags.push(Diagnostic {
                                        message: format!(
                                            "Duplicate non-repeatable flag `--{}` on the same line",
                                            flag.name
                                        ),
                                        range: FileRange {
                                            file_id,
                                            range: to_text_range(arg.span),
                                        },
                                        severity: Severity::Warning,
                                        tags: None,
                                    });
                                } else {
                                    seen_single_flags.insert(flag.name.clone(), arg.span);
                                }
                            }
                        }
                        BazelrcArgKind::Value => {}
                    }
                    idx += 1;
                }
            }
            _ => {}
        }
    }

    // Undefined `--config=<name>` checks.
    for (cfg_name, cfg_span) in parsed.referenced_configs() {
        let is_platform = graph.platform_config_enabled && PLATFORM_CONFIGS.contains(&cfg_name);
        if !is_platform
            && !graph.has_missing_try_import
            && !graph.defined_config_names.contains(cfg_name)
        {
            diags.push(Diagnostic {
                message: format!("Config `{cfg_name}` is not defined in this file or its imports"),
                range: FileRange {
                    file_id,
                    range: to_text_range(cfg_span),
                },
                severity: Severity::Warning,
                tags: None,
            });
        }
    }

    diags
}

pub(crate) fn completions(
    db: &Database,
    pos: FilePosition,
    _trigger_character: Option<String>,
    allow_snippets: bool,
) -> Option<Vec<CompletionItem>> {
    let file = db.get_file(pos.file_id)?;
    let contents = file.contents(db);
    let offset: usize = pos.pos.into();
    let offset = offset.min(contents.len());

    // Extract current line start up to cursor (respecting `\` continuations lightly).
    let line_start = contents[..offset].rfind('\n').map_or(0, |i| i + 1);
    let before = &contents[line_start..offset];
    let trimmed_before = before.trim_start_matches([' ', '\t']);

    // Don't offer completions inside comment lines.
    if trimmed_before.starts_with('#') {
        return None;
    }

    let leading_ws = before.len() - trimmed_before.len();
    let token_rel_start = before.rfind([' ', '\t']).map_or(leading_ws, |i| i + 1);
    let current_token = &before[token_rel_start..];
    let token_start_offset = line_start + token_rel_start;
    let token_range = TextRange::new(
        TextSize::from(token_start_offset as u32),
        TextSize::from(offset as u32),
    );

    let first_word_end = trimmed_before
        .find([' ', '\t'])
        .unwrap_or(trimmed_before.len());
    let first_word = &trimmed_before[..first_word_end];
    let at_first_token = token_rel_start == leading_ws;

    let mut items = Vec::new();
    let graph = collect_rc_graph(db, pos.file_id);

    // 1. Command / directive / `:config` position.
    if at_first_token {
        if let Some(colon_idx) = current_token.find(':') {
            let cfg_start = token_start_offset + colon_idx + 1;
            let cfg_range = TextRange::new(
                TextSize::from(cfg_start as u32),
                TextSize::from(offset as u32),
            );
            let mut names: BTreeMap<String, &str> = BTreeMap::new();
            for name in &graph.defined_config_names {
                names.insert(name.clone(), "Defined config");
            }
            let parsed = parse_with_catalog(contents, &db.flag_catalog);
            for (name, _) in parsed.referenced_configs() {
                names.entry(name.to_string()).or_insert("Referenced config");
            }
            for &plat in PLATFORM_CONFIGS {
                names.entry(plat.to_string()).or_insert("Platform config");
            }
            for (name, detail) in names {
                items.push(CompletionItem {
                    label: name.clone(),
                    kind: CompletionItemKind::Class,
                    mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                        range: cfg_range,
                        new_text: name,
                    }))),
                    filter_text: None,
                    detail: Some(detail.to_string()),
                    documentation: None,
                    is_snippet: false,
                    additional_text_edits: Vec::new(),
                    relevance: CompletionRelevance::Ranked(0),
                });
            }
            return Some(items);
        }

        // Import directives
        for (dir, doc) in [
            (
                "import",
                "Imports another `.bazelrc` file. Fails if the file does not exist.",
            ),
            (
                "try-import",
                "Imports another `.bazelrc` file if it exists; silently ignores missing files.",
            ),
        ] {
            let (new_text, is_snippet) = if allow_snippets {
                (format!("{dir} %workspace%/$0"), true)
            } else {
                (format!("{dir} "), false)
            };
            items.push(CompletionItem {
                label: dir.to_string(),
                kind: CompletionItemKind::Keyword,
                mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                    range: token_range,
                    new_text,
                }))),
                filter_text: None,
                detail: Some("directive".to_string()),
                documentation: Some(doc.to_string()),
                is_snippet,
                additional_text_edits: Vec::new(),
                relevance: CompletionRelevance::Ranked(0),
            });
        }

        for cmd in db.flag_catalog.commands() {
            items.push(CompletionItem {
                label: cmd.clone(),
                kind: CompletionItemKind::Module,
                mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                    range: token_range,
                    new_text: cmd.clone(),
                }))),
                filter_text: None,
                detail: Some("Bazel command".to_string()),
                documentation: None,
                is_snippet: false,
                additional_text_edits: Vec::new(),
                relevance: CompletionRelevance::VariableOrKeyword,
            });
        }
        return Some(items);
    }

    // 2. `import` / `try-import` path completion.
    if first_word == "import" || first_word == "try-import" {
        add_import_path_completions(db, pos.file_id, current_token, token_range, &mut items);
        return Some(items);
    }

    // Determine Bazel command for this line.
    let command = first_word.split_once(':').map_or(first_word, |(c, _)| c);
    let catalog = &db.flag_catalog;

    // 3. `--flag=value` completion.
    if let Some(rest) = current_token.strip_prefix("--")
        && let Some(eq_idx) = rest.find('=')
    {
        let flag_name = &rest[..eq_idx];
        let val_start = token_start_offset + 2 + eq_idx + 1;
        let val_range = TextRange::new(
            TextSize::from(val_start as u32),
            TextSize::from(offset as u32),
        );
        add_flag_value_completions(db, catalog, flag_name, &graph, val_range, &mut items);
        return Some(items);
    }

    // 4. Space-separated value after a value-requiring flag (e.g. `--config |`, `-c |`).
    let prev_words: Vec<&str> = before[..token_rel_start].split_whitespace().collect();
    if let Some(&prev) = prev_words.last()
        && prev_words.len() >= 2
        && !current_token.starts_with('-')
    {
        let resolved_flag = if let Some(long) = prev.strip_prefix("--")
            && !long.contains('=')
        {
            catalog
                .lookup_flag(long)
                .filter(|m| !m.negated && m.flag.requires_value)
                .map(|m| m.flag)
        } else if let Some(abbrev) = prev.strip_prefix('-')
            && abbrev.len() == 1
        {
            catalog.lookup_abbrev(abbrev).filter(|f| f.requires_value)
        } else {
            None
        };
        if let Some(flag) = resolved_flag {
            add_flag_value_completions(db, catalog, &flag.name, &graph, token_range, &mut items);
            return Some(items);
        }
    }

    // 5. Short flag completion (`-`).
    if current_token.starts_with('-') && !current_token.starts_with("--") {
        let typed_short = current_token.trim_start_matches('-');
        for flag in catalog.flags_for_command(command) {
            if flag.is_hidden() && typed_short.is_empty() {
                continue;
            }
            if let Some(abbrev) = &flag.abbreviation {
                let insert = if flag.requires_value {
                    format!("-{abbrev} ")
                } else {
                    format!("-{abbrev}")
                };
                items.push(CompletionItem {
                    label: format!("-{abbrev}"),
                    kind: CompletionItemKind::Field,
                    mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                        range: token_range,
                        new_text: insert,
                    }))),
                    filter_text: None,
                    detail: Some(format!("--{}", flag.name)),
                    documentation: Some(format_flag_markdown(flag, false)),
                    is_snippet: false,
                    additional_text_edits: Vec::new(),
                    relevance: CompletionRelevance::Ranked(0),
                });
            }
        }
        return Some(items);
    }

    // 6. Long flag completion (`--...` or after whitespace on an option line).
    let typed_flag = current_token.trim_start_matches('-');
    for flag in catalog.flags_for_command(command) {
        if flag.is_hidden() && (typed_flag.is_empty() || !flag.name.contains(typed_flag)) {
            continue;
        }
        let insert = if flag.requires_value {
            format!("--{}=", flag.name)
        } else {
            format!("--{}", flag.name)
        };
        let relevance = if flag.is_deprecated() || flag.is_hidden() {
            CompletionRelevance::Builtin
        } else {
            CompletionRelevance::VariableOrKeyword
        };
        items.push(CompletionItem {
            label: format!("--{}", flag.name),
            kind: CompletionItemKind::Field,
            mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                range: token_range,
                new_text: insert,
            }))),
            filter_text: Some(format!("--{}", flag.name)),
            detail: Some(flag_detail(flag)),
            documentation: Some(format_flag_markdown(flag, false)),
            is_snippet: false,
            additional_text_edits: Vec::new(),
            relevance,
        });
        if flag.has_negative_flag {
            items.push(CompletionItem {
                label: format!("--no{}", flag.name),
                kind: CompletionItemKind::Field,
                mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                    range: token_range,
                    new_text: format!("--no{}", flag.name),
                }))),
                filter_text: Some(format!("--no{}", flag.name)),
                detail: Some(format!("negate --{}", flag.name)),
                documentation: Some(format_flag_markdown(flag, true)),
                is_snippet: false,
                additional_text_edits: Vec::new(),
                relevance: CompletionRelevance::Builtin,
            });
        }
    }

    Some(items)
}

fn add_flag_value_completions(
    db: &Database,
    catalog: &FlagCatalog,
    flag_name: &str,
    graph: &RcGraph,
    val_range: TextRange,
    items: &mut Vec<CompletionItem>,
) {
    if flag_name == "config" {
        let mut names: BTreeMap<String, &str> = BTreeMap::new();
        for name in &graph.defined_config_names {
            names.insert(name.clone(), "Defined config");
        }
        for &plat in PLATFORM_CONFIGS {
            names.entry(plat.to_string()).or_insert("Platform config");
        }
        for (name, detail) in names {
            items.push(CompletionItem {
                label: name.clone(),
                kind: CompletionItemKind::Class,
                mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                    range: val_range,
                    new_text: name,
                }))),
                filter_text: None,
                detail: Some(detail.to_string()),
                documentation: None,
                is_snippet: false,
                additional_text_edits: Vec::new(),
                relevance: CompletionRelevance::Ranked(0),
            });
        }
        return;
    }

    let Some(matched) = catalog.lookup_flag(flag_name) else {
        return;
    };
    let flag = matched.flag;

    if !flag.enum_values.is_empty() {
        for ev in &flag.enum_values {
            let is_default = flag.default_value.as_deref() == Some(ev.as_str());
            items.push(CompletionItem {
                label: ev.clone(),
                kind: CompletionItemKind::Constant,
                mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                    range: val_range,
                    new_text: ev.clone(),
                }))),
                filter_text: None,
                detail: is_default.then(|| "default".to_string()),
                documentation: None,
                is_snippet: false,
                additional_text_edits: Vec::new(),
                relevance: CompletionRelevance::Ranked(u16::from(!is_default)),
            });
        }
        return;
    }

    if flag.is_tristate() {
        for val in ["auto", "true", "false"] {
            items.push(CompletionItem {
                label: val.to_string(),
                kind: CompletionItemKind::Constant,
                mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                    range: val_range,
                    new_text: val.to_string(),
                }))),
                filter_text: None,
                detail: Some("tristate".to_string()),
                documentation: None,
                is_snippet: false,
                additional_text_edits: Vec::new(),
                relevance: CompletionRelevance::Ranked(0),
            });
        }
        return;
    }

    if flag.is_boolean() {
        for val in ["true", "false"] {
            items.push(CompletionItem {
                label: val.to_string(),
                kind: CompletionItemKind::Constant,
                mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                    range: val_range,
                    new_text: val.to_string(),
                }))),
                filter_text: None,
                detail: Some("boolean".to_string()),
                documentation: None,
                is_snippet: false,
                additional_text_edits: Vec::new(),
                relevance: CompletionRelevance::Ranked(0),
            });
        }
        return;
    }

    if flag.is_label_flag() {
        for target in db.get_all_workspace_targets().iter().take(100) {
            items.push(CompletionItem {
                label: target.clone(),
                kind: CompletionItemKind::Variable,
                mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                    range: val_range,
                    new_text: target.clone(),
                }))),
                filter_text: None,
                detail: Some("workspace target".to_string()),
                documentation: None,
                is_snippet: false,
                additional_text_edits: Vec::new(),
                relevance: CompletionRelevance::VariableOrKeyword,
            });
        }
    }
}

fn add_import_path_completions(
    db: &Database,
    _file_id: FileId,
    current_token: &str,
    token_range: TextRange,
    items: &mut Vec<CompletionItem>,
) {
    if "%workspace%/".starts_with(current_token) {
        items.push(CompletionItem {
            label: "%workspace%/".to_string(),
            kind: CompletionItemKind::Keyword,
            mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                range: token_range,
                new_text: "%workspace%/".to_string(),
            }))),
            filter_text: None,
            detail: Some("Workspace root placeholder".to_string()),
            documentation: Some(
                "Expands to the root directory of the current Bazel workspace.".to_string(),
            ),
            is_snippet: false,
            additional_text_edits: Vec::new(),
            relevance: CompletionRelevance::Ranked(0),
        });
    }

    let Some(ws_root) = db.loader.workspace_root() else {
        return;
    };
    let (prefix_dir, replace_prefix) =
        if let Some(rest) = current_token.strip_prefix("%workspace%/") {
            let dir_rel = rest.rfind('/').map_or("", |i| &rest[..i]);
            let base = if dir_rel.is_empty() {
                "%workspace%/".to_string()
            } else {
                format!("%workspace%/{dir_rel}/")
            };
            (ws_root.join(dir_rel), base)
        } else if current_token.is_empty() {
            (ws_root, "%workspace%/".to_string())
        } else {
            let dir_rel = current_token.rfind('/').map_or("", |i| &current_token[..i]);
            let base = if dir_rel.is_empty() {
                String::new()
            } else {
                format!("{dir_rel}/")
            };
            (ws_root.join(dir_rel), base)
        };

    let Ok(entries) = fs::read_dir(&prefix_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if ft.is_dir() {
            if name_str.starts_with('.') || name_str.starts_with("bazel-") || name_str == "target" {
                continue;
            }
            let new_text = format!("{replace_prefix}{name_str}/");
            items.push(CompletionItem {
                label: format!("{name_str}/"),
                kind: CompletionItemKind::Folder,
                mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                    range: token_range,
                    new_text,
                }))),
                filter_text: None,
                detail: Some("directory".to_string()),
                documentation: None,
                is_snippet: false,
                additional_text_edits: Vec::new(),
                relevance: CompletionRelevance::VariableOrKeyword,
            });
        } else if ft.is_file() && pesto_bazel::is_bazelrc_file_name(name_str) {
            let new_text = format!("{replace_prefix}{name_str}");
            items.push(CompletionItem {
                label: name_str.to_string(),
                kind: CompletionItemKind::File,
                mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                    range: token_range,
                    new_text,
                }))),
                filter_text: None,
                detail: Some("bazelrc".to_string()),
                documentation: None,
                is_snippet: false,
                additional_text_edits: Vec::new(),
                relevance: CompletionRelevance::Ranked(1),
            });
        }
    }
}

pub(crate) fn hover(db: &Database, pos: FilePosition) -> Option<Hover> {
    let file = db.get_file(pos.file_id)?;
    let parsed = parse_with_catalog(file.contents(db), &db.flag_catalog);
    let offset: usize = pos.pos.into();
    let catalog = &db.flag_catalog;
    let ws_root = db.loader.workspace_root();
    let cur_path = db.loader.file_path(pos.file_id);
    let cur_dir = cur_path.as_deref().and_then(Path::parent);

    for item in &parsed.items {
        match item {
            BazelrcItem::Import(imp) => {
                if imp.keyword_span.contains_inclusive(offset) {
                    let text = match imp.kind {
                        ImportKind::Import => {
                            "**`import`**\n\nImports another `.bazelrc` file. Fails if the target file cannot be found."
                        }
                        ImportKind::TryImport => {
                            "**`try-import`**\n\nImports another `.bazelrc` file if it exists. Silently ignored if missing."
                        }
                    };
                    return Some(Hover {
                        contents: Markup {
                            value: text.to_string(),
                        },
                        range: Some(to_text_range(imp.keyword_span)),
                    });
                }
                if let Some(arg) = &imp.path
                    && arg.span.contains_inclusive(offset)
                {
                    let resolved = resolve_import_path(&arg.unquoted, ws_root.as_deref(), cur_dir);
                    let mut md = format!("**{}** `{}`\n", imp.kind.as_str(), arg.unquoted);
                    if let Some(path) = resolved {
                        let exists = find_file_id_by_path(db, &path).is_some() || path.is_file();
                        let status = if exists { "found" } else { "not found" };
                        let _ = writeln!(md, "\nResolved path: `{}` ({status})", path.display());
                    }
                    return Some(Hover {
                        contents: Markup { value: md },
                        range: Some(to_text_range(arg.span)),
                    });
                }
            }
            BazelrcItem::OptionLine(line) => {
                if line.command_span.contains_inclusive(offset) {
                    if !catalog.is_loaded || !catalog.is_known_command(&line.command) {
                        return None;
                    }
                    let count = catalog.flags_for_command(&line.command).count();
                    let md = format!(
                        "**`{}`** — Bazel command ({count} known flag(s) from `bazel help flags-as-proto`)",
                        line.command
                    );
                    return Some(Hover {
                        contents: Markup { value: md },
                        range: Some(to_text_range(line.command_span)),
                    });
                }
                if let (Some(cfg), Some(cfg_span)) = (&line.config, line.config_span)
                    && cfg_span.contains_inclusive(offset)
                {
                    let graph = collect_rc_graph(db, pos.file_id);
                    let defs = graph
                        .defined_configs
                        .iter()
                        .filter(|d| d.config == *cfg)
                        .count();
                    let uses = parsed
                        .referenced_configs()
                        .into_iter()
                        .filter(|(c, _)| *c == cfg.as_str())
                        .count();
                    let md = format!(
                        "**Config `: {cfg}`**\n\nDefined {defs} time(s) · Referenced {uses} time(s) in this file."
                    );
                    return Some(Hover {
                        contents: Markup { value: md },
                        range: Some(to_text_range(cfg_span)),
                    });
                }
                for (idx, arg) in line.args.iter().enumerate() {
                    if !arg.span.contains_inclusive(offset) {
                        continue;
                    }
                    match &arg.kind {
                        BazelrcArgKind::LongFlag {
                            name,
                            value,
                            value_span,
                            ..
                        } => {
                            if name == "config"
                                && let (Some(cfg), Some(v_span)) = (value.as_deref(), value_span)
                                && v_span.contains_inclusive(offset)
                            {
                                let graph = collect_rc_graph(db, pos.file_id);
                                let defs: Vec<&str> = graph
                                    .defined_configs
                                    .iter()
                                    .filter(|d| d.config == cfg)
                                    .map(|d| d.command.as_str())
                                    .collect();
                                let md = if defs.is_empty() {
                                    format!("**Config `{cfg}`** (not defined)")
                                } else {
                                    format!(
                                        "**Config `{cfg}`**\n\nDefined for: `{}`",
                                        defs.join("`, `")
                                    )
                                };
                                return Some(Hover {
                                    contents: Markup { value: md },
                                    range: Some(to_text_range(*v_span)),
                                });
                            }
                            let matched = catalog.lookup_flag(name)?;
                            return Some(Hover {
                                contents: Markup {
                                    value: format_flag_markdown(matched.flag, matched.negated),
                                },
                                range: Some(to_text_range(arg.span)),
                            });
                        }
                        BazelrcArgKind::ShortFlag { abbrev, .. } => {
                            let flag = catalog.lookup_abbrev(abbrev)?;
                            return Some(Hover {
                                contents: Markup {
                                    value: format_flag_markdown(flag, false),
                                },
                                range: Some(to_text_range(arg.span)),
                            });
                        }
                        BazelrcArgKind::StarlarkFlag { label, negated, .. } => {
                            let neg_note = if *negated { " (negated)" } else { "" };
                            let md = format!(
                                "**Starlark build setting**{neg_note}\n\n```text\n{label}\n```"
                            );
                            return Some(Hover {
                                contents: Markup { value: md },
                                range: Some(to_text_range(arg.span)),
                            });
                        }
                        BazelrcArgKind::Value => {
                            if idx > 0
                                && let BazelrcArgKind::LongFlag {
                                    name, value: None, ..
                                } = &line.args[idx - 1].kind
                                && name == "config"
                            {
                                let graph = collect_rc_graph(db, pos.file_id);
                                let defs = graph
                                    .defined_configs
                                    .iter()
                                    .filter(|d| d.config == arg.unquoted)
                                    .count();
                                let md = format!(
                                    "**Config `{}`**\n\nDefined {defs} time(s).",
                                    arg.unquoted
                                );
                                return Some(Hover {
                                    contents: Markup { value: md },
                                    range: Some(to_text_range(arg.span)),
                                });
                            }
                        }
                        BazelrcArgKind::DoubleDash => {}
                    }
                }
            }
            _ => {}
        }
    }
    None
}

pub(crate) fn goto_definition(db: &Database, pos: FilePosition) -> Option<Vec<LocationLink>> {
    let file = db.get_file(pos.file_id)?;
    let parsed = parse_with_catalog(file.contents(db), &db.flag_catalog);
    let offset: usize = pos.pos.into();
    let ws_root = db.loader.workspace_root();
    let cur_path = db.loader.file_path(pos.file_id);
    let cur_dir = cur_path.as_deref().and_then(Path::parent);

    for item in &parsed.items {
        match item {
            BazelrcItem::Import(imp) => {
                if imp.keyword_span.contains_inclusive(offset) {
                    return Some(crate::builtin_stubs::resolve_bazelrc_directive(
                        imp.kind,
                        to_text_range(imp.keyword_span),
                    ));
                }
                if let Some(arg) = &imp.path
                    && arg.span.contains_inclusive(offset)
                {
                    let resolved = resolve_import_path(&arg.unquoted, ws_root.as_deref(), cur_dir)?;
                    let origin = Some(to_text_range(arg.span));
                    if let Some(target_fid) = find_file_id_by_path(db, &resolved) {
                        return Some(vec![LocationLink::Local {
                            origin_selection_range: origin,
                            target_range: TextRange::empty(TextSize::from(0)),
                            target_selection_range: TextRange::empty(TextSize::from(0)),
                            target_file_id: target_fid,
                        }]);
                    }
                    if resolved.is_file() {
                        return Some(vec![LocationLink::External {
                            origin_selection_range: origin,
                            target_path: resolved,
                        }]);
                    }
                }
            }
            BazelrcItem::OptionLine(line) => {
                if line.command_span.contains_inclusive(offset)
                    && ((db.flag_catalog.is_loaded
                        && db.flag_catalog.is_known_command(&line.command))
                        || matches!(line.command.as_str(), "common" | "always" | "startup"))
                {
                    return crate::builtin_stubs::resolve_bazelrc_command(
                        db,
                        &line.command,
                        to_text_range(line.command_span),
                    );
                }
                for (idx, arg) in line.args.iter().enumerate() {
                    if !arg.span.contains_inclusive(offset) {
                        continue;
                    }
                    match &arg.kind {
                        BazelrcArgKind::LongFlag {
                            name,
                            name_span,
                            value,
                            value_span,
                            ..
                        } => {
                            if name == "config"
                                && let (Some(val), Some(val_span)) = (value.as_deref(), *value_span)
                                && val_span.contains_inclusive(offset)
                            {
                                return Some(config_def_links(db, pos.file_id, val, val_span));
                            }
                            if let (Some(val), Some(val_span)) = (value.as_deref(), *value_span)
                                && val_span.contains_inclusive(offset)
                                && is_bazel_label_like(val)
                            {
                                return resolve_label_link(db, pos.file_id, val, val_span);
                            }
                            if name_span.contains_inclusive(offset)
                                && let Some(matched) = db.flag_catalog.lookup_flag(name)
                            {
                                return crate::builtin_stubs::resolve_bazelrc_flag(
                                    matched.flag,
                                    to_text_range(*name_span),
                                );
                            }
                        }
                        BazelrcArgKind::ShortFlag {
                            abbrev, name_span, ..
                        } => {
                            if name_span.contains_inclusive(offset)
                                && let Some(flag) = db.flag_catalog.lookup_abbrev(abbrev)
                            {
                                return crate::builtin_stubs::resolve_bazelrc_flag(
                                    flag,
                                    to_text_range(*name_span),
                                );
                            }
                        }
                        BazelrcArgKind::StarlarkFlag {
                            label, label_span, ..
                        } => {
                            if label_span.contains_inclusive(offset) {
                                return resolve_label_link(db, pos.file_id, label, *label_span);
                            }
                        }
                        BazelrcArgKind::Value => {
                            if idx > 0
                                && let BazelrcArgKind::LongFlag {
                                    name, value: None, ..
                                } = &line.args[idx - 1].kind
                                && name == "config"
                            {
                                return Some(config_def_links(
                                    db,
                                    pos.file_id,
                                    &arg.unquoted,
                                    arg.span,
                                ));
                            }
                            if is_bazel_label_like(&arg.unquoted) {
                                return resolve_label_link(
                                    db,
                                    pos.file_id,
                                    &arg.unquoted,
                                    arg.span,
                                );
                            }
                        }
                        BazelrcArgKind::DoubleDash => {}
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn config_def_links(
    db: &Database,
    file_id: FileId,
    config_name: &str,
    origin_span: Span,
) -> Vec<LocationLink> {
    let graph = collect_rc_graph(db, file_id);
    let origin = Some(to_text_range(origin_span));
    graph
        .defined_configs
        .into_iter()
        .filter(|d| d.config == config_name)
        .filter_map(|d| {
            let range = to_text_range(d.span);
            if let Some(target_fid) = d.file_id {
                Some(LocationLink::Local {
                    origin_selection_range: origin,
                    target_range: range,
                    target_selection_range: range,
                    target_file_id: target_fid,
                })
            } else {
                d.path.map(|target_path| LocationLink::External {
                    origin_selection_range: origin,
                    target_path,
                })
            }
        })
        .collect()
}

fn resolve_label_link(
    db: &Database,
    from: FileId,
    raw_label: &str,
    span: Span,
) -> Option<Vec<LocationLink>> {
    let label = strip_aspect_suffix(raw_label);
    let resolved = db.resolve_path(label, from).ok()??;
    let origin = Some(to_text_range(span));
    let link = match resolved {
        ResolvedPath::Source { path } => LocationLink::External {
            origin_selection_range: origin,
            target_path: path,
        },
        ResolvedPath::BuildTarget { build_file, .. } => LocationLink::Local {
            origin_selection_range: origin,
            target_range: TextRange::empty(TextSize::from(0)),
            target_selection_range: TextRange::empty(TextSize::from(0)),
            target_file_id: build_file,
        },
    };
    Some(vec![link])
}

pub(crate) fn document_links(db: &Database, file_id: FileId) -> Option<Vec<DocumentLink>> {
    let file = db.get_file(file_id)?;
    let parsed = parse_with_catalog(file.contents(db), &db.flag_catalog);
    let ws_root = db.loader.workspace_root();
    let cur_path = db.loader.file_path(file_id);
    let cur_dir = cur_path.as_deref().and_then(Path::parent);
    let mut links = Vec::new();

    for item in &parsed.items {
        match item {
            BazelrcItem::Import(imp) => {
                if let Some(arg) = &imp.path
                    && let Some(resolved) =
                        resolve_import_path(&arg.unquoted, ws_root.as_deref(), cur_dir)
                {
                    let target = find_file_id_by_path(db, &resolved).map_or_else(
                        || {
                            resolved
                                .is_file()
                                .then_some(DocumentLinkTarget::Path(resolved))
                        },
                        |fid| Some(DocumentLinkTarget::FileId(fid)),
                    );
                    if let Some(target) = target {
                        links.push(DocumentLink {
                            range: to_text_range(arg.span),
                            target,
                            tooltip: Some(arg.unquoted.clone()),
                        });
                    }
                }
            }
            BazelrcItem::OptionLine(line) => {
                for arg in &line.args {
                    let (raw_label, span) = match &arg.kind {
                        BazelrcArgKind::StarlarkFlag {
                            label, label_span, ..
                        } => (label.as_str(), *label_span),
                        BazelrcArgKind::LongFlag {
                            value: Some(v),
                            value_span: Some(v_span),
                            ..
                        } if is_bazel_label_like(v) => (v.as_str(), *v_span),
                        BazelrcArgKind::Value if is_bazel_label_like(&arg.unquoted) => {
                            (arg.unquoted.as_str(), arg.span)
                        }
                        _ => continue,
                    };
                    let label = strip_aspect_suffix(raw_label);
                    if let Ok(Some(resolved)) = db.resolve_path(label, file_id) {
                        let target = match resolved {
                            ResolvedPath::Source { path } => DocumentLinkTarget::Path(path),
                            ResolvedPath::BuildTarget { build_file, .. } => {
                                DocumentLinkTarget::FileId(build_file)
                            }
                        };
                        links.push(DocumentLink {
                            range: to_text_range(span),
                            target,
                            tooltip: Some(label.to_string()),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    Some(links)
}

pub(crate) fn document_symbols(db: &Database, file_id: FileId) -> Option<Vec<DocumentSymbol>> {
    let file = db.get_file(file_id)?;
    let parsed = parse_with_catalog(file.contents(db), &db.flag_catalog);
    let mut symbols = Vec::new();
    let mut groups: BTreeMap<String, (TextRange, Vec<DocumentSymbol>)> = BTreeMap::new();

    for item in &parsed.items {
        match item {
            BazelrcItem::Import(imp) => {
                let name = imp.path.as_ref().map_or_else(
                    || imp.kind.as_str().to_string(),
                    |p| format!("{} {}", imp.kind.as_str(), p.unquoted),
                );
                let range = to_text_range(imp.span);
                symbols.push(DocumentSymbol {
                    name,
                    detail: None,
                    kind: SymbolKind::File,
                    tags: None,
                    range,
                    selection_range: range,
                    children: None,
                });
            }
            BazelrcItem::OptionLine(line) => {
                let group_name = line.config.as_ref().map_or_else(
                    || line.command.clone(),
                    |cfg| format!("{}:{cfg}", line.command),
                );
                let line_range = to_text_range(line.span);
                let entry = groups
                    .entry(group_name)
                    .or_insert_with(|| (line_range, Vec::new()));
                entry.0 = entry.0.cover(line_range);
                for arg in &line.args {
                    let arg_range = to_text_range(arg.span);
                    entry.1.push(DocumentSymbol {
                        name: arg.raw.clone(),
                        detail: None,
                        kind: SymbolKind::Property,
                        tags: None,
                        range: arg_range,
                        selection_range: arg_range,
                        children: None,
                    });
                }
            }
            _ => {}
        }
    }

    for (name, (range, children)) in groups {
        symbols.push(DocumentSymbol {
            name,
            detail: None,
            kind: SymbolKind::Namespace,
            tags: None,
            range,
            selection_range: range,
            children: Some(children),
        });
    }

    symbols.sort_by_key(|s| s.range.start());
    Some(symbols)
}

fn config_at_offset(parsed: &BazelrcFile, offset: usize) -> Option<(&str, Span)> {
    parsed
        .defined_configs()
        .into_iter()
        .chain(parsed.referenced_configs())
        .find(|(_, span)| span.contains_inclusive(offset))
}

fn collect_config_occurrences(
    db: &Database,
    config_name: &str,
    include_declaration: bool,
) -> Vec<(Location, bool)> {
    let mut out = Vec::new();
    for entry in db.files.iter() {
        let fid = *entry.key();
        let file = *entry.value();
        if file.api_context(db) != APIContext::Bazelrc {
            continue;
        }
        let parsed = parse_with_catalog(file.contents(db), &db.flag_catalog);
        if include_declaration {
            for (name, span) in parsed.defined_configs() {
                if name == config_name {
                    out.push((
                        Location {
                            file_id: fid,
                            range: to_text_range(span),
                        },
                        true,
                    ));
                }
            }
        }
        for (name, span) in parsed.referenced_configs() {
            if name == config_name {
                out.push((
                    Location {
                        file_id: fid,
                        range: to_text_range(span),
                    },
                    false,
                ));
            }
        }
    }
    out
}

pub(crate) fn find_references(
    db: &Database,
    pos: FilePosition,
    include_declaration: bool,
) -> Option<Vec<Location>> {
    let file = db.get_file(pos.file_id)?;
    let parsed = parse_with_catalog(file.contents(db), &db.flag_catalog);
    let (config_name, _) = config_at_offset(&parsed, pos.pos.into())?;
    let locs = collect_config_occurrences(db, config_name, include_declaration)
        .into_iter()
        .map(|(loc, _)| loc)
        .collect();
    Some(locs)
}

pub(crate) fn document_highlight(
    db: &Database,
    pos: FilePosition,
) -> Option<Vec<DocumentHighlight>> {
    let file = db.get_file(pos.file_id)?;
    let parsed = parse_with_catalog(file.contents(db), &db.flag_catalog);
    let offset: usize = pos.pos.into();

    if let Some((config_name, _)) = config_at_offset(&parsed, offset) {
        let mut highlights = Vec::new();
        for (name, span) in parsed.defined_configs() {
            if name == config_name {
                highlights.push(DocumentHighlight {
                    range: to_text_range(span),
                    kind: DocumentHighlightKind::Write,
                });
            }
        }
        for (name, span) in parsed.referenced_configs() {
            if name == config_name {
                highlights.push(DocumentHighlight {
                    range: to_text_range(span),
                    kind: DocumentHighlightKind::Read,
                });
            }
        }
        return Some(highlights);
    }

    // Highlight matching long flag names in the current file.
    let mut target_flag: Option<String> = None;
    for item in &parsed.items {
        let BazelrcItem::OptionLine(line) = item else {
            continue;
        };
        for arg in &line.args {
            if let BazelrcArgKind::LongFlag {
                name, name_span, ..
            } = &arg.kind
                && name_span.contains_inclusive(offset)
            {
                let canon = db
                    .flag_catalog
                    .lookup_flag(name)
                    .map_or_else(|| name.clone(), |m| m.flag.name.clone());
                target_flag = Some(canon);
                break;
            }
        }
    }
    let target = target_flag?;
    let mut highlights = Vec::new();
    for item in &parsed.items {
        let BazelrcItem::OptionLine(line) = item else {
            continue;
        };
        for arg in &line.args {
            if let BazelrcArgKind::LongFlag {
                name, name_span, ..
            } = &arg.kind
            {
                let canon = db
                    .flag_catalog
                    .lookup_flag(name)
                    .map_or_else(|| name.clone(), |m| m.flag.name.clone());
                if canon == target {
                    highlights.push(DocumentHighlight {
                        range: to_text_range(*name_span),
                        kind: DocumentHighlightKind::Read,
                    });
                }
            }
        }
    }
    Some(highlights)
}

pub(crate) fn prepare_rename(db: &Database, pos: FilePosition) -> Option<(TextRange, String)> {
    let file = db.get_file(pos.file_id)?;
    let parsed = parse_with_catalog(file.contents(db), &db.flag_catalog);
    let (config_name, span) = config_at_offset(&parsed, pos.pos.into())?;
    Some((to_text_range(span), config_name.to_owned()))
}

pub(crate) fn rename(
    db: &Database,
    pos: FilePosition,
    new_name: &str,
) -> Result<Option<FileEdits>, String> {
    if new_name.is_empty()
        || !new_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(format!(
            "`{new_name}` is not a valid `.bazelrc` config name"
        ));
    }
    let Some(file) = db.get_file(pos.file_id) else {
        return Ok(None);
    };
    let parsed = parse_with_catalog(file.contents(db), &db.flag_catalog);
    let Some((config_name, _)) = config_at_offset(&parsed, pos.pos.into()) else {
        return Ok(None);
    };
    let mut by_file: BTreeMap<FileId, Vec<TextEdit>> = BTreeMap::new();
    for (loc, _) in collect_config_occurrences(db, config_name, true) {
        let edits = by_file.entry(loc.file_id).or_default();
        if !edits.iter().any(|e| e.range == loc.range) {
            edits.push(TextEdit {
                range: loc.range,
                new_text: new_name.to_string(),
            });
        }
    }
    Ok(Some(by_file.into_iter().collect()))
}

pub(crate) fn semantic_tokens(
    db: &Database,
    file_id: FileId,
    range: Option<TextRange>,
) -> Option<Vec<SemanticToken>> {
    let file = db.get_file(file_id)?;
    let parsed = parse_with_catalog(file.contents(db), &db.flag_catalog);
    let catalog = &db.flag_catalog;
    let mut tokens = Vec::new();

    let mut push = |span: Span, token_type: SemanticTokenType, modifiers: u32| {
        let r = to_text_range(span);
        if !crate::semantic_tokens::in_range(r, range) {
            return;
        }
        tokens.push(SemanticToken {
            range: r,
            token_type,
            modifiers,
        });
    };

    for (_, span) in parsed.referenced_configs() {
        push(span, SemanticTokenType::Type, 0);
    }
    for item in &parsed.items {
        match item {
            BazelrcItem::Import(imp) => {
                push(imp.keyword_span, SemanticTokenType::Keyword, 0);
            }
            BazelrcItem::OptionLine(line) => {
                push(line.command_span, SemanticTokenType::Namespace, 0);
                if let Some(cfg_span) = line.config_span {
                    push(
                        cfg_span,
                        SemanticTokenType::Type,
                        semantic_token_modifier::DECLARATION,
                    );
                }
                for arg in &line.args {
                    match &arg.kind {
                        BazelrcArgKind::LongFlag {
                            name, name_span, ..
                        } => {
                            let full_flag_span = Span::new(arg.span.start, name_span.end);
                            let mut mods = 0;
                            if let Some(m) = catalog.lookup_flag(name)
                                && (m.used_old_name || m.flag.is_deprecated())
                            {
                                mods |= semantic_token_modifier::DEPRECATED;
                            }
                            push(full_flag_span, SemanticTokenType::Property, mods);
                        }
                        BazelrcArgKind::StarlarkFlag { label_span, .. } => {
                            push(
                                Span::new(arg.span.start, label_span.end),
                                SemanticTokenType::Namespace,
                                0,
                            );
                        }
                        BazelrcArgKind::ShortFlag {
                            abbrev,
                            name_span,
                            eq_span,
                            value,
                            ..
                        } => {
                            // Without flag metadata a compiler value like -fsanitize can
                            // look like a short option with an attached argument.
                            let flag = catalog.lookup_abbrev(abbrev);
                            if flag.is_none() && eq_span.is_none() && value.is_some() {
                                continue;
                            }
                            push(
                                Span::new(arg.span.start, name_span.end),
                                SemanticTokenType::Property,
                                if flag.is_some_and(BazelFlag::is_deprecated) {
                                    semantic_token_modifier::DEPRECATED
                                } else {
                                    0
                                },
                            );
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    tokens.sort_by_key(|t| (t.range.start(), t.range.end()));
    Some(tokens)
}

pub(crate) fn folding_ranges(db: &Database, file_id: FileId) -> Option<Vec<FoldingRange>> {
    let file = db.get_file(file_id)?;
    let parsed = parse_with_catalog(file.contents(db), &db.flag_catalog);
    let li = line_index(db, file);
    let mut ranges = Vec::new();

    let mut comment_block: Option<(u32, u32)> = None;
    let mut opt_block: Option<(String, u32, u32)> = None;

    let flush_comments = |ranges: &mut Vec<FoldingRange>, blk: &mut Option<(u32, u32)>| {
        if let Some((s, e)) = blk.take()
            && e > s
        {
            ranges.push(FoldingRange {
                start_line: s,
                end_line: e,
                kind: Some(FoldingRangeKind::Comment),
            });
        }
    };
    let flush_opts = |ranges: &mut Vec<FoldingRange>, blk: &mut Option<(String, u32, u32)>| {
        if let Some((_, s, e)) = blk.take()
            && e > s
        {
            ranges.push(FoldingRange {
                start_line: s,
                end_line: e,
                kind: Some(FoldingRangeKind::Region),
            });
        }
    };

    for item in &parsed.items {
        match item {
            BazelrcItem::Comment { span, .. } => {
                flush_opts(&mut ranges, &mut opt_block);
                let s = li.line_col(TextSize::from(span.start as u32)).line;
                let e = li
                    .line_col(TextSize::from(span.end.saturating_sub(1) as u32))
                    .line;
                match &mut comment_block {
                    Some((_, end)) if s <= *end + 1 => *end = e,
                    _ => {
                        flush_comments(&mut ranges, &mut comment_block);
                        comment_block = Some((s, e));
                    }
                }
            }
            BazelrcItem::OptionLine(line) => {
                flush_comments(&mut ranges, &mut comment_block);
                let s = li.line_col(TextSize::from(line.span.start as u32)).line;
                let e = li
                    .line_col(TextSize::from(line.span.end.saturating_sub(1) as u32))
                    .line;
                if e > s {
                    ranges.push(FoldingRange {
                        start_line: s,
                        end_line: e,
                        kind: Some(FoldingRangeKind::Region),
                    });
                }
                let key = line.config.as_ref().map_or_else(
                    || line.command.clone(),
                    |cfg| format!("{}:{cfg}", line.command),
                );
                match &mut opt_block {
                    Some((k, _, end)) if *k == key && s <= *end + 1 => *end = e,
                    _ => {
                        flush_opts(&mut ranges, &mut opt_block);
                        opt_block = Some((key, s, e));
                    }
                }
            }
            _ => {
                flush_comments(&mut ranges, &mut comment_block);
                flush_opts(&mut ranges, &mut opt_block);
            }
        }
    }
    flush_comments(&mut ranges, &mut comment_block);
    flush_opts(&mut ranges, &mut opt_block);
    Some(ranges)
}

pub(crate) fn code_actions(
    db: &Database,
    file_id: FileId,
    range: TextRange,
) -> Option<Vec<CodeAction>> {
    let file = db.get_file(file_id)?;
    let parsed = parse_with_catalog(file.contents(db), &db.flag_catalog);
    let catalog = &db.flag_catalog;
    let ws_root = db.loader.workspace_root();
    let cur_path = db.loader.file_path(file_id);
    let cur_dir = cur_path.as_deref().and_then(Path::parent);
    let mut actions = Vec::new();

    let overlaps = |span: Span| {
        let r = to_text_range(span);
        r.start() <= range.end() && range.start() <= r.end()
    };

    for item in &parsed.items {
        match item {
            BazelrcItem::Import(imp) => {
                if imp.kind == ImportKind::Import
                    && overlaps(imp.span)
                    && let Some(arg) = &imp.path
                    && let Some(ws) = ws_root.as_deref()
                    && let Some(resolved) = resolve_import_path(&arg.unquoted, Some(ws), cur_dir)
                    && find_file_id_by_path(db, &resolved).is_none()
                    && !resolved.is_file()
                {
                    actions.push(CodeAction {
                        title: "Change `import` to `try-import`".to_string(),
                        kind: CodeActionKind::QuickFix,
                        edits: vec![(
                            file_id,
                            vec![TextEdit {
                                range: to_text_range(imp.keyword_span),
                                new_text: "try-import".to_string(),
                            }],
                        )],
                    });
                }
            }
            BazelrcItem::OptionLine(line) => {
                if overlaps(line.command_span)
                    && !catalog.is_known_command(&line.command)
                    && let Some(suggested) = catalog.suggest_similar_command(&line.command)
                {
                    actions.push(CodeAction {
                        title: format!("Replace `{}` with `{suggested}`", line.command),
                        kind: CodeActionKind::QuickFix,
                        edits: vec![(
                            file_id,
                            vec![TextEdit {
                                range: to_text_range(line.command_span),
                                new_text: suggested.to_string(),
                            }],
                        )],
                    });
                }
                for arg in &line.args {
                    let BazelrcArgKind::LongFlag {
                        name, name_span, ..
                    } = &arg.kind
                    else {
                        continue;
                    };
                    if !overlaps(arg.span) {
                        continue;
                    }
                    if let Some(m) = catalog.lookup_flag(name) {
                        if m.used_old_name {
                            actions.push(CodeAction {
                                title: format!(
                                    "Replace deprecated alias `--{name}` with `--{}`",
                                    m.flag.name
                                ),
                                kind: CodeActionKind::QuickFix,
                                edits: vec![(
                                    file_id,
                                    vec![TextEdit {
                                        range: to_text_range(*name_span),
                                        new_text: m.flag.name.clone(),
                                    }],
                                )],
                            });
                        }
                    } else if catalog.is_loaded {
                        for sug in catalog.suggest_similar_flags(name, &line.command, 2) {
                            actions.push(CodeAction {
                                title: format!("Replace `--{name}` with `--{}`", sug.name),
                                kind: CodeActionKind::QuickFix,
                                edits: vec![(
                                    file_id,
                                    vec![TextEdit {
                                        range: to_text_range(*name_span),
                                        new_text: sug.name.clone(),
                                    }],
                                )],
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }

    Some(actions)
}

pub(crate) fn selection_ranges(
    db: &Database,
    file_id: FileId,
    positions: Vec<TextSize>,
) -> Option<Vec<SelectionRange>> {
    let file = db.get_file(file_id)?;
    let contents = file.contents(db);
    let parsed = parse_with_catalog(contents, &db.flag_catalog);
    let full = TextRange::new(TextSize::from(0), TextSize::from(contents.len() as u32));

    let out = positions
        .into_iter()
        .map(|pos| {
            let off: usize = pos.into();
            let mut chain = vec![full];
            for item in &parsed.items {
                match item {
                    BazelrcItem::OptionLine(line) if line.span.contains_inclusive(off) => {
                        chain.push(to_text_range(line.span));
                        if line.command_span.contains_inclusive(off) {
                            chain.push(to_text_range(line.command_span));
                        } else if let Some(cs) = line.config_span
                            && cs.contains_inclusive(off)
                        {
                            chain.push(to_text_range(cs));
                        } else {
                            for arg in &line.args {
                                if arg.span.contains_inclusive(off) {
                                    chain.push(to_text_range(arg.span));
                                    if let BazelrcArgKind::LongFlag {
                                        name_span,
                                        value_span,
                                        ..
                                    } = &arg.kind
                                    {
                                        if name_span.contains_inclusive(off) {
                                            chain.push(to_text_range(*name_span));
                                        } else if let Some(vs) = value_span
                                            && vs.contains_inclusive(off)
                                        {
                                            chain.push(to_text_range(*vs));
                                        }
                                    }
                                    break;
                                }
                            }
                        }
                        break;
                    }
                    BazelrcItem::Import(imp) if imp.span.contains_inclusive(off) => {
                        chain.push(to_text_range(imp.span));
                        if let Some(p) = &imp.path
                            && p.span.contains_inclusive(off)
                        {
                            chain.push(to_text_range(p.span));
                        }
                        break;
                    }
                    BazelrcItem::Comment { span, .. } if span.contains_inclusive(off) => {
                        chain.push(to_text_range(*span));
                        break;
                    }
                    _ => {}
                }
            }
            let mut node: Option<SelectionRange> = None;
            for r in chain {
                if node.as_ref().is_some_and(|n| n.range == r) {
                    continue;
                }
                node = Some(SelectionRange {
                    range: r,
                    parent: node.map(Box::new),
                });
            }
            node.unwrap_or(SelectionRange {
                range: full,
                parent: None,
            })
        })
        .collect();
    Some(out)
}

pub(crate) fn show_syntax_tree(db: &Database, file_id: FileId) -> Option<String> {
    let file = db.get_file(file_id)?;
    Some(parse_with_catalog(file.contents(db), &db.flag_catalog).format_syntax_tree())
}

#[cfg(test)]
mod tests {
    use pesto_bazel::APIContext;
    use pesto_bazel::bazel_flags::BazelFlag;
    use pesto_bazel::bazel_flags::FlagCatalog;
    use pesto_common::FileInfo;
    use pesto_common::Severity;
    use pesto_hir::Fixture;

    use crate::Analysis;
    use crate::FilePosition;

    fn make_analysis(files: &[(&str, &str)]) -> (Analysis, Vec<pesto_common::FileId>) {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let mut ids = Vec::new();
        for (path, content) in files {
            ids.push(fixture.add_file_with_options(
                &mut analysis.db,
                path,
                content,
                FileInfo {
                    api_context: APIContext::Bazelrc,
                    is_external: false,
                },
            ));
        }
        loader.add_files_from_fixture(&analysis.db, &fixture);
        (analysis, ids)
    }

    fn test_flag_catalog() -> FlagCatalog {
        FlagCatalog::from_flags(vec![
            BazelFlag {
                name: "keep_going".to_string(),
                has_negative_flag: true,
                documentation: "Continue as much as possible after an error.".to_string(),
                commands: vec!["build".to_string(), "test".to_string()],
                abbreviation: Some("k".to_string()),
                allows_multiple: false,
                effect_tags: Vec::new(),
                metadata_tags: Vec::new(),
                documentation_category: None,
                requires_value: false,
                old_name: None,
                deprecation_warning: None,
                default_value: Some("false".to_string()),
                option_expansions: Vec::new(),
                type_converter: Some("boolean".to_string()),
                enum_values: Vec::new(),
            },
            BazelFlag {
                name: "test_output".to_string(),
                has_negative_flag: false,
                documentation: "Specifies desired output mode for test results.".to_string(),
                commands: vec!["test".to_string(), "build".to_string()],
                abbreviation: None,
                allows_multiple: false,
                effect_tags: Vec::new(),
                metadata_tags: Vec::new(),
                documentation_category: None,
                requires_value: true,
                old_name: None,
                deprecation_warning: None,
                default_value: Some("summary".to_string()),
                option_expansions: Vec::new(),
                type_converter: Some("enum".to_string()),
                enum_values: vec![
                    "summary".to_string(),
                    "errors".to_string(),
                    "all".to_string(),
                ],
            },
            BazelFlag {
                name: "output_base".to_string(),
                has_negative_flag: false,
                documentation: "Directory for Bazel output files.".to_string(),
                commands: vec!["startup".to_string()],
                abbreviation: None,
                allows_multiple: false,
                effect_tags: Vec::new(),
                metadata_tags: Vec::new(),
                documentation_category: None,
                requires_value: true,
                old_name: None,
                deprecation_warning: None,
                default_value: None,
                option_expansions: Vec::new(),
                type_converter: Some("path".to_string()),
                enum_values: Vec::new(),
            },
        ])
    }

    #[test]
    fn repo_bazelrc_has_zero_diagnostics_when_catalog_unloaded() {
        let contents = include_str!("../../../.bazelrc");
        let (analysis, ids) = make_analysis(&[(".bazelrc", contents)]);
        let diags = analysis.snapshot().diagnostics(ids[0]).unwrap();
        assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
    }

    #[test]
    fn diagnostics_catch_errors_only_when_catalog_loaded() {
        let src = "\
startup:bad --output_base=/tmp/b
build --output_base=/tmp/b
build --test_output=bogus
build --notest_output
build --totally_custom_flag=1
buid --keep_going
build --config=missing_cfg
";
        let (mut analysis, ids) = make_analysis(&[(".bazelrc", src)]);

        // Unloaded catalog: structural checks only, no false-positive unknown cmd/flag warnings.
        let unloaded_diags = analysis.snapshot().diagnostics(ids[0]).unwrap();
        let unloaded_msgs: Vec<&str> = unloaded_diags.iter().map(|d| d.message.as_str()).collect();
        assert!(
            unloaded_msgs.iter().any(|m| m.contains("cannot be scoped")),
            "{unloaded_msgs:?}"
        );
        assert!(
            unloaded_msgs
                .iter()
                .any(|m| m.contains("Config `missing_cfg` is not defined")),
            "{unloaded_msgs:?}"
        );
        assert!(
            !unloaded_msgs
                .iter()
                .any(|m| m.contains("Unknown Bazel command")),
            "{unloaded_msgs:?}"
        );
        assert!(
            !unloaded_msgs
                .iter()
                .any(|m| m.contains("totally_custom_flag")),
            "{unloaded_msgs:?}"
        );

        // Loaded catalog from Bazel flags-as-proto: full semantic validation.
        analysis.set_flag_catalog(test_flag_catalog());
        let diags = analysis.snapshot().diagnostics(ids[0]).unwrap();
        let msgs: Vec<&str> = diags.iter().map(|d| d.message.as_str()).collect();
        assert!(
            msgs.iter().any(|m| m.contains("cannot be scoped")),
            "{msgs:?}"
        );
        assert!(
            msgs.iter()
                .any(|m| m.contains("not valid for command `build`")),
            "{msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m.contains("Invalid value `bogus`")),
            "{msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m.contains("cannot be negated")),
            "{msgs:?}"
        );
        assert!(
            msgs.iter()
                .any(|m| m.contains("Unknown Bazel command `buid`")),
            "{msgs:?}"
        );
        assert!(
            msgs.iter()
                .any(|m| m.contains("Config `missing_cfg` is not defined")),
            "{msgs:?}"
        );
        assert!(diags.iter().any(|d| {
            d.severity == Severity::Warning && d.message.contains("totally_custom_flag")
        }));
    }

    #[test]
    fn completions_hover_goto_rename_and_symbols() {
        let rc = "\
import %workspace%/ci.bazelrc
build:local --test_output=errors
test --config=ci --test_output=
";
        let ci = "build:ci --keep_going\n";
        let (mut analysis, ids) = make_analysis(&[(".bazelrc", rc), ("ci.bazelrc", ci)]);
        analysis.set_flag_catalog(test_flag_catalog());
        let snap = analysis.snapshot();

        // Enum value completion
        let end_of_line = rc.find("--test_output=\n").unwrap() + "--test_output=".len();
        let items = snap
            .completions(
                FilePosition {
                    file_id: ids[0],
                    pos: (end_of_line as u32).into(),
                },
                Some("=".to_string()),
                false,
            )
            .unwrap()
            .unwrap();
        assert!(items.iter().any(|i| i.label == "errors"));
        assert!(items.iter().any(|i| i.label == "all"));

        // Goto definition on `--config=ci` jumps to `ci.bazelrc`
        let cfg_pos = rc.find("=ci").unwrap() + 1;
        let links = snap
            .goto_definition(
                FilePosition {
                    file_id: ids[0],
                    pos: (cfg_pos as u32).into(),
                },
                false,
            )
            .unwrap()
            .unwrap();
        assert_eq!(links.len(), 1);
        assert!(matches!(
            &links[0],
            crate::LocationLink::Local { target_file_id, .. } if *target_file_id == ids[1]
        ));

        // Rename `ci` across both files
        let edits = snap
            .rename(
                FilePosition {
                    file_id: ids[0],
                    pos: (cfg_pos as u32).into(),
                },
                "release",
            )
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(edits.len(), 2);

        // Hover on `--keep_going`
        let kg_pos = ci.find("keep_going").unwrap();
        let hover = snap
            .hover(FilePosition {
                file_id: ids[1],
                pos: (kg_pos as u32).into(),
            })
            .unwrap()
            .unwrap();
        assert!(hover.contents.value.contains("keep_going"));

        // Document symbols
        let syms = snap.document_symbols(ids[0]).unwrap().unwrap();
        assert!(syms.iter().any(|s| s.name.starts_with("import")));
        assert!(syms.iter().any(|s| s.name == "build:local"));
    }

    #[test]
    fn goto_definition_for_bazelrc_builtins() {
        let rc = "\
import %workspace%/ci.bazelrc
common --keep_going
build --test_output=errors
test --notest_output
";
        let (mut analysis, ids) = make_analysis(&[(".bazelrc", rc)]);
        analysis.set_flag_catalog(test_flag_catalog());
        let snap = analysis.snapshot();

        // Directive `import`
        let imp_pos = rc.find("import").unwrap() + 2;
        let imp_links = snap
            .goto_definition(
                FilePosition {
                    file_id: ids[0],
                    pos: (imp_pos as u32).into(),
                },
                false,
            )
            .unwrap()
            .unwrap();
        assert!(matches!(
            &imp_links[0],
            crate::LocationLink::Virtual { virtual_path, .. }
                if virtual_path == "bazelrc/directives.bazelrc"
        ));

        // Command `common`
        let cmd_pos = rc.find("common").unwrap() + 2;
        let cmd_links = snap
            .goto_definition(
                FilePosition {
                    file_id: ids[0],
                    pos: (cmd_pos as u32).into(),
                },
                false,
            )
            .unwrap()
            .unwrap();
        assert!(matches!(
            &cmd_links[0],
            crate::LocationLink::Virtual { virtual_path, .. }
                if virtual_path == "bazelrc/commands/common.bazelrc"
        ));

        // Flag `--keep_going`
        let flag_pos = rc.find("--keep_going").unwrap() + 4;
        let flag_links = snap
            .goto_definition(
                FilePosition {
                    file_id: ids[0],
                    pos: (flag_pos as u32).into(),
                },
                false,
            )
            .unwrap()
            .unwrap();
        assert!(matches!(
            &flag_links[0],
            crate::LocationLink::Virtual { virtual_path, .. }
                if virtual_path == "bazelrc/flags/keep_going.bazelrc"
        ));

        // Flag with value `--test_output=errors` on flag name
        let to_pos = rc.find("--test_output=errors").unwrap() + 4;
        let to_links = snap
            .goto_definition(
                FilePosition {
                    file_id: ids[0],
                    pos: (to_pos as u32).into(),
                },
                false,
            )
            .unwrap()
            .unwrap();
        assert!(matches!(
            &to_links[0],
            crate::LocationLink::Virtual { virtual_path, .. }
                if virtual_path == "bazelrc/flags/test_output.bazelrc"
        ));
    }

    #[test]
    fn catalog_binds_dash_values_and_enum_spellings() {
        let mut flags = test_flag_catalog().all_flags().to_vec();
        let mut copt = flags
            .iter()
            .find(|f| f.name == "output_base")
            .unwrap()
            .clone();
        copt.name = "copt".into();
        copt.commands = vec!["build".into()];
        copt.abbreviation = Some("c".into());
        copt.allows_multiple = true;
        flags.push(copt);
        let src = "build --copt -fsanitize=address --copt -O1 -c -g \\\n  --copt '-DDEFINE' --copt -fno-omit-frame-pointer --test_output=ERRORS\n\
                   build --test_output 'eRrOrS' -- --unknown\n\
                   build --test_output=bad\n\
                   build -c\n\
                   build --copt --\n";
        let (mut analysis, ids) = make_analysis(&[(".bazelrc", src)]);
        analysis.set_flag_catalog(FlagCatalog::from_flags(flags));
        let diags = analysis.snapshot().diagnostics(ids[0]).unwrap();
        let spans: Vec<_> = diags
            .iter()
            .map(|d| &src[std::ops::Range::<usize>::from(d.range.range)])
            .collect();
        assert_eq!(spans, ["bad", "-c", "--copt"], "{diags:?}");
    }

    #[test]
    fn config_rename_skips_flag_values_and_preserves_quotes() {
        let mut flags = test_flag_catalog().all_flags().to_vec();
        let mut copt = flags
            .iter()
            .find(|f| f.name == "output_base")
            .unwrap()
            .clone();
        copt.name = "copt".into();
        copt.commands = vec!["build".into()];
        copt.abbreviation = Some("c".into());
        copt.allows_multiple = true;
        let mut config = copt.clone();
        config.name = "config".into();
        config.abbreviation = None;
        flags.extend([copt, config]);
        let src = r#"build:ci --keep_going
build --copt --config=ci -c --config=missing
build --copt --config ci
build -- --config=ci --config=missing
build --config='ci' --config "ci"
"#;
        let (mut analysis, ids) = make_analysis(&[(".bazelrc", src)]);
        analysis.set_flag_catalog(FlagCatalog::from_flags(flags));
        let snap = analysis.snapshot();
        let id = ids[0];
        let diagnostics = snap.diagnostics(id).unwrap();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let at = |offset: usize| FilePosition {
            file_id: id,
            pos: (offset as u32).into(),
        };
        for ignored in [src.find("=ci").unwrap(), src.rfind("=ci").unwrap()] {
            assert!(snap.prepare_rename(at(ignored + 1)).unwrap().is_none());
        }
        let pos = at(src.find("'ci'").unwrap() + 1);
        let refs = snap.find_references(pos, true).unwrap().unwrap();
        assert_eq!(refs.len(), 3);
        for loc in refs {
            assert_eq!(&src[std::ops::Range::<usize>::from(loc.range)], "ci");
        }
        let tokens = snap.semantic_tokens(id, None).unwrap().unwrap();
        assert_eq!(
            tokens
                .iter()
                .filter(|t| t.token_type == crate::SemanticTokenType::Type)
                .count(),
            3
        );
        let edits = snap.rename(pos, "release").unwrap().unwrap().unwrap();
        let mut updated = src.to_owned();
        let mut edits = edits[0].1.clone();
        edits.sort_by_key(|e| std::cmp::Reverse(e.range.start()));
        for e in edits {
            updated.replace_range(std::ops::Range::<usize>::from(e.range), &e.new_text);
        }
        assert_eq!(
            updated,
            src.replace("build:ci", "build:release")
                .replace("'ci'", "'release'")
                .replace("\"ci\"", "\"release\"")
        );
    }

    #[test]
    fn semantic_tokens_do_not_split_compiler_values_or_build_settings() {
        let src = "try-import %workspace%/config\nbuild:asan --copt -fsanitize=address --no//pkg:setting -c opt -- --ignored\n";
        let (analysis, ids) = make_analysis(&[(".bazelrc", src)]);
        let tokens = analysis
            .snapshot()
            .semantic_tokens(ids[0], None)
            .unwrap()
            .unwrap();
        assert_eq!(tokens[0].token_type, crate::SemanticTokenType::Keyword);
        let names: Vec<_> = tokens
            .iter()
            .map(|t| &src[std::ops::Range::<usize>::from(t.range)])
            .collect();
        assert_eq!(
            names,
            [
                "try-import",
                "build",
                "asan",
                "--copt",
                "--no//pkg:setting",
                "-c"
            ]
        );
    }

    #[test]
    fn semantic_tokens_for_deprecated_flags_and_config_ranges() {
        let mut flags = test_flag_catalog().all_flags().to_vec();
        flags
            .iter_mut()
            .find(|f| f.name == "keep_going")
            .unwrap()
            .old_name = Some("old_keep".into());
        let src = "build:ci --old_keep --config=ci\r\n";
        let (mut analysis, ids) = make_analysis(&[(".bazelrc", src)]);
        analysis.set_flag_catalog(FlagCatalog::from_flags(flags));
        let snapshot = analysis.snapshot();
        let full = snapshot.semantic_tokens(ids[0], None).unwrap().unwrap();
        let deprecated: Vec<_> = full
            .iter()
            .filter(|t| t.modifiers & super::semantic_token_modifier::DEPRECATED != 0)
            .map(|t| &src[std::ops::Range::<usize>::from(t.range)])
            .collect();
        assert_eq!(deprecated, ["--old_keep"]);
        let colon = pesto_syntax::TextRange::new(5.into(), 6.into());
        assert!(
            snapshot
                .semantic_tokens(ids[0], Some(colon))
                .unwrap()
                .unwrap()
                .is_empty()
        );
    }
}
