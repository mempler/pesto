use std::collections::HashMap;
use std::fmt::Write as _;

use pesto_bazel::bazel_flags::BazelFlag;
use pesto_bazel::bazeliskrc::all_options;
use pesto_bazel::bazelrc::ImportKind;
use pesto_hir::BuiltinFieldInfo;
use pesto_hir::BuiltinFuncInfo;
use pesto_hir::BuiltinGlobalContext;
use pesto_hir::BuiltinParamInfo;
use pesto_hir::BuiltinProviderInfo;
use pesto_hir::BuiltinTarget;
use pesto_hir::BuiltinTypeInfo;
use pesto_hir::Semantics;
use pesto_syntax::T;
use pesto_syntax::TextRange;
use pesto_syntax::TextSize;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;

use crate::Database;
use crate::DocumentSymbol;
use crate::Hover;
use crate::LocationLink;
use crate::Markup;
use crate::SymbolKind;
use crate::util::pick_best_token;

const BAZEL_COMMAND_DOCS_URL: &str = "https://bazel.build/reference/command-line-reference";
const BAZELRC_DOCS_URL: &str = "https://bazel.build/run/bazelrc#imports";
const BAZELISKRC_DOCS_URL: &str =
    "https://github.com/bazelbuild/bazelisk#bazeliskrc-configuration-file";
const BAZEL_COMMON_ATTRS_URL: &str = "https://bazel.build/reference/be/common-definitions";

struct RenderedStub {
    contents: String,
    header_range: TextRange,
    /// Maps symbol key (e.g. function name, field name, `field:<name>`, flag name, option key)
    /// to `(full_range, selection_range)`.
    symbols: HashMap<String, (TextRange, TextRange)>,
    /// Maps `(func_name, original_param_name)` to `(param_full_range, param_name_range)`.
    params: HashMap<(String, String), (TextRange, TextRange)>,
}

impl RenderedStub {
    fn new() -> Self {
        Self {
            contents: String::new(),
            header_range: TextRange::empty(TextSize::from(0)),
            symbols: HashMap::new(),
            params: HashMap::new(),
        }
    }

    fn offset(&self) -> TextSize {
        TextSize::from(self.contents.len() as u32)
    }

    fn push_str(&mut self, s: &str) {
        self.contents.push_str(s);
    }

    fn push_comment_lines(&mut self, text: &str, prefix: &str) {
        for line in text.lines() {
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                self.contents.push_str(prefix.trim_end());
            } else {
                self.contents.push_str(prefix);
                self.contents.push_str(trimmed);
            }
            self.contents.push('\n');
        }
    }

    fn record_header(&mut self, start: TextSize, end: TextSize) {
        self.header_range = TextRange::new(start, end);
    }

    fn range_for_symbol(&self, key: Option<&str>) -> (TextRange, TextRange) {
        key.and_then(|k| self.symbols.get(k).copied())
            .unwrap_or((self.header_range, self.header_range))
    }

    fn range_for_param(&self, func: &str, param: &str) -> Option<(TextRange, TextRange)> {
        self.params
            .get(&(func.to_string(), param.to_string()))
            .copied()
    }
}

fn is_safe_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg.contains('/')
        && !seg.contains('\\')
        && !seg.contains('\0')
        && !seg.contains("..")
}

fn globals_virtual_path(context: BuiltinGlobalContext) -> &'static str {
    match context {
        BuiltinGlobalContext::Bzl => "globals/bzl.bzl",
        BuiltinGlobalContext::Module => "globals/module_bazel.bzl",
        BuiltinGlobalContext::Repo => "globals/repo.bzl",
        BuiltinGlobalContext::Workspace => "globals/workspace.bzl",
        BuiltinGlobalContext::Cquery => "globals/cquery.bzl",
        BuiltinGlobalContext::Vendor => "globals/vendor.bzl",
    }
}

fn globals_context_from_path(file: &str) -> Option<BuiltinGlobalContext> {
    Some(match file {
        "bzl.bzl" => BuiltinGlobalContext::Bzl,
        "module_bazel.bzl" => BuiltinGlobalContext::Module,
        "repo.bzl" => BuiltinGlobalContext::Repo,
        "workspace.bzl" => BuiltinGlobalContext::Workspace,
        "cquery.bzl" => BuiltinGlobalContext::Cquery,
        "vendor.bzl" => BuiltinGlobalContext::Vendor,
        _ => return None,
    })
}

fn globals_title(context: BuiltinGlobalContext) -> &'static str {
    match context {
        BuiltinGlobalContext::Bzl => "Bazel .bzl / BUILD globals",
        BuiltinGlobalContext::Module => "Bazel MODULE.bazel globals",
        BuiltinGlobalContext::Repo => "Bazel REPO.bazel globals",
        BuiltinGlobalContext::Workspace => "Bazel WORKSPACE globals",
        BuiltinGlobalContext::Cquery => "Bazel cquery globals",
        BuiltinGlobalContext::Vendor => "Bazel VENDOR.bazel globals",
    }
}

fn type_virtual_path(name: &str) -> Option<String> {
    is_safe_segment(name).then(|| format!("types/{name}.bzl"))
}

fn provider_virtual_path(name: &str) -> Option<String> {
    is_safe_segment(name).then(|| format!("providers/{name}.bzl"))
}

fn common_attrs_virtual_path(is_repository: bool) -> &'static str {
    if is_repository {
        "types/common_attrs_repository.bzl"
    } else {
        "types/common_attrs_build.bzl"
    }
}

fn bazelrc_flag_virtual_path(name: &str) -> Option<String> {
    is_safe_segment(name).then(|| format!("bazelrc/flags/{name}.bazelrc"))
}

fn bazelrc_command_virtual_path(command: &str) -> Option<String> {
    is_safe_segment(command).then(|| format!("bazelrc/commands/{command}.bazelrc"))
}

const BAZELRC_DIRECTIVES_PATH: &str = "bazelrc/directives.bazelrc";
const BAZELISKRC_OPTIONS_PATH: &str = "bazeliskrc/options.bazeliskrc";

fn is_starlark_keyword(s: &str) -> bool {
    matches!(
        s,
        "and"
            | "break"
            | "continue"
            | "def"
            | "elif"
            | "else"
            | "for"
            | "if"
            | "in"
            | "lambda"
            | "load"
            | "not"
            | "or"
            | "pass"
            | "return"
            | "True"
            | "False"
            | "None"
    )
}

