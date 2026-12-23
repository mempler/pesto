use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use lsp_server::Connection;
use lsp_server::Message;
use lsp_server::Notification;
use lsp_server::Request;
use lsp_server::RequestId;
use lsp_types::notification::DidChangeTextDocument;
use lsp_types::notification::DidChangeWatchedFiles;
use lsp_types::notification::DidOpenTextDocument;
use lsp_types::notification::Exit;
use lsp_types::request::CallHierarchyPrepare;
use lsp_types::request::CodeActionRequest;
use lsp_types::request::CodeLensRequest;
use lsp_types::request::Completion;
use lsp_types::request::DocumentHighlightRequest;
use lsp_types::request::DocumentSymbolRequest;
use lsp_types::request::FoldingRangeRequest;
use lsp_types::request::HoverRequest;
use lsp_types::request::InlayHintRequest;
use lsp_types::request::LinkedEditingRange;
use lsp_types::request::PrepareRenameRequest;
use lsp_types::request::Rename;
use lsp_types::request::SelectionRangeRequest;
use lsp_types::request::SemanticTokensFullRequest;
use lsp_types::request::Shutdown;
use lsp_types::request::WillRenameFiles;
use lsp_types::request::WorkspaceSymbolRequest;
use pesto_bazel::Builtins;
use pesto_bazel::client::BazelClient;
use pesto_bazel::client::BazelInfo;

use crate::bazel::BazelContext;
use crate::config::ServerConfig;
use crate::convert::url_from_path_buf;
use crate::server::Server;

struct MockBazelClient;

impl BazelClient for MockBazelClient {
    fn build_language(&self) -> anyhow::Result<Vec<u8>> {
        Ok(Vec::new())
    }

    fn info(&self) -> anyhow::Result<BazelInfo> {
        Ok(BazelInfo::default())
    }

    fn resolve_repo_from_mapping(
        &self,
        _apparent_repo: &str,
        _from_repo: &str,
    ) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    fn clear_repo_mappings(&self) {}

    fn null_query_external_repo_targets(&self, _repo: &str) -> anyhow::Result<()> {
        Ok(())
    }

