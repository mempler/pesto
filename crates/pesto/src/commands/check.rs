use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use annotate_snippets::AnnotationKind;
use annotate_snippets::Group;
use annotate_snippets::Level;
use annotate_snippets::Renderer;
use annotate_snippets::Snippet;
use anyhow::anyhow;
use clap::Args;
use crossbeam_channel::Receiver;
use pesto_bazel::client::BazelCLI;
use pesto_bazel::client::BazelClient;
use pesto_bazel::client::BazelInfo;
use pesto_common::Diagnostic;
use pesto_common::FileId;
use pesto_common::FileInfo;
use pesto_common::Severity;
use pesto_ide::Analysis;
use pesto_ide::Change;
use walkdir::DirEntry;
use walkdir::WalkDir;

use crate::bazel::BazelContext;
use crate::commands::InferenceOptions;
use crate::document;
use crate::document::DefaultFileLoader;
use crate::document::PathInterner;
use crate::event_loop::Task;
use crate::server::BcrModuleRegistry;
use crate::server::load_bazel_builtins;

#[derive(Args, Default)]
pub(crate) struct CheckCommand {
    /// Paths to typecheck.
    pub(crate) paths: Vec<String>,

    /// Path to the Bazel binary.
    #[clap(long = "bazel_path", default_value = "bazel")]
    pub(crate) bazel_path: PathBuf,

    /// Disable automatic fetching of missing external repositories.
    #[clap(long = "no_fetch", default_value_t = false)]
    pub(crate) no_fetch: bool,

    /// Use local files only. Do not start Bazel or request registry data.
    #[clap(long = "local_only")]
    pub(crate) local_only: bool,

    /// Path to the Bazel output base.
    #[clap(long = "output_base")]
    pub(crate) output_base: Option<String>,

    /// Specify patterns of files/directories to ignore.
    #[clap(long = "ignore_pattern")]
    pub(crate) ignore_patterns: Vec<String>,

    /// Additional Starlark/Python stub files or directories providing builtin definitions.
    #[clap(long = "stub_paths", value_delimiter = ',')]
    pub(crate) stub_paths: Vec<PathBuf>,

    #[command(flatten)]
    pub(crate) inference_options: InferenceOptions,
}

impl CheckCommand {
    pub(crate) fn run(self) -> anyhow::Result<()> {
        let bazel_client: Arc<dyn BazelClient> = Arc::new(if self.local_only {
            BazelCLI::local_only()
        } else {
            BazelCLI::new(self.bazel_path)
        });
        let bazel_cx = if self.local_only {
            BazelContext::local(std::env::current_dir()?)?
        } else {
            BazelContext::new(&*bazel_client)
                .map_err(|err| anyhow!("failed to initialize Bazel context: {err}"))?
        };
        let mut builtins = load_bazel_builtins();
        if !self.stub_paths.is_empty() {
            let extra = crate::stubs::load_stub_builtins(&self.stub_paths);
            crate::stubs::merge_builtins(&mut builtins, extra);
        }
        let (fetch_repo_sender, fetch_repo_receiver) = crossbeam_channel::unbounded();
        let interner = Arc::new(PathInterner::default());
        let loader = Arc::new(DefaultFileLoader::new(
            Arc::clone(&bazel_client),
            Arc::clone(&interner),
            bazel_cx.info.workspace.clone(),
            bazel_cx.info.workspace_name.clone(),
            bazel_cx.info.output_base.join("external"),
            fetch_repo_sender,
            bazel_cx.bzlmod_enabled,
        ));

        if self.local_only {
            loader.enable_background_mappings(true);
        }
        let loader_for_analysis = Arc::clone(&loader);
        let mut analysis = Analysis::new(
            loader_for_analysis,
            pesto_ide::InferenceOptions {
                infer_ctx_attributes: !self.inference_options.disable_infer_ctx_attributes,
                use_code_flow_analysis: !self.inference_options.disable_code_flow_analysis,
                ..Default::default()
            },
        );

        analysis.set_builtin_defs(builtins, bazel_cx.rules);
        analysis.set_flag_catalog(bazel_cx.flag_catalog);
        let bcr_client = Arc::new(pesto_bazel::bzlmod::BcrClient::new(
            bazel_cx.info.workspace.clone(),
            false,
        ));
        analysis.set_module_registry(Arc::new(BcrModuleRegistry::new(bcr_client, None)));

        let mut checker = Checker::new(
            analysis,
            bazel_client,
            loader,
            fetch_repo_receiver,
            bazel_cx.bzlmod_enabled,
            self.no_fetch || self.local_only,
            bazel_cx.info,
            interner,
            self.paths,
            self.ignore_patterns,
        )?;
        checker.report_diagnostics()
    }
}

