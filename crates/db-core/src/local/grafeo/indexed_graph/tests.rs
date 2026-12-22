use super::*;
use crate::local::grafeo::graph_store::GraphStore;

const KEY: &str = "revision_row_key";

fn find(store: &GraphStore, value: &str) -> Vec<NodeId> {
    store.read_open(|graph| {
        graph
            .find_nodes_by_property(KEY, &Value::from(value))
            .unwrap()
    })
}

#[test]
fn a_built_index_follows_created_changed_and_deleted_rows() {
    let store = GraphStore::new(GrafeoDB::new_in_memory());
    // The first lookup builds the index, so every later change has to reach it by its commit.
    assert_eq!(find(&store, "first"), []);
    let create = |value: &str| {
        store
            .write(|graph| graph.create_node_with_props(&["Row"], [(KEY, Value::from(value))]))
            .unwrap()
    };
    let (kept, changed, deleted) = (create("first"), create("first"), create("first"));
    assert_eq!(find(&store, "first"), [kept, changed, deleted]);

    store
        .write(|graph| {
            graph.set_node_property(changed, KEY, Value::from("second"))?;
            graph.delete_node(deleted)
        })
        .unwrap();
    assert_eq!(find(&store, "first"), [kept]);
    assert_eq!(find(&store, "second"), [changed]);
}

#[test]
fn a_commit_with_an_unknown_outcome_rebuilds_the_index() {
    let graph = IndexedGraph::from(GrafeoDB::new_in_memory());
    let value = Value::from("first");
    assert_eq!(graph.find_nodes_by_property(KEY, &value).unwrap(), []);
    let row = graph.commit_indexed(&HashSet::new(), || {
        let row = graph
            .create_node_with_props(&["Row"], [(KEY, value.clone())])
            .unwrap();
        (row, false)
    });
    assert_eq!(graph.find_nodes_by_property(KEY, &value).unwrap(), [row]);
}

#[test]
fn scanned_entries_serve_their_own_file_and_no_other() {
    let directory = tempfile::tempdir().unwrap();
    let create = |name: &str, padding: usize| {
        let path = directory.path().join(name);
        let graph = GrafeoDB::open(&path).unwrap();
        for _ in 0..padding {
            graph.create_node(&["Other"]).unwrap();
        }
        let row = graph
            .create_node_with_props(&["Row"], [(KEY, Value::from("first"))])
            .unwrap();
        graph.close().unwrap();
        (path, row)
    };
    let (path, row) = create("graph.grafeo", 0);
    // As after startup compaction: same rows, another file, other node ids.
    let (replacement, moved_row) = create("replacement.grafeo", 3);
    let open = |file: &Path| {
        let scanned = ScannedEntries::read(&path).unwrap();
        IndexedGraph::with_scanned(GrafeoDB::open(file).unwrap(), Some(scanned))
    };

    let original = open(&path);
    assert!(
        original.entries.read().unwrap().is_some(),
        "scan was not adopted"
    );
    let value = Value::from("first");
    assert_eq!(original.find_nodes_by_property(KEY, &value).unwrap(), [row]);
    drop(original);
    assert_eq!(
        open(&replacement)
            .find_nodes_by_property(KEY, &value)
            .unwrap(),
        [moved_row]
    );
}
