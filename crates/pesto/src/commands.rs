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