    fn repo_mapping_keys(&self, _from_repo: &str) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }

    fn query_all_workspace_targets(&self) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }

    fn fetch_repo(&self, _repo: &str) -> anyhow::Result<()> {
        Ok(())
    }

    fn dump_repo_mapping(&self, _repo: &str) -> anyhow::Result<HashMap<String, String>> {
        Ok(HashMap::new())
    }

    fn mod_graph(&self) -> anyhow::Result<Vec<u8>> {
        Ok(br#"{
            "key": "<root>",
            "name": "test_ws",
            "version": "",
            "dependencies": [
                {
                    "key": "rules_rust@0.76.0",
                    "name": "rules_rust",
                    "version": "0.76.0",
                    "dependencies": []
                }
            ]
        }"#
        .to_vec())
    }
}

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new(name: &str) -> Self {
        let base = std::env::var_os("TEST_TMPDIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let root = base.join(format!("pesto_lsp_test_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn write(&self, rel: &str, contents: &str) -> PathBuf {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, contents).unwrap();
        path
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct TestClient {
    conn: Connection,
    next_id: i32,
}

impl TestClient {
    fn send_notification<N>(&self, params: N::Params)
    where
        N: lsp_types::notification::Notification,
    {
        self.conn
            .sender
            .send(Message::Notification(Notification::new(
                N::METHOD.to_string(),
                params,
            )))
            .unwrap();
    }

    fn send_request<R>(&mut self, params: R::Params) -> R::Result
    where
        R: lsp_types::request::Request,
    {
        let id = RequestId::from(self.next_id);
        self.next_id += 1;
        self.conn
            .sender
            .send(Message::Request(Request::new(
                id.clone(),
                R::METHOD.to_string(),
                params,
            )))
            .unwrap();
        loop {
            match self.conn.receiver.recv().unwrap() {
                Message::Response(resp) if resp.id == id => match resp.response_result {
                    Ok(result) => return serde_json::from_value(result).unwrap(),
                    Err(err) => panic!("LSP request {} failed: {err:?}", R::METHOD),
                },
                Message::Notification(_) | Message::Request(_) | Message::Response(_) => {}
            }
        }
    }
}

fn wait_for_workspace_symbol(client: &mut TestClient, query: &str) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let resp =
            client.send_request::<WorkspaceSymbolRequest>(lsp_types::WorkspaceSymbolParams {
                query: query.to_string(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            });
        let names: Vec<String> = match resp {
            Some(lsp_types::WorkspaceSymbolResponse::Nested(syms)) => {
                syms.into_iter().map(|s| s.name).collect()
            }
            Some(lsp_types::WorkspaceSymbolResponse::Flat(syms)) => {
                syms.into_iter().map(|s| s.name).collect()
            }
            None => Vec::new(),
        };
        if names.iter().any(|n| n == query) {
            return names;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for workspace symbol \"{query}\""
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn test_lsp_end_to_end_protocol_and_indexing() {
    let ws = TempWorkspace::new("e2e");
    let defs_contents = r#"def exported_helper(target_name):
    """Helpful docstring."""
    return target_name

def extra_util():
    pass
"#;
    let main_contents = r#"load("//:defs.bzl", "exported_helper")

RESULT = exported_helper("hi")
"#;
    let build_contents = "rust_test(name = \"smoke_test\")\n";

    let module_contents = r#"module(name = "test_ws")
bazel_dep(name = "rules_rust", version = "0.75.0")
rust = use_extension("@rules_rust//rust:extensions.bzl", "rust")
use_repo(rust, "")
"#;
    let lock_contents = r#"{
  "lockFileVersion": 28,
  "registryFileHashes": {
    "https://bcr.bazel.build/bazel_registry.json": "abc",
    "https://bcr.bazel.build/modules/rules_rust/0.75.0/MODULE.bazel": "def",
    "https://bcr.bazel.build/modules/rules_rust/0.76.0/MODULE.bazel": "ghi",
    "https://bcr.bazel.build/modules/rules_rust/0.76.0/source.json": "jkl"
  },
  "selectedYankedVersions": {
    "rules_rust@0.75.0": "broken"
  },
  "moduleExtensions": {
    "@@rules_rust+//rust:extensions.bzl%rust": {
      "general": {
        "generatedRepoSpecs": {
          "rust_toolchains": {}
        }
      }
    }
  }
}"#;
    let module_path = ws.write("MODULE.bazel", module_contents);
    let _lock_path = ws.write("MODULE.bazel.lock", lock_contents);
    let module_uri = url_from_path_buf(&module_path).unwrap();
    let defs_path = ws.write("defs.bzl", defs_contents);
    let main_path = ws.write("main.bzl", main_contents);
    let build_path = ws.write("BUILD.bazel", build_contents);

    let defs_uri = url_from_path_buf(&defs_path).unwrap();
    let main_uri = url_from_path_buf(&main_path).unwrap();
    let build_uri = url_from_path_buf(&build_path).unwrap();

    let (client_conn, server_conn) = Connection::memory();
    let bazel_cx = BazelContext {
        info: BazelInfo {
            output_base: ws.root.join(".bazel_output_base"),
            release: "release 9.4.0".to_string(),
            starlark_semantics: String::new(),
            workspace: ws.root.clone(),
            workspace_name: None,
        },
        rules: Builtins::default(),
        bzlmod_enabled: true,
        flag_catalog: pesto_bazel::bazel_flags::FlagCatalog::empty(),
    };
    let config = ServerConfig {
        client: crate::config::ClientFeatures {
            document_changes: true,
            ..Default::default()
        },
        bcr_network: false,
        bcr_cache_dir: Some(ws.root.join(".bcr_cache")),
        ..Default::default()
    };
    let server =
        Server::new_with_bazel_context(server_conn, config, Arc::new(MockBazelClient), bazel_cx)
            .unwrap();
    let server_thread = thread::spawn(move || {
        server.run().unwrap();
    });

    let mut client = TestClient {
        conn: client_conn,
        next_id: 1,
    };

    // 1. Background workspace indexing finds `exported_helper` without opening `defs.bzl`.
    let indexed = wait_for_workspace_symbol(&mut client, "exported_helper");
    assert!(indexed.iter().any(|s| s == "exported_helper"));

    // 2. Open `main.bzl` and `BUILD.bazel`.
    client.send_notification::<DidOpenTextDocument>(lsp_types::DidOpenTextDocumentParams {
        text_document: lsp_types::TextDocumentItem {
            uri: main_uri.clone(),
            language_id: "starlark".to_string(),
            version: 1,
            text: main_contents.to_string(),
        },
    });
    client.send_notification::<DidOpenTextDocument>(lsp_types::DidOpenTextDocumentParams {
        text_document: lsp_types::TextDocumentItem {
            uri: build_uri.clone(),
            language_id: "starlark".to_string(),
            version: 1,
            text: build_contents.to_string(),
        },
    });

    let helper_pos = lsp_types::Position {
        line: 2,
        character: 12,
    };

    // 3. Hover
    let hover = client
        .send_request::<HoverRequest>(lsp_types::HoverParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: main_uri.clone(),
                },
                position: helper_pos,
            },
            work_done_progress_params: Default::default(),
        })
        .expect("expected hover");
    assert!(
        hover.range.is_some(),
        "expected hover range to be populated"
    );
    match hover.contents {
        lsp_types::HoverContents::Markup(m) => {
            assert!(m.value.contains("Helpful docstring."), "{}", m.value);
            assert!(m.value.contains("Loaded from `//:defs.bzl`"), "{}", m.value);
        }
        other => panic!("unexpected hover contents: {other:?}"),
    }

    // 4. Completion with detail & documentation
    let completions = client
        .send_request::<Completion>(lsp_types::CompletionParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: main_uri.clone(),
                },
                position: helper_pos,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        })
        .expect("expected completions");
    let items = match completions {
        lsp_types::CompletionResponse::Array(items) => items,
        lsp_types::CompletionResponse::List(list) => list.items,
    };
    let helper_item = items
        .iter()
        .find(|i| i.label == "exported_helper")
        .expect("expected exported_helper completion");
    assert!(helper_item.detail.is_some());
    assert!(helper_item.documentation.is_some());

    // 5. Document symbols
    let symbols = client
        .send_request::<DocumentSymbolRequest>(lsp_types::DocumentSymbolParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: main_uri.clone(),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("expected document symbols");
    match symbols {
        lsp_types::DocumentSymbolResponse::Nested(syms) => {
            assert!(syms.iter().any(|s| s.name == "RESULT"));
        }
        lsp_types::DocumentSymbolResponse::Flat(_) => {
            panic!("unexpected document symbols: {symbols:?}")
        }
    }

    // 6. Document highlight
    let highlights = client
        .send_request::<DocumentHighlightRequest>(lsp_types::DocumentHighlightParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: main_uri.clone(),
                },
                position: helper_pos,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("expected highlights");
    assert!(!highlights.is_empty());

    // 7. Inlay hints
    let hints = client
        .send_request::<InlayHintRequest>(lsp_types::InlayHintParams {
            work_done_progress_params: Default::default(),
            text_document: lsp_types::TextDocumentIdentifier {
                uri: main_uri.clone(),
            },
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: 0,
                    character: 0,
                },
                end: lsp_types::Position {
                    line: 3,
                    character: 0,
                },
            },
        })
        .expect("expected inlay hints");
    assert!(hints.iter().any(|h| matches!(
        &h.label,
        lsp_types::InlayHintLabel::String(s) if s == "target_name="
    )));

    // 8. Semantic tokens
    let sem_tokens = client
        .send_request::<SemanticTokensFullRequest>(lsp_types::SemanticTokensParams {
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            text_document: lsp_types::TextDocumentIdentifier {
                uri: main_uri.clone(),
            },
        })
        .expect("expected semantic tokens");
    match sem_tokens {
        lsp_types::SemanticTokensResult::Tokens(t) => assert!(!t.data.is_empty()),
        lsp_types::SemanticTokensResult::Partial(_) => {
            panic!("unexpected semantic tokens: {sem_tokens:?}");
        }
    }

    // 9. Folding ranges on defs.bzl (indexed from disk!)
    let folding = client
        .send_request::<FoldingRangeRequest>(lsp_types::FoldingRangeParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: defs_uri.clone(),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("expected folding ranges");
    assert!(!folding.is_empty());

    // 10. Selection ranges
    let sel_ranges = client
        .send_request::<SelectionRangeRequest>(lsp_types::SelectionRangeParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: main_uri.clone(),
            },
            positions: vec![helper_pos],
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("expected selection ranges");
    assert_eq!(sel_ranges.len(), 1);
    assert!(sel_ranges[0].parent.is_some());

    // 11. Prepare rename & rename on RESULT
    let result_pos = lsp_types::Position {
        line: 2,
        character: 2,
    };
    let prep = client
        .send_request::<PrepareRenameRequest>(lsp_types::TextDocumentPositionParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: main_uri.clone(),
            },
            position: result_pos,
        })
        .expect("expected prepareRename");
    match prep {
        lsp_types::PrepareRenameResponse::RangeWithPlaceholder { placeholder, .. } => {
            assert_eq!(placeholder, "RESULT");
        }
        other => panic!("unexpected prepareRename: {other:?}"),
    }
    let edit = client
        .send_request::<Rename>(lsp_types::RenameParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: main_uri.clone(),
                },
                position: result_pos,
            },
            new_name: "OUTPUT".to_string(),
            work_done_progress_params: Default::default(),
        })
        .expect("expected rename edit");
    let Some(lsp_types::DocumentChanges::Edits(changes)) = edit.document_changes else {
        panic!("client supports versioned edits");
    };
    let change = changes
        .iter()
        .find(|c| c.text_document.uri == main_uri)
        .unwrap();
    assert_eq!(change.text_document.version, Some(1));
    assert!(!change.edits.is_empty());

    // 12. Prepare call hierarchy
    let ch = client
        .send_request::<CallHierarchyPrepare>(lsp_types::CallHierarchyPrepareParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: main_uri.clone(),
                },
                position: helper_pos,
            },
            work_done_progress_params: Default::default(),
        })
        .expect("expected call hierarchy item");
    assert_eq!(ch.len(), 1);
    assert_eq!(ch[0].name, "exported_helper");

    // 13. Code lens on BUILD.bazel
    let lenses = client
        .send_request::<CodeLensRequest>(lsp_types::CodeLensParams {
            text_document: lsp_types::TextDocumentIdentifier { uri: build_uri },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("expected code lenses");
    let lens_titles: Vec<&str> = lenses
        .iter()
        .filter_map(|l| l.command.as_ref().map(|c| c.title.as_str()))
        .collect();
    assert_eq!(
        lens_titles,
        vec!["Build //:smoke_test", "Test //:smoke_test"]
    );

    // 14. Auto-import code action after adding undefined `extra_util()` in main.bzl
    let updated_main = format!("{main_contents}extra_util()\n");
    client.send_notification::<DidChangeTextDocument>(lsp_types::DidChangeTextDocumentParams {
        text_document: lsp_types::VersionedTextDocumentIdentifier {
            uri: main_uri.clone(),
            version: 2,
        },
        content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: updated_main,
        }],
    });
    let actions = client
        .send_request::<CodeActionRequest>(lsp_types::CodeActionParams {
            text_document: lsp_types::TextDocumentIdentifier { uri: main_uri },
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: 3,
                    character: 0,
                },
                end: lsp_types::Position {
                    line: 3,
                    character: 10,
                },
            },
            context: lsp_types::CodeActionContext::default(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("expected code actions");
    assert!(
        actions.iter().any(|a| match a {
            lsp_types::CodeActionOrCommand::CodeAction(ca) => {
                ca.title == "Add \"extra_util\" to load(\"//:defs.bzl\")"
            }
            lsp_types::CodeActionOrCommand::Command(_) => false,
        }),
        "expected auto-import code action, got: {actions:?}"
    );

    // 15. External file change via `workspace/didChangeWatchedFiles`
    let new_defs = format!("{defs_contents}\ndef newly_added_on_disk():\n    pass\n");
    fs::write(&defs_path, new_defs).unwrap();
    client.send_notification::<DidChangeWatchedFiles>(lsp_types::DidChangeWatchedFilesParams {
        changes: vec![lsp_types::FileEvent {
            uri: defs_uri.clone(),
            typ: lsp_types::FileChangeType::CHANGED,
        }],
    });
    let updated_syms = wait_for_workspace_symbol(&mut client, "newly_added_on_disk");
    assert!(updated_syms.iter().any(|s| s == "newly_added_on_disk"));

    // 16. Linked editing ranges & willRenameFiles
    let linked = client
        .send_request::<LinkedEditingRange>(lsp_types::LinkedEditingRangeParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: defs_uri.clone(),
                },
                position: lsp_types::Position {
                    line: 0,
                    character: 22,
                },
            },
            work_done_progress_params: Default::default(),
        })
        .expect("expected linked editing ranges");
    assert_eq!(linked.ranges.len(), 2);

    let renamed_defs_uri = url_from_path_buf(ws.root.join("renamed_defs.bzl")).unwrap();
    let will_rename = client
        .send_request::<WillRenameFiles>(lsp_types::RenameFilesParams {
            files: vec![lsp_types::FileRename {
                old_uri: defs_uri.to_string(),
                new_uri: renamed_defs_uri.to_string(),
            }],
        })
        .expect("expected willRenameFiles edit");
    assert!(matches!(will_rename.document_changes,
        Some(lsp_types::DocumentChanges::Edits(edits)) if !edits.is_empty()));

    // 17. MODULE.bazel autocomplete, hover, inlay hints, and update code action (offline lockfile)
    client.send_notification::<DidOpenTextDocument>(lsp_types::DidOpenTextDocumentParams {
        text_document: lsp_types::TextDocumentItem {
            uri: module_uri.clone(),
            language_id: "starlark".to_string(),
            version: 1,
            text: module_contents.to_string(),
        },
    });
    let mod_ver_comp = client
        .send_request::<Completion>(lsp_types::CompletionParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: module_uri.clone(),
                },
                position: lsp_types::Position {
                    line: 1,
                    character: 44,
                },
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        })
        .expect("expected MODULE.bazel version completions");
    let mod_ver_items = match mod_ver_comp {
        lsp_types::CompletionResponse::Array(items) => items,
        lsp_types::CompletionResponse::List(list) => list.items,
    };
    assert!(mod_ver_items.iter().any(|i| i.label == "0.76.0"));

    let use_repo_comp = client
        .send_request::<Completion>(lsp_types::CompletionParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: module_uri.clone(),
                },
                position: lsp_types::Position {
                    line: 3,
                    character: 16,
                },
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        })
        .expect("expected use_repo completions");
    let use_repo_items = match use_repo_comp {
        lsp_types::CompletionResponse::Array(items) => items,
        lsp_types::CompletionResponse::List(list) => list.items,
    };
    assert!(use_repo_items.iter().any(|i| i.label == "rust_toolchains"));

    let mod_hover = client
        .send_request::<HoverRequest>(lsp_types::HoverParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: module_uri.clone(),
                },
                position: lsp_types::Position {
                    line: 1,
                    character: 22,
                },
            },
            work_done_progress_params: Default::default(),
        })
        .expect("expected MODULE.bazel hover");
    if let lsp_types::HoverContents::Markup(m) = mod_hover.contents {
        assert!(m.value.contains("rules_rust @ 0.75.0"));
        assert!(m.value.contains("0.76.0"));
        assert!(m.value.contains("Yanked"));
    } else {
        panic!("expected markup hover");
    }

    let mod_hints = client
        .send_request::<InlayHintRequest>(lsp_types::InlayHintParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: module_uri.clone(),
            },
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: 0,
                    character: 0,
                },
                end: lsp_types::Position {
                    line: 4,
                    character: 0,
                },
            },
            work_done_progress_params: Default::default(),
        })
        .expect("expected MODULE.bazel inlay hints");
    assert!(mod_hints.iter().any(|h| match &h.label {
        lsp_types::InlayHintLabel::String(s) => s.contains("yanked"),
        lsp_types::InlayHintLabel::LabelParts(_) => false,
    }));

    let mod_actions = client
        .send_request::<CodeActionRequest>(lsp_types::CodeActionParams {
            text_document: lsp_types::TextDocumentIdentifier { uri: module_uri },
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: 1,
                    character: 0,
                },
                end: lsp_types::Position {
                    line: 1,
                    character: 48,
                },
            },
            context: lsp_types::CodeActionContext::default(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("expected MODULE.bazel code actions");
    assert!(mod_actions.iter().any(|a| match a {
        lsp_types::CodeActionOrCommand::CodeAction(ca) => {
            ca.title == "Update \"rules_rust\" to \"0.76.0\""
        }
        lsp_types::CodeActionOrCommand::Command(_) => false,
    }));

    // 18. Blank-file first-edit completion (#250)
    let blank_path = ws.write("blank.bzl", "");
    let blank_uri = url_from_path_buf(blank_path).unwrap();
    client.send_notification::<DidOpenTextDocument>(lsp_types::DidOpenTextDocumentParams {
        text_document: lsp_types::TextDocumentItem {
            uri: blank_uri.clone(),
            language_id: "starlark".to_string(),
            version: 1,
            text: String::new(),
        },
    });
    client.send_notification::<DidChangeTextDocument>(lsp_types::DidChangeTextDocumentParams {
        text_document: lsp_types::VersionedTextDocumentIdentifier {
            uri: blank_uri.clone(),
            version: 2,
        },
        content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
            range: Some(lsp_types::Range {
                start: lsp_types::Position::new(0, 0),
                end: lsp_types::Position::new(0, 0),
            }),
            range_length: None,
            text: "d".to_string(),
        }],
    });
    let blank_comp = client
        .send_request::<Completion>(lsp_types::CompletionParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: blank_uri },
                position: lsp_types::Position::new(0, 1),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        })
        .expect("expected completion on blank file after first edit");
    let blank_labels: Vec<String> = match blank_comp {
        lsp_types::CompletionResponse::Array(items) => items.into_iter().map(|i| i.label).collect(),
        lsp_types::CompletionResponse::List(list) => {
            list.items.into_iter().map(|i| i.label).collect()
        }
    };
    assert!(
        blank_labels.iter().any(|l| l == "def"),
        "expected 'def' in {blank_labels:?}"
    );

    // 19. pesto.gotoBazelRules command (#100)
    let src_path = ws.write("pkg/foo.cc", "int main() { return 0; }\n");
    let build_for_cmd = ws.write(
        "pkg/BUILD.bazel",
        "cc_library(\n    name = \"foo_lib\",\n    srcs = [\"foo.cc\"],\n)\n",
    );
    let src_uri = url_from_path_buf(src_path).unwrap();
    let cmd_res = client
        .send_request::<lsp_types::request::ExecuteCommand>(lsp_types::ExecuteCommandParams {
            command: "pesto.gotoBazelRules".to_string(),
            arguments: vec![serde_json::Value::String(src_uri.to_string())],
            work_done_progress_params: Default::default(),
        })
        .expect("expected executeCommand result");
    let locs: Vec<lsp_types::Location> = serde_json::from_value(cmd_res).unwrap();
    assert_eq!(locs.len(), 1, "{locs:?}");
    assert_eq!(
        crate::convert::path_buf_from_url(&locs[0].uri).unwrap(),
        build_for_cmd
    );
    assert_eq!(locs[0].range.start.line, 0);

    // 20. Graceful shutdown
    let _: () = client.send_request::<Shutdown>(());
    client.send_notification::<Exit>(());
    server_thread.join().unwrap();
}

