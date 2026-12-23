use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;

use pesto_bazel::APIContext;
use pesto_common::FileId;

use crate::server::Server;

/// Immutable input for a blocking tool. Never hold a Salsa snapshot or a
/// document lock while waiting for an external process.
pub(crate) struct BuildifierInput {
    executable: String,
    path: PathBuf,
    file_type: &'static str,
    pub(crate) contents: String,
}

impl BuildifierInput {
    pub(crate) fn new(server: &Server, file: FileId) -> Option<Self> {
        let documents = server.document_manager.read();
        let doc = documents.get(file)?;
        let file_type = match doc.info.api_context {
            APIContext::Build => "build",
            APIContext::Bzl | APIContext::Scl | APIContext::Prelude => "bzl",
            APIContext::Module => "module",
            APIContext::Workspace => "workspace",
            APIContext::Bazelrc | APIContext::Bazeliskrc => return None,
            _ => "default",
        };
        Some(Self {
            executable: server
                .config
                .args
                .buildifier_path
                .clone()
                .unwrap_or_else(|| "buildifier".into()),
            path: documents.lookup_by_file_id(file),
            file_type,
            contents: doc.contents.clone(),
        })
    }

    pub(crate) fn run(&self, args: &[&str]) -> std::io::Result<Output> {
        let mut child = Command::new(&self.executable)
            .args(args)
            .args(["-type", self.file_type, "-path"])
            .arg(&self.path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(self.contents.as_bytes());
        }
        child.wait_with_output()
    }
}
