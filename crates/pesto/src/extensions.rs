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