#[test]
fn test_lsp_bazelrc_and_bazeliskrc_e2e() {
    use lsp_types::request::GotoDefinition;
    use pesto_bazel::bazel_flags::BazelFlag;
    use pesto_bazel::bazel_flags::FlagCatalog;

    let ws = TempWorkspace::new("rc_e2e");
    let ci_contents = "build:ci --keep_going\n";
    let rc_contents = "\
import %workspace%/ci.bazelrc
build --config=ci --test_output=
";
    let isk_contents = "\
USE_BAZEL_VERSION=9.4.0
BAZELISK_VERIFY_SHA256=bad
";
    let ci_path = ws.write("ci.bazelrc", ci_contents);
    let rc_path = ws.write(".bazelrc", rc_contents);
    let isk_path = ws.write(".bazeliskrc", isk_contents);

    let ci_uri = url_from_path_buf(&ci_path).unwrap();
    let rc_uri = url_from_path_buf(&rc_path).unwrap();
    let isk_uri = url_from_path_buf(&isk_path).unwrap();

    let (client_conn, server_conn) = Connection::memory();
    let catalog = FlagCatalog::from_flags(vec![
        BazelFlag {
            name: "keep_going".to_string(),
            has_negative_flag: true,
            documentation: "Keep going after error.".to_string(),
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
            documentation: "Test output mode.".to_string(),
            commands: vec!["build".to_string(), "test".to_string()],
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
            enum_values: vec!["summary".to_string(), "errors".to_string()],
        },
    ]);
    let bazel_cx = BazelContext {
        info: BazelInfo {
            output_base: ws.root.join(".bazel_output_base"),
            release: "release 9.4.0".to_string(),
            starlark_semantics: String::new(),
            workspace: ws.root.clone(),
            workspace_name: None,
        },
        rules: Builtins::default(),
        bzlmod_enabled: true,
        flag_catalog: catalog,
    };
    let config = ServerConfig {
        bcr_network: false,
        analysis_debounce: Duration::from_millis(10),
        bcr_cache_dir: Some(ws.root.join(".bcr_cache")),
        ..Default::default()
    };
    let server =
        Server::new_with_bazel_context(server_conn, config, Arc::new(MockBazelClient), bazel_cx)
            .unwrap();
    let server_thread = thread::spawn(move || {
        server.run().unwrap();
    });

    let mut client = TestClient {
        conn: client_conn,
        next_id: 1,
    };

    client.send_notification::<DidOpenTextDocument>(lsp_types::DidOpenTextDocumentParams {
        text_document: lsp_types::TextDocumentItem {
            uri: ci_uri.clone(),
            language_id: "bazelrc".to_string(),
            version: 1,
            text: ci_contents.to_string(),
        },
    });
    client.send_notification::<DidOpenTextDocument>(lsp_types::DidOpenTextDocumentParams {
        text_document: lsp_types::TextDocumentItem {
            uri: rc_uri.clone(),
            language_id: "bazelrc".to_string(),
            version: 1,
            text: rc_contents.to_string(),
        },
    });
    client.send_notification::<DidOpenTextDocument>(lsp_types::DidOpenTextDocumentParams {
        text_document: lsp_types::TextDocumentItem {
            uri: isk_uri.clone(),
            language_id: "bazeliskrc".to_string(),
            version: 1,
            text: isk_contents.to_string(),
        },
    });

    // send_request consumes intervening notifications, including diagnostics
    // that finish while a completion or hover is running.
    let published = client.diagnostics(&isk_uri);
    assert_eq!(published.version, Some(1));
    assert!(
        published
            .diagnostics
            .iter()
            .any(|d| d.message.contains("64-character")),
        "expected SHA-256 diagnostic for .bazeliskrc: {published:?}"
    );

    // Completion on `--test_output=`
    let comp = client
        .send_request::<Completion>(lsp_types::CompletionParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: rc_uri.clone(),
                },
                position: lsp_types::Position::new(1, 32),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: Some(lsp_types::CompletionContext {
                trigger_kind: lsp_types::CompletionTriggerKind::TRIGGER_CHARACTER,
                trigger_character: Some("=".to_string()),
            }),
        })
        .expect("expected bazelrc completions");
    let items = match comp {
        lsp_types::CompletionResponse::Array(items) => items,
        lsp_types::CompletionResponse::List(list) => list.items,
    };
    assert!(items.iter().any(|i| i.label == "errors"), "{items:?}");

    // Goto-definition on `--config=ci` jumps to `ci.bazelrc`
    let goto = client
        .send_request::<GotoDefinition>(lsp_types::GotoDefinitionParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: rc_uri.clone(),
                },
                position: lsp_types::Position::new(1, 16),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("expected goto-definition response");
    match goto {
        lsp_types::GotoDefinitionResponse::Array(locs) => {
            assert_eq!(locs.len(), 1);
            assert_eq!(locs[0].uri, ci_uri);
            assert_eq!(locs[0].range.start, lsp_types::Position::new(0, 6));
        }
        lsp_types::GotoDefinitionResponse::Link(links) => {
            assert_eq!(links.len(), 1);
            assert_eq!(links[0].target_uri, ci_uri);
        }
        other @ lsp_types::GotoDefinitionResponse::Scalar(_) => {
            panic!("unexpected goto response: {other:?}")
        }
    }

    // Hover on `USE_BAZEL_VERSION` in `.bazeliskrc`
    let hover = client
        .send_request::<HoverRequest>(lsp_types::HoverParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: isk_uri },
                position: lsp_types::Position::new(0, 4),
            },
            work_done_progress_params: Default::default(),
        })
        .expect("expected bazeliskrc hover");
    match hover.contents {
        lsp_types::HoverContents::Markup(m) => assert!(m.value.contains("USE_BAZEL_VERSION")),
        other => panic!("unexpected hover: {other:?}"),
    }

    // Rename `ci` config across `.bazelrc` and `ci.bazelrc`
    let edit = client
        .send_request::<Rename>(lsp_types::RenameParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: rc_uri },
                position: lsp_types::Position::new(1, 16),
            },
            new_name: "release".to_string(),
            work_done_progress_params: Default::default(),
        })
        .expect("expected rename edit");
    #[expect(clippy::mutable_key_type)]
    let changes = edit.changes.expect("expected workspace changes");
    assert_eq!(changes.len(), 2, "{changes:?}");

    let _: () = client.send_request::<Shutdown>(());
    client.send_notification::<Exit>(());
    server_thread.join().unwrap();
}

