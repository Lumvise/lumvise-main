//! Candidate counts prove current lookups do not hydrate a file's retained predecessors.
use super::*;
use crate::local::grafeo::graph_store::{GraphStore, GraphTransaction};
use grafeo::Value;

fn source_node(graph: &GraphTransaction<'_>, selected: Option<bool>) -> crate::Result<NodeId> {
    let mut properties = vec![
        ("project_root", Value::from("/repo")),
        ("path", Value::from("src/main.rs")),
    ];
    if let Some(selected) = selected {
        properties.push(("revision_selected", Value::from(selected)));
    }
    graph.create_node_with_props(&["SemanticElement"], properties)
}

#[test]
fn current_path_candidates_stay_constant_as_retained_history_grows() {
    for history in [0, 10, 100] {
        let store = GraphStore::new(GrafeoDB::new_in_memory());
        let expected = store
            .write(|graph| {
                let current = source_node(graph, Some(true))?;
                let unmanaged = source_node(graph, None)?;
                for _ in 0..history {
                    source_node(graph, Some(false))?;
                }
                Ok([current, unmanaged].into_iter().collect::<BTreeSet<_>>())
            })
            .unwrap();
        store.read_open(|graph| {
            let mut index = ElementPathIndex::default();
            index.rebuild(graph).unwrap();
            assert_eq!(
                index
                    .select("/repo", "src/")
                    .into_iter()
                    .collect::<BTreeSet<_>>(),
                expected,
                "current lookup pulled in {history} historical candidates"
            );
            assert_eq!(index.select_location("/repo", "src/main.rs").len(), 2);
        });
    }
}

#[test]
fn revision_header_paths_keep_navigation_after_body_retirement() {
    let store = GraphStore::new(GrafeoDB::new_in_memory());
    store
        .write(|graph| {
            for _ in 0..10 {
                graph.create_node_with_props(
                    &["SemanticRevisionRow"],
                    [
                        ("revision_project_root", Value::from("/repo")),
                        ("revision_record_path", Value::from("src/main.rs")),
                        ("revision_selected", Value::from(false)),
                    ],
                )?;
            }
            Ok(())
        })
        .unwrap();
    store.read_open(|graph| {
        let mut index = ElementPathIndex::revision_headers();
        index.rebuild(graph).unwrap();
        assert_eq!(index.select("/repo", "src/").len(), 10);
    });
}

#[test]
fn warm_current_index_follows_retirement_and_reselection() {
    let store = GraphStore::new(GrafeoDB::new_in_memory());
    let node = store.write(|graph| source_node(graph, Some(true))).unwrap();
    let mut index = ElementPathIndex::default();
    store.read(|graph| index.rebuild(graph)).unwrap();
    for selected in [false, true, false] {
        store
            .write(|graph| graph.set_node_property(node, "revision_selected", selected.into()))
            .unwrap();
        store.read_open(|graph| index.apply(graph, &HashSet::from([node.0]), &HashSet::new()));
        assert_eq!(index.select("/repo", "src/").len(), usize::from(selected));
        assert_eq!(
            index.select_location("/repo", "src/main.rs").len(),
            usize::from(selected)
        );
    }
}

#[test]
fn removing_one_id_under_a_shared_path_keeps_the_other_in_order() {
    let store = GraphStore::new(GrafeoDB::new_in_memory());
    // The skipped nodes fill the first chunk, so the live ones are read in a second.
    let [far, first, second] = store
        .write(|graph| {
            for _ in 0..BUILD_CHUNK {
                source_node(graph, Some(false))?;
            }
            // "./" is stripped only in the location key: the two maps hold the pair under different keys.
            let at = |path| {
                graph.create_node_with_props(
                    &["SemanticElement"],
                    [
                        ("project_root", Value::from("/repo")),
                        ("path", Value::from(path)),
                    ],
                )
            };
            Ok([at("src/z.rs")?, at("./src/a.rs")?, at("./src/a.rs")?])
        })
        .unwrap();
    let mut index = ElementPathIndex::default();
    store.read_open(|graph| index.rebuild(graph)).unwrap();
    let remove = |index: &mut ElementPathIndex, node: NodeId| {
        store.write(|graph| graph.delete_node(node)).unwrap();
        store.read_open(|graph| index.apply(graph, &HashSet::new(), &HashSet::from([node.0])));
    };
    assert_eq!(index.select("/repo", ""), [first, second, far]);

    remove(&mut index, first);
    assert_eq!(index.select("/repo", ""), [second, far]);
    assert_eq!(index.select_location("/repo", "src/a.rs"), [second]);

    remove(&mut index, second);
    remove(&mut index, far);
    assert!(index.keys.is_empty() && index.locations.is_empty() && index.by_node.is_empty());
}
