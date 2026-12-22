use std::path::Path;
use std::path::PathBuf;
#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
use dashmap::DashMap;
use pesto_bazel::APIContext;
use pesto_bazel::Builtins;
#[cfg(test)]
use pesto_common::File;
use pesto_common::FileId;
use pesto_common::FileInfo;
#[cfg(test)]
use pesto_common::LoadItemCandidate;
#[cfg(test)]
use pesto_common::ResolvedPath;
use pesto_syntax::TextRange;
use pesto_syntax::TextSize;
use pesto_test_util::FixtureFile;
use pesto_test_util::FixtureType;
use pesto_test_util::make_test_builtins;
use rustc_hash::FxHashMap;

#[cfg(test)]
use crate::BuiltinDefs;
use crate::Db;
#[cfg(test)]
use crate::GlobalContext;
#[cfg(test)]
use crate::InferenceOptions;

#[cfg(test)]
#[derive(Default)]
#[salsa::db(pesto_common::Jar, crate::Jar)]
pub(crate) struct TestDatabase {
    builtin_defs: Option<BuiltinDefs>,
    storage: salsa::Storage<Self>,
    files: Arc<DashMap<FileId, File>>,
    load_map: Arc<DashMap<String, FileId>>,
    prelude_file: Option<FileId>,
    #[expect(clippy::rc_buffer)]
    all_workspace_targets: Arc<Vec<String>>,
    pub(crate) gcx: Arc<GlobalContext>,
}

#[cfg(test)]
impl TestDatabase {
    pub(crate) fn register_load(&self, path: &str, file_id: FileId) {
        self.load_map.insert(path.to_string(), file_id);
    }
}

#[cfg(test)]
impl salsa::Database for TestDatabase {}

#[cfg(test)]
impl pesto_common::Db for TestDatabase {
    fn create_file(&mut self, file_id: FileId, info: FileInfo, contents: String) -> File {
        let file = File::new(self, file_id, info, contents);
        self.files.insert(file_id, file);
        file
    }

    fn update_file(&mut self, file_id: FileId, contents: String) {
        if let Some(file) = self.files.get(&file_id).map(|file_id| *file_id) {
            file.set_contents(self).to(contents);
        }
    }

    fn load_file(&self, path: &str, _from: FileId) -> anyhow::Result<Option<File>> {
        if let Some(file_id) = self.load_map.get(path).map(|id| *id)
            && let Some(file) = self.files.get(&file_id).map(|f| *f)
        {
            return Ok(Some(file));
        }
        Ok(Some(File::new(
            self,
            FileId(0),
            FileInfo {
                api_context: APIContext::Bzl,
                is_external: false,
            },
            String::new(),
        )))
    }

    fn get_file(&self, file_id: FileId) -> Option<File> {
        self.files.get(&file_id).map(|file| *file)
    }

    fn list_load_candidates(
        &self,
        _path: &str,
        _from: FileId,
    ) -> anyhow::Result<Option<Vec<LoadItemCandidate>>> {
        Ok(None)
    }

    fn resolve_path(&self, _path: &str, _from: FileId) -> anyhow::Result<Option<ResolvedPath>> {
        Ok(None)
    }

    fn resolve_build_file(&self, _file_id: FileId) -> Option<String> {
        None
    }

    fn resolve_file_label(&self, _file_id: FileId) -> Option<String> {
        None
    }

    fn resolve_package_dir(&self, _file_id: FileId) -> Option<PathBuf> {
        None
    }
}

#[cfg(test)]
impl Db for TestDatabase {
    fn set_builtin_defs(&mut self, builtins: Builtins, rules: Builtins) {
        if let Some(defs) = self.builtin_defs {
            defs.set_builtins(self).to(builtins);
            defs.set_rules(self).to(rules);
        } else {
            self.builtin_defs = Some(BuiltinDefs::new(self, builtins, rules));
        }
    }

    fn get_builtin_defs(&self) -> BuiltinDefs {
        self.builtin_defs
            .unwrap_or_else(|| BuiltinDefs::new(self, Builtins::default(), Builtins::default()))
    }

    fn set_bazel_prelude_file(&mut self, file_id: FileId) {
        self.prelude_file = Some(file_id);
    }

    fn get_bazel_prelude_file(&self) -> Option<FileId> {
        self.prelude_file
    }