#[test]
fn test_lsp_external_repo_autofetch_load_and_goto_def() {
    use lsp_types::notification::PublishDiagnostics;
    use lsp_types::request::GotoDefinition;

    struct FetchingMockBazelClient {
        external_dir: PathBuf,
        fetched_load_repo: crossbeam_channel::Sender<()>,
        fetched_target_repo: crossbeam_channel::Sender<()>,
    }

    impl BazelClient for FetchingMockBazelClient {
        fn build_language(&self) -> anyhow::Result<Vec<u8>> {
            Ok(Vec::new())
        }

        fn info(&self) -> anyhow::Result<BazelInfo> {
            Ok(BazelInfo::default())
        }

        fn resolve_repo_from_mapping(
            &self,
            apparent_repo: &str,
            from_repo: &str,
        ) -> anyhow::Result<Option<String>> {
            if from_repo.is_empty() {
                match apparent_repo {
                    "ext_repo" => Ok(Some("ext_repo+".to_string())),
                    "ext_targets" => Ok(Some("ext_targets+".to_string())),
                    _ => Ok(None),
                }
            } else {
                Ok(None)
            }
        }

        fn clear_repo_mappings(&self) {}

        fn null_query_external_repo_targets(&self, _repo: &str) -> anyhow::Result<()> {
            Ok(())
        }

        fn repo_mapping_keys(&self, from_repo: &str) -> anyhow::Result<Vec<String>> {
            if from_repo.is_empty() {
                Ok(vec!["ext_repo".to_string(), "ext_targets".to_string()])
            } else {
                Ok(Vec::new())
            }
        }

        fn query_all_workspace_targets(&self) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }

        fn fetch_repo(&self, repo: &str) -> anyhow::Result<()> {
            if repo == "ext_repo+" {
                let pkg_dir = self.external_dir.join("ext_repo+/pkg");
                fs::create_dir_all(&pkg_dir).unwrap();
                fs::write(pkg_dir.join("defs.bzl"), "MY_VAL = 42\n").unwrap();
                self.fetched_load_repo.send(()).unwrap();
            } else if repo == "ext_targets+" {
                let pkg_dir = self.external_dir.join("ext_targets+/pkg");
                fs::create_dir_all(&pkg_dir).unwrap();
                fs::write(
                    pkg_dir.join("BUILD.bazel"),
                    "genrule(name = \"target\", outs = [\"out\"], cmd = \"\")\n",
                )
                .unwrap();
                self.fetched_target_repo.send(()).unwrap();
            }
            Ok(())
        }

        fn dump_repo_mapping(&self, repo: &str) -> anyhow::Result<HashMap<String, String>> {
            let mut map = HashMap::new();
            if repo.is_empty() {
                map.insert("ext_repo".to_string(), "ext_repo+".to_string());
                map.insert("ext_targets".to_string(), "ext_targets+".to_string());
            }
            Ok(map)
        }

        fn mod_graph(&self) -> anyhow::Result<Vec<u8>> {
            Ok(Vec::new())
        }
    }

    let ws = TempWorkspace::new("ext_autofetch");
    let output_base = ws.root.join(".bazel_output_base");
    let external_dir = output_base.join("external");
    fs::create_dir_all(&external_dir).unwrap();
    ws.write("MODULE.bazel", "module(name = \"test_ws\")\n");

    let main_contents = r#"load("@ext_repo//pkg:defs.bzl", "MY_VAL")

