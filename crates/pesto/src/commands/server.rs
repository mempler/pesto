use std::path::PathBuf;

use clap::Parser;
use log::info;
use lsp_server::Connection;

use crate::commands::InferenceOptions;
use crate::config::Startup;
use crate::config::server_capabilities;
use crate::get_version;
use crate::server::Server;

#[derive(Parser)]
pub(crate) struct ServerCommand {
    /// Path to the Bazel binary.
    #[clap(long = "bazel_path")]
    pub(crate) bazel_path: Option<String>,

    /// Bazel startup argument, before the command. Repeat once per argument.
    #[clap(long = "bazel_startup_arg", allow_hyphen_values = true)]
    pub(crate) bazel_startup_args: Vec<String>,

    /// Path to the buildifier binary for document formatting.
    #[clap(long = "buildifier_path")]
    pub(crate) buildifier_path: Option<String>,

    /// Enable buildifier lint diagnostics (requires buildifier).
    #[clap(long = "enable_buildifier_lint", default_value_t = false)]
    pub(crate) enable_buildifier_lint: bool,

    /// Disable inlay hints.
    #[clap(long = "disable_inlay_hints", default_value_t = false)]
    pub(crate) disable_inlay_hints: bool,

    /// Disable semantic tokens.
    #[clap(long = "disable_semantic_tokens", default_value_t = false)]
    pub(crate) disable_semantic_tokens: bool,

    /// Disable code lenses for BUILD targets.
    #[clap(long = "disable_code_lens", default_value_t = false)]
    pub(crate) disable_code_lens: bool,

    /// Disable background indexing of workspace Starlark files.
    #[clap(long = "disable_workspace_indexing", default_value_t = false)]
    pub(crate) disable_workspace_indexing: bool,

    /// Disable automatic fetching of missing external repositories.
    #[clap(long = "no_fetch")]
    pub(crate) no_fetch: bool,

    /// Use local files only. Do not start Bazel or request registry data.
    #[clap(long = "local_only")]
    pub(crate) local_only: bool,

    /// Disable network requests to the Bazel Central Registry for MODULE.bazel features.
    #[clap(long = "disable_bcr_network", default_value_t = false)]
    pub(crate) disable_bcr_network: bool,

    /// Enable completions for labels for targets in the current workspace.
    #[clap(
        long = "experimental_enable_label_completions",
        default_value_t = false
    )]
    pub(crate) enable_label_completions: bool,

    #[clap(
        long = "experimental_goto_definition_skip_re_exports",
        default_value_t = false
    )]
    pub(crate) goto_definition_skip_re_exports: bool,

    /// After receiving an edit event, the amount of time in milliseconds
    /// the server will wait for additional events before running analysis
    #[clap(long = "analysis_debounce_interval", default_value_t = 250)]
    pub(crate) analysis_debounce_interval: u64,

    /// Additional Starlark/Python stub files or directories providing builtin definitions.
    #[clap(long = "stub_paths", value_delimiter = ',')]
    pub(crate) stub_paths: Vec<PathBuf>,

    #[command(flatten)]
    pub(crate) inference_options: InferenceOptions,
}

impl Default for ServerCommand {
    fn default() -> Self {
        // Running without a subcommand uses exactly the CLI's server defaults.
        Self::try_parse_from(["pesto"]).expect("valid server defaults")
    }
}

impl ServerCommand {
    pub(crate) fn run(self) -> anyhow::Result<()> {
        info!("pesto, v{}", get_version());

        // Create the transport over stdio.
        let (connection, io_threads) = Connection::stdio();

        let server_capabilities = serde_json::to_value(server_capabilities(&self))?;
        let initialize_params =
            serde_json::from_value(connection.initialize(server_capabilities)?)?;
        let startup = Startup::new(self, initialize_params);
        Server::new(connection, startup)?.run()?;

        // Graceful shutdown.
        info!("connection closed, exiting");
        io_threads.join()?;

        Ok(())
    }
}

#[test]
fn implicit_server_uses_the_same_defaults_as_the_server_subcommand() {
    use clap::Parser;
    let crate::Commands::Server(explicit) = crate::Cli::try_parse_from(["pesto", "server"])
        .unwrap()
        .command
        .unwrap()
    else {
        panic!("expected server command")
    };
    let implicit = ServerCommand::default();
    assert_eq!(explicit.analysis_debounce_interval, 250);
    assert_eq!(
        implicit.analysis_debounce_interval,
        explicit.analysis_debounce_interval
    );
    assert_eq!(
        implicit.inference_options.infer_ctx_attributes,
        explicit.inference_options.infer_ctx_attributes
    );
    assert_eq!(
        implicit.inference_options.use_code_flow_analysis,
        explicit.inference_options.use_code_flow_analysis
    );
}