struct FileMetadata {
    path: PathBuf,
    contents: String,
}

struct Checker {
    analysis: Analysis,
    bazel_client: Arc<dyn BazelClient>,
    loader: Arc<DefaultFileLoader>,
    fetch_repo_receiver: Receiver<Task>,
    bzlmod_enabled: bool,
    no_fetch: bool,
    bazel_info: BazelInfo,
    interner: Arc<PathInterner>,
    files: HashMap<FileId, FileMetadata>,
    ignored_files: HashSet<PathBuf>,
}

fn diagnostic_to_message<'a>(diagnostic: &'a Diagnostic, metadata: &'a FileMetadata) -> Group<'a> {
    let start: usize = diagnostic.range.range.start().into();
    let end: usize = diagnostic.range.range.end().into();
    let level = match diagnostic.severity {
        Severity::Info => Level::INFO,
        Severity::Warning => Level::WARNING,
        Severity::Error => Level::ERROR,
    };
    level.primary_title(&diagnostic.message).element(
        Snippet::source(&metadata.contents)
            .path(metadata.path.as_os_str().to_str().unwrap_or(""))
            .fold(true)
            .line_start(1)
            .annotation(AnnotationKind::Primary.span(start..end)),
    )
}

fn is_hidden(entry: &DirEntry) -> bool {
    entry.file_name().to_str().is_some_and(|s| {
        if pesto_bazel::is_bazelrc_file_name(s) || pesto_bazel::is_bazeliskrc_file_name(s) {
            return false;
        }
        // Don't consider lone "." as a hidden entry.
        s.starts_with('.') && s != "."
    })
}

impl Checker {
    #[expect(clippy::too_many_arguments)]
    fn new(
        analysis: Analysis,
        bazel_client: Arc<dyn BazelClient>,
        loader: Arc<DefaultFileLoader>,
        fetch_repo_receiver: Receiver<Task>,
        bzlmod_enabled: bool,
        no_fetch: bool,
        bazel_info: BazelInfo,
        interner: Arc<PathInterner>,
        paths: Vec<String>,
        ignore_patterns: Vec<String>,
    ) -> anyhow::Result<Self> {
        let mut checker = Self {
            analysis,
            bazel_client,
            loader,
            fetch_repo_receiver,
            bzlmod_enabled,
            no_fetch,
            interner,
            bazel_info,
            files: Default::default(),
            ignored_files: Default::default(),
        };
        let mut change = Change::default();

        for path in paths {
            for entry in WalkDir::new(&path).into_iter().filter_entry(|e| {
                !is_hidden(e)
                    && !ignore_patterns
                        .iter()
                        .any(|pat| e.file_name().to_str().is_some_and(|s| s == pat))
            }) {
                let entry = entry?;
                if entry.file_type().is_file() {
                    let is_explicit = entry.path().as_os_str().to_str() == Some(path.as_str());
                    checker.load_file(&mut change, entry.path(), is_explicit)?;
                }
            }
        }

        checker.analysis.apply_change(change);
        Ok(checker)
    }

    fn load_file(
        &mut self,
        change: &mut Change,
        path: &Path,
        is_explicit: bool,
    ) -> anyhow::Result<()> {
        let canonical_path = PathBuf::from(&path).canonicalize()?;
        if self.interner.lookup_by_path_buf(&canonical_path).is_some() {
            return Ok(());
        }

        let ws_root = pesto_bazel::resolve_workspace(&canonical_path)
            .ok()
            .flatten()
            .map_or_else(|| self.bazel_info.workspace.clone(), |(root, _)| root);
        let Some(api_context) = document::api_context_for_workspace_path(&ws_root, &canonical_path)
        else {
            if is_explicit {
                self.ignored_files.insert(path.to_path_buf());
            }
            return Ok(());
        };

        let contents = fs::read_to_string(&canonical_path)?;

        let info = FileInfo {
            api_context,
            is_external: canonical_path.starts_with(&self.bazel_info.output_base),
        };

        let file_id = self.interner.intern_path(canonical_path);
        change.create_file(file_id, info, contents.clone());
        self.files.insert(
            file_id,
            FileMetadata {
                path: path.to_path_buf(),
                contents,
            },
        );

        Ok(())
    }