X = MY_VAL
T = "@ext_targets//pkg:target"
"#;
    let main_path = ws.write("main.bzl", main_contents);
    let main_uri = url_from_path_buf(&main_path).unwrap();

    let (fetched_load_repo, load_complete) = crossbeam_channel::unbounded();
    let (fetched_target_repo, target_complete) = crossbeam_channel::unbounded();
    let mock_client = Arc::new(FetchingMockBazelClient {
        external_dir: external_dir.clone(),
        fetched_load_repo,
        fetched_target_repo,
    });
    let bazel_cx = BazelContext {
        info: BazelInfo {
            output_base,
            release: "release 9.4.0".to_string(),
            starlark_semantics: String::new(),
            workspace: ws.root.clone(),
            workspace_name: None,
        },
        rules: Builtins::default(),
        bzlmod_enabled: true,
        flag_catalog: pesto_bazel::bazel_flags::FlagCatalog::empty(),
    };
    let config = ServerConfig {
        bcr_network: false,
        workspace_indexing: false,
        analysis_debounce: Duration::from_millis(10),
        bcr_cache_dir: Some(ws.root.join(".bcr_cache")),
        ..Default::default()
    };

    let (client_conn, server_conn) = Connection::memory();
    let client_for_server = Arc::clone(&mock_client);
    let server =
        Server::new_with_bazel_context(server_conn, config, client_for_server, bazel_cx).unwrap();
    let server_thread = thread::spawn(move || {
        server.run().unwrap();
    });

    let mut client = TestClient {
        conn: client_conn,
        next_id: 1,
    };

    // 1. Opening main.bzl triggers autofetch for `@ext_repo` and clears module-resolution diagnostics.
    client.send_notification::<DidOpenTextDocument>(lsp_types::DidOpenTextDocumentParams {
        text_document: lsp_types::TextDocumentItem {
            uri: main_uri.clone(),
            language_id: "starlark".to_string(),
            version: 1,
            text: main_contents.to_string(),
        },
    });

    load_complete
        .recv_timeout(Duration::from_secs(5))
        .expect("expected ext_repo+ to be auto-fetched");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut resolved_cleanly = false;
    while Instant::now() < deadline && !resolved_cleanly {
        if let Ok(Message::Notification(not)) = client
            .conn
            .receiver
            .recv_timeout(Duration::from_millis(200))
            && not.method == <PublishDiagnostics as lsp_types::notification::Notification>::METHOD
        {
            let params: lsp_types::PublishDiagnosticsParams =
                serde_json::from_value(not.params).unwrap();
            if params.uri == main_uri
                && !params
                    .diagnostics
                    .iter()
                    .any(|d| d.message.contains("Could not resolve module"))
            {
                resolved_cleanly = true;
            }
        }
    }
    assert!(
        resolved_cleanly,
        "expected diagnostics to clear after ext_repo+ auto-fetch"
    );

    // Verify Go to Definition on `MY_VAL` jumps to the fetched file.
    let goto_val = client
        .send_request::<GotoDefinition>(lsp_types::GotoDefinitionParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: main_uri.clone(),
                },
                position: lsp_types::Position::new(2, 6),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("expected goto-definition for MY_VAL");
    let expected_defs_path = external_dir
        .join("ext_repo+/pkg/defs.bzl")
        .canonicalize()
        .unwrap();
    match goto_val {
        lsp_types::GotoDefinitionResponse::Array(locs) => {
            assert_eq!(locs.len(), 1);
            assert_eq!(
                crate::convert::path_buf_from_url(&locs[0].uri)
                    .unwrap()
                    .canonicalize()
                    .unwrap(),
                expected_defs_path
            );
        }
        lsp_types::GotoDefinitionResponse::Link(links) => {
            assert_eq!(links.len(), 1);
            assert_eq!(
                crate::convert::path_buf_from_url(&links[0].target_uri)
                    .unwrap()
                    .canonicalize()
                    .unwrap(),
                expected_defs_path
            );
        }
        other @ lsp_types::GotoDefinitionResponse::Scalar(_) => {
            panic!("unexpected goto response: {other:?}")
        }
    }

    // 2. Go to Definition on `"@ext_targets//pkg:target"` triggers auto-fetch and then resolves.
    let target_params = lsp_types::GotoDefinitionParams {
        text_document_position_params: lsp_types::TextDocumentPositionParams {
            text_document: lsp_types::TextDocumentIdentifier { uri: main_uri },
            position: lsp_types::Position::new(3, 12),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let _ = client.send_request::<GotoDefinition>(target_params.clone());

    target_complete
        .recv_timeout(Duration::from_secs(5))
        .expect("expected ext_targets+ to be auto-fetched from goto-definition");
    let expected_build_path = external_dir
        .join("ext_targets+/pkg/BUILD.bazel")
        .canonicalize()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut resolved_target = false;
    while Instant::now() < deadline && !resolved_target {
        match client.send_request::<GotoDefinition>(target_params.clone()) {
            Some(lsp_types::GotoDefinitionResponse::Array(locs))
                if locs.len() == 1
                    && crate::convert::path_buf_from_url(&locs[0].uri)
                        .unwrap()
                        .canonicalize()
                        .unwrap()
                        == expected_build_path =>
            {
                resolved_target = true;
            }
            Some(lsp_types::GotoDefinitionResponse::Link(links))
                if links.len() == 1
                    && crate::convert::path_buf_from_url(&links[0].target_uri)
                        .unwrap()
                        .canonicalize()
                        .unwrap()
                        == expected_build_path =>
            {
                resolved_target = true;
            }
            _ => thread::sleep(Duration::from_millis(25)),
        }
    }
    assert!(
        resolved_target,
        "expected goto-definition on @ext_targets//pkg:target to resolve after auto-fetch"
    );

    let _: () = client.send_request::<Shutdown>(());
    client.send_notification::<Exit>(());
    server_thread.join().unwrap();
}

#[test]
fn test_virtual_builtin_ctrl_click_and_fallback() {
    use lsp_types::request::GotoDefinition;
    use pesto_bazel::bazel_flags::BazelFlag;
    use pesto_bazel::bazel_flags::FlagCatalog;

    use crate::extensions::VirtualDocument;
    use crate::extensions::VirtualDocumentParams;

    let ws = TempWorkspace::new("virtual_builtins");
    ws.write(
        "MODULE.bazel",
        "bazel_dep(name = \"demo\", version = \"1.0\")\n",
    );
    let bzl_path = ws.write(
        "defs.bzl",
        "rule(implementation = lambda c: None)\nlen([1])\n",
    );
    let rc_path = ws.write(".bazelrc", "build --compilation_mode=opt\n");
    let bzlisk_path = ws.write(".bazeliskrc", "USE_BAZEL_VERSION=9.4.0\n");

    let make_cx = || BazelContext {
        info: BazelInfo {
            workspace: ws.root.clone(),
            ..Default::default()
        },
        rules: Builtins::default(),
        bzlmod_enabled: true,
        flag_catalog: FlagCatalog::from_flags(vec![BazelFlag {
            name: "compilation_mode".to_string(),
            has_negative_flag: false,
            documentation: "Compilation mode.".to_string(),
            commands: vec!["build".to_string()],
            abbreviation: Some("c".to_string()),
            allows_multiple: false,
            effect_tags: vec![],
            metadata_tags: vec![],
            documentation_category: None,
            requires_value: true,
            old_name: None,
            deprecation_warning: None,
            default_value: Some("fastbuild".to_string()),
            option_expansions: vec![],
            type_converter: None,
            enum_values: vec![],
        }]),
    };

    // Case 1: Client supports virtual builtin URIs (VS Code).
    let (client_conn, server_conn) = Connection::memory();
    let config = ServerConfig {
        client: crate::config::ClientFeatures {
            virtual_builtins: true,
            ..Default::default()
        },
        bcr_cache_dir: Some(ws.root.join(".bcr_cache")),
        ..Default::default()
    };
    let server =
        Server::new_with_bazel_context(server_conn, config, Arc::new(MockBazelClient), make_cx())
            .unwrap();
    let server_thread = thread::spawn(move || {
        server.run().unwrap();
    });
    let mut client = TestClient {
        conn: client_conn,
        next_id: 1,
    };

    let bzl_uri = url_from_path_buf(&bzl_path).unwrap();
    let rc_uri = url_from_path_buf(&rc_path).unwrap();
    let bzlisk_uri = url_from_path_buf(&bzlisk_path).unwrap();
    for (uri, lang, text) in [
        (
            &bzl_uri,
            "starlark",
            "rule(implementation = lambda c: None)\nlen([1])\n",
        ),
        (&rc_uri, "bazelrc", "build --compilation_mode=opt\n"),
        (&bzlisk_uri, "bazeliskrc", "USE_BAZEL_VERSION=9.4.0\n"),
    ] {
        client.send_notification::<DidOpenTextDocument>(lsp_types::DidOpenTextDocumentParams {
            text_document: lsp_types::TextDocumentItem {
                uri: uri.clone(),
                language_id: lang.to_string(),
                version: 1,
                text: text.to_string(),
            },
        });
    }

    let check_virtual_def = |client: &mut TestClient,
                             uri: &lsp_types::Uri,
                             line: u32,
                             ch: u32,
                             expected_prefix: &str| {
        let resp = client.send_request::<GotoDefinition>(lsp_types::GotoDefinitionParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: uri.clone() },
                position: lsp_types::Position {
                    line,
                    character: ch,
                },
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        });
        let Some(lsp_types::GotoDefinitionResponse::Array(locs)) = resp else {
            panic!(
                "expected Array response for {}:{line}:{ch}, got {resp:?}",
                uri.as_str()
            );
        };
        assert_eq!(locs.len(), 1);
        assert!(
            locs[0].uri.as_str().starts_with(expected_prefix),
            "expected uri starting with {expected_prefix}, got {}",
            locs[0].uri.as_str()
        );
        locs[0].uri.clone()
    };

    let rule_uri = check_virtual_def(
        &mut client,
        &bzl_uri,
        0,
        2,
        "pesto-builtin://bazel/globals/bzl.bzl",
    );
    let _ = check_virtual_def(
        &mut client,
        &bzl_uri,
        1,
        1,
        "pesto-builtin://bazel/globals/intrinsics.bzl",
    );
    let _ = check_virtual_def(
        &mut client,
        &rc_uri,
        0,
        10,
        "pesto-builtin://bazel/bazelrc/flags/compilation_mode.bazelrc",
    );
    let _ = check_virtual_def(
        &mut client,
        &bzlisk_uri,
        0,
        4,
        "pesto-builtin://bazel/bazeliskrc/options.bazeliskrc",
    );

    let stub = client
        .send_request::<VirtualDocument>(VirtualDocumentParams {
            uri: rule_uri.clone(),
        })
        .expect("expected virtual document content");
    assert!(stub.contains("def rule("));

    // Guarded notifications/requests on virtual URIs do not fail.
    client.send_notification::<DidOpenTextDocument>(lsp_types::DidOpenTextDocumentParams {
        text_document: lsp_types::TextDocumentItem {
            uri: rule_uri.clone(),
            language_id: "starlark".to_string(),
            version: 1,
            text: stub,
        },
    });
    let _ = client.send_request::<DocumentSymbolRequest>(lsp_types::DocumentSymbolParams {
        text_document: lsp_types::TextDocumentIdentifier {
            uri: rule_uri.clone(),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    });
    let _ = client.send_request::<InlayHintRequest>(lsp_types::InlayHintParams {
        text_document: lsp_types::TextDocumentIdentifier {
            uri: rule_uri.clone(),
        },
        range: Default::default(),
        work_done_progress_params: Default::default(),
    });
    let _ = client.send_request::<SemanticTokensFullRequest>(lsp_types::SemanticTokensParams {
        text_document: lsp_types::TextDocumentIdentifier { uri: rule_uri },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    });

    // Verify typeDefinition on a variable of builtin type returns a virtual type stub.
    let typed_path = ws.write("typed.bzl", "s = \"hello\"\ns\n");
    let typed_uri = url_from_path_buf(&typed_path).unwrap();
    client.send_notification::<DidOpenTextDocument>(lsp_types::DidOpenTextDocumentParams {
        text_document: lsp_types::TextDocumentItem {
            uri: typed_uri.clone(),
            language_id: "starlark".to_string(),
            version: 1,
            text: "s = \"hello\"\ns\n".to_string(),
        },
    });
    let td_resp = client.send_request::<lsp_types::request::GotoTypeDefinition>(
        lsp_types::GotoDefinitionParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: typed_uri },
                position: lsp_types::Position {
                    line: 1,
                    character: 0,
                },
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        },
    );
    let Some(lsp_types::GotoDefinitionResponse::Array(td_locs)) = td_resp else {
        panic!("expected Array typeDefinition response, got {td_resp:?}");
    };
    assert_eq!(td_locs.len(), 1);
    assert_eq!(
        td_locs[0].uri.as_str(),
        "pesto-builtin://bazel/types/string.bzl"
    );

    // Verify real builtin.pb stubs parse with zero syntax errors and support navigation & hover.
    for vpath in [
        "globals/bzl.bzl",
        "types/ctx.bzl",
        "types/attr.bzl",
        "providers/DefaultInfo.bzl",
    ] {
        let vuri: lsp_types::Uri = format!("pesto-builtin://bazel/{vpath}").parse().unwrap();
        let content = client
            .send_request::<VirtualDocument>(VirtualDocumentParams { uri: vuri })
            .unwrap_or_else(|| panic!("expected real stub for {vpath}"));
        let mut errs = Vec::new();
        let _ = pesto_syntax::parse_module(&content, &mut |e| errs.push(e));
        assert!(
            errs.is_empty(),
            "real stub `{vpath}` had syntax errors: {errs:?}\n---\n{content}"
        );
    }

    let ctx_uri: lsp_types::Uri = "pesto-builtin://bazel/types/ctx.bzl".parse().unwrap();
    let ctx_content = client
        .send_request::<VirtualDocument>(VirtualDocumentParams {
            uri: ctx_uri.clone(),
        })
        .expect("expected ctx stub");
    let actions_line_idx = ctx_content
        .lines()
        .enumerate()
        .find_map(|(i, line)| line.starts_with("actions: actions").then_some(i))
        .expect("expected `actions: actions` in ctx.bzl stub");
    let actions_char = "actions: ".len() as u32 + 1;
    let _ = check_virtual_def(
        &mut client,
        &ctx_uri,
        actions_line_idx as u32,
        actions_char,
        "pesto-builtin://bazel/types/actions.bzl",
    );
    let hover = client
        .send_request::<HoverRequest>(lsp_types::HoverParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: ctx_uri },
                position: lsp_types::Position {
                    line: actions_line_idx as u32,
                    character: actions_char,
                },
            },
            work_done_progress_params: Default::default(),
        })
        .expect("expected hover inside ctx.bzl stub");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("expected markup hover");
    };
    assert!(markup.value.contains("(type) actions"));

    let _: () = client.send_request::<Shutdown>(());
    client.send_notification::<Exit>(());
    server_thread.join().unwrap();

    // Case 2: Client does NOT support virtual builtin URIs (file fallback).
    let (client_conn2, server_conn2) = Connection::memory();
    let config2 = ServerConfig {
        bcr_cache_dir: Some(ws.root.join(".bcr_cache")),
        ..Default::default()
    };
    let server2 =
        Server::new_with_bazel_context(server_conn2, config2, Arc::new(MockBazelClient), make_cx())
            .unwrap();
    let server_thread2 = thread::spawn(move || {
        server2.run().unwrap();
    });
    let mut client2 = TestClient {
        conn: client_conn2,
        next_id: 1,
    };
    client2.send_notification::<DidOpenTextDocument>(lsp_types::DidOpenTextDocumentParams {
        text_document: lsp_types::TextDocumentItem {
            uri: bzl_uri.clone(),
            language_id: "starlark".to_string(),
            version: 1,
            text: "rule(implementation = lambda c: None)\n".to_string(),
        },
    });
    let fallback_uri = check_virtual_def(&mut client2, &bzl_uri, 0, 2, "file://");
    let fallback_path = crate::convert::path_buf_from_url(&fallback_uri).unwrap();
    assert!(fallback_path.is_file());
    assert!(
        fs::read_to_string(&fallback_path)
            .unwrap()
            .contains("def rule(")
    );

    let _: () = client2.send_request::<Shutdown>(());
    client2.send_notification::<Exit>(());
    server_thread2.join().unwrap();
}

mod lifecycle {
    use serde_json::json;

    use super::*;

    mod scheduling;

    const TIMEOUT: Duration = Duration::from_secs(5);

