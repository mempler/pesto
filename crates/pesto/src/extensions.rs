use lsp_types::TextDocumentIdentifier;
use lsp_types::request::Request;
use serde::Deserialize;
use serde::Serialize;

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ShowSyntaxTreeParams {
    pub text_document: TextDocumentIdentifier,
}

#[derive(Debug)]
pub(crate) enum ShowSyntaxTree {}

impl Request for ShowSyntaxTree {
    type Params = ShowSyntaxTreeParams;
    type Result = String;
    const METHOD: &'static str = "pesto/showSyntaxTree";
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ShowHirParams {
    pub text_document: TextDocumentIdentifier,
}

#[derive(Debug)]
pub(crate) enum ShowHir {}

impl Request for ShowHir {
    type Params = ShowHirParams;
    type Result = String;
    const METHOD: &'static str = "pesto/showHir";
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VirtualDocumentParams {
    pub uri: lsp_types::Uri,
}

#[derive(Debug)]
pub(crate) enum VirtualDocument {}

impl Request for VirtualDocument {
    type Params = VirtualDocumentParams;
    type Result = Option<String>;
    const METHOD: &'static str = "pesto/virtualDocument";
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct TargetParams {
    pub repository: String,
    pub package: Option<String>,
    pub search: String,
    pub offset: usize,
    pub limit: Option<usize>,
}

pub(crate) enum Targets {}
impl Request for Targets {
    type Params = TargetParams;
    type Result = serde_json::Value;
    const METHOD: &'static str = "pesto/targets";
}

pub(crate) enum TargetAtCursor {}
impl Request for TargetAtCursor {
    type Params = lsp_types::TextDocumentPositionParams;
    type Result = Option<serde_json::Value>;
    const METHOD: &'static str = "pesto/targetAtCursor";
}

pub(crate) enum ResolveLabel {}
impl Request for ResolveLabel {
    type Params = lsp_types::TextDocumentPositionParams;
    type Result = serde_json::Value;
    const METHOD: &'static str = "pesto/resolveLabel";
}

pub(crate) enum InferredType {}
impl Request for InferredType {
    type Params = lsp_types::TextDocumentPositionParams;
    type Result = Option<String>;
    const METHOD: &'static str = "pesto/inferredType";
}

pub(crate) enum ExplainType {}
impl Request for ExplainType {
    type Params = lsp_types::TextDocumentPositionParams;
    type Result = Option<serde_json::Value>;
    const METHOD: &'static str = "pesto/explainType";
}
