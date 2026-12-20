use starpls_syntax::SyntaxKind::*;
use starpls_syntax::SyntaxNode;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SectionKind {
    Args,
    Attributes,
    Returns,
    Raises,
    Examples,
    Note,
    Warning,
    Deprecated,
}

fn classify_section_header(trimmed: &str) -> Option<(SectionKind, &'static str)> {
    match trimmed {
        "Args:" | "Arguments:" => Some((SectionKind::Args, "**Parameters**")),
        "Attributes:" => Some((SectionKind::Attributes, "**Attributes**")),
        "Returns:" | "Yields:" => Some((SectionKind::Returns, "**Returns**")),
        "Raises:" | "Errors:" => Some((SectionKind::Raises, "**Raises**")),
        "Example:" | "Examples:" => Some((SectionKind::Examples, "**Examples**")),
        "Note:" | "Notes:" => Some((SectionKind::Note, "**Note:**")),
        "Warning:" | "Warnings:" => Some((SectionKind::Warning, "**Warning:**")),
        "Deprecated:" => Some((SectionKind::Deprecated, "**Deprecated:**")),
        _ => None,
    }
}

fn parse_entry_line(trimmed: &str) -> Option<(&str, Option<&str>, &str)> {
    let cleaned = trimmed.strip_prefix("- ").unwrap_or(trimmed);
    let cleaned = cleaned.trim_start_matches('*');
    let (head, desc) = cleaned.split_once(':')?;
    let head = head.trim();
    let (name, ty) = if let Some((n, rest)) = head.split_once('(') {
        let ty = rest.trim_end().strip_suffix(')')?;
        (n.trim(), Some(ty.trim()))
    } else {
        (head, None)
    };
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    {
        return None;
    }
    Some((name, ty, desc.trim()))
}

fn is_directive_comment(text: &str) -> bool {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("type:")
        || lower.starts_with("buildifier:")
        || lower.starts_with("noqa")
        || lower.starts_with("pylint:")
        || lower.starts_with("fmt:")
        || lower.starts_with("isort:")
        || lower.starts_with("coding:")
        || lower.starts_with("gazelle:")
        || trimmed.starts_with("-*-")
}

fn strip_comment_prefix(raw: &str) -> &str {
    let s = raw.strip_prefix('#').unwrap_or(raw);
    s.strip_prefix(' ').unwrap_or(s)
}

fn collapse_blank_lines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut newlines = 0usize;
    for ch in input.chars() {
        if ch == '\n' {
            newlines += 1;
            if newlines <= 2 {
                out.push('\n');
            }
        } else {
            newlines = 0;
            out.push(ch);
        }
    }
    out.trim().to_string()
}

/// Formats a Starlark docstring or Bazel builtin documentation string as clean Markdown,
/// converting Google/Stardoc sections (`Args:`, `Returns:`, `Raises:`, `Examples:`,
/// `Note:`, `Warning:`, `Deprecated:`) into readable Markdown headings, bullets, and callouts.
pub(crate) fn format_doc_markdown(raw: &str) -> String {
    let unindented = unindent::unindent(raw);
    let mut out = String::new();
    let mut in_fence = false;
    let mut section: Option<SectionKind> = None;
    let mut entry_indent: Option<usize> = None;
    let mut returns_started = false;

    for raw_line in unindented.lines() {
        let trimmed = raw_line.trim();
        let indent = raw_line.chars().take_while(|c| c.is_whitespace()).count();

        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            out.push_str(raw_line);
            out.push('\n');
            continue;
        }

        if in_fence {
            out.push_str(raw_line);
            out.push('\n');
            continue;
        }

        if trimmed.is_empty() {
            out.push('\n');
            if !matches!(section, Some(SectionKind::Examples)) {
                entry_indent = None;
            }
            continue;
        }

        if indent == 0 {
            if let Some((kind, heading)) = classify_section_header(trimmed) {
                section = Some(kind);
                entry_indent = None;
                returns_started = false;
                if !out.is_empty() && !out.ends_with("\n\n") {
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push('\n');
                }
                match kind {
                    SectionKind::Note | SectionKind::Warning | SectionKind::Deprecated => {
                        out.push_str("> ");
                        out.push_str(heading);
                        out.push('\n');
                    }
                    _ => {
                        out.push_str(heading);
                        out.push_str("\n\n");
                    }
                }
                continue;
            } else if section.is_some() {
                section = None;
                entry_indent = None;
            }
        }

        match section {
            Some(SectionKind::Args | SectionKind::Attributes | SectionKind::Raises) => {
                if let Some((name, ty, desc)) = parse_entry_line(trimmed) {
                    let prefix_bullet = match entry_indent {
                        Some(prev) if indent > prev => "  - ",
                        _ => "- ",
                    };
                    if entry_indent.is_none() || indent <= entry_indent.unwrap_or(indent) {
                        entry_indent = Some(indent);
                    }
                    out.push_str(prefix_bullet);
                    out.push('`');
                    out.push_str(name);
                    out.push('`');
                    if let Some(ty) = ty {
                        out.push_str(" (*");
                        out.push_str(ty);
                        out.push_str("*)");
                    }
                    if !desc.is_empty() {
                        out.push_str(": ");
                        out.push_str(desc);
                    }
                    out.push('\n');
                } else if entry_indent.is_some_and(|ei| indent > ei) {
                    if out.ends_with('\n') {
                        out.pop();
                    }
                    out.push(' ');
                    out.push_str(trimmed);
                    out.push('\n');
                } else {
                    out.push_str(trimmed);
                    out.push('\n');
                }
            }
            Some(SectionKind::Returns) => {
                if !returns_started {
                    returns_started = true;
                    if let Some((ty, desc)) = trimmed.split_once(':') {
                        let ty = ty.trim();
                        let desc = desc.trim();
                        if !ty.is_empty()
                            && ty.chars().all(|c| {
                                c.is_ascii_alphanumeric()
                                    || matches!(c, '_' | '[' | ']' | ',' | ' ' | '|' | '.')
                            })
                            && !ty.contains("  ")
                            && !desc.is_empty()
                        {
                            out.push_str("- *");
                            out.push_str(ty);
                            out.push_str("*: ");
                            out.push_str(desc);
                            out.push('\n');
                            continue;
                        }
                    }
                }
                out.push_str(trimmed);
                out.push('\n');
            }
            Some(SectionKind::Note | SectionKind::Warning | SectionKind::Deprecated) => {
                out.push_str("> ");
                out.push_str(trimmed);
                out.push('\n');
            }
            Some(SectionKind::Examples) => {
                out.push_str(raw_line);
                out.push('\n');
            }
            None => {
                out.push_str(raw_line);
                out.push('\n');
            }
        }
    }

    collapse_blank_lines(&out)
}