    fn make_server(ws: &TempWorkspace, lint: bool) -> (TestClient, Server) {
        ws.write("WORKSPACE", "");
        ws.write("BUILD.bazel", "");
        let config = ServerConfig {
            bcr_network: false,
            workspace_indexing: false,
            analysis_debounce: Duration::from_millis(10),
            buildifier_lint: lint,
            buildifier_path: ws.root.join("buildifier").to_string_lossy().to_string(),
            bcr_cache_dir: Some(ws.root.join(".bcr_cache")),
            ..Default::default()
        };
        let (conn, server_conn) = Connection::memory();
        let server = Server::new_with_bazel_context(
            server_conn,
            config,
            Arc::new(MockBazelClient),
            BazelContext {
                info: BazelInfo {
                    workspace: ws.root.clone(),
                    output_base: ws.root.join("out"),
                    ..Default::default()
                },
                rules: Builtins::default(),
                bzlmod_enabled: false,
                flag_catalog: pesto_bazel::bazel_flags::FlagCatalog::empty(),
            },
        )
        .unwrap();
        (TestClient { conn, next_id: 1 }, server)
    }

    fn start(ws: &TempWorkspace, lint: bool) -> (TestClient, thread::JoinHandle<()>) {
        let (client, server) = make_server(ws, lint);
        (client, thread::spawn(move || server.run().unwrap()))
    }

    #[test]
    fn registry_warmup_does_not_change_the_document_generation() {
        use crate::event_loop::Event;
        use crate::event_loop::Task;

        let ws = TempWorkspace::new("registry_revision");
        let (client, mut server) = make_server(&ws, false);
        let uri = url_from_path_buf(ws.write("MODULE.bazel", "")).unwrap();
        client.open(&uri, "bazel_dep(name = 'rules_demo', version = '1.0.0')");
        server.handle_event(Event::Message(
            server.connection.receiver.try_recv().unwrap(),
        ));
        let generation = server.generation;
        loop {
            let task = server
                .task_pool_handle
                .receiver
                .recv_timeout(TIMEOUT)
                .unwrap();
            let done = matches!(task, Task::BcrMetadataLoaded);
            server.handle_event(Event::Task(task));
            if done {
                break;
            }
        }
        assert_eq!(
            server.generation, generation,
            "a metadata lookup must not invalidate an in-flight read of the same version"
        );
    }

    #[test]
    fn registry_requests_are_coalesced_until_the_owner_receives_the_result() {
        use crate::event_loop::Task;

        let ws = TempWorkspace::new("registry_coalescing");
        let (_, server) = make_server(&ws, false);
        let events = &server.task_pool_handle.receiver;
        server.registry.request(vec!["rules_demo".into()], false);
        assert!(matches!(events.try_recv(), Ok(Task::BcrMetadataRequested)));
        server.run_registry_batch();
        for _ in 0..100 {
            server.registry.request(vec!["rules_demo".into()], false);
        }
        assert!(matches!(
            events.recv_timeout(TIMEOUT),
            Ok(Task::BcrMetadataLoaded)
        ));
        assert!(server.registry_batch_finished());
        // A second batch would invalidate the very hover that triggered the
        // cache miss. The next distinct request should start from idle.
        server.registry.request(vec!["other".into()], false);
        assert!(matches!(events.try_recv(), Ok(Task::BcrMetadataRequested)));
    }

    #[test]
    fn bazel_initialization_reuses_the_local_index_and_defers_external_reads() {
        let ws = TempWorkspace::new("index_coalescing");
        let (_, mut server) = make_server(&ws, false);
        server.spawn_workspace_indexing(ws.root.clone(), ws.root.join("unconfigured"));
        let crate::event_loop::Task::WorkspaceFilesIndexed(local) = server
            .task_pool_handle
            .receiver
            .recv_timeout(TIMEOUT)
            .unwrap()
        else {
            panic!("expected local index");
        };
        // Simulate learning the actual output base before the local index
        // result is consumed, then receiving a duplicate configuration.
        let output = ws.root.join("out/external");
        fs::create_dir_all(&output).unwrap();
        server.enable_bzlmod_for_indexing();
        for _ in 0..2 {
            server.spawn_workspace_indexing(ws.root.clone(), output.clone());
        }
        assert!(server.snapshot().workspace_index_pending);
        server.apply_indexed_files(local);
        assert!(
            !server.snapshot().workspace_index_pending,
            "repeated local scan"
        );
        assert!(server.loader.take_mapping_job().is_some());

        // An external refresh after local completion must not put local
        // target rename back into the pending state.
        server.spawn_workspace_indexing(ws.root.clone(), output);
        assert!(!server.snapshot().workspace_index_pending);
    }

    #[test]
    fn external_index_and_stale_local_result_cannot_unblock_target_rename() {
        use crate::event_loop::Task;

        let ws = TempWorkspace::new("index_scope");
        let (_, mut server) = make_server(&ws, false);
        let output = ws.root.join("out/external");
        server.spawn_workspace_indexing(ws.root.clone(), output.clone());
        let Task::WorkspaceFilesIndexed(stale) = server
            .task_pool_handle
            .receiver
            .recv_timeout(TIMEOUT)
            .unwrap()
        else {
            panic!("expected local index");
        };

        // The new local scope contains an unreadable Starlark file.
        let other = TempWorkspace::new("incomplete_index");
        fs::write(other.root.join("invalid.bzl"), [0xff]).unwrap();
        server.enable_bzlmod_for_indexing();
        server.spawn_workspace_indexing(other.root.clone(), output);
        server.apply_indexed_files(stale);
        assert!(server.snapshot().workspace_index_pending);
        let mapping = server.loader.take_mapping_job().unwrap().run();
        assert!(server.loader.apply_mappings(mapping));
        server.start_external_indexing();

        // Deliver both results, in whichever order the workers finish.
        let deadline = Instant::now() + TIMEOUT;
        let mut received = 0;
        while received < 2 {
            if let Task::WorkspaceFilesIndexed(result) = server
                .task_pool_handle
                .receiver
                .recv_deadline(deadline)
                .unwrap()
            {
                server.apply_indexed_files(result);
                assert!(server.snapshot().workspace_index_pending);
                received += 1;
            }
        }
    }

    #[test]
    fn completed_format_requests_are_bounded_until_the_owner_receives_results() {
        use crate::buildifier::FORMAT_QUEUE_CAPACITY;
        use crate::event_loop::Task;

        let ws = TempWorkspace::new("format_backpressure");
        let (client, mut server) = make_server(&ws, false);
        let uri = url_from_path_buf(ws.root.join("unopened.bzl")).unwrap();
        let limit = i32::try_from(FORMAT_QUEUE_CAPACITY + 1).unwrap();
        for id in 0..=limit {
            server.handle_request(
                Request::new(
                    id.into(),
                    "textDocument/formatting".into(),
                    json!({"textDocument":{"uri":uri},"options":{"tabSize":4, "insertSpaces":true}}),
                ),
                false,
            );
            if id < limit {
                // Simulate rapid tool completions before the owner processes
                // any results. The formatter's own channel never fills up.
                while !matches!(
                    server
                        .task_pool_handle
                        .receiver
                        .recv_timeout(TIMEOUT)
                        .unwrap(),
                    Task::ResponseReady(..)
                ) {}
            }
        }
        assert_eq!(server.pending.len(), FORMAT_QUEUE_CAPACITY + 1);
        assert_eq!(
            client.request_error(limit),
            lsp_server::ErrorCode::RequestFailed as i32
        );
    }

