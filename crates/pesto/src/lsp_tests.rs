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
        let root = base.join(format!("pesto_lsp_test_{}_{}", name, std::process::id()));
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
                    Err(err) => panic!("LSP request {} failed: {:?}", R::METHOD, err),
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
    };
    let mut config = ServerConfig::default();
    config.args.disable_bcr_network = true;
    let server = Server::new_with_bazel_context(
        server_conn,
        config,
        Arc::new(MockBazelClient),
        bazel_cx,
        false,
    )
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
    assert!(edit.changes.is_some_and(|c| c.contains_key(&main_uri)));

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
    assert!(will_rename.changes.is_some_and(|c| !c.is_empty()));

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