/// Extracts contiguous leading `# ...` comment lines immediately above a statement,
/// or a trailing same-line `# ...` comment if no leading comment exists.
pub(crate) fn extract_leading_comment(stmt_node: &SyntaxNode) -> Option<String> {
    let mut lines = Vec::new();
    let mut cur = stmt_node.prev_sibling_or_token();
    let mut saw_newline_since_comment = 0usize;

    while let Some(el) = cur {
        match el.kind() {
            COMMENT => {
                let text = el.as_token()?.text();
                let stripped = strip_comment_prefix(text);
                if !is_directive_comment(stripped) {
                    lines.push(stripped.trim_end().to_string());
                }
                saw_newline_since_comment = 0;
            }
            NEWLINE => {
                saw_newline_since_comment += 1;
                if saw_newline_since_comment >= 2 && !lines.is_empty() {
                    break;
                }
                if saw_newline_since_comment >= 2 {
                    break;
                }
            }
            WHITESPACE | INDENT | DEDENT => {}
            _ => break,
        }
        cur = el.prev_sibling_or_token();
    }

    if !lines.is_empty() {
        lines.reverse();
        let joined = lines.join("\n").trim().to_string();
        if !joined.is_empty() {
            return Some(joined);
        }
    }

    // Fallback: trailing same-line comment on the statement (e.g. `FOO = 1  # max retries`).
    let mut next = stmt_node.next_sibling_or_token();
    while let Some(el) = next {
        match el.kind() {
            NEWLINE => break,
            COMMENT => {
                let text = el.as_token()?.text();
                let stripped = strip_comment_prefix(text);
                if !is_directive_comment(stripped) {
                    let trimmed = stripped.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_string());
                    }
                }
            }
            _ => {}
        }
        next = el.next_sibling_or_token();
    }

    None
}

/// Extracts the leading comment block at the top of a Starlark module when no
/// module docstring is present.
pub(crate) fn extract_file_leading_comment(root: &SyntaxNode) -> Option<String> {
    let mut lines = Vec::new();
    let mut blank_run = 0usize;

    for el in root.children_with_tokens() {
        match el.kind() {
            COMMENT => {
                let text = el.as_token()?.text();
                if text.starts_with("#!") {
                    continue;
                }
                let stripped = strip_comment_prefix(text);
                if !is_directive_comment(stripped) {
                    lines.push(stripped.trim_end().to_string());
                }
                blank_run = 0;
            }
            NEWLINE => {
                blank_run += 1;
                if blank_run >= 2 && !lines.is_empty() {
                    break;
                }
            }
            WHITESPACE => {}
            _ => break,
        }
    }

    let joined = lines.join("\n").trim().to_string();
    (!joined.is_empty()).then_some(joined)
}

/// Returns the enclosing statement node (`DefStmt` or `AssignStmt`) for a definition syntax node.
pub(crate) fn enclosing_stmt_for_def(node: &SyntaxNode) -> Option<SyntaxNode> {
    for ancestor in node.ancestors() {
        if matches!(ancestor.kind(), DEF_STMT | ASSIGN_STMT | LOAD_STMT) {
            return Some(ancestor);
        }
    }
    None
}

/// Produces a concise single-line summary for compact attribute/field lists.
pub(crate) fn first_doc_line(doc: &str) -> String {
    let line = doc
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    const MAX_LEN: usize = 100;
    if line.chars().count() <= MAX_LEN {
        line.to_string()
    } else {
        let mut s: String = line.chars().take(MAX_LEN - 1).collect();
        s.push('…');
        s
    }
}