    #[test]
    fn queued_cpu_requests_do_not_pin_snapshots() {
        let ws = TempWorkspace::new("queued_cpu_snapshots");
        let (client, mut server) = make_server(&ws, false);
        let (workers, release) = server.task_pool_handle.park_workers();

        // Every ServerSnapshot holds one config reference. While the workers
        // are parked only admitted jobs may retain those snapshots.
        let baseline = Arc::strong_count(&server.config);
        for id in 1..=32 {
            server.handle_request(
                Request::new(id.into(), "workspace/symbol".into(), json!({"query":"x"})),
                false,
            );
        }
        let retained = Arc::strong_count(&server.config) - baseline;
        assert!(
            retained < workers,
            "{retained} bulk snapshots for {workers} workers"
        );
        let uri = url_from_path_buf(ws.root.join("BUILD.bazel")).unwrap();
        server.handle_request(
            Request::new(
                33.into(),
                "textDocument/hover".into(),
                json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 0}}),
            ),
            false,
        );
        assert_eq!(
            Arc::strong_count(&server.config) - baseline,
            retained + 1,
            "hover should get an active slot even with many bulk requests waiting"
        );
        drop(release);

        let handle = thread::spawn(move || server.run().unwrap());
        let deadline = Instant::now() + TIMEOUT;
        let mut responses = std::collections::HashSet::new();
        while responses.len() < 33 {
            if let Message::Response(response) =
                client.conn.receiver.recv_deadline(deadline).unwrap()
            {
                assert!(response.response_result.is_ok(), "{response:?}");
                assert!(responses.insert(response.id));
            }
        }
        stop(client, handle);
    }

    #[test]
    fn request_burst_bounds_pending_work_and_answers_every_id() {
        let ws = TempWorkspace::new("cpu_backpressure");
        let (client, mut server) = make_server(&ws, false);
        // Keep responses in the worker channel, simulating a busy owner.
        for id in 1..=256 {
            server.handle_request(
                Request::new(id.into(), "workspace/symbol".into(), json!({"query":"x"})),
                false,
            );
        }
        assert!(
            server.pending.len() <= 72,
            "{} pending",
            server.pending.len()
        );
        let handle = thread::spawn(move || server.run().unwrap());
        let deadline = Instant::now() + TIMEOUT;
        let mut responses = std::collections::HashSet::new();
        let mut rejected = 0;
        while responses.len() < 256 {
            if let Message::Response(response) =
                client.conn.receiver.recv_deadline(deadline).unwrap()
            {
                if let Err(error) = response.response_result {
                    assert_eq!(error.code, lsp_server::ErrorCode::RequestFailed as i32);
                    rejected += 1;
                }
                assert!(responses.insert(response.id));
            }
        }
        assert!(rejected > 0);
        stop(client, handle);
    }

    #[test]
    fn idle_refresh_runs_after_a_save_during_cooldown() {
        let ws = TempWorkspace::new("trailing_refresh");
        let (client, mut server) = make_server(&ws, false);
        let config = Arc::get_mut(&mut server.config).unwrap();
        config.query_targets = true;
        config.client.work_done_progress = true;
        let now = Instant::now();
        server.simulate_target_refresh_at(now);
        server.refresh_all_workspace_targets();
        assert!(server.waiting_for_target_cooldown());

        // Advance the elapsed time without making the test sleep. There is no
        // subsequent input to wake the event loop until the refresh begins.
        server.simulate_target_refresh_at(now.checked_sub(Duration::from_secs(6)).unwrap());
        let handle = thread::spawn(move || server.run().unwrap());
        let Message::Request(progress) = client.conn.receiver.recv_timeout(TIMEOUT).unwrap() else {
            panic!("expected target refresh progress");
        };
        assert_eq!(progress.params["token"], "RefreshAllWorkspaceTargets");
        stop(client, handle);
    }

    #[test]
    fn dropping_server_cancels_admitted_and_queued_work() {
        let ws = TempWorkspace::new("drop_cancel");
        let (_client, mut server) = make_server(&ws, false);
        let (_, release) = server.task_pool_handle.park_workers();
        for id in 2..=10 {
            server.handle_request(
                Request::new(id.into(), "workspace/symbol".into(), json!({"query":"x"})),
                false,
            );
        }
        let cancellation: Vec<_> = server.pending.values().cloned().collect();
        assert!(cancellation.len() > 1);
        drop(server);
        drop(release);
        assert!(
            cancellation
                .iter()
                .all(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        );
    }

    #[test]
    fn shutdown_with_queued_requests_ignores_late_results() {
        let ws = TempWorkspace::new("queued_shutdown");
        let (client, mut server) = make_server(&ws, false);
        let (_, release) = server.task_pool_handle.park_workers();
        for id in 2..=32 {
            server.handle_request(
                Request::new(id.into(), "workspace/symbol".into(), json!({"query":"x"})),
                false,
            );
        }
        let mut pending = server
            .pending
            .keys()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(pending.len(), 31);
        let handle = thread::spawn(move || server.run().unwrap());
        client
            .conn
            .sender
            .send(Request::new(1.into(), "shutdown".into(), ()).into())
            .unwrap();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let Message::Response(response) = client.conn.receiver.recv_deadline(deadline).unwrap()
            else {
                continue;
            };
            if response.id == 1.into() {
                assert!(response.response_result.unwrap().is_null());
                break;
            }
            assert!(
                pending.remove(&response.id),
                "unexpected response {:?}",
                response.id
            );
            assert_eq!(
                response.response_result.unwrap_err().code,
                lsp_server::ErrorCode::RequestCanceled as i32
            );
        }
        client.send_notification::<Exit>(());
        handle.join().unwrap();
        drop(release);
        assert!(
            pending.is_empty(),
            "{} requests left unanswered",
            pending.len()
        );
    }

    #[test]
    fn cancelling_a_queued_request_frees_capacity_and_allows_id_reuse() {
        let ws = TempWorkspace::new("queued_cancel");
        let (client, mut server) = make_server(&ws, false);
        let (_, release) = server.task_pool_handle.park_workers();
        let symbol =
            |id: i32| Request::new(id.into(), "workspace/symbol".into(), json!({"query":"x"}));
        // Fill all bulk slots. The last accepted request is still in the queue.
        for id in 1..=128 {
            server.handle_request(symbol(id), false);
            if !server.pending.contains_key(&id.into()) {
                break;
            }
        }
        let last = i32::try_from(server.pending.len()).unwrap();
        assert!(last < 128);
        let handle = thread::spawn(move || server.run().unwrap());
        client.notify("$/cancelRequest", json!({"id":last}));
        assert_eq!(
            client.request_error(last),
            lsp_server::ErrorCode::RequestCanceled as i32
        );
        client
            .conn
            .sender
            .send(Message::Request(symbol(last)))
            .unwrap();

        // The owner handles unknown methods immediately. If the replacement
        // were rejected for overload its error would precede this response.
        client
            .conn
            .sender
            .send(Message::Request(Request::new(
                0.into(),
                "test/barrier".into(),
                json!({}),
            )))
            .unwrap();
        let Message::Response(response) = client.conn.receiver.recv_timeout(TIMEOUT).unwrap()
        else {
            panic!("expected response to barrier");
        };
        assert_eq!(response.id, RequestId::from(0));
        drop(release);
        let mut responses = std::collections::HashSet::new();
        let deadline = Instant::now() + TIMEOUT;
        while responses.len() < last as usize {
            if let Message::Response(r) = client.conn.receiver.recv_deadline(deadline).unwrap() {
                assert!(r.response_result.is_ok(), "{r:?}");
                assert!(responses.insert(r.id));
            }
        }
        assert!(responses.contains(&RequestId::from(last)));
        stop(client, handle);
    }

    fn stop(mut client: TestClient, handle: thread::JoinHandle<()>) {
        client.send_request::<Shutdown>(());
        client.send_notification::<Exit>(());
        handle.join().unwrap();
    }

    impl TestClient {
        fn notify(&self, method: &str, params: serde_json::Value) {
            self.conn
                .sender
                .send(Message::Notification(Notification::new(
                    method.into(),
                    params,
                )))
                .unwrap();
        }
        fn open(&self, uri: &lsp_types::Uri, text: &str) {
            self.notify("textDocument/didOpen", json!({"textDocument": {"uri":uri,"version":1,"languageId":"starlark","text":text}}));
        }
        fn edit(&self, uri: &lsp_types::Uri, text: &str, version: i32) {
            self.notify("textDocument/didChange", json!({"textDocument": {"uri":uri,"version":version},"contentChanges":[{"text":text}]}));
        }
        pub(super) fn diagnostics(
            &self,
            uri: &lsp_types::Uri,
        ) -> lsp_types::PublishDiagnosticsParams {
            let deadline = Instant::now() + TIMEOUT;
            loop {
                if let Message::Notification(n) =
                    self.conn.receiver.recv_deadline(deadline).unwrap()
                    && n.method == "textDocument/publishDiagnostics"
                {
                    let p: lsp_types::PublishDiagnosticsParams =
                        serde_json::from_value(n.params).unwrap();
                    if &p.uri == uri {
                        return p;
                    }
                }
            }
        }
        fn format(&self, uri: &lsp_types::Uri) {
            self.format_with_id(uri, 0);
        }

        fn format_with_id(&self, uri: &lsp_types::Uri, id: i32) {
            self.conn.sender.send(Message::Request(Request::new(
                id.into(),
                "textDocument/formatting".into(),
                json!({"textDocument":{"uri":uri},"options":{"tabSize":4, "insertSpaces":true}}),
            ))).unwrap();
        }

        fn response(&self, id: i32) -> lsp_server::Response {
            let deadline = Instant::now() + TIMEOUT;
            loop {
                if let Message::Response(r) = self.conn.receiver.recv_deadline(deadline).unwrap()
                    && r.id == RequestId::from(id)
                {
                    return r;
                }
            }
        }

        fn request_error(&self, id: i32) -> i32 {
            self.response(id).response_result.unwrap_err().code
        }
    }

    #[test]
    fn disabled_index_blocks_target_rename() {
        let ws = TempWorkspace::new("rename_without_index");
        let (client, handle) = start(&ws, false);
        let uri = url_from_path_buf(ws.root.join("BUILD.bazel")).unwrap();
        client.open(&uri, "filegroup(name='lib')\n");
        client.conn.sender.send(Message::Request(Request::new(
            0.into(),
            "textDocument/rename".into(),
            json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 17}, "newName": "other"}),
        ))).unwrap();
        assert_eq!(
            client.request_error(0),
            lsp_server::ErrorCode::RequestFailed as i32
        );
        stop(client, handle);
    }

    #[test]
    fn invalid_params_do_not_kill_the_server() {
        let ws = TempWorkspace::new("bad_params");
        let (client, handle) = start(&ws, false);
        client
            .conn
            .sender
            .send(Message::Request(Request::new(
                0.into(),
                "textDocument/hover".into(),
                json!({}),
            )))
            .unwrap();
        assert_eq!(client.request_error(0), -32602);
        client.notify("textDocument/didChange", json!({}));
        client.notify("custom/unknown", json!({}));
        stop(client, handle);
    }

    #[test]
    fn close_restores_disk_and_removes_deleted_documents() {
        let ws = TempWorkspace::new("close");
        let (mut client, handle) = start(&ws, false);
        let path = ws.write("defs.bzl", "initial = 1\n");
        let uri = url_from_path_buf(&path).unwrap();
        for (text, change_type) in [(Some("def disk_only():\n    pass\n"), 2), (None, 3)] {
            client.open(&uri, "def draft_only():\n    pass\n");
            if let Some(text) = text {
                ws.write("defs.bzl", text);
            } else {
                fs::remove_file(&path).unwrap();
            }
            client.notify(
                "workspace/didChangeWatchedFiles",
                json!({"changes":[{"uri":uri,"type":change_type}]}),
            );
            wait_for_workspace_symbol(&mut client, "draft_only");
            client.notify("textDocument/didClose", json!({"textDocument":{"uri":uri}}));
            let found =
                client.send_request::<WorkspaceSymbolRequest>(lsp_types::WorkspaceSymbolParams {
                    query: "only".into(),
                    ..Default::default()
                });
            let symbols = serde_json::to_value(found).unwrap();
            assert!(!symbols.to_string().contains("draft_only"));
            assert_eq!(symbols.to_string().contains("disk_only"), text.is_some());
        }
        stop(client, handle);
    }

    #[test]
    fn rechecks_open_importers_without_editing_them() {
        let ws = TempWorkspace::new("recheck");
        let (client, handle) = start(&ws, false);
        let defs = url_from_path_buf(ws.write("defs.bzl", "value = 1\n")).unwrap();
        let main = url_from_path_buf(ws.write("main.bzl", "")).unwrap();
        client.open(&defs, "value = 1\n");
        client.open(&main, "load(\"//:defs.bzl\", \"value\")\nresult = value\n");
        assert!(client.diagnostics(&main).diagnostics.is_empty());
        client.edit(&defs, "other = 1\n", 2);
        let error = client.diagnostics(&main);
        assert_eq!(error.version, Some(1));
        assert!(
            error
                .diagnostics
                .iter()
                .any(|d| d.message.contains("value"))
        );
        client.notify(
            "textDocument/didClose",
            json!({"textDocument":{"uri":defs}}),
        );
        assert!(client.diagnostics(&main).diagnostics.is_empty());
        fs::remove_file(ws.root.join("defs.bzl")).unwrap();
        client.notify(
            "workspace/didChangeWatchedFiles",
            json!({"changes":[{"uri":defs,"type":3}]}),
        );
        let deleted = client.diagnostics(&main);
        assert!(
            deleted
                .diagnostics
                .iter()
                .any(|d| d.message.contains("Could not resolve module")),
            "{deleted:?}"
        );
        ws.write("defs.bzl", "value = 3\n");
        client.notify(
            "workspace/didChangeWatchedFiles",
            json!({"changes":[{"uri":defs,"type":1}]}),
        );
        assert!(client.diagnostics(&main).diagnostics.is_empty());
        stop(client, handle);
    }

    #[cfg(unix)]
    fn blocked_tool(ws: &TempWorkspace) {
        use std::os::unix::fs::PermissionsExt;
        // Hold the first invocation until a specific client action has completed.
        let path = ws.write("buildifier", r#"#!/bin/sh
cd "${0%/*}" || exit 1
text=$(cat)
case "$1:$text" in
  -type:*lint_only*) echo 'lint_only = 1' ;;
  *old_marker*|*lint_only*)
    echo "$$" > pid
    touch started
    while [ -e started ] && [ ! -e release ]; do sleep 0.01; done
    if [ "$1" = "-type" ]; then echo 'old_marker = 1'; exit 0; fi
    echo '{"files":[{"warnings":[{"message":"stale","start":{"line":1,"column":1},"end":{"line":1,"column":2}}]}]}'
    ;;
  *) echo '{"files":[{"warnings":[]}]}' ;;
