use starpls_common::Db as _;
use starpls_common::FileId;
use starpls_common::FileInfo;

use crate::document_symbols::document_symbols;
use crate::document_symbols::DocumentSymbol;
use crate::document_symbols::SymbolKind;
use crate::Database;
use crate::Location;

const MAX_WORKSPACE_SYMBOLS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceSymbol {
    pub name: String,
    pub kind: SymbolKind,
    pub container_name: Option<String>,
    pub location: Location,
}

fn collect_symbols(
    file_id: FileId,
    symbols: Vec<DocumentSymbol>,
    container_name: Option<&str>,
    query_lower: &str,
    out: &mut Vec<WorkspaceSymbol>,
) {
    for sym in symbols {
        if out.len() >= MAX_WORKSPACE_SYMBOLS {
            return;
        }
        let matches = query_lower.is_empty() || sym.name.to_lowercase().contains(query_lower);
        let name = sym.name.clone();
        if matches {
            out.push(WorkspaceSymbol {
                name: sym.name,
                kind: sym.kind,
                container_name: container_name.map(str::to_string),
                location: Location {
                    file_id,
                    range: sym.selection_range,
                },
            });
        }
        if let Some(children) = sym.children {
            collect_symbols(file_id, children, Some(&name), query_lower, out);
        }
    }
}

pub(crate) fn workspace_symbols(db: &Database, query: &str) -> Vec<WorkspaceSymbol> {
    let query_lower = query.to_lowercase();
    let file_ids: Vec<FileId> = db.files.iter().map(|entry| *entry.key()).collect();
    let mut results = Vec::new();

    for file_id in file_ids {
        if results.len() >= MAX_WORKSPACE_SYMBOLS {
            break;
        }
        let Some(file) = db.get_file(file_id) else {
            continue;
        };
        if matches!(
            file.info(db),
            Some(FileInfo::Bazel {
                is_external: true,
                ..
            })
        ) {
            continue;
        }
        if let Some(symbols) = document_symbols(db, file_id) {
            collect_symbols(file_id, symbols, None, &query_lower, &mut results);
        }
    }

    results
}

#[cfg(test)]
mod tests {
    use starpls_hir::Fixture;

    use crate::Analysis;

    #[test]
    fn test_workspace_symbols_query() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file(
            &mut analysis.db,
            "//:a.bzl",
            r#"
def build_widget():
    pass

def other_fn():
    pass
"#,
        );
        fixture.add_file(
            &mut analysis.db,
            "//:b.bzl",
            r#"
WIDGET_COUNT = 5
"#,
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);

        let matches = analysis
            .snapshot()
            .workspace_symbols("widget".to_string())
            .unwrap();
        let names: Vec<&str> = matches.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"build_widget"));
        assert!(names.contains(&"WIDGET_COUNT"));
        assert!(!names.contains(&"other_fn"));
    }
}