fn sanitize_ident(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('*');
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    let mut out = String::with_capacity(trimmed.len() + 1);
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx == 0 {
            if ch.is_ascii_alphabetic() || ch == '_' {
                out.push(ch);
            } else {
                out.push('_');
                if ch.is_ascii_digit() {
                    out.push(ch);
                }
            }
        } else if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        return fallback.to_string();
    }
    if is_starlark_keyword(&out) {
        out.push('_');
    }
    out
}

fn is_valid_type_annotation(ty: &str) -> bool {
    let mut had_err = false;
    let probe = format!("_x: {ty}\n");
    let _ = pesto_syntax::parse_module(&probe, &mut |_| {
        had_err = true;
    });
    !had_err
}

fn is_valid_default_expr(expr: &str) -> bool {
    let mut had_err = false;
    let probe = format!("def _f(x = {expr}):\n    pass\n");
    let _ = pesto_syntax::parse_module(&probe, &mut |_| {
        had_err = true;
    });
    !had_err
}

fn replace_bound_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\''
            && let Some(&next) = chars.get(i + 1)
            && next.is_ascii_digit()
        {
            out.push('T');
            i += 1;
            while i < chars.len() && chars[i].is_ascii_digit() {
                out.push(chars[i]);
                i += 1;
            }
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn replace_literal_types(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("Literal[") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + "Literal[".len()..];
        if let Some(end) = after.find(']') {
            let inner = after[..end].trim();
            let replacement = if inner == "True" || inner == "False" {
                "bool"
            } else if inner.starts_with('"') || inner.starts_with('\'') {
                "string"
            } else if inner.parse::<i64>().is_ok() {
                "int"
            } else {
                "Any"
            };
            out.push_str(replacement);
            rest = &after[end + 1..];
        } else {
            out.push_str("Any");
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn sanitize_type_str(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "Unknown" || trimmed == "Unbound" {
        return "Any".to_string();
    }
    let replaced = replace_literal_types(&replace_bound_vars(trimmed));
    if replaced == "Provider[_]" || replaced == "_" {
        return "Any".to_string();
    }
    if replaced.starts_with("Provider[") && replaced.ends_with(']') {
        let inner = &replaced["Provider[".len()..replaced.len() - 1];
        if is_valid_type_annotation(inner) && !inner.is_empty() {
            return inner.to_string();
        }
        return "Any".to_string();
    }
    let candidate = replaced.replace(" or ", " | ");
    if is_valid_type_annotation(&candidate) {
        candidate
    } else {
        "Any".to_string()
    }
}

fn sanitize_default_value(raw: &str) -> Option<(String, Option<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if matches!(trimmed, "None" | "True" | "False" | "[]" | "{}" | "()")
        || trimmed.parse::<i64>().is_ok()
        || trimmed.parse::<f64>().is_ok()
    {
        return Some((trimmed.to_string(), None));
    }
    if ((trimmed.starts_with('"') && trimmed.ends_with('"'))
        || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
        && is_valid_default_expr(trimmed)
    {
        return Some((trimmed.to_string(), None));
    }
    if is_valid_default_expr(trimmed) && !trimmed.contains('\n') && trimmed.len() <= 40 {
        return Some((trimmed.to_string(), None));
    }
    Some(("None".to_string(), Some(trimmed.to_string())))
}

fn escape_docstring(raw: &str) -> String {
    let mut escaped = raw.replace('\\', "\\\\").replace("\"\"\"", "\\\"\\\"\\\"");
    if escaped.ends_with('"') {
        escaped.pop();
        escaped.push_str("\\\"");
    }
    escaped
}

fn write_docstring(stub: &mut RenderedStub, indent: &str, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let escaped = escape_docstring(trimmed);
    if !escaped.contains('\n') && escaped.len() <= 100 {
        let _ = writeln!(stub.contents, "{indent}\"\"\"{escaped}\"\"\"");
    } else {
        let _ = writeln!(stub.contents, "{indent}\"\"\"");
        for line in escaped.lines() {
            if !line.trim().is_empty() {
                stub.contents.push_str(indent);
                stub.contents.push_str(line);
            }
            stub.contents.push('\n');
        }
        let _ = writeln!(stub.contents, "{indent}\"\"\"");
    }
}

fn write_file_header(
    stub: &mut RenderedStub,
    title: &str,
    doc_url: Option<&str>,
    module_doc: Option<&str>,
) {
    let start = stub.offset();
    let _ = writeln!(stub.contents, "# {title}");
    if let Some(url) = doc_url {
        let _ = writeln!(stub.contents, "# Documentation: {url}");
    }
    stub.push_str("# (Generated read-only stub by Pesto)\n");
    let end = start + TextSize::from(format!("# {title}").len() as u32);
    stub.record_header(start, end);
    if let Some(doc) = module_doc
        && !doc.trim().is_empty()
    {
        stub.push_str("\n");
        write_docstring(stub, "", doc);
    }
    stub.push_str("\n");
}

struct FormattedParam {
    orig_name: String,
    ident_name: String,
    rendered: String,
    name_offset_in_rendered: usize,
    name_len: usize,
    default_note: Option<String>,
}

fn format_param(param: &BuiltinParamInfo) -> FormattedParam {
    if param.is_args_list {
        if param.name.is_empty() {
            return FormattedParam {
                orig_name: param.name.clone(),
                ident_name: String::new(),
                rendered: "*".to_string(),
                name_offset_in_rendered: 0,
                name_len: 1,
                default_note: None,
            };
        }
        let ident = sanitize_ident(&param.name, "args");
        let ty = sanitize_type_str(&param.type_display);
        let rendered = if ty == "Any" && param.type_display.trim().is_empty() {
            format!("*{ident}")
        } else {
            format!("*{ident}: {ty}")
        };
        return FormattedParam {
            orig_name: param.name.clone(),
            name_len: ident.len(),
            ident_name: ident,
            rendered,
            name_offset_in_rendered: 1,
            default_note: None,
        };
    }

    if param.is_kwargs_dict {
        let ident = sanitize_ident(&param.name, "kwargs");
        let ty = sanitize_type_str(&param.type_display);
        let rendered = if ty == "Any" && param.type_display.trim().is_empty() {
            format!("**{ident}")
        } else {
            format!("**{ident}: {ty}")
        };
        return FormattedParam {
            orig_name: param.name.clone(),
            name_len: ident.len(),
            ident_name: ident,
            rendered,
            name_offset_in_rendered: 2,
            default_note: None,
        };
    }

    let ident = sanitize_ident(&param.name, "arg");
    let ty = sanitize_type_str(&param.type_display);
    let mut rendered = format!("{ident}: {ty}");
    let mut default_note = None;
    if let Some(raw_default) = param.default_value.as_deref() {
        if let Some((default_expr, note)) = sanitize_default_value(raw_default) {
            let _ = write!(rendered, " = {default_expr}");
            default_note = note;
        }
    } else if !param.is_mandatory {
        rendered.push_str(" = None");
    }

    FormattedParam {
        orig_name: param.name.clone(),
        name_len: ident.len(),
        ident_name: ident,
        rendered,
        name_offset_in_rendered: 0,
        default_note,
    }
}

fn build_function_docstring(func: &BuiltinFuncInfo, params: &[FormattedParam]) -> String {
    let mut parts = Vec::new();
    let base_doc = func.doc.trim();
    if !base_doc.is_empty() {
        parts.push(base_doc.to_string());
    }
    let mut args_lines = Vec::new();
    for (raw, fmt) in func.params.iter().zip(params.iter()) {
        if raw.name.is_empty() {
            continue;
        }
        let doc = raw.doc.trim();
        let note = fmt
            .default_note
            .as_deref()
            .map(|d| format!(" (default: {d})"));
        if doc.is_empty() && note.is_none() {
            continue;
        }
        let mut line = format!("    {}", fmt.ident_name);
        if !raw.type_display.trim().is_empty() && raw.type_display != "Unknown" {
            let _ = write!(line, " ({})", raw.type_display.trim());
        }
        line.push(':');
        if !doc.is_empty() {
            let first = doc.lines().map(str::trim).collect::<Vec<_>>().join(" ");
            let _ = write!(line, " {first}");
        }
        if let Some(n) = note {
            line.push_str(&n);
        }
        args_lines.push(line);
    }
    if !args_lines.is_empty() {
        parts.push(format!("Args:\n{}", args_lines.join("\n")));
    }
    if let Some(url) = &func.doc_url {
        parts.push(format!("Documentation: {url}"));
    }
    parts.join("\n\n")
}

fn emit_function(stub: &mut RenderedStub, func: &BuiltinFuncInfo, symbol_key: &str) {
    let def_name = sanitize_ident(&func.name, "fn_");
    let ret_ty = sanitize_type_str(&func.ret_type_display);
    let formatted_params: Vec<FormattedParam> = func.params.iter().map(format_param).collect();

    let single_line_params = formatted_params
        .iter()
        .map(|p| p.rendered.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let single_line_header = format!("def {def_name}({single_line_params}) -> {ret_ty}:");
    let use_multiline = formatted_params.len() >= 3 || single_line_header.len() > 88;

    let def_start = stub.offset();
    stub.push_str("def ");
    let name_start = stub.offset();
    stub.push_str(&def_name);
    let name_end = stub.offset();

    if formatted_params.is_empty() {
        let _ = writeln!(stub.contents, "() -> {ret_ty}:");
    } else if !use_multiline {
        stub.push_str("(");
        for (idx, param) in formatted_params.iter().enumerate() {
            if idx > 0 {
                stub.push_str(", ");
            }
            let p_start = stub.offset();
            stub.push_str(&param.rendered);
            let p_end = stub.offset();
            let pn_start = p_start + TextSize::from(param.name_offset_in_rendered as u32);
            let pn_end = pn_start + TextSize::from(param.name_len as u32);
            if !param.orig_name.is_empty() {
                stub.params.insert(
                    (func.name.clone(), param.orig_name.clone()),
                    (
                        TextRange::new(p_start, p_end),
                        TextRange::new(pn_start, pn_end),
                    ),
                );
            }
        }
        let _ = writeln!(stub.contents, ") -> {ret_ty}:");
    } else {
        stub.push_str("(\n");
        for param in &formatted_params {
            stub.push_str("    ");
            let p_start = stub.offset();
            stub.push_str(&param.rendered);
            let p_end = stub.offset();
            let pn_start = p_start + TextSize::from(param.name_offset_in_rendered as u32);
            let pn_end = pn_start + TextSize::from(param.name_len as u32);
            if !param.orig_name.is_empty() {
                stub.params.insert(
                    (func.name.clone(), param.orig_name.clone()),
                    (
                        TextRange::new(p_start, p_end),
                        TextRange::new(pn_start, pn_end),
                    ),
                );
            }
            stub.push_str(",\n");
        }
        let _ = writeln!(stub.contents, ") -> {ret_ty}:");
    }

    let def_end = stub.offset();
    stub.symbols.insert(
        symbol_key.to_string(),
        (
            TextRange::new(def_start, def_end),
            TextRange::new(name_start, name_end),
        ),
    );

    let docstring = build_function_docstring(func, &formatted_params);
    if !docstring.is_empty() {
        write_docstring(stub, "    ", &docstring);
    }
    stub.push_str("    pass\n\n");
}

fn emit_field(stub: &mut RenderedStub, field: &BuiltinFieldInfo, symbol_key: &str) {
    let field_name = sanitize_ident(&field.name, "field_");
    let ty = sanitize_type_str(&field.type_display);
    let line_start = stub.offset();
    stub.push_str(&field_name);
    let name_end = stub.offset();
    let _ = writeln!(stub.contents, ": {ty}");
    let line_end = stub.offset();
    stub.symbols.insert(
        symbol_key.to_string(),
        (
            TextRange::new(line_start, line_end),
            TextRange::new(line_start, name_end),
        ),
    );
    if !field.doc.trim().is_empty() {
        write_docstring(stub, "", &field.doc);
    }
    stub.push_str("\n");
}

fn render_globals(db: &Database, context: BuiltinGlobalContext) -> RenderedStub {
    let sema = Semantics::new(db);
    let globals = sema.builtin_globals_info(context);
    let mut stub = RenderedStub::new();
    let doc_url = match context {
        BuiltinGlobalContext::Bzl => "https://bazel.build/rules/lib/globals/bzl",
        BuiltinGlobalContext::Module => "https://bazel.build/rules/lib/globals/module",
        BuiltinGlobalContext::Repo => "https://bazel.build/rules/lib/globals/repo",
        BuiltinGlobalContext::Workspace => "https://bazel.build/rules/lib/globals/workspace",
        BuiltinGlobalContext::Cquery => "https://bazel.build/rules/lib/globals/cquery",
        BuiltinGlobalContext::Vendor => "https://bazel.build/rules/lib/globals/vendor",
    };
    write_file_header(&mut stub, globals_title(context), Some(doc_url), None);
    for var in &globals.variables {
        emit_field(&mut stub, var, &var.name);
    }
    for func in &globals.functions {
        emit_function(&mut stub, func, &func.name);
    }
    stub
}

fn render_intrinsics(db: &Database) -> RenderedStub {
    let sema = Semantics::new(db);
    let funcs = sema.intrinsic_functions_info();
    let mut stub = RenderedStub::new();
    write_file_header(
        &mut stub,
        "Starlark built-in functions",
        Some("https://bazel.build/rules/lib/globals/all"),
        None,
    );
    for func in &funcs {
        emit_function(&mut stub, func, &func.name);
    }
    stub
}

fn render_type(info: &BuiltinTypeInfo) -> RenderedStub {
    let mut stub = RenderedStub::new();
    write_file_header(
        &mut stub,
        &format!("Builtin Bazel type: {}", info.name),
        info.doc_url.as_deref(),
        Some(&info.doc),
    );
    if !info.fields.is_empty() {
        stub.push_str("# Fields\n\n");
        for field in &info.fields {
            emit_field(&mut stub, field, &field.name);
        }
    }
    if !info.methods.is_empty() {
        stub.push_str("# Methods\n\n");
        for method in &info.methods {
            emit_function(&mut stub, method, &method.name);
        }
    }
    stub
}

fn render_provider(info: &BuiltinProviderInfo) -> RenderedStub {
    let mut stub = RenderedStub::new();
    write_file_header(
        &mut stub,
        &format!("Builtin Bazel provider: {}", info.name),
        info.doc_url.as_deref(),
        Some(&info.doc),
    );
    let ctor = BuiltinFuncInfo {
        name: info.name.clone(),
        parent_type: None,
        params: info.params.clone(),
        ret_type_display: info.name.clone(),
        doc: info.doc.clone(),
        doc_url: info.doc_url.clone(),
    };
    emit_function(&mut stub, &ctor, &info.name);
    if !info.fields.is_empty() {
        stub.push_str("# Fields\n\n");
        for field in &info.fields {
            emit_field(&mut stub, field, &format!("field:{}", field.name));
        }
    }
    stub
}

fn render_common_rule_attrs(db: &Database, is_repository: bool) -> RenderedStub {
    let sema = Semantics::new(db);
    let attrs = sema.common_rule_attributes_info(is_repository);
    let mut stub = RenderedStub::new();
    let title = if is_repository {
        "Common Bazel repository rule attributes"
    } else {
        "Common Bazel build rule attributes"
    };
    write_file_header(&mut stub, title, Some(BAZEL_COMMON_ATTRS_URL), None);
    for attr in &attrs {
        emit_field(&mut stub, attr, &attr.name);
    }
    stub
}

fn render_bazelrc_flag(flag: &BazelFlag) -> RenderedStub {
    let mut stub = RenderedStub::new();
    let start = stub.offset();
    let mut title = format!("# Bazel flag: --{}", flag.name);
    if flag.has_negative_flag {
        let _ = write!(title, " / --no{}", flag.name);
    }
    if let Some(abbrev) = &flag.abbreviation {
        let _ = write!(title, " (-{abbrev})");
    }
    let _ = writeln!(stub.contents, "{title}");
    let _ = writeln!(
        stub.contents,
        "# Documentation: {BAZEL_COMMAND_DOCS_URL}#flag--{}",
        flag.name
    );
    stub.push_str("# (Generated read-only stub by Pesto)\n\n");
    stub.record_header(start, start + TextSize::from(title.len() as u32));

    let sample_cmd = flag
        .commands
        .iter()
        .find(|c| c.as_str() == "build")
        .or_else(|| flag.commands.first())
        .map_or("common", String::as_str);
    let line_start = stub.offset();
    let _ = write!(stub.contents, "{sample_cmd} ");
    let flag_start = stub.offset();
    let _ = write!(stub.contents, "--{}", flag.name);
    let flag_end = stub.offset();
    if let Some(default) = &flag.default_value
        && !default.is_empty()
        && !default.contains('\n')
    {
        let _ = write!(stub.contents, "={default}");
    }
    stub.push_str("\n");
    let line_end = stub.offset();
    stub.symbols.insert(
        flag.name.clone(),
        (
            TextRange::new(line_start, line_end),
            TextRange::new(flag_start, flag_end),
        ),
    );

    stub.push_str("\n");
    if let Some(ty) = &flag.type_converter {
        let _ = writeln!(stub.contents, "# Type: {ty}");
    }
    if let Some(default) = &flag.default_value {
        let _ = writeln!(stub.contents, "# Default: {default}");
    }
    if !flag.commands.is_empty() {
        let _ = writeln!(stub.contents, "# Commands: {}", flag.commands.join(", "));
    }
    if !flag.enum_values.is_empty() {
        let _ = writeln!(stub.contents, "# Values: {}", flag.enum_values.join(", "));
    }
    if flag.allows_multiple {
        stub.push_str("# Repeatable: yes\n");
    }
    if let Some(old_name) = &flag.old_name {
        let _ = writeln!(stub.contents, "# Old name: --{old_name}");
    }
    if let Some(dep) = &flag.deprecation_warning {
        stub.push_comment_lines(&format!("Deprecated: {dep}"), "# ");
    } else if flag.is_deprecated() {
        stub.push_str("# Deprecated: yes\n");
    }
    if !flag.option_expansions.is_empty() {
        let _ = writeln!(
            stub.contents,
            "# Expands to: {}",
            flag.option_expansions.join(" ")
        );
    }
    if !flag.documentation.trim().is_empty() {
        stub.push_str("#\n");
        stub.push_comment_lines(flag.documentation.trim(), "# ");
    }
    stub
}

fn first_doc_summary(doc: &str) -> String {
    let line = doc
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    if line.chars().count() <= 100 {
        line.to_string()
    } else {
        let mut s: String = line.chars().take(99).collect();
        s.push('…');
        s
    }
}

fn render_bazelrc_command(db: &Database, command: &str) -> RenderedStub {
    let mut stub = RenderedStub::new();
    let start = stub.offset();
    let title = format!("# Bazel command: {command}");
    let _ = writeln!(stub.contents, "{title}");
    let _ = writeln!(stub.contents, "# Documentation: {BAZEL_COMMAND_DOCS_URL}");
    stub.push_str("# (Generated read-only stub by Pesto)\n\n");
    stub.record_header(start, start + TextSize::from(title.len() as u32));

    let cmd_start = stub.offset();
    stub.push_str(command);
    let cmd_end = stub.offset();
    stub.push_str("\n\n");
    stub.symbols.insert(
        command.to_string(),
        (
            TextRange::new(cmd_start, cmd_end),
            TextRange::new(cmd_start, cmd_end),
        ),
    );

    match command {
        "common" => stub.push_str("# Applies options to all Bazel commands that accept them.\n"),
        "always" => stub.push_str("# Applies options unconditionally to all Bazel commands.\n"),
        "startup" => {
            stub.push_str("# Startup options passed before the Bazel subcommand.\n");
        }
        _ => {}
    }

    let mut flags: Vec<&BazelFlag> = db
        .flag_catalog
        .flags_for_command(command)
        .filter(|f| !f.is_hidden())
        .collect();
    flags.sort_by(|a, b| a.name.cmp(&b.name));

    let _ = writeln!(stub.contents, "# Known flags ({}):", flags.len());
    for flag in flags {
        let summary = first_doc_summary(&flag.documentation);
        if summary.is_empty() {
            let _ = writeln!(stub.contents, "#   --{}", flag.name);
        } else {
            let _ = writeln!(stub.contents, "#   --{}: {summary}", flag.name);
        }
    }
    stub
}

fn render_bazelrc_directives() -> RenderedStub {
    let mut stub = RenderedStub::new();
    let start = stub.offset();
    let title = "# Bazel rc directives";
    let _ = writeln!(stub.contents, "{title}");
    let _ = writeln!(stub.contents, "# Documentation: {BAZELRC_DOCS_URL}");
    stub.push_str("# (Generated read-only stub by Pesto)\n\n");
    stub.record_header(start, start + TextSize::from(title.len() as u32));

    stub.push_str("# Imports another bazelrc file; fails if the file does not exist.\n");
    let imp_start = stub.offset();
    stub.push_str("import");
    let imp_end = stub.offset();
    stub.push_str(" %workspace%/path/to/file.bazelrc\n\n");
    let imp_line_end = stub.offset();
    stub.symbols.insert(
        "import".to_string(),
        (
            TextRange::new(imp_start, imp_line_end),
            TextRange::new(imp_start, imp_end),
        ),
    );

    stub.push_str("# Imports another bazelrc file if it exists; silently ignored otherwise.\n");
    let try_start = stub.offset();
    stub.push_str("try-import");
    let try_end = stub.offset();
    stub.push_str(" %workspace%/user.bazelrc\n");
    let try_line_end = stub.offset();
    stub.symbols.insert(
        "try-import".to_string(),
        (
            TextRange::new(try_start, try_line_end),
            TextRange::new(try_start, try_end),
        ),
    );
    stub
}

fn render_bazeliskrc_options() -> RenderedStub {
    let mut stub = RenderedStub::new();
    let start = stub.offset();
    let title = "# Bazelisk configuration options (.bazeliskrc)";
    let _ = writeln!(stub.contents, "{title}");
    let _ = writeln!(stub.contents, "# Documentation: {BAZELISKRC_DOCS_URL}");
    stub.push_str("# (Generated read-only stub by Pesto)\n\n");
    stub.record_header(start, start + TextSize::from(title.len() as u32));

    for spec in all_options() {
        stub.push_comment_lines(spec.summary, "# ");
        stub.push_comment_lines(spec.description, "# ");
        if !spec.suggested_values.is_empty() {
            let _ = writeln!(
                stub.contents,
                "# Suggested values: {}",
                spec.suggested_values.join(", ")
            );
        }
        let line_start = stub.offset();
        stub.push_str(spec.key);
        let key_end = stub.offset();
        let example_val = spec.example.split_once('=').map_or("", |(_, v)| v);
        let _ = writeln!(stub.contents, "={example_val}");
        let line_end = stub.offset();
        stub.symbols.insert(
            spec.key.to_string(),
            (
                TextRange::new(line_start, line_end),
                TextRange::new(line_start, key_end),
            ),
        );
        stub.push_str("\n");
    }
    stub
}

fn render_stub(db: &Database, virtual_path: &str) -> Option<RenderedStub> {
    if let Some(rest) = virtual_path.strip_prefix("globals/") {
        if rest == "intrinsics.bzl" {
            return Some(render_intrinsics(db));
        }
        let context = globals_context_from_path(rest)?;
        return Some(render_globals(db, context));
    }
    if let Some(rest) = virtual_path.strip_prefix("types/") {
        if rest == "common_attrs_build.bzl" {
            return Some(render_common_rule_attrs(db, false));
        }
        if rest == "common_attrs_repository.bzl" {
            return Some(render_common_rule_attrs(db, true));
        }
        let name = rest.strip_suffix(".bzl")?;
        if !is_safe_segment(name) {
            return None;
        }
        let info = Semantics::new(db).builtin_type_info(name)?;
        return Some(render_type(&info));
    }
    if let Some(rest) = virtual_path.strip_prefix("providers/") {
        let name = rest.strip_suffix(".bzl")?;
        if !is_safe_segment(name) {
            return None;
        }
        let info = Semantics::new(db).builtin_provider_info(name)?;
        return Some(render_provider(&info));
    }
    if let Some(rest) = virtual_path.strip_prefix("bazelrc/flags/") {
        let name = rest.strip_suffix(".bazelrc")?;
        if !is_safe_segment(name) {
            return None;
        }
        let matched = db.flag_catalog.lookup_flag(name)?;
        return Some(render_bazelrc_flag(matched.flag));
    }
    if let Some(rest) = virtual_path.strip_prefix("bazelrc/commands/") {
        let cmd = rest.strip_suffix(".bazelrc")?;
        if !is_safe_segment(cmd) {
            return None;
        }
        let is_known = (db.flag_catalog.is_loaded && db.flag_catalog.is_known_command(cmd))
            || matches!(cmd, "common" | "always" | "startup");
        return is_known.then(|| render_bazelrc_command(db, cmd));
    }
    if virtual_path == BAZELRC_DIRECTIVES_PATH {
        return Some(render_bazelrc_directives());
    }
    if virtual_path == BAZELISKRC_OPTIONS_PATH {
        return Some(render_bazeliskrc_options());
    }
    None
}

pub(crate) fn render_virtual_document(db: &Database, virtual_path: &str) -> Option<String> {
    render_stub(db, virtual_path).map(|s| s.contents)
}

pub(crate) fn resolve_builtin_target(
    db: &Database,
    target: BuiltinTarget,
    origin_selection_range: Option<TextRange>,
) -> Option<Vec<LocationLink>> {
    let (virtual_path, symbol_key, param_lookup) = match target {
        BuiltinTarget::GlobalFunction {
            context,
            name,
            param,
        } => {
            let path = globals_virtual_path(context).to_string();
            let param_pair = param.map(|p| (name.clone(), p));
            (path, Some(name), param_pair)
        }
        BuiltinTarget::GlobalVariable { context, name } => {
            let path = globals_virtual_path(context).to_string();
            (path, Some(name), None)
        }
        BuiltinTarget::IntrinsicFunction { name, param } => {
            let path = "globals/intrinsics.bzl".to_string();
            let param_pair = param.map(|p| (name.clone(), p));
            (path, Some(name), param_pair)
        }
        BuiltinTarget::Type {
            name,
            member,
            param,
        } => {
            let path = type_virtual_path(&name)?;
            let param_pair = match (&member, param) {
                (Some(m), Some(p)) => Some((m.clone(), p)),
                _ => None,
            };
            (path, member, param_pair)
        }
        BuiltinTarget::Provider { name, field, param } => {
            let path = provider_virtual_path(&name)?;
            let symbol_key = if let Some(f) = field {
                Some(format!("field:{f}"))
            } else {
                Some(name.clone())
            };
            let param_pair = param.map(|p| (name, p));
            (path, symbol_key, param_pair)
        }
        BuiltinTarget::CommonRuleAttribute {
            is_repository,
            name,
        } => {
            let path = common_attrs_virtual_path(is_repository).to_string();
            (path, Some(name), None)
        }
    };

    let stub = render_stub(db, &virtual_path)?;
    let (target_range, target_selection_range) = param_lookup
        .and_then(|(func, param)| stub.range_for_param(&func, &param))
        .unwrap_or_else(|| stub.range_for_symbol(symbol_key.as_deref()));
    Some(vec![LocationLink::Virtual {
        origin_selection_range,
        target_range,
        target_selection_range,
        virtual_path,
    }])
}

pub(crate) fn resolve_bazelrc_flag(
    flag: &BazelFlag,
    origin: TextRange,
) -> Option<Vec<LocationLink>> {
    let virtual_path = bazelrc_flag_virtual_path(&flag.name)?;
    let stub = render_bazelrc_flag(flag);
    let (target_range, target_selection_range) = stub.range_for_symbol(Some(&flag.name));
    Some(vec![LocationLink::Virtual {
        origin_selection_range: Some(origin),
        target_range,
        target_selection_range,
        virtual_path,
    }])
}

pub(crate) fn resolve_bazelrc_command(
    db: &Database,
    command: &str,
    origin: TextRange,
) -> Option<Vec<LocationLink>> {
    let virtual_path = bazelrc_command_virtual_path(command)?;
    let stub = render_bazelrc_command(db, command);
    let (target_range, target_selection_range) = stub.range_for_symbol(Some(command));
    Some(vec![LocationLink::Virtual {
        origin_selection_range: Some(origin),
        target_range,
        target_selection_range,
        virtual_path,
    }])
}

pub(crate) fn resolve_bazelrc_directive(kind: ImportKind, origin: TextRange) -> Vec<LocationLink> {
    let stub = render_bazelrc_directives();
    let (target_range, target_selection_range) = stub.range_for_symbol(Some(kind.as_str()));
    vec![LocationLink::Virtual {
        origin_selection_range: Some(origin),
        target_range,
        target_selection_range,
        virtual_path: BAZELRC_DIRECTIVES_PATH.to_string(),
    }]
}

pub(crate) fn resolve_bazeliskrc_option(key: &str, origin: TextRange) -> Vec<LocationLink> {
    let stub = render_bazeliskrc_options();
    let (target_range, target_selection_range) = stub.range_for_symbol(Some(key));
    vec![LocationLink::Virtual {
        origin_selection_range: Some(origin),
        target_range,
        target_selection_range,
        virtual_path: BAZELISKRC_OPTIONS_PATH.to_string(),
    }]
}

fn find_flag_token_at_offset(contents: &str, offset: usize) -> Option<(String, TextRange)> {
    let line_start = contents[..offset.min(contents.len())]
        .rfind('\n')
        .map_or(0, |i| i + 1);
    let line_end = contents[offset.min(contents.len())..]
        .find('\n')
        .map_or(contents.len(), |i| offset.min(contents.len()) + i);
    let line = &contents[line_start..line_end];
    let rel = offset.saturating_sub(line_start);
    let flag_idx = line.find("--")?;
    let rest = &line[flag_idx + 2..];
    let name_len = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    if name_len == 0 {
        return None;
    }
    let start = flag_idx;
    let end = flag_idx + 2 + name_len;
    if rel < start || rel > end {
        return None;
    }
    let name = line[flag_idx + 2..end].to_string();
    let range = TextRange::new(
        TextSize::from((line_start + start) as u32),
        TextSize::from((line_start + end) as u32),
    );
    Some((name, range))
}

#[expect(clippy::case_sensitive_file_extension_comparisons)]
pub(crate) fn virtual_goto_definition(
    db: &Database,
    virtual_path: &str,
    pos: TextSize,
) -> Option<Vec<LocationLink>> {
    let contents = render_virtual_document(db, virtual_path)?;
    if virtual_path.ends_with(".bzl") {
        let parse = pesto_syntax::parse_module(&contents, &mut |_| {});
        let token = pick_best_token(parse.syntax().token_at_offset(pos), |kind| match kind {
            T![ident] => 2,
            T!['('] | T![')'] | T!['['] | T![']'] | T!['{'] | T!['}'] => 0,
            kind if kind.is_trivia_token() => 0,
            _ => 1,
        })?;
        let parent = token.parent()?;
        if ast::PathSegment::can_cast(parent.kind()) {
            let target =
                Semantics::new(db).resolve_builtin_type_or_provider_target(token.text())?;
            return resolve_builtin_target(db, target, Some(token.text_range()));
        }
        return None;
    }
    if virtual_path.starts_with("bazelrc/commands/") {
        let offset: usize = pos.into();
        let (flag_name, range) = find_flag_token_at_offset(&contents, offset)?;
        let matched = db.flag_catalog.lookup_flag(&flag_name)?;
        return resolve_bazelrc_flag(matched.flag, range);
    }
    None
}

#[expect(clippy::case_sensitive_file_extension_comparisons)]
pub(crate) fn virtual_hover(db: &Database, virtual_path: &str, pos: TextSize) -> Option<Hover> {
    if !virtual_path.ends_with(".bzl") {
        return None;
    }
    let contents = render_virtual_document(db, virtual_path)?;
    let parse = pesto_syntax::parse_module(&contents, &mut |_| {});
    let token = pick_best_token(parse.syntax().token_at_offset(pos), |kind| match kind {
        T![ident] => 2,
        T!['('] | T![')'] | T!['['] | T![']'] | T!['{'] | T!['}'] => 0,
        kind if kind.is_trivia_token() => 0,
        _ => 1,
    })?;
    let parent = token.parent()?;
    if !ast::PathSegment::can_cast(parent.kind()) {
        return None;
    }
    let sema = Semantics::new(db);
    let name = token.text();
    let (kind, doc, doc_url) = if let Some(provider) = sema.builtin_provider_info(name) {
        ("provider", provider.doc, provider.doc_url)
    } else {
        let ty = sema.builtin_type_info(name)?;
        ("type", ty.doc, ty.doc_url)
    };
    let mut value = format!("```python\n({kind}) {name}\n```\n");
    if !doc.trim().is_empty() {
        value.push_str("\n---\n\n");
        value.push_str(doc.trim());
        value.push('\n');
    }
    if let Some(url) = doc_url {
        value.push_str("\n---\n\n");
        let _ = writeln!(value, "[Bazel documentation]({url})");
    }
    Some(Hover {
        contents: Markup { value },
        range: Some(token.text_range()),
    })
}

#[expect(clippy::case_sensitive_file_extension_comparisons)]
pub(crate) fn virtual_document_symbols(
    db: &Database,
    virtual_path: &str,
) -> Option<Vec<DocumentSymbol>> {
    if virtual_path == BAZELISKRC_OPTIONS_PATH {
        let stub = render_bazeliskrc_options();
        let mut symbols: Vec<DocumentSymbol> = all_options()
            .iter()
            .filter_map(|spec| {
                let (range, selection_range) = stub.symbols.get(spec.key).copied()?;
                Some(DocumentSymbol {
                    name: spec.key.to_string(),
                    detail: Some(spec.summary.to_string()),
                    kind: SymbolKind::Property,
                    tags: None,
                    range,
                    selection_range,
                    children: None,
                })
            })
            .collect();
        symbols.sort_by_key(|s| s.range.start());
        return Some(symbols);
    }

    if !virtual_path.ends_with(".bzl") {
        return None;
    }

    let contents = render_virtual_document(db, virtual_path)?;
    let parse = pesto_syntax::parse_module(&contents, &mut |_| {});
    let module = ast::Module::cast(parse.syntax())?;
    let mut symbols = Vec::new();
    for stmt in module.statements() {
        match stmt {
            ast::Statement::Def(def_stmt) => {
                let Some(name_node) = def_stmt.name() else {
                    continue;
                };
                let Some(name_tok) = name_node.name() else {
                    continue;
                };
                symbols.push(DocumentSymbol {
                    name: name_tok.text().to_string(),
                    detail: None,
                    kind: SymbolKind::Function,
                    tags: None,
                    range: def_stmt.syntax().text_range(),
                    selection_range: name_node.syntax().text_range(),
                    children: None,
                });
            }
            ast::Statement::Assign(assign_stmt) => {
                let Some(ast::Expression::Name(name_ref)) = assign_stmt.lhs() else {
                    continue;
                };
                let Some(name_tok) = name_ref.name() else {
                    continue;
                };
                let detail = assign_stmt
                    .type_annotation()
                    .map(|t| t.syntax().text().to_string().trim().to_string());
                symbols.push(DocumentSymbol {
                    name: name_tok.text().to_string(),
                    detail,
                    kind: SymbolKind::Field,
                    tags: None,
                    range: assign_stmt.syntax().text_range(),
                    selection_range: name_ref.syntax().text_range(),
                    children: None,
                });
            }
            _ => {}
        }
    }
    Some(symbols)
}

#[cfg(test)]
mod tests {
    use pesto_bazel::Builtins;
    use pesto_bazel::bazel_flags::FlagCatalog;
    use pesto_bazel::builtin::Callable;
    use pesto_bazel::builtin::Param;
    use pesto_bazel::builtin::Type;
    use pesto_bazel::builtin::Value;

    use super::*;
    use crate::Analysis;

    fn assert_valid_starlark(label: &str, src: &str) {
        let mut errs = Vec::new();
        let _ = pesto_syntax::parse_module(src, &mut |e| {
            errs.push(e);
        });
        assert!(
            errs.is_empty(),
            "generated stub `{label}` had syntax errors: {errs:?}\n---\n{src}"
        );
    }

    fn test_analysis() -> Analysis {
        let (mut analysis, _) = Analysis::new_for_test();
        let builtins = Builtins {
            r#type: vec![
                Type {
                    name: "ctx".to_string(),
                    doc: "Rule context \"\"\"quoted\"\"\".".to_string(),
                    field: vec![Value {
                        name: "actions".to_string(),
                        r#type: "actions".to_string(),
                        doc: "Action factory.".to_string(),
                        callable: None,
                        api_context: 0,
                    }],
                },
                Type {
                    name: "actions".to_string(),
                    doc: "Actions API.".to_string(),
                    field: vec![Value {
                        name: "run".to_string(),
                        r#type: "None".to_string(),
                        doc: "Runs an action.".to_string(),
                        callable: Some(Callable {
                            param: vec![
                                Param {
                                    name: "outputs".to_string(),
                                    r#type: "list of Files".to_string(),
                                    doc: "Output files.".to_string(),
                                    default_value: String::new(),
                                    is_mandatory: true,
                                    is_star_arg: false,
                                    is_star_star_arg: false,
                                },
                                Param {
                                    name: "mnemonic".to_string(),
                                    r#type: "string".to_string(),
                                    doc: "Action mnemonic.".to_string(),
                                    default_value: "unbound".to_string(),
                                    is_mandatory: false,
                                    is_star_arg: false,
                                    is_star_star_arg: false,
                                },
                                Param {
                                    name: "in".to_string(),
                                    r#type: "string".to_string(),
                                    doc: "Keyword collision param.".to_string(),
                                    default_value: "\"ok\"".to_string(),
                                    is_mandatory: false,
                                    is_star_arg: false,
                                    is_star_star_arg: false,
                                },
                            ],
                            return_type: "None".to_string(),
                        }),
                        api_context: 0,
                    }],
                },
                Type {
                    name: "DefaultInfo".to_string(),
                    doc: "Default outputs provider.".to_string(),
                    field: vec![Value {
                        name: "files".to_string(),
                        r#type: "depset of Files".to_string(),
                        doc: "Default files.".to_string(),
                        callable: None,
                        api_context: 0,
                    }],
                },
            ],
            global: vec![Value {
                name: "DefaultInfo".to_string(),
                r#type: "DefaultInfo".to_string(),
                doc: "DefaultInfo constructor.".to_string(),
                callable: Some(Callable {
                    param: vec![Param {
                        name: "files".to_string(),
                        r#type: "depset of Files".to_string(),
                        doc: "Output files.".to_string(),
                        default_value: "None".to_string(),
                        is_mandatory: false,
                        is_star_arg: false,
                        is_star_star_arg: false,
                    }],
                    return_type: "DefaultInfo".to_string(),
                }),
                api_context: 0,
            }],
        };
        analysis.set_builtin_defs(builtins, Builtins::default());
        analysis.set_flag_catalog(FlagCatalog::from_flags(vec![BazelFlag {
            name: "compilation_mode".to_string(),
            has_negative_flag: false,
            documentation: "Specify how C++ code is compiled.".to_string(),
            commands: vec!["build".to_string(), "test".to_string()],
            abbreviation: Some("c".to_string()),
            allows_multiple: false,
            effect_tags: vec![],
            metadata_tags: vec![],
            documentation_category: None,
            requires_value: true,
            old_name: Some("comp_mode".to_string()),
            deprecation_warning: None,
            default_value: Some("fastbuild".to_string()),
            option_expansions: vec![],
            type_converter: Some("fastbuild|dbg|opt".to_string()),
            enum_values: vec![
                "fastbuild".to_string(),
                "dbg".to_string(),
                "opt".to_string(),
            ],
        }]));
        analysis
    }

    #[test]
    fn renders_valid_starlark_stubs_for_all_categories() {
        let analysis = test_analysis();
        let db = &analysis.db;

        for path in [
            "globals/bzl.bzl",
            "globals/module_bazel.bzl",
            "globals/repo.bzl",
            "globals/workspace.bzl",
            "globals/cquery.bzl",
            "globals/vendor.bzl",
            "globals/intrinsics.bzl",
            "types/common_attrs_build.bzl",
            "types/common_attrs_repository.bzl",
            "types/ctx.bzl",
            "types/actions.bzl",
            "types/Target.bzl",
            "types/depset.bzl",
            "types/string.bzl",
            "types/bytes.bzl",
            "types/list.bzl",
            "types/dict.bzl",
            "providers/DefaultInfo.bzl",
        ] {
            let content = render_virtual_document(db, path)
                .unwrap_or_else(|| panic!("expected stub for {path}"));
            assert_valid_starlark(path, &content);
        }
    }

    #[test]
    fn renders_bazelrc_and_bazeliskrc_stubs() {
        let analysis = test_analysis();
        let db = &analysis.db;

        let flag = render_virtual_document(db, "bazelrc/flags/compilation_mode.bazelrc").unwrap();
        assert!(flag.contains("build --compilation_mode=fastbuild"));
        assert!(flag.contains(
            "https://bazel.build/reference/command-line-reference#flag--compilation_mode"
        ));

        let cmd = render_virtual_document(db, "bazelrc/commands/build.bazelrc").unwrap();
        assert!(cmd.contains("--compilation_mode"));

        let dir = render_virtual_document(db, BAZELRC_DIRECTIVES_PATH).unwrap();
        assert!(dir.contains("import"));
        assert!(dir.contains("try-import"));

        let bzlisk = render_virtual_document(db, BAZELISKRC_OPTIONS_PATH).unwrap();
        assert!(bzlisk.contains("USE_BAZEL_VERSION="));

        let links =
            resolve_bazelrc_directive(ImportKind::TryImport, TextRange::empty(TextSize::from(0)));
        assert_eq!(links.len(), 1);
    }

    #[test]
    fn virtual_navigation_hover_and_symbols_work() {
        let analysis = test_analysis();
        let db = &analysis.db;

        let ctx_stub = render_virtual_document(db, "types/ctx.bzl").unwrap();
        let actions_ty_offset = ctx_stub.find(": actions").unwrap() + 3;
        let links = virtual_goto_definition(
            db,
            "types/ctx.bzl",
            TextSize::from(actions_ty_offset as u32),
        )
        .expect("expected goto_def on actions type");
        assert!(matches!(
            &links[0],
            LocationLink::Virtual { virtual_path, .. } if virtual_path == "types/actions.bzl"
        ));

        let hover = virtual_hover(
            db,
            "types/ctx.bzl",
            TextSize::from(actions_ty_offset as u32),
        )
        .expect("expected hover on actions type");
        assert!(hover.contents.value.contains("(type) actions"));

        let syms = virtual_document_symbols(db, "types/actions.bzl").unwrap();
        assert!(syms.iter().any(|s| s.name == "run"));

        let bzlisk_syms = virtual_document_symbols(db, BAZELISKRC_OPTIONS_PATH).unwrap();
        assert!(bzlisk_syms.iter().any(|s| s.name == "USE_BAZEL_VERSION"));

        let cmd_stub = render_virtual_document(db, "bazelrc/commands/build.bazelrc").unwrap();
        let flag_off = cmd_stub.find("--compilation_mode").unwrap() + 4;
        let flag_links = virtual_goto_definition(
            db,
            "bazelrc/commands/build.bazelrc",
            TextSize::from(flag_off as u32),
        )
        .expect("expected goto_def on flag in command stub");
        assert!(matches!(
            &flag_links[0],
            LocationLink::Virtual { virtual_path, .. }
                if virtual_path == "bazelrc/flags/compilation_mode.bazelrc"
        ));
    }

    #[test]
    fn rejects_path_traversal_segments() {
        let analysis = test_analysis();
        let db = &analysis.db;
        assert!(render_virtual_document(db, "types/../secrets.bzl").is_none());
        assert!(render_virtual_document(db, "bazelrc/flags/../../etc/passwd.bazelrc").is_none());
    }
}