    fn report_diagnostics_for_file(
        diagnostics: &[Diagnostic],
        metadata: &FileMetadata,
        num_errors: &mut usize,
        num_warnings: &mut usize,
        num_infos: &mut usize,
    ) {
        let renderer = Renderer::styled();
        for diagnostic in diagnostics {
            match diagnostic.severity {
                Severity::Info => *num_infos += 1,
                Severity::Warning => *num_warnings += 1,
                Severity::Error => *num_errors += 1,
            }
            anstream::print!(
                "{}\n\n",
                renderer.render(&[diagnostic_to_message(diagnostic, metadata)])
            );
        }
    }

    // Only discard a pass if fetching dependencies invalidated its results.
    fn collect_diagnostics(&mut self) -> anyhow::Result<Vec<(FileId, Vec<Diagnostic>)>> {
        const MAX_PREFETCH_PASSES: usize = 4;
        let mut fetched_repos = HashSet::new();
        let mut files = self.files.keys().copied().collect::<Vec<_>>();
        files.sort_unstable();
        let mut remaining = if self.no_fetch {
            0
        } else {
            MAX_PREFETCH_PASSES
        };
        loop {
            let snapshot = self.analysis.snapshot();
            let mut diagnostics = Vec::with_capacity(files.len());
            for &file_id in &files {
                diagnostics.push((file_id, snapshot.diagnostics(file_id)?));
            }
            drop(snapshot);
            if remaining == 0 {
                return Ok(diagnostics);
            }

            let mut to_fetch = Vec::new();
            while let Ok(task) = self.fetch_repo_receiver.try_recv() {
                if let Task::FetchExternalRepoRequest(req) = task
                    && fetched_repos.insert(req.repo.clone())
                {
                    to_fetch.push(req.repo);
                }
            }
            if to_fetch.is_empty() {
                return Ok(diagnostics);
            }
            remaining -= 1;
            if self.bzlmod_enabled {
                let _ = self.bazel_client.fetch_repos(&to_fetch);
            } else {
                for repo in &to_fetch {
                    let _ = self.bazel_client.null_query_external_repo_targets(repo);
                }
            }
            self.loader.clear_load_cache();
            self.analysis.invalidate_type_inference();
        }
    }

    fn report_diagnostics(&mut self) -> anyhow::Result<()> {
        let diagnostics = self.collect_diagnostics()?;
        let mut num_errors = 0;
        let mut num_warnings = 0;
        let mut num_infos = 0;

        let mut ignored_files = self.ignored_files.iter().collect::<Vec<_>>();
        ignored_files.sort();

        for path in ignored_files {
            anstream::print!(
                "{}\n\n",
                Renderer::styled().render(&[Group::with_title(Level::WARNING.primary_title(
                    format!("non-Bazel Starlark file {} was ignored", path.display())
                ))])
            );
            num_warnings += 1;
        }

        for (file_id, diagnostics) in diagnostics {
            Self::report_diagnostics_for_file(
                &diagnostics,
                &self.files[&file_id],
                &mut num_errors,
                &mut num_warnings,
                &mut num_infos,
            );
        }

        if num_errors > 0 {
            if num_warnings > 0 {
                anstream::println!(
                    "{}",
                    Renderer::styled().render(&[Group::with_title(Level::ERROR.primary_title(
                        format!("failed with {num_errors} errors and {num_warnings} warnings")
                    ))])
                );
            } else {
                anstream::println!(
                    "{}",
                    Renderer::styled().render(&[Group::with_title(
                        Level::ERROR.primary_title(format!("failed with {num_errors} errors"))
                    )])
                );
            }
            std::process::exit(1);
        }
        if num_warnings > 0 {
            anstream::println!(
                "{}",
                Renderer::styled().render(&[Group::with_title(
                    Level::WARNING.primary_title(format!("passed with {num_warnings} warnings"))
                )])
            );
        }

        Ok(())
    }
}