esac
"#);
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(unix)]
    fn wait_started(ws: &TempWorkspace) {
        let deadline = Instant::now() + TIMEOUT;
        while !ws.root.join("started").exists() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    #[cfg(unix)]
    fn unrelated_edits_do_not_cancel_valid_formatting() {
        let ws = TempWorkspace::new("unrelated_edit");
        blocked_tool(&ws);
        let (client, handle) = start(&ws, false);
        let uri = url_from_path_buf(ws.write("defs.bzl", "")).unwrap();
        let other = url_from_path_buf(ws.write("other.bzl", "")).unwrap();
        client.open(&uri, "old_marker=1\n");
        client.format(&uri);
        wait_started(&ws);
        client.open(&other, "other = 1\n");
        // Diagnostics for the unrelated document prove the edit was handled.
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match client.conn.receiver.recv_deadline(deadline).unwrap() {
                Message::Response(r) => panic!("formatter terminated early: {r:?}"),
                Message::Notification(n)
                    if n.method == "textDocument/publishDiagnostics"
                        && n.params["uri"] == json!(other) =>
                {
                    break;
                }
                _ => {}
            }
        }
        ws.write("release", "");
        let edits = client.response(0).response_result.unwrap();
        assert_eq!(edits[0]["newText"], "old_marker = 1\n");
        stop(client, handle);
    }

    #[test]
    #[cfg(unix)]
    fn cancel_while_formatting_does_not_block_an_edit() {
        let ws = TempWorkspace::new("cancel");
        blocked_tool(&ws);
        let (client, handle) = start(&ws, false);
        let uri = url_from_path_buf(ws.write("defs.bzl", "")).unwrap();
        client.open(&uri, "old_marker=1\n");
        client.format(&uri);
        wait_started(&ws);
        client.notify("$/cancelRequest", json!({"id":0}));
        assert_eq!(client.request_error(0), -32800);
        client.edit(&uri, "fresh=2\n", 2);
        while client.diagnostics(&uri).version == Some(1) {}
        stop(client, handle);
        ws.write("release", "");
    }

    #[test]
    #[cfg(unix)]
    fn never_replay_formatting_after_reopening_the_same_version() {
        let ws = TempWorkspace::new("reopen");
        blocked_tool(&ws);
        let (client, handle) = start(&ws, false);
        let uri = url_from_path_buf(ws.write("defs.bzl", "")).unwrap();
        client.open(&uri, "old_marker=1\n");
        client.format(&uri);
        wait_started(&ws);
        client.notify("textDocument/didClose", json!({"textDocument":{"uri":uri}}));
        client.open(&uri, "fresh=2\n");
        // A cancelled tool may finish before or after either publication.
        // Observe all three events without consuming the error while waiting
        // for the diagnostics or unblocking the old formatter by hand.
        let deadline = Instant::now() + TIMEOUT;
        let mut closed = false;
        let mut reopened = false;
        let mut rejected = false;
        while !reopened || !rejected {
            match client.conn.receiver.recv_deadline(deadline).unwrap() {
                Message::Response(r) if r.id == RequestId::from(0) => {
                    assert_eq!(r.response_result.unwrap_err().code, -32801);
                    rejected = true;
                }
                Message::Notification(n) if n.method == "textDocument/publishDiagnostics" => {
                    let p: lsp_types::PublishDiagnosticsParams =
                        serde_json::from_value(n.params).unwrap();
                    if p.uri == uri {
                        if closed {
                            assert_eq!(p.version, Some(1));
                            reopened = true;
                        } else {
                            closed = p.version.is_none();
                        }
                    }
                }
                _ => {}
            }
        }
        assert_buildifier_reaped(&ws);
        stop(client, handle);
    }

    #[test]
    #[cfg(unix)]
    fn stale_lint_never_publishes_as_new_version() {
        let ws = TempWorkspace::new("stale");
        blocked_tool(&ws);
        let (client, handle) = start(&ws, true);
        let uri = url_from_path_buf(ws.write("defs.bzl", "")).unwrap();
        client.open(&uri, "old_marker = 1\n");
        wait_started(&ws);
        client.edit(&uri, "fresh = 2\n", 2);
        assert_buildifier_reaped(&ws);
        let mut result = client.diagnostics(&uri);
        // Version 1 is legitimate only if the result won the race with didChange.
        if result.version == Some(1) {
            result = client.diagnostics(&uri);
        }
        assert_eq!(result.version, Some(2));
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        stop(client, handle);
    }

    #[cfg(unix)]
    fn assert_buildifier_reaped(ws: &TempWorkspace) {
        let pid = fs::read_to_string(ws.root.join("pid")).unwrap();
        let deadline = Instant::now() + TIMEOUT;
        while std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .output()
            .unwrap()
            .status
            .success()
        {
            if Instant::now() >= deadline {
                // Release the fake even when run against a server without supervision.
                ws.write("release", "");
                panic!("Buildifier {} was still running", pid.trim());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_formatter_is_reaped_without_shutting_down() {
        let ws = TempWorkspace::new("reap_formatter");
        blocked_tool(&ws);
        let (client, handle) = start(&ws, false);
        let uri = url_from_path_buf(ws.write("defs.bzl", "")).unwrap();
        client.open(&uri, "old_marker=1\n");
        client.format(&uri);
        wait_started(&ws);
        client.notify("$/cancelRequest", json!({"id":0}));
        assert_eq!(client.request_error(0), -32800);
        assert_buildifier_reaped(&ws);
        stop(client, handle);
    }

    #[cfg(unix)]
    #[test]
    fn blocked_formatter_bounds_the_queue_and_rejects_excess_requests() {
        let ws = TempWorkspace::new("formatter_queue");
        blocked_tool(&ws);
        let (client, handle) = start(&ws, false);
        let uri = url_from_path_buf(ws.write("defs.bzl", "")).unwrap();
        client.open(&uri, "old_marker=1\n");
        client.format(&uri);
        wait_started(&ws);
        for id in 2..=6 {
            client.format_with_id(&uri, id);
        }
        assert_eq!(
            client.request_error(6),
            lsp_server::ErrorCode::RequestFailed as i32
        );
        stop(client, handle);
        assert_buildifier_reaped(&ws);
    }

    #[cfg(unix)]
    #[test]
    fn formatting_succeeds_while_lint_is_blocked() {
        let ws = TempWorkspace::new("lint_and_format");
        blocked_tool(&ws);
        let (client, handle) = start(&ws, true);
        let uri = url_from_path_buf(ws.write("defs.bzl", "")).unwrap();
        client.open(&uri, "lint_only=1\n");
        wait_started(&ws);
        client.format(&uri);
        let edits = client.response(0).response_result.unwrap();
        assert_eq!(edits[0]["newText"], "lint_only = 1\n");
        assert_eq!(edits[0]["range"]["end"], json!({"line":1, "character":0}));
        stop(client, handle);
        assert_buildifier_reaped(&ws);
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_reaps_blocked_linter() {
        let ws = TempWorkspace::new("reap_linter");
        blocked_tool(&ws);
        let (client, handle) = start(&ws, true);
        let uri = url_from_path_buf(ws.write("defs.bzl", "")).unwrap();
        client.open(&uri, "old_marker=1\n");
        wait_started(&ws);
        stop(client, handle);
        assert_buildifier_reaped(&ws);
    }

    #[cfg(unix)]
    #[test]
    fn oversized_formatter_output_is_never_an_edit() {
        use std::os::unix::fs::PermissionsExt;
        let ws = TempWorkspace::new("formatter_output");
        let path = ws.write(
            "buildifier",
            "#!/bin/sh\ncat >/dev/null\ndd if=/dev/zero bs=1048576 count=9\n",
        );
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        let (client, handle) = start(&ws, false);
        let uri = url_from_path_buf(ws.write("defs.bzl", "")).unwrap();
        client.open(&uri, "x=1\n");
        client.format(&uri);
        assert_eq!(
            client.request_error(0),
            lsp_server::ErrorCode::RequestFailed as i32
        );
        stop(client, handle);
    }
}
