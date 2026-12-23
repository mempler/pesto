//! Providers advertised in the initialize response. Keep token indices in sync
//! with the IDE encoder and report the same triggers to every client.

use lsp_types::CallHierarchyServerCapability;
use lsp_types::CodeActionKind;
use lsp_types::CodeActionOptions;
use lsp_types::CodeActionProviderCapability;
use lsp_types::CodeLensOptions;
use lsp_types::CompletionOptions;
use lsp_types::DeclarationCapability;
use lsp_types::DocumentLinkOptions;
use lsp_types::FileOperationFilter;
use lsp_types::FileOperationPattern;
use lsp_types::FileOperationPatternKind;
use lsp_types::FileOperationRegistrationOptions;
use lsp_types::FoldingRangeProviderCapability;
use lsp_types::HoverProviderCapability;
use lsp_types::LinkedEditingRangeServerCapabilities;
use lsp_types::OneOf;
use lsp_types::RenameOptions;
use lsp_types::SelectionRangeProviderCapability;
use lsp_types::SemanticTokenModifier;
use lsp_types::SemanticTokenType;
use lsp_types::SemanticTokensFullOptions;
use lsp_types::SemanticTokensLegend;
use lsp_types::SemanticTokensOptions;
use lsp_types::SemanticTokensServerCapabilities;
use lsp_types::ServerCapabilities;
use lsp_types::SignatureHelpOptions;
use lsp_types::TextDocumentSyncCapability;
use lsp_types::TextDocumentSyncKind;
use lsp_types::TypeDefinitionProviderCapability;

use crate::commands::server::ServerCommand;

const COMPLETION_TRIGGER_CHARACTERS: &[char] = &['.', '"', '\'', '/', ':', '@', '-', '=', '%'];
const SIGNATURE_HELP_TRIGGER_CHARACTERS: &[char] = &['(', ',', ')'];

fn semantic_tokens_legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: vec![
            SemanticTokenType::FUNCTION,
            SemanticTokenType::PARAMETER,
            SemanticTokenType::VARIABLE,
            SemanticTokenType::PROPERTY,
            SemanticTokenType::TYPE,
            SemanticTokenType::MACRO,
            SemanticTokenType::NAMESPACE,
            SemanticTokenType::METHOD,
            SemanticTokenType::KEYWORD,
        ],
        token_modifiers: vec![
            SemanticTokenModifier::DECLARATION,
            SemanticTokenModifier::READONLY,
            SemanticTokenModifier::DEFAULT_LIBRARY,
            SemanticTokenModifier::DEPRECATED,
            SemanticTokenModifier::new("bazelRule"),
        ],
    }
}

fn make_trigger_characters(chars: &[char]) -> Vec<String> {
    chars.iter().map(ToString::to_string).collect()
}

pub(crate) fn server_capabilities(args: &ServerCommand) -> ServerCapabilities {
    ServerCapabilities {
        experimental: Some(
            serde_json::json!({"pestoWorkspaceIndex":true,"pestoTypeExplanation":true}),
        ),
        call_hierarchy_provider: Some(CallHierarchyServerCapability::Simple(true)),
        code_action_provider: Some(CodeActionProviderCapability::Options(CodeActionOptions {
            code_action_kinds: Some(vec![
                CodeActionKind::QUICKFIX,
                CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
            ]),
            ..Default::default()
        })),
        code_lens_provider: (!args.disable_code_lens).then_some(CodeLensOptions {
            resolve_provider: Some(false),
        }),
        completion_provider: Some(CompletionOptions {
            trigger_characters: Some(make_trigger_characters(COMPLETION_TRIGGER_CHARACTERS)),
            ..Default::default()
        }),
        declaration_provider: Some(DeclarationCapability::Simple(true)),
        definition_provider: Some(OneOf::Left(true)),
        document_formatting_provider: Some(OneOf::Left(true)),
        document_highlight_provider: Some(OneOf::Left(true)),
        document_link_provider: Some(DocumentLinkOptions {
            resolve_provider: Some(false),
            work_done_progress_options: Default::default(),
        }),
        document_symbol_provider: Some(OneOf::Left(true)),
        execute_command_provider: Some(lsp_types::ExecuteCommandOptions {
            commands: vec!["pesto.gotoBazelRules".to_string()],
            ..Default::default()
        }),
        folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        inlay_hint_provider: (!args.disable_inlay_hints).then_some(OneOf::Left(true)),
        linked_editing_range_provider: Some(LinkedEditingRangeServerCapabilities::Simple(true)),
        references_provider: Some(OneOf::Left(true)),
        rename_provider: Some(OneOf::Right(RenameOptions {
            prepare_provider: Some(true),
            work_done_progress_options: Default::default(),
        })),
        selection_range_provider: Some(SelectionRangeProviderCapability::Simple(true)),
        semantic_tokens_provider: (!args.disable_semantic_tokens).then_some(
            SemanticTokensServerCapabilities::SemanticTokensOptions(SemanticTokensOptions {
                legend: semantic_tokens_legend(),
                full: Some(SemanticTokensFullOptions::Bool(true)),
                range: Some(true),
                ..Default::default()
            }),
        ),
        signature_help_provider: Some(SignatureHelpOptions {
            trigger_characters: Some(make_trigger_characters(SIGNATURE_HELP_TRIGGER_CHARACTERS)),
            ..Default::default()
        }),
        text_document_sync: Some(TextDocumentSyncCapability::Kind(
            TextDocumentSyncKind::INCREMENTAL,
        )),
        type_definition_provider: Some(TypeDefinitionProviderCapability::Simple(true)),
        workspace: Some(lsp_types::WorkspaceServerCapabilities {
            file_operations: Some(lsp_types::WorkspaceFileOperationsServerCapabilities {
                will_rename: Some(FileOperationRegistrationOptions {
                    filters: vec![FileOperationFilter {
                        scheme: Some("file".to_string()),
                        pattern: FileOperationPattern {
                            glob: "**/*.{bzl,scl}".to_string(),
                            matches: Some(FileOperationPatternKind::File),
                            options: None,
                        },
                    }],
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        workspace_symbol_provider: Some(OneOf::Left(true)),
        ..Default::default()
    }
}

#[test]
fn semantic_token_legend_matches_ide_encoding() {
    use pesto_ide::SemanticTokenType as Kind;
    use pesto_ide::semantic_token_modifier as modifier;
    let legend = semantic_tokens_legend();
    for (kind, name) in [
        (Kind::Function, "function"),
        (Kind::Parameter, "parameter"),
        (Kind::Variable, "variable"),
        (Kind::Property, "property"),
        (Kind::Type, "type"),
        (Kind::Macro, "macro"),
        (Kind::Namespace, "namespace"),
        (Kind::Method, "method"),
        (Kind::Keyword, "keyword"),
    ] {
        assert_eq!(legend.token_types[kind as usize].as_str(), name);
    }
    for (bit, name) in [
        (modifier::DECLARATION, "declaration"),
        (modifier::READONLY, "readonly"),
        (modifier::DEFAULT_LIBRARY, "defaultLibrary"),
        (modifier::DEPRECATED, "deprecated"),
        (modifier::BAZEL_RULE, "bazelRule"),
    ] {
        assert_eq!(
            legend.token_modifiers[bit.trailing_zeros() as usize].as_str(),
            name
        );
    }
}
