use std::path::PathBuf;

use lsp_types::ClientCapabilities;

use crate::commands::server::ServerCommand;

#[derive(Default)]
pub(crate) struct ServerConfig {
    pub(crate) args: ServerCommand,
    pub(crate) caps: ClientCapabilities,
    pub(crate) supports_virtual_builtins: bool,
    pub(crate) supports_workspace_index: bool,
    pub(crate) root: Option<PathBuf>,
    pub(crate) bcr_cache_dir: Option<PathBuf>,
}

macro_rules! try_or_default {
    ($expr:expr) => {
        (|| $expr)().unwrap_or_default()
    };
}

impl ServerConfig {
    pub(crate) fn supports_document_changes(&self) -> bool {
        try_or_default!(
            self.caps
                .workspace
                .as_ref()?
                .workspace_edit
                .as_ref()?
                .document_changes
        )
    }

    pub(crate) fn has_text_document_definition_link_support(&self) -> bool {
        try_or_default!(self.caps.text_document.as_ref()?.definition?.link_support)
    }

    pub(crate) fn has_insert_replace_support(&self) -> bool {
        try_or_default!(
            self.caps
                .text_document
                .as_ref()?
                .completion
                .as_ref()?
                .completion_item
                .as_ref()?
                .insert_replace_support
        )
    }

    pub(crate) fn has_snippet_support(&self) -> bool {
        try_or_default!(
            self.caps
                .text_document
                .as_ref()?
                .completion
                .as_ref()?
                .completion_item
                .as_ref()?
                .snippet_support
        )
    }

    pub(crate) fn has_inlay_hint_refresh_support(&self) -> bool {
        try_or_default!(
            self.caps
                .workspace
                .as_ref()?
                .inlay_hint
                .as_ref()?
                .refresh_support
        )
    }

    pub(crate) fn has_work_done_progress_support(&self) -> bool {
        try_or_default!(self.caps.window.as_ref()?.work_done_progress)
    }
}
