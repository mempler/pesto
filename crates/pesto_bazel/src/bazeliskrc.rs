use std::fmt::Write as _;

use crate::bazel_flags::levenshtein;
use crate::bazelrc::Span;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BazeliskrcFile {
    pub items: Vec<BazeliskrcItem>,
    pub errors: Vec<BazeliskrcParseError>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BazeliskrcItem {
    Comment { span: Span, text: String },
    Entry(BazeliskrcEntry),
    InvalidLine { span: Span },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BazeliskrcEntry {
    pub key: String,
    pub key_span: Span,
    pub eq_span: Span,
    pub value: String,
    pub raw_value: String,
    pub value_span: Span,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BazeliskrcParseError {
    pub message: String,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BazeliskValueKind {
    Version,
    FallbackVersion,
    Sha256,
    Url,
    FormatUrl,
    Path,
    Bool,
    Token,
    FlagList,
    String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BazeliskOptionSpec {
    pub key: &'static str,
    pub summary: &'static str,
    pub description: &'static str,
    pub value_kind: BazeliskValueKind,
    pub example: &'static str,
    pub suggested_values: &'static [&'static str],
}

pub const FORMAT_URL_PLACEHOLDERS: &[(&str, &str)] = &[
    ("%v", "Bazel version (e.g. `9.4.0`)."),
    (
        "%o",
        "Operating system (e.g. `linux`, `darwin`, `windows`).",
    ),
    ("%m", "Machine architecture (e.g. `x86_64`, `arm64`)."),
    (
        "%e",
        "Executable extension (`.exe` on Windows, empty elsewhere).",
    ),
    ("%h", "SHA-256 checksum string (when configured)."),
];

pub const BAZELISKRC_OPTIONS: &[BazeliskOptionSpec] = &[
    BazeliskOptionSpec {
        key: "USE_BAZEL_VERSION",
        summary: "Pin the Bazel version managed by Bazelisk.",
        description: "Overrides `.bazelversion` when set in `.bazeliskrc` (shell environment variable still takes highest precedence). Supports exact releases (e.g. `9.4.0`), release candidates (`8.0.0rc1`), rolling/major aliases (`latest`, `last_green`, `last_rc`, `rolling`, `9.x`, `8.x`), commit SHAs, forks (`fork/version`), or absolute paths to local Bazel binaries.",
        value_kind: BazeliskValueKind::Version,
        example: "USE_BAZEL_VERSION=9.4.0",
        suggested_values: &[
            "latest",
            "last_green",
            "last_rc",
            "rolling",
            "9.x",
            "8.x",
            "7.x",
        ],
    },
    BazeliskOptionSpec {
        key: "USE_BAZEL_FALLBACK_VERSION",
        summary: "Fallback Bazel version when no version is otherwise configured.",
        description: "Used when neither `USE_BAZEL_VERSION` nor `.bazelversion` is present. Supports prefixes `error:` (fail), `warn:` (log warning and use version), or `silent:` (quietly use version).",
        value_kind: BazeliskValueKind::FallbackVersion,
        example: "USE_BAZEL_FALLBACK_VERSION=warn:latest",
        suggested_values: &[
            "error",
            "warn:latest",
            "silent:latest",
            "latest",
            "last_green",
            "rolling",
        ],
    },
    BazeliskOptionSpec {
        key: "BAZELISK_BASE_URL",
        summary: "Override the base URL for downloading Bazel binaries.",
        description: "Useful for internal mirrors or corporate proxies. Bazelisk appends `/<version>/<filename>` to this URL.",
        value_kind: BazeliskValueKind::Url,
        example: "BAZELISK_BASE_URL=https://internal.example.com/bazel",
        suggested_values: &["https://github.com/bazelbuild/bazel/releases/download"],
    },
    BazeliskOptionSpec {
        key: "BAZELISK_FORMAT_URL",
        summary: "Custom URL format template for downloading Bazel binaries.",
        description: "Supports placeholders: `%v` (version), `%o` (OS), `%m` (architecture), `%e` (executable extension), `%h` (SHA-256).",
        value_kind: BazeliskValueKind::FormatUrl,
        example: "BAZELISK_FORMAT_URL=https://mirror.example.com/bazel/%v/bazel-%v-%o-%m%e",
        suggested_values: &[
            "https://github.com/bazelbuild/bazel/releases/download/%v/bazel-%v-%o-%m%e",
        ],
    },
    BazeliskOptionSpec {
        key: "BAZELISK_VERIFY_SHA256",
        summary: "Expected SHA-256 checksum for the downloaded Bazel binary.",
        description: "Bazelisk verifies that the downloaded binary matches this 64-character hexadecimal SHA-256 digest before executing it.",
        value_kind: BazeliskValueKind::Sha256,
        example: "BAZELISK_VERIFY_SHA256=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        suggested_values: &[],
    },
    BazeliskOptionSpec {
        key: "BAZELISK_HOME",
        summary: "Directory where Bazelisk caches downloaded Bazel binaries.",
        description: "Overrides the OS default cache directory (e.g. `~/.cache/bazelisk` on Linux, `~/Library/Caches/bazelisk` on macOS).",
        value_kind: BazeliskValueKind::Path,
        example: "BAZELISK_HOME=/cache/bazelisk",
        suggested_values: &[],
    },
    BazeliskOptionSpec {
        key: "BAZELISK_HOME_LINUX",
        summary: "Linux-specific override for `BAZELISK_HOME`.",
        description: "Overrides the Bazelisk download cache directory on Linux hosts.",
        value_kind: BazeliskValueKind::Path,
        example: "BAZELISK_HOME_LINUX=/cache/bazelisk",
        suggested_values: &[],
    },
    BazeliskOptionSpec {
        key: "BAZELISK_HOME_DARWIN",
        summary: "macOS-specific override for `BAZELISK_HOME`.",
        description: "Overrides the Bazelisk download cache directory on macOS hosts.",
        value_kind: BazeliskValueKind::Path,
        example: "BAZELISK_HOME_DARWIN=/Users/dev/.cache/bazelisk",
        suggested_values: &[],
    },
    BazeliskOptionSpec {
        key: "BAZELISK_HOME_WINDOWS",
        summary: "Windows-specific override for `BAZELISK_HOME`.",
        description: "Overrides the Bazelisk download cache directory on Windows hosts.",
        value_kind: BazeliskValueKind::Path,
        example: "BAZELISK_HOME_WINDOWS=C:\\bazelisk-cache",
        suggested_values: &[],
    },
    BazeliskOptionSpec {
        key: "BAZELISK_GITHUB_TOKEN",
        summary: "GitHub API token used to avoid rate limits.",
        description: "Authenticates requests to the GitHub API when listing Bazel releases. **Warning:** avoid committing secrets into a shared workspace `.bazeliskrc`; prefer `~/.bazeliskrc` or environment variables.",
        value_kind: BazeliskValueKind::Token,
        example: "BAZELISK_GITHUB_TOKEN=ghp_example",
        suggested_values: &[],
    },
    BazeliskOptionSpec {
        key: "BAZELISK_SKIP_WRAPPER",
        summary: "Skip executing local `tools/bazel` wrapper script.",
        description: "When set to a non-empty truthy value, Bazelisk executes the downloaded Bazel binary directly instead of delegating to `tools/bazel`.",
        value_kind: BazeliskValueKind::Bool,
        example: "BAZELISK_SKIP_WRAPPER=true",
        suggested_values: &["true", "false", "1", "0"],
    },
    BazeliskOptionSpec {
        key: "BAZELISK_NOJDK",
        summary: "Download the `bazel_nojdk` binary without an embedded JDK.",
        description: "When set to a non-zero/truthy value, fetches the smaller `bazel_nojdk` artifact instead of the default bundle containing OpenJDK.",
        value_kind: BazeliskValueKind::Bool,
        example: "BAZELISK_NOJDK=1",
        suggested_values: &["1", "0", "true", "false"],
    },
    BazeliskOptionSpec {
        key: "BAZELISK_SHUTDOWN",
        summary: "Run `bazel shutdown` between `--migrate` / `--bisect` builds.",
        description: "When non-empty, Bazelisk stops the Bazel server between migration/bisection runs to avoid stale daemon state.",
        value_kind: BazeliskValueKind::Bool,
        example: "BAZELISK_SHUTDOWN=1",
        suggested_values: &["1", "0", "true", "false"],
    },
    BazeliskOptionSpec {
        key: "BAZELISK_CLEAN",
        summary: "Run `bazel clean --expunge` between `--migrate` / `--bisect` builds.",
        description: "When non-empty, Bazelisk expunges the output base between migration/bisection runs.",
        value_kind: BazeliskValueKind::Bool,
        example: "BAZELISK_CLEAN=1",
        suggested_values: &["1", "0", "true", "false"],
    },
    BazeliskOptionSpec {
        key: "BAZELISK_INCOMPATIBLE_FLAGS",
        summary: "Comma-separated list of `--incompatible_*` flags for `--migrate`.",
        description: "Restricts which incompatible flags Bazelisk tests when running `bazelisk --migrate`.",
        value_kind: BazeliskValueKind::FlagList,
        example: "BAZELISK_INCOMPATIBLE_FLAGS=--incompatible_strict_action_env,--incompatible_disallow_empty_glob",
        suggested_values: &[],
    },
    BazeliskOptionSpec {
        key: "BAZELISK_USER_AGENT",
        summary: "Override the HTTP `User-Agent` header sent by Bazelisk.",
        description: "Sets the `User-Agent` header when downloading Bazel releases (defaults to `Bazelisk/<version>`).",
        value_kind: BazeliskValueKind::String,
        example: "BAZELISK_USER_AGENT=Bazelisk/custom",
        suggested_values: &[],
    },
    BazeliskOptionSpec {
        key: "NETRC",
        summary: "Absolute path to a `.netrc` file for HTTP authentication.",
        description: "Overrides the default `~/.netrc` path when authenticating against private Bazel binary mirrors.",
        value_kind: BazeliskValueKind::Path,
        example: "NETRC=/etc/bazel/netrc",
        suggested_values: &[],
    },
];

pub fn all_options() -> &'static [BazeliskOptionSpec] {
    BAZELISKRC_OPTIONS
}

pub fn lookup_option(key: &str) -> Option<&'static BazeliskOptionSpec> {
    BAZELISKRC_OPTIONS.iter().find(|opt| opt.key == key)
}

pub fn suggest_similar_option(key: &str) -> Option<&'static BazeliskOptionSpec> {
    BAZELISKRC_OPTIONS
        .iter()
        .filter_map(|opt| {
            let dist = levenshtein(&key.to_ascii_uppercase(), opt.key);
            (dist > 0 && dist <= 4).then_some((dist, opt))
        })
        .min_by_key(|(dist, opt)| (*dist, opt.key))
        .map(|(_, opt)| opt)
}

impl BazeliskrcFile {
    pub fn format_syntax_tree(&self) -> String {
        let mut out = String::from("BAZELISKRC_FILE\n");
        for item in &self.items {
            match item {
                BazeliskrcItem::Comment { span, text } => {
                    let _ = writeln!(out, "  COMMENT ({}..{}) {text:?}", span.start, span.end);
                }
                BazeliskrcItem::Entry(entry) => {
                    let _ = writeln!(
                        out,
                        "  ENTRY ({}..{}) {}={:?}",
                        entry.span.start, entry.span.end, entry.key, entry.value
                    );
                }
                BazeliskrcItem::InvalidLine { span } => {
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

pub fn parse(input: &str) -> BazeliskrcFile {
    let mut items = Vec::new();
    let mut errors = Vec::new();
    let mut offset = 0usize;

    for raw_line in input.split_inclusive('\n') {
        let line_no_nl = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = line_no_nl.strip_suffix('\r').unwrap_or(line_no_nl);
        let line_start = offset;
        let line_end = line_start + line.len();
        offset += raw_line.len();

        let leading_ws = line.len() - line.trim_start_matches([' ', '\t']).len();
        let trimmed = line[leading_ws..].trim_end_matches([' ', '\t']);
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('#') {
            items.push(BazeliskrcItem::Comment {
                span: Span::new(
                    line_start + leading_ws,
                    line_start + leading_ws + trimmed.len(),
                ),
                text: trimmed.to_string(),
            });
            continue;
        }

        if let Some(eq_rel) = trimmed.find('=') {
            let key_raw = &trimmed[..eq_rel];
            let key_trimmed = key_raw.trim_end_matches([' ', '\t']);
            let key_start = line_start + leading_ws;
            let key_end = key_start + key_trimmed.len();
            let eq_pos = key_start + eq_rel;
            let val_part = &trimmed[eq_rel + 1..];
            let val_leading = val_part.len() - val_part.trim_start_matches([' ', '\t']).len();
            let val_trimmed = val_part[val_leading..].trim_end_matches([' ', '\t']);
            let val_start = eq_pos + 1 + val_leading;
            let val_end = val_start + val_trimmed.len();

            if key_trimmed.is_empty() {
                errors.push(BazeliskrcParseError {
                    message: "Missing key before `=`".to_string(),
                    span: Span::new(key_start, eq_pos + 1),
                });
                items.push(BazeliskrcItem::InvalidLine {
                    span: Span::new(key_start, line_end),
                });
                continue;
            }

            items.push(BazeliskrcItem::Entry(BazeliskrcEntry {
                key: key_trimmed.to_string(),
                key_span: Span::new(key_start, key_end),
                eq_span: Span::new(eq_pos, eq_pos + 1),
                value: val_trimmed.to_string(),
                raw_value: val_part.to_string(),
                value_span: Span::new(val_start, val_end),
                span: Span::new(key_start, line_start + leading_ws + trimmed.len()),
            }));
        } else {
            let span = Span::new(
                line_start + leading_ws,
                line_start + leading_ws + trimmed.len(),
            );
            errors.push(BazeliskrcParseError {
                message: "Expected `KEY=VALUE` entry".to_string(),
                span,
            });
            items.push(BazeliskrcItem::InvalidLine { span });
        }
    }

    BazeliskrcFile { items, errors }
}

pub fn validate_version_spec(value: &str) -> Option<String> {
    let v = value.trim();
    if v.is_empty() {
        return Some("`USE_BAZEL_VERSION` cannot be empty".to_string());
    }
    if matches!(v, "latest" | "last_green" | "last_rc" | "rolling") {
        return None;
    }
    // Major alias like `9.x`, `8.x`, `7.*`
    if let Some(major) = v.strip_suffix(".x").or_else(|| v.strip_suffix(".*"))
        && !major.is_empty()
        && major.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    // Local binary path (absolute or relative with slash)
    if v.starts_with('/') || v.contains('/') || v.contains('\\') {
        return None;
    }
    // 40-char commit SHA
    if v.len() == 40 && v.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    // Semver-like version (optionally with `-rc`, `-pre`, `rc1`, etc.)
    let is_semver_like = v
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
        && v.chars().next().is_some_and(|c| c.is_ascii_digit());
    if is_semver_like {
        return None;
    }
    Some(format!(
        "Unrecognized Bazel version specifier `{v}` (expected e.g. `9.4.0`, `8.x`, `latest`, `last_green`, `rolling`, a commit SHA, or a path)"
    ))
}

pub fn validate_fallback_version(value: &str) -> Option<String> {
    let v = value.trim();
    if v.is_empty() {
        return Some("`USE_BAZEL_FALLBACK_VERSION` cannot be empty".to_string());
    }
    if v == "error" {
        return None;
    }
    for prefix in ["error:", "warn:", "silent:"] {
        if let Some(rest) = v.strip_prefix(prefix) {
            if rest.is_empty() {
                return Some(format!("Expected a Bazel version after `{prefix}`"));
            }
            return validate_version_spec(rest);
        }
    }
    validate_version_spec(v)
}

pub fn validate_sha256(value: &str) -> Option<String> {
    let v = value.trim();
    if v.len() != 64 || !v.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(
            "`BAZELISK_VERIFY_SHA256` must be a 64-character hexadecimal SHA-256 digest"
                .to_string(),
        );
    }
    None
}

pub fn validate_url(value: &str) -> Option<String> {
    let v = value.trim();
    if v.is_empty() {
        return Some("URL cannot be empty".to_string());
    }
    if !(v.starts_with("https://") || v.starts_with("http://") || v.starts_with("file://")) {
        return Some(format!(
            "Expected URL starting with `https://`, `http://`, or `file://`, got `{v}`"
        ));
    }
    None
}

pub fn validate_format_url(value: &str) -> Option<String> {
    if let Some(err) = validate_url(value) {
        return Some(err);
    }
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 1 >= bytes.len() {
                return Some("Trailing `%` placeholder in `BAZELISK_FORMAT_URL`".to_string());
            }
            let next = bytes[i + 1];
            if !matches!(next, b'v' | b'o' | b'm' | b'e' | b'h' | b'%') {
                return Some(format!(
                    "Unknown placeholder `%{}` in `BAZELISK_FORMAT_URL` (valid: `%v`, `%o`, `%m`, `%e`, `%h`)",
                    next as char
                ));
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    None
}

pub fn validate_truthy_bool(value: &str) -> Option<String> {
    let v = value.trim();
    if v.is_empty()
        || matches!(
            v.to_ascii_lowercase().as_str(),
            "true" | "false" | "1" | "0" | "yes" | "no" | "on" | "off"
        )
    {
        return None;
    }
    Some(format!(
        "Unexpected boolean value `{v}` (prefer `true`/`false` or `1`/`0`)"
    ))
}

pub fn validate_incompatible_flags(value: &str) -> Option<String> {
    for raw in value.split(',') {
        let flag = raw.trim();
        if flag.is_empty() {
            continue;
        }
        if !flag.starts_with("--incompatible_") {
            return Some(format!("Flag `{flag}` should start with `--incompatible_`"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_repo_bazeliskrc_cleanly() {
        let contents = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.bazeliskrc"),
        )
        .unwrap();
        let parsed = parse(&contents);
        assert!(parsed.errors.is_empty(), "errors: {:?}", parsed.errors);
        assert_eq!(parsed.items.len(), 1);
        let BazeliskrcItem::Entry(entry) = &parsed.items[0] else {
            panic!("expected entry");
        };
        assert_eq!(entry.key, "USE_BAZEL_VERSION");
        assert_eq!(entry.value, "9.4.0");
    }

    #[test]
    fn parses_comments_entries_and_errors() {
        let src = "\
# comment
USE_BAZEL_VERSION=9.4.0
INVALID_LINE
=missing_key
BAZELISK_NOJDK=1
";
        let parsed = parse(src);
        assert_eq!(parsed.errors.len(), 2);
        assert_eq!(parsed.items.len(), 5);
    }

    #[test]
    fn schema_lookup_and_suggestions() {
        assert!(lookup_option("USE_BAZEL_VERSION").is_some());
        assert!(lookup_option("BAZELISK_VERIFY_SHA256").is_some());
        assert!(lookup_option("UNKNOWN_KEY").is_none());
        assert_eq!(
            suggest_similar_option("USE_BAZEL_VERSIN").unwrap().key,
            "USE_BAZEL_VERSION"
        );
    }

    #[test]
    fn validators_cover_all_kinds() {
        assert!(validate_version_spec("9.4.0").is_none());
        assert!(validate_version_spec("last_green").is_none());
        assert!(validate_version_spec("9.x").is_none());
        assert!(validate_version_spec("invalid version!").is_some());

        assert!(validate_fallback_version("error").is_none());
        assert!(validate_fallback_version("warn:8.2.0").is_none());
        assert!(validate_fallback_version("silent:").is_some());

        assert!(validate_sha256(&"a".repeat(64)).is_none());
        assert!(validate_sha256("short").is_some());

        assert!(validate_url("https://example.com/bazel").is_none());
        assert!(validate_url("ftp://example.com").is_some());

        assert!(validate_format_url("https://mirror.example.com/%v/bazel-%v-%o-%m%e").is_none());
        assert!(validate_format_url("https://mirror.example.com/%z").is_some());

        assert!(validate_truthy_bool("true").is_none());
        assert!(validate_truthy_bool("1").is_none());
        assert!(validate_truthy_bool("maybe").is_some());

        assert!(validate_incompatible_flags("--incompatible_a,--incompatible_b").is_none());
        assert!(validate_incompatible_flags("--other_flag").is_some());
    }
}
