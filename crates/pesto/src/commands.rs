use clap::Args;

pub(crate) mod check;
pub(crate) mod dap;
pub(crate) mod server;

#[derive(Args, Default)]
pub(crate) struct InferenceOptions {
    /// Preview stricter union, optional-value and annotated return diagnostics.
    #[clap(long = "preview_diagnostics")]
    pub(crate) preview_diagnostics: bool,

    /// Infer attributes on a rule implementation function's context parameter (enabled by default).
    #[clap(long = "experimental_infer_ctx_attributes", default_value_t = true)]
    pub(crate) infer_ctx_attributes: bool,

    /// Disable inferring attributes on a rule implementation function's context parameter.
    #[clap(long = "disable_infer_ctx_attributes", default_value_t = false)]
    pub(crate) disable_infer_ctx_attributes: bool,

    /// Use code-flow analysis during typechecking (enabled by default).
    #[clap(long = "experimental_use_code_flow_analysis", default_value_t = true)]
    pub(crate) use_code_flow_analysis: bool,

    /// Disable code-flow analysis during typechecking.
    #[clap(long = "disable_code_flow_analysis", default_value_t = false)]
    pub(crate) disable_code_flow_analysis: bool,
}

impl From<InferenceOptions> for pesto_ide::InferenceOptions {
    fn from(options: InferenceOptions) -> Self {
        // The legacy opt-in flags remain accepted. Both features now default
        // to enabled, and an explicit disable takes precedence.
        Self {
            preview_diagnostics: options.preview_diagnostics,
            infer_ctx_attributes: !options.disable_infer_ctx_attributes,
            use_code_flow_analysis: !options.disable_code_flow_analysis,
            ..Default::default()
        }
    }
}
