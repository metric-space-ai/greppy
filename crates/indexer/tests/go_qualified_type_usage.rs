//! Exercise the Anko-shaped query path through the real parser, resolver and store.
use greppy_indexer::index;
use greppy_store::Store;
use std::fs;

#[test]
fn qualified_go_type_usage_reaches_the_graph_without_guessing_ambiguous_names() {
    let repo = tempfile::tempdir().unwrap();
    fs::create_dir_all(repo.path().join("ast")).unwrap();
    fs::create_dir_all(repo.path().join("vm")).unwrap();
    fs::write(
        repo.path().join("ast/stmt.go"),
        "package ast\ntype VarStmt struct{}\n",
    )
    .unwrap();
    fs::write(
        repo.path().join("vm/vmStmt.go"),
        "package vm\nimport \"example/ast\"\nfunc runSingleStmt(stmt interface{}) {\n switch stmt.(type) {\n case *ast.VarStmt:\n  _ = ast.VarStmt{}\n }\n}\n",
    )
    .unwrap();
    let mut store = Store::open_memory().unwrap();
    index(&mut store, repo.path(), "anko").unwrap();
    let target = store
        .get_node_by_qname("anko", "ast/stmt.go::Class::VarStmt")
        .unwrap()
        .unwrap();
    let caller = store
        .get_node_by_qname("anko", "vm/vmStmt.go::Function::runSingleStmt")
        .unwrap()
        .unwrap();
    assert!(
        store
            .incoming_edges(target.id, Some("USAGE"), 30)
            .unwrap()
            .iter()
            .any(|edge| edge.source_id == caller.id),
        "who-calls must have the indexed type-switch/composite-literal usage"
    );

    // The import tells `ast` from `other`, but not from another `ast`.
    let users = |folder: &str, file: &str| {
        fs::create_dir_all(repo.path().join(folder)).unwrap();
        let source = "package ast\ntype VarStmt struct{}\n";
        fs::write(repo.path().join(folder).join("stmt.go"), source).unwrap();
        let mut store = Store::open_memory().unwrap();
        index(&mut store, repo.path(), "anko").unwrap();
        let name = format!("{file}::Class::VarStmt");
        let target = store.get_node_by_qname("anko", &name).unwrap().unwrap();
        let edges = store.incoming_edges(target.id, Some("USAGE"), 30);
        edges.unwrap().len()
    };
    assert_eq!(users("other", "ast/stmt.go"), 1);
    assert_eq!(users("other", "other/stmt.go"), 0);
    for file in ["ast/stmt.go", "old/ast/stmt.go"] {
        assert_eq!(
            users("old/ast", file),
            0,
            "the existing conservative resolver must not guess among duplicate types"
        );
    }
}
