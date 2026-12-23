use std::fmt::Debug;
use std::path::PathBuf;

use pesto_bazel::APIContext;
use pesto_syntax::LineIndex;
use pesto_syntax::Module;
use pesto_syntax::ParseTree;
use pesto_syntax::SyntaxNode;
use pesto_syntax::line_index as syntax_line_index;
use pesto_syntax::parse_module;

pub use crate::diagnostics::Diagnostic;
pub use crate::diagnostics::DiagnosticTag;
pub use crate::diagnostics::Diagnostics;
pub use crate::diagnostics::FileRange;
pub use crate::diagnostics::Severity;

mod diagnostics;
mod util;

#[salsa::jar(db = Db)]
pub struct Jar(
    Diagnostics,
    File,
    LineIndexResult,
    Parse,
    parse,
    line_index_query,
);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadItemCandidateKind {
    Directory,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadItemCandidate {
    pub kind: LoadItemCandidateKind,
    pub path: String,
    pub replace_trailing_slash: bool,
}

/// A Key corresponding to an interned file path. Use these instead of `Path`s to refer to files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId(pub u32);

/// A resolved module path that was absent at read time. This allows a
/// subsequent revision to recheck its existence without resolving the label
/// again or scheduling another repository fetch. Keep diagnostics unchanged.
#[derive(Debug)]
pub struct MissingModule {
    pub path: PathBuf,
    message: String,
}

impl MissingModule {
    pub fn load_error(path: PathBuf, error: std::io::Error) -> anyhow::Error {
        if error.kind() != std::io::ErrorKind::NotFound {
            return error.into();
        }
        let message = error.to_string();
        anyhow::Error::new(error).context(Self { path, message })
    }
}

impl std::fmt::Display for MissingModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub enum ResolvedPath {
    Source {
        path: PathBuf,
    },
    BuildTarget {
        build_file: FileId,
        target: String,
        contents: Option<String>,
    },
}

/// The base Salsa database. Supports file-related operations, like getting/setting file contents.
pub trait Db: salsa::DbWithJar<Jar> {
    /// Creates a `File` in the database. This will overwrite the currently active
    /// `File` for the given `FileId`, if it exists.
    fn create_file(&mut self, file_id: FileId, info: FileInfo, contents: String) -> File;

    /// Sets the contents the `File` identified by the given `FileId`. Has no affect
    /// if the file doesn't exist.
    fn update_file(&mut self, file_id: FileId, contents: String);

    /// Loads a file from the filesystem.
    fn load_file(&self, path: &str, from: FileId) -> anyhow::Result<Option<File>>;

    /// Returns the `File` identified by the given `FileId`.
    fn get_file(&self, file_id: FileId) -> Option<File>;

    fn list_load_candidates(
        &self,
        path: &str,
        from: FileId,
    ) -> anyhow::Result<Option<Vec<LoadItemCandidate>>>;

    fn resolve_path(&self, path: &str, from: FileId) -> anyhow::Result<Option<ResolvedPath>>;

    fn resolve_build_file(&self, file_id: FileId) -> Option<String>;

    /// Returns the workspace-relative Bazel label (e.g. `//pkg:file.bzl`) for the given file,
    /// or `None` if it is external or outside the workspace.
    fn resolve_file_label(&self, file_id: FileId) -> Option<String>;

    /// Returns the filesystem directory containing the given file, if known.
    fn resolve_package_dir(&self, file_id: FileId) -> Option<PathBuf>;
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileInfo {
    pub api_context: APIContext,
    pub is_external: bool,
}

#[salsa::input]
pub struct File {
    pub id: FileId,
    pub info: FileInfo,
    #[return_ref]
    pub contents: String,
}

impl File {
    pub fn api_context(&self, db: &dyn Db) -> APIContext {
        self.info(db).api_context
    }

    pub fn is_external(&self, db: &dyn Db) -> bool {
        self.info(db).is_external
    }
}

#[salsa::tracked]
pub struct Parse {
    pub file: File,
    module: ParseTree<Module>,
}

impl Parse {
    pub fn tree(&self, db: &dyn Db) -> Module {
        self.module(db).tree()
    }

    pub fn syntax(&self, db: &dyn Db) -> SyntaxNode {
        self.module(db).syntax()
    }
}

#[allow(clippy::clone_on_copy, unreachable_pub)]
#[salsa::tracked]
pub fn parse(db: &dyn Db, file: File) -> Parse {
    let parse = parse_module(file.contents(db), &mut |err| {
        Diagnostics::push(
            db,
            Diagnostic {
                message: err.message,
                range: FileRange {
                    file_id: file.id(db),
                    range: err.range,
                },
                severity: Severity::Error,
                tags: None,
            },
        );
    });
    Parse::new(db, file, parse)
}

#[salsa::tracked]
struct LineIndexResult {
    #[return_ref]
    pub inner: LineIndex,
}

#[allow(clippy::clone_on_copy)]
#[salsa::tracked]
fn line_index_query(db: &dyn Db, file: File) -> LineIndexResult {
    let line_index = syntax_line_index(file.contents(db));
    LineIndexResult::new(db, line_index)
}

pub fn line_index(db: &dyn Db, file: File) -> &LineIndex {
    line_index_query(db, file).inner(db)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InFile<T: Clone + Debug> {
    pub file: File,
    pub value: T,
}

impl<T: Copy + Debug> Copy for InFile<T> {}
