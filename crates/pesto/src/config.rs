//! Convert CLI and initialize inputs once. Snapshots only share effective
//! settings. Workspace identity and mutable Bazel state belong to the server.

use std::path::PathBuf;
use std::time::Duration;

use lsp_types::InitializeParams;

use crate::commands::server::ServerCommand;

mod capabilities;
pub(crate) use capabilities::server_capabilities;

pub(crate) struct Startup {
    pub(crate) local_only: bool,
    pub(crate) root: Option<PathBuf>,
    pub(crate) bazel_path: String,
    pub(crate) bazel_startup_args: Vec<String>,
    pub(crate) config: ServerConfig,
}

pub(crate) struct ServerConfig {
    pub(crate) client: ClientFeatures,
    pub(crate) fetch_repositories: bool,
    pub(crate) bcr_network: bool,
    pub(crate) bcr_cache_dir: Option<PathBuf>,
    pub(crate) workspace_indexing: bool,
    pub(crate) query_targets: bool,
    pub(crate) buildifier_path: String,
    pub(crate) buildifier_lint: bool,
    pub(crate) goto_definition_skip_re_exports: bool,
    pub(crate) analysis_debounce: Duration,
    pub(crate) inference: pesto_ide::InferenceOptions,
    pub(crate) stub_paths: Vec<PathBuf>,
}

#[derive(Default)]
pub(crate) struct ClientFeatures {
    pub(crate) document_changes: bool,
    pub(crate) definition_links: bool,
    pub(crate) insert_replace: bool,
    pub(crate) snippets: bool,
    pub(crate) inlay_hint_refresh: bool,
    pub(crate) work_done_progress: bool,
    pub(crate) virtual_builtins: bool,
    pub(crate) workspace_index: bool,
}

impl ClientFeatures {
    fn new(params: &InitializeParams) -> Self {
        let caps = &params.capabilities;
        let workspace = caps.workspace.as_ref();
        let document = caps.text_document.as_ref();
        let completion = document
            .and_then(|d| d.completion.as_ref())
            .and_then(|c| c.completion_item.as_ref());
        // Unrecognized client options are allowed. Each opt-in must be a boolean.
        let enabled = |key: &str| {
            params
                .initialization_options
                .as_ref()
                .and_then(|opts| opts.get(key))
                .and_then(serde_json::Value::as_bool)
                == Some(true)
        };
        Self {
            document_changes: workspace
                .and_then(|w| w.workspace_edit.as_ref())
                .and_then(|edit| edit.document_changes)
                == Some(true),
            definition_links: document
                .and_then(|d| d.definition)
                .and_then(|d| d.link_support)
                == Some(true),
            insert_replace: completion.and_then(|c| c.insert_replace_support) == Some(true),
            snippets: completion.and_then(|c| c.snippet_support) == Some(true),
            inlay_hint_refresh: workspace
                .and_then(|w| w.inlay_hint.as_ref())
                .and_then(|h| h.refresh_support)
                == Some(true),
            work_done_progress: caps.window.as_ref().and_then(|w| w.work_done_progress)
                == Some(true),
            virtual_builtins: enabled("builtinVirtualDocs"),
            workspace_index: enabled("workspaceIndex"),
        }
    }
}

impl Startup {
    pub(crate) fn new(args: ServerCommand, params: InitializeParams) -> Self {
        // A client per folder can advertise the whole workspace. Prefer its
        // explicit root and never select the first of several folders.
        #[allow(deprecated)]
        let root = params
            .root_uri
            .as_ref()
            .and_then(|uri| crate::convert::path_buf_from_url(uri).ok())
            .or_else(|| {
                let [folder] = params.workspace_folders.as_deref()? else {
                    return None;
                };
                crate::convert::path_buf_from_url(&folder.uri).ok()
            });
        Self {
            root,
            local_only: args.local_only,
            bazel_path: args.bazel_path.unwrap_or_else(|| "bazel".into()),
            bazel_startup_args: args.bazel_startup_args,
            config: ServerConfig {
                client: ClientFeatures::new(&params),
                fetch_repositories: !args.local_only && !args.no_fetch,
                bcr_network: !args.local_only && !args.disable_bcr_network,
                bcr_cache_dir: None,
                workspace_indexing: !args.disable_workspace_indexing,
                query_targets: !args.local_only && args.enable_label_completions,
                buildifier_path: args.buildifier_path.unwrap_or_else(|| "buildifier".into()),
                buildifier_lint: args.enable_buildifier_lint,
                goto_definition_skip_re_exports: args.goto_definition_skip_re_exports,
                analysis_debounce: Duration::from_millis(args.analysis_debounce_interval),
                inference: args.inference_options.into(),
                stub_paths: args.stub_paths,
            },
        }
    }
}

#[cfg(test)]
impl Default for ServerConfig {
    fn default() -> Self {
        Startup::new(ServerCommand::default(), InitializeParams::default()).config
    }
}