    fn gcx(&self) -> &GlobalContext {
        &self.gcx
    }

    fn set_all_workspace_targets(&mut self, targets: Vec<String>) {
        self.all_workspace_targets = Arc::new(targets);
    }

    fn get_all_workspace_targets(&self) -> Arc<Vec<String>> {
        Arc::clone(&self.all_workspace_targets)
    }
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestDatabaseBuilder {
    options: InferenceOptions,
    functions: Vec<String>,
    globals: Vec<(String, String)>,
    types: Vec<FixtureType>,
}

#[cfg(test)]
impl TestDatabaseBuilder {
    pub(crate) fn add_function(&mut self, name: impl Into<String>) {
        self.functions.push(name.into());
    }

    pub(crate) fn add_global(&mut self, name: impl Into<String>, ty: impl Into<String>) {
        self.globals.push((name.into(), ty.into()));
    }

    pub(crate) fn add_type(&mut self, ty: FixtureType) {
        self.types.push(ty);
    }

    pub(crate) fn set_inference_options(&mut self, options: InferenceOptions) {
        self.options = options;
    }

    pub(crate) fn build(self) -> TestDatabase {
        let mut db = TestDatabase {
            gcx: Arc::new(GlobalContext::new(self.options)),
            ..Default::default()
        };
        db.set_builtin_defs(
            make_test_builtins(self.functions, self.globals, self.types),
            Builtins::default(),
        );
        db
    }
}

pub struct Fixture {
    pub path_to_file_id: FxHashMap<PathBuf, FileId>,
    pub selected_ranges: Vec<(FileId, TextRange)>,
    pub cursor_pos: Option<(FileId, TextSize)>,
    next_file_id: u32,
}

impl Fixture {
    pub fn new(db: &mut dyn Db) -> Self {
        let fixture = Self {
            path_to_file_id: Default::default(),
            selected_ranges: Default::default(),
            cursor_pos: None,
            next_file_id: 0,
        };

        // Add builtins here as needed for tests.
        // TODO(withered-magic): Make this a little bit nicer.
        let functions = vec!["provider", "rule", "struct"];
        let globals = vec![("attr", "attr")];
        let types = vec![FixtureType::new("attr", vec![], vec!["int", "string"])];
        db.set_builtin_defs(
            make_test_builtins(functions, globals, types),
            Builtins::default(),
        );

        fixture
    }

    /// Provides a convenient way to quickly construct a fixture from a single file, as is commonly
    /// needed by tests.
    pub fn from_single_file(db: &mut dyn Db, contents: &str) -> (Self, FileId) {
        let mut fixture = Self::new(db);
        let file_id = fixture.add_file(db, "main.bzl", contents);
        (fixture, file_id)
    }

    pub fn add_file(&mut self, db: &mut dyn Db, path: impl AsRef<Path>, contents: &str) -> FileId {
        self.add_file_with_options(
            db,
            path,
            contents,
            FileInfo {
                api_context: APIContext::Bzl,
                is_external: false,
            },
        )
    }

    pub fn add_prelude_file(&mut self, db: &mut dyn Db, contents: &str) -> FileId {
        let file_id = self.add_file_with_options(
            db,
            "tools/build_rules/prelude_bazel",
            contents,
            FileInfo {
                api_context: APIContext::Prelude,
                is_external: false,
            },
        );
        db.set_bazel_prelude_file(file_id);
        file_id
    }

    pub fn add_file_with_options(
        &mut self,
        db: &mut dyn Db,
        path: impl AsRef<Path>,
        contents: &str,
        info: FileInfo,
    ) -> FileId {
        let fixture = FixtureFile::parse(contents);
        let file_id = FileId(self.next_file_id);
        self.next_file_id += 1;
        self.path_to_file_id
            .insert(path.as_ref().to_path_buf(), file_id);
        db.create_file(file_id, info, fixture.contents);

        if let Some(cursor_pos) = fixture.cursor_pos {
            assert!(
                self.cursor_pos.is_none(),
                "cannot have more than one cursor_pos"
            );
            self.cursor_pos = Some((file_id, cursor_pos));
        }
        self.selected_ranges.extend(
            fixture
                .selected_ranges
                .into_iter()
                .map(|range| (file_id, range)),
        );

        file_id
    }
}
