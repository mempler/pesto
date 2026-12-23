use pesto_ide::AnalysisSnapshot;

use crate::buildifier::BuildifierInput;
use crate::convert;
use crate::document::DocumentStamp;
use crate::server::Server;

#[derive(Debug)]
pub(crate) struct Diagnostics {
    pub(crate) generation: u64,
    document: DocumentStamp,
    registry_revision: Option<u64>,
    messages: Vec<lsp_types::Diagnostic>,
    needs_lint: bool,
}

impl Diagnostics {
    pub(crate) fn collect(
        snapshot: &AnalysisSnapshot,
        needs_lint: bool,
        generation: u64,
        document: DocumentStamp,
        registry_revision: Option<u64>,
    ) -> Result<Option<Self>, pesto_ide::Cancelled> {
        let file = document.file_id;
        let Some(index) = snapshot.line_index(file)? else {
            return Ok(None);
        };
        let diagnostics = snapshot
            .diagnostics(file)?
            .into_iter()
            .filter_map(|d| convert::lsp_diagnostic_from_native(d, index))
            .collect();
        Ok(Some(Self {
            generation,
            registry_revision,
            document,
            messages: diagnostics,
            needs_lint,
        }))
    }

    pub(crate) fn lint(mut self, input: BuildifierInput, cancelled: impl Fn() -> bool) -> Self {
        match input.run(&["-mode=check", "-lint=warn", "-format=json"], cancelled) {
            Ok(output) => {
                if let Ok(stdout) = std::str::from_utf8(&output.stdout) {
                    self.messages.extend(parse_buildifier_warnings(stdout));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => log::warn!("Buildifier lint failed: {err}"),
        }
        self
    }

    /// Check freshness at both handoffs. A close/reopen can reuse a version
    /// and dependencies can change while the editor's own version stays put.
    pub(crate) fn publish(mut self, server: &mut Server) {
        let file = self.document.file_id;
        if self.generation != server.generation
            || self
                .registry_revision
                .is_some_and(|revision| revision != server.analysis_debouncer.registry_revision)
            || server.document_manager.read().stamp(file) != Some(self.document)
        {
            return;
        }

        if self.needs_lint
            && let Some(input) = BuildifierInput::new(server, file)
        {
            self.needs_lint = false;
            // On overload deliver native diagnostics rather than delaying
            // them or dropping an empty publication that clears stale errors.
            match server.buildifier.lint(self, input) {
                Ok(()) => return,
                Err(native) => self = native,
            }
        }

        if let Some(uri) = server.document_manager.read().uri(file) {
            server.analysis_debouncer.published(self.document);
            server.send_notification::<lsp_types::notification::PublishDiagnostics>(
                lsp_types::PublishDiagnosticsParams {
                    uri,
                    diagnostics: self.messages,
                    version: Some(self.document.version),
                },
            );
        }
    }
}

fn parse_buildifier_warnings(json: &str) -> Vec<lsp_types::Diagnostic> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let mut diags = Vec::new();
    let Some(files) = val.get("files").and_then(|v| v.as_array()) else {
        return diags;
    };
    for file in files {
        let Some(warnings) = file.get("warnings").and_then(|v| v.as_array()) else {
            continue;
        };
        for w in warnings {
            let Some(message) = w.get("message").and_then(|v| v.as_str()) else {
                continue;
            };
            let coordinate = |position: &str, field: &str, default| {
                w.get(position)
                    .and_then(|s| s.get(field))
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok())
                    .map_or(default, |value| value.saturating_sub(1))
            };
            let start_line = coordinate("start", "line", 0);
            let start_col = coordinate("start", "column", 0);
            let end_line = coordinate("end", "line", start_line);
            let end_col = coordinate("end", "column", start_col);
            let code = w
                .get("category")
                .and_then(|v| v.as_str())
                .map(|s| lsp_types::NumberOrString::String(s.to_string()));
            diags.push(lsp_types::Diagnostic {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: start_line,
                        character: start_col,
                    },
                    end: lsp_types::Position {
                        line: end_line,
                        character: end_col,
                    },
                },
                severity: Some(lsp_types::DiagnosticSeverity::WARNING),
                code,
                source: Some("buildifier".to_string()),
                message: message.to_string(),
                ..Default::default()
            });
        }
    }
    diags
}

#[cfg(test)]
mod tests {
    use super::parse_buildifier_warnings;

    #[test]
    fn malformed_buildifier_coordinates_do_not_kill_the_lint_worker() {
        let json = r#"{"files":[{"warnings":[{"message":"warning","start":{"line":4294967296,"column":4294967296}}]}]}"#;
        let warnings = parse_buildifier_warnings(json);
        assert_eq!(warnings[0].range, lsp_types::Range::default());
    }

    #[test]
    fn test_parse_buildifier_warnings() {
        let sample = r#"{
            "success": false,
            "files": [
                {
                    "filename": "BUILD.bazel",
                    "formatted": false,
                    "valid": true,
                    "warnings": [
                        {
                            "start": {"line": 2, "column": 5, "offset": 10},
                            "end": {"line": 2, "column": 12, "offset": 17},
                            "category": "unsorted-dict-items",
                            "message": "Dictionary items are out of their lexicographical order."
                        }
                    ]
                }
            ]
        }"#;
        let diags = parse_buildifier_warnings(sample);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].source.as_deref(), Some("buildifier"));
        assert_eq!(diags[0].range.start.line, 1);
        assert_eq!(diags[0].range.start.character, 4);
        assert_eq!(diags[0].range.end.line, 1);
        assert_eq!(diags[0].range.end.character, 11);
        assert_eq!(
            diags[0].code,
            Some(lsp_types::NumberOrString::String(
                "unsorted-dict-items".to_string()
            ))
        );
    }
}
