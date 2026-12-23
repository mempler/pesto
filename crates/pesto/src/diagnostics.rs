use crate::buildifier::BuildifierInput;
use crate::convert;
use crate::document::DocumentStamp;
use crate::event_loop::Task;
use crate::server::Server;
use crate::server::ServerSnapshot;

#[derive(Debug)]
pub(crate) struct Diagnostics {
    generation: u64,
    document: DocumentStamp,
    messages: Vec<lsp_types::Diagnostic>,
    needs_lint: bool,
}

impl Diagnostics {
    pub(crate) fn collect(
        snapshot: &ServerSnapshot,
        generation: u64,
        document: DocumentStamp,
    ) -> Result<Option<Self>, pesto_ide::Cancelled> {
        let file = document.file_id;
        let Some(index) = snapshot.analysis_snapshot.line_index(file)? else {
            return Ok(None);
        };
        let diagnostics = snapshot
            .analysis_snapshot
            .diagnostics(file)?
            .into_iter()
            .filter_map(|d| convert::lsp_diagnostic_from_native(d, index))
            .collect();
        Ok(Some(Self {
            generation,
            document,
            messages: diagnostics,
            needs_lint: snapshot.config.args.enable_buildifier_lint,
        }))
    }

    /// Check freshness at both handoffs. A close/reopen can reuse a version
    /// and dependencies can change while the editor's own version stays put.
    pub(crate) fn publish(mut self, server: &Server) {
        let file = self.document.file_id;
        if self.generation != server.generation
            || server.document_manager.read().stamp(file) != Some(self.document)
        {
            return;
        }

        if self.needs_lint
            && let Some(input) = BuildifierInput::new(server, file)
        {
            self.needs_lint = false;
            server.bg_task_pool.spawn(move || {
                if let Ok(output) = input.run(&["-mode=check", "-lint=warn", "-format=json"])
                    && let Ok(stdout) = std::str::from_utf8(&output.stdout)
                {
                    self.messages.extend(parse_buildifier_warnings(stdout));
                }
                Task::DiagnosticsReady(vec![self])
            });
            return;
        }

        let path = server.document_manager.read().lookup_by_file_id(file);
        if let Some(uri) = convert::url_from_path_buf(path) {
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
            let start_line = w
                .get("start")
                .and_then(|s| s.get("line"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1)
                .saturating_sub(1) as u32;
            let start_col = w
                .get("start")
                .and_then(|s| s.get("column"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1)
                .saturating_sub(1) as u32;
            let end_line = w
                .get("end")
                .and_then(|s| s.get("line"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_else(|| u64::from(start_line + 1))
                .saturating_sub(1) as u32;
            let end_col = w
                .get("end")
                .and_then(|s| s.get("column"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_else(|| u64::from(start_col + 1))
                .saturating_sub(1) as u32;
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
