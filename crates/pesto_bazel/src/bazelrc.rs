use std::fmt::Write as _;
use std::path::Path;
use std::path::PathBuf;

use crate::bazel_flags::FlagCatalog;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub const fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }

    pub const fn contains(self, offset: usize) -> bool {
        offset >= self.start && offset < self.end
    }

    pub const fn contains_inclusive(self, offset: usize) -> bool {
        offset >= self.start && offset <= self.end
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportKind {
    Import,
    TryImport,
}

impl ImportKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::TryImport => "try-import",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BazelrcFile {
    pub items: Vec<BazelrcItem>,
    pub errors: Vec<BazelrcParseError>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BazelrcItem {
    Comment { span: Span, text: String },
    Import(BazelrcImport),
    OptionLine(BazelrcOptionLine),
    InvalidLine { span: Span },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BazelrcImport {
    pub kind: ImportKind,
    pub keyword_span: Span,
    pub path: Option<BazelrcArg>,
    pub extra_args: Vec<BazelrcArg>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BazelrcOptionLine {
    pub command: String,
    pub command_span: Span,
    pub colon_span: Option<Span>,
    pub config: Option<String>,
    pub config_span: Option<Span>,
    pub args: Vec<BazelrcArg>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BazelrcArg {
    pub raw: String,
    pub unquoted: String,
    pub span: Span,
    pub kind: BazelrcArgKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BazelrcArgKind {
    LongFlag {
        name: String,
        negated: bool,
        name_span: Span,
        eq_span: Option<Span>,
        value: Option<String>,
        value_span: Option<Span>,
    },
    StarlarkFlag {
        label: String,
        negated: bool,
        label_span: Span,
        eq_span: Option<Span>,
        value: Option<String>,
        value_span: Option<Span>,
    },
    ShortFlag {
        abbrev: String,
        name_span: Span,
        eq_span: Option<Span>,
        value: Option<String>,
        value_span: Option<Span>,
    },
    DoubleDash,
    Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BazelrcParseError {
    pub message: String,
    pub span: Span,
}

impl BazelrcFile {
    pub fn defined_configs(&self) -> Vec<(&str, Span)> {
        self.items
            .iter()
            .filter_map(|item| {
                let BazelrcItem::OptionLine(line) = item else {
                    return None;
                };
                Some((line.config.as_deref()?, line.config_span?))
            })
            .collect()
    }

    pub fn referenced_configs(&self) -> Vec<(&str, Span)> {
        let mut out = Vec::new();
        for item in &self.items {
            let BazelrcItem::OptionLine(line) = item else {
                continue;
            };
            let mut idx = 0;
            while idx < line.args.len() {
                let arg = &line.args[idx];
                if let BazelrcArgKind::LongFlag {
                    name,
                    negated: false,
                    value,
                    value_span,
                    ..
                } = &arg.kind
                    && name == "config"
                {
                    if let (Some(val), Some(val_span)) = (value.as_deref(), *value_span) {
                        if !val.is_empty() {
                            let raw = &arg.raw[val_span.start - arg.span.start..];
                            out.push((val, config_span(raw, val_span)));
                        }
                    } else if let Some(next) = line.args.get(idx + 1)
                        && matches!(next.kind, BazelrcArgKind::Value)
                        && !next.unquoted.is_empty()
                    {
                        out.push((next.unquoted.as_str(), config_span(&next.raw, next.span)));
                        idx += 1;
                    }
                }
                idx += 1;
            }
        }
        out
    }

    pub fn has_enable_platform_specific_config(&self) -> bool {
        let mut enabled = false;
        for item in &self.items {
            let BazelrcItem::OptionLine(line) = item else {
                continue;
            };
            for arg in &line.args {
                if let BazelrcArgKind::LongFlag {
                    name,
                    negated,
                    value,
                    ..
                } = &arg.kind
                {
                    if name == "noenable_platform_specific_config" {
                        enabled = false;
                    } else if name == "enable_platform_specific_config" {
                        enabled = !*negated
                            && value
                                .as_deref()
                                .is_none_or(|v| matches!(v, "true" | "1" | "yes"));
                    }
                }
            }
        }
        enabled
    }

    pub fn format_syntax_tree(&self) -> String {
        let mut out = String::from("BAZELRC_FILE\n");
        for item in &self.items {
            match item {
                BazelrcItem::Comment { span, text } => {
                    let _ = writeln!(out, "  COMMENT ({}..{}) {text:?}", span.start, span.end);
                }
                BazelrcItem::Import(imp) => {
                    let _ = writeln!(
                        out,
                        "  {} ({}..{})",
                        imp.kind.as_str(),
                        imp.span.start,
                        imp.span.end
                    );
                    if let Some(path) = &imp.path {
                        let _ = writeln!(
                            out,
                            "    PATH ({}..{}) {:?}",
                            path.span.start, path.span.end, path.unquoted
                        );
                    }
                }
                BazelrcItem::OptionLine(line) => {
                    if let Some(cfg) = &line.config {
                        let _ = writeln!(
                            out,
                            "  OPTION_LINE ({}..{}) {}:{}",
                            line.span.start, line.span.end, line.command, cfg
                        );
                    } else {
                        let _ = writeln!(
                            out,
                            "  OPTION_LINE ({}..{}) {}",
                            line.span.start, line.span.end, line.command
                        );
                    }
                    for arg in &line.args {
                        let _ = writeln!(
                            out,
                            "    ARG ({}..{}) {:?}",
                            arg.span.start, arg.span.end, arg.raw
                        );
                    }
                }
                BazelrcItem::InvalidLine { span } => {
                    let _ = writeln!(out, "  INVALID_LINE ({}..{})", span.start, span.end);
                }
            }
        }
        for err in &self.errors {
            let _ = writeln!(
                out,
                "  ERROR ({}..{}) {}",
                err.span.start, err.span.end, err.message
            );
        }
        out
    }
}

pub fn resolve_import_path(
    raw_path: &str,
    workspace_root: Option<&Path>,
    current_dir: Option<&Path>,
) -> Option<PathBuf> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("%workspace%/") {
        return workspace_root.map(|root| root.join(rest));
    }
    if trimmed == "%workspace%" {
        return workspace_root.map(Path::to_path_buf);
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    workspace_root.or(current_dir).map(|base| base.join(path))
}

#[derive(Clone, Debug)]
struct RawToken {
    raw: String,
    unquoted: String,
    span: Span,
}

pub fn parse(input: &str) -> BazelrcFile {
    parse_with_catalog(input, &FlagCatalog::default())
}

// Config names are editable. Keep the surrounding quotes outside the edit.
fn config_span(raw: &str, span: Span) -> Span {
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'"' | b'\'') && bytes.first() == bytes.last() {
        Span::new(span.start + 1, span.end - 1)
    } else {
        span
    }
}

/// Classify space-separated option values once, before diagnostics, references
/// and other consumers interpret the tokens. A compiler argument that looks
/// like a Bazel flag (e.g. `--copt --config=debug`) is still a value.
pub fn parse_with_catalog(input: &str, catalog: &FlagCatalog) -> BazelrcFile {
    let mut items = Vec::new();
    let mut errors = Vec::new();
    let bytes = input.as_bytes();
    let mut pos = 0;

    while pos < bytes.len() {
        // Skip horizontal whitespace at line start.
        let line_start = pos;
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | b'\r') {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        if bytes[pos] == b'\n' {
            pos += 1;
            continue;
        }

        // Comment-only line.
        if bytes[pos] == b'#' {
            let start = pos;
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            let end = trim_trailing_cr(bytes, pos);
            items.push(BazelrcItem::Comment {
                span: Span::new(start, end),
                text: input[start..end].to_string(),
            });
            if pos < bytes.len() && bytes[pos] == b'\n' {
                pos += 1;
            }
            continue;
        }

        // Tokenize a logical line (supporting `\` line continuations).
        let (tokens, line_end, next_pos) = scan_logical_line(input, pos, &mut errors);
        pos = next_pos;

        if tokens.is_empty() {
            let _ = line_start;
            continue;
        }

        let first = &tokens[0];
        let full_span = Span::new(first.span.start, line_end);

        // Check `import` / `try-import`.
        let cmd_base = first
            .unquoted
            .split_once(':')
            .map_or(first.unquoted.as_str(), |(c, _)| c);
        if cmd_base == "import" || cmd_base == "try-import" {
            let kind = if cmd_base == "import" {
                ImportKind::Import
            } else {
                ImportKind::TryImport
            };
            if first.unquoted.contains(':') {
                errors.push(BazelrcParseError {
                    message: format!("`{cmd_base}` cannot have a `:config` suffix"),
                    span: first.span,
                });
            }
            let path = tokens.get(1).map(|t| BazelrcArg {
                raw: t.raw.clone(),
                unquoted: t.unquoted.clone(),
                span: t.span,
                kind: BazelrcArgKind::Value,
            });
            if path.is_none() {
                errors.push(BazelrcParseError {
                    message: format!("Missing file path after `{cmd_base}`"),
                    span: first.span,
                });
            }
            let extra_args: Vec<BazelrcArg> = tokens
                .iter()
                .skip(2)
                .map(|t| BazelrcArg {
                    raw: t.raw.clone(),
                    unquoted: t.unquoted.clone(),
                    span: t.span,
                    kind: BazelrcArgKind::Value,
                })
                .collect();
            if let Some(first_extra) = extra_args.first() {
                let last_extra = extra_args.last().unwrap_or(first_extra);
                errors.push(BazelrcParseError {
                    message: format!("Unexpected extra argument(s) in `{cmd_base}` directive"),
                    span: Span::new(first_extra.span.start, last_extra.span.end),
                });
            }
            items.push(BazelrcItem::Import(BazelrcImport {
                kind,
                keyword_span: first.span,
                path,
                extra_args,
                span: full_span,
            }));
            continue;
        }

        // Parse `<command>[:<config>]`.
        let (command, command_span, colon_span, config, config_span) =
            if let Some(colon_rel) = first.raw.find(':') {
                let cmd = first.raw[..colon_rel].to_string();
                let raw_cfg = &first.raw[colon_rel + 1..];
                let cfg = unquote_simple(raw_cfg);
                let cmd_span = Span::new(first.span.start, first.span.start + colon_rel);
                let c_span = Span::new(
                    first.span.start + colon_rel,
                    first.span.start + colon_rel + 1,
                );
                let cfg_span = config_span(
                    raw_cfg,
                    Span::new(first.span.start + colon_rel + 1, first.span.end),
                );
                if cfg.is_empty() {
                    errors.push(BazelrcParseError {
                        message: "Empty `:config` name".to_string(),
                        span: Span::new(c_span.start, first.span.end),
                    });
                }
                (
                    cmd,
                    cmd_span,
                    Some(c_span),
                    (!cfg.is_empty()).then_some(cfg),
                    (!cfg_span.is_empty()).then_some(cfg_span),
                )
            } else {
                (first.unquoted.clone(), first.span, None, None, None)
            };

        if command.is_empty() {
            errors.push(BazelrcParseError {
                message: "Expected a Bazel command before `:`".to_string(),
                span: full_span,
            });
            items.push(BazelrcItem::InvalidLine { span: full_span });
            continue;
        }

        let mut after_double_dash = false;
        let mut needs_value = false;
        let args: Vec<BazelrcArg> = tokens
            .iter()
            .skip(1)
            .map(|tok| {
                let kind = if after_double_dash || (needs_value && tok.raw != "--") {
                    BazelrcArgKind::Value
                } else {
                    classify_arg(tok)
                };
                needs_value = match &kind {
                    BazelrcArgKind::LongFlag {
                        name, value: None, ..
                    } => catalog
                        .lookup_flag(name)
                        .map_or(name == "config", |m| !m.negated && m.flag.requires_value),
                    BazelrcArgKind::ShortFlag {
                        abbrev,
                        value: None,
                        ..
                    } => catalog
                        .lookup_abbrev(abbrev)
                        .is_some_and(|f| f.requires_value),
                    BazelrcArgKind::DoubleDash => {
                        after_double_dash = true;
                        false
                    }
                    _ => false,
                };
                BazelrcArg {
                    raw: tok.raw.clone(),
                    unquoted: tok.unquoted.clone(),
                    span: tok.span,
                    kind,
                }
            })
            .collect();

        if args.is_empty() {
            errors.push(BazelrcParseError {
                message: format!("Expected at least one option after `{}`", first.raw),
                span: first.span,
            });
        }

        items.push(BazelrcItem::OptionLine(BazelrcOptionLine {
            command,
            command_span,
            colon_span,
            config,
            config_span,
            args,
            span: full_span,
        }));
    }

    BazelrcFile { items, errors }
}

fn trim_trailing_cr(bytes: &[u8], mut end: usize) -> usize {
    if end > 0 && bytes[end - 1] == b'\r' {
        end -= 1;
    }
    end
}

fn scan_logical_line(
    input: &str,
    start: usize,
    errors: &mut Vec<BazelrcParseError>,
) -> (Vec<RawToken>, usize, usize) {
    let bytes = input.as_bytes();
    let mut pos = start;
    let mut tokens = Vec::new();
    let mut line_end = start;

    while pos < bytes.len() {
        // Skip horizontal whitespace.
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | b'\r') {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        if bytes[pos] == b'\n' {
            pos += 1;
            break;
        }

        // Backslash line continuation outside quotes.
        if bytes[pos] == b'\\' {
            if pos + 1 < bytes.len() && bytes[pos + 1] == b'\n' {
                pos += 2;
                continue;
            }
            if pos + 2 < bytes.len() && bytes[pos + 1] == b'\r' && bytes[pos + 2] == b'\n' {
                pos += 3;
                continue;
            }
        }

        // Comment starts at `#` at start of token (after whitespace / line start).
        if bytes[pos] == b'#' {
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            if pos < bytes.len() && bytes[pos] == b'\n' {
                pos += 1;
            }
            break;
        }

        let tok_start = pos;
        let mut unquoted = String::new();
        let mut quote: Option<u8> = None;
        let mut quote_start = tok_start;

        while pos < bytes.len() {
            let b = bytes[pos];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                    pos += 1;
                    continue;
                }
                if b == b'\\' && q == b'"' && pos + 1 < bytes.len() {
                    let next = bytes[pos + 1];
                    if next == b'\n' {
                        pos += 2;
                        continue;
                    }
                    if next == b'\r' && pos + 2 < bytes.len() && bytes[pos + 2] == b'\n' {
                        pos += 3;
                        continue;
                    }
                    let ch = input[pos + 1..].chars().next().unwrap_or('\\');
                    unquoted.push(ch);
                    pos += 1 + ch.len_utf8();
                    continue;
                }
                if b == b'\n' {
                    // Unclosed quote before newline: stop at newline and report error.
                    break;
                }
            } else {
                if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                    break;
                }
                if b == b'\'' || b == b'"' {
                    quote = Some(b);
                    quote_start = pos;
                    pos += 1;
                    continue;
                }
                if b == b'\\' && pos + 1 < bytes.len() {
                    let next = bytes[pos + 1];
                    if next == b'\n'
                        || (next == b'\r' && pos + 2 < bytes.len() && bytes[pos + 2] == b'\n')
                    {
                        // Line continuation terminates the token cleanly.
                        break;
                    }
                    let ch = input[pos + 1..].chars().next().unwrap_or('\\');
                    unquoted.push(ch);
                    pos += 1 + ch.len_utf8();
                    continue;
                }
            }
            let ch = input[pos..].chars().next().unwrap_or('\0');
            unquoted.push(ch);
            pos += ch.len_utf8();
        }

        let tok_end = trim_trailing_cr(bytes, pos);
        if let Some(q) = quote {
            errors.push(BazelrcParseError {
                message: format!("Unclosed `{}` quote", q as char),
                span: Span::new(quote_start, tok_end),
            });
        }
        line_end = tok_end;
        tokens.push(RawToken {
            raw: input[tok_start..tok_end].to_string(),
            unquoted,
            span: Span::new(tok_start, tok_end),
        });
    }

    (tokens, line_end, pos)
}

fn classify_arg(tok: &RawToken) -> BazelrcArgKind {
    if tok.raw == "--" {
        return BazelrcArgKind::DoubleDash;
    }

    if let Some(rest) = tok.raw.strip_prefix("--") {
        let (flag_part, eq_rel, val_part) = split_flag_value(rest);
        let flag_start = tok.span.start + 2;
        let eq_span = eq_rel.map(|r| Span::new(flag_start + r, flag_start + r + 1));
        let value_span = eq_rel.map(|r| Span::new(flag_start + r + 1, tok.span.end));
        let unquoted_value = val_part.map(|_| extract_unquoted_value(&tok.unquoted, flag_part));

        // Detect Starlark build setting flags: --//..., --@..., --@@..., --no//..., --no@..., --no@@...
        if let Some(label_rest) = flag_part
            .strip_prefix("no")
            .filter(|s| s.starts_with("//") || s.starts_with('@'))
        {
            return BazelrcArgKind::StarlarkFlag {
                label: label_rest.to_string(),
                negated: true,
                label_span: Span::new(flag_start + 2, flag_start + flag_part.len()),
                eq_span,
                value: unquoted_value,
                value_span,
            };
        }
        if flag_part.starts_with("//") || flag_part.starts_with('@') {
            return BazelrcArgKind::StarlarkFlag {
                label: flag_part.to_string(),
                negated: false,
                label_span: Span::new(flag_start, flag_start + flag_part.len()),
                eq_span,
                value: unquoted_value,
                value_span,
            };
        }

        return BazelrcArgKind::LongFlag {
            name: flag_part.to_string(),
            negated: false,
            name_span: Span::new(flag_start, flag_start + flag_part.len()),
            eq_span,
            value: unquoted_value,
            value_span,
        };
    }

    if let Some(rest) = tok.raw.strip_prefix('-')
        && let Some(first_ch) = rest.chars().next()
        && first_ch.is_ascii_alphabetic()
    {
        let abbrev_len = first_ch.len_utf8();
        let abbrev = rest[..abbrev_len].to_string();
        let name_start = tok.span.start + 1;
        let name_span = Span::new(name_start, name_start + abbrev_len);
        let after = &rest[abbrev_len..];
        if after.is_empty() {
            return BazelrcArgKind::ShortFlag {
                abbrev,
                name_span,
                eq_span: None,
                value: None,
                value_span: None,
            };
        }
        if let Some(val) = after.strip_prefix('=') {
            return BazelrcArgKind::ShortFlag {
                abbrev,
                name_span,
                eq_span: Some(Span::new(name_span.end, name_span.end + 1)),
                value: Some(unquote_simple(val)),
                value_span: Some(Span::new(name_span.end + 1, tok.span.end)),
            };
        }
        return BazelrcArgKind::ShortFlag {
            abbrev,
            name_span,
            eq_span: None,
            value: Some(unquote_simple(after)),
            value_span: Some(Span::new(name_span.end, tok.span.end)),
        };
    }

    BazelrcArgKind::Value
}

fn split_flag_value(rest: &str) -> (&str, Option<usize>, Option<&str>) {
    if let Some(eq_idx) = rest.find('=') {
        (&rest[..eq_idx], Some(eq_idx), Some(&rest[eq_idx + 1..]))
    } else {
        (rest, None, None)
    }
}

fn extract_unquoted_value(unquoted: &str, flag_part: &str) -> String {
    let prefix = format!("--{flag_part}=");
    unquoted.strip_prefix(&prefix).map_or_else(
        || {
            unquoted
                .split_once('=')
                .map_or_default(|(_, v)| v.to_string())
        },
        str::to_string,
    )
}

fn unquote_simple(val: &str) -> String {
    if val.len() >= 2
        && ((val.starts_with('"') && val.ends_with('"'))
            || (val.starts_with('\'') && val.ends_with('\'')))
    {
        val[1..val.len() - 1].to_string()
    } else {
        val.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_repo_bazelrc_cleanly() {
        let contents = include_str!("../../../.bazelrc");
        let parsed = parse(contents);
        assert!(parsed.errors.is_empty(), "errors: {:?}", parsed.errors);
        assert!(parsed.has_enable_platform_specific_config());
        let configs: Vec<&str> = parsed
            .defined_configs()
            .into_iter()
            .map(|(c, _)| c)
            .collect();
        assert!(configs.contains(&"linux"));
        assert!(configs.contains(&"ci"));
    }

    #[test]
    fn parses_imports_continuations_quotes_and_comments() {
        let src = "\
# leading comment
import %workspace%/tools/base.bazelrc
try-import %workspace%/user.bazelrc # trailing comment
build:ci --copt=\"-DFOO=bar # baz\" \\
    --test_output=errors
build --@rules_rust//rust/settings:clippy_flag=-Dwarnings
build --no//pkg:flag
build --foo=a#b
test -c opt --config=ci --config linux
";
        let parsed = parse(src);
        assert!(parsed.errors.is_empty(), "errors: {:?}", parsed.errors);
        assert_eq!(parsed.items.len(), 8);

        let refs: Vec<&str> = parsed
            .referenced_configs()
            .into_iter()
            .map(|(c, _)| c)
            .collect();
        assert_eq!(refs, vec!["ci", "linux"]);

        // Ensure `--foo=a#b` did NOT strip `#b`.
        let BazelrcItem::OptionLine(opt_line) = &parsed.items[6] else {
            panic!("expected option line");
        };
        let BazelrcArgKind::LongFlag { value, .. } = &opt_line.args[0].kind else {
            panic!("expected long flag");
        };
        assert_eq!(value.as_deref(), Some("a#b"));

        // Ensure Starlark flags are recognized.
        let BazelrcItem::OptionLine(star_line) = &parsed.items[4] else {
            panic!("expected option line");
        };
        assert!(matches!(
            &star_line.args[0].kind,
            BazelrcArgKind::StarlarkFlag {
                label,
                negated: false,
                value: Some(v),
                ..
            } if label == "@rules_rust//rust/settings:clippy_flag" && v == "-Dwarnings"
        ));

        let BazelrcItem::OptionLine(neg_star_line) = &parsed.items[5] else {
            panic!("expected option line");
        };
        assert!(matches!(
            &neg_star_line.args[0].kind,
            BazelrcArgKind::StarlarkFlag {
                label,
                negated: true,
                ..
            } if label == "//pkg:flag"
        ));
    }

    #[test]
    fn reports_parse_errors_accurately() {
        let src = "\
import
import:bad path.bazelrc
build:
build
build --copt=\"unterminated
";
        let parsed = parse(src);
        assert!(parsed.errors.len() >= 5, "errors: {:?}", parsed.errors);
    }

    #[test]
    fn resolves_import_paths() {
        let ws = Path::new("/ws");
        let cur = Path::new("/ws/tools");
        assert_eq!(
            resolve_import_path("%workspace%/tools/ci.bazelrc", Some(ws), Some(cur)),
            Some(PathBuf::from("/ws/tools/ci.bazelrc"))
        );
        assert_eq!(
            resolve_import_path("/etc/bazel.bazelrc", Some(ws), Some(cur)),
            Some(PathBuf::from("/etc/bazel.bazelrc"))
        );
        assert_eq!(
            resolve_import_path("tools/ci.bazelrc", Some(ws), Some(cur)),
            Some(PathBuf::from("/ws/tools/ci.bazelrc"))
        );
    }
}
