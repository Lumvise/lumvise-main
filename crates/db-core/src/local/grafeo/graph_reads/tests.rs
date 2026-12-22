//! Chunked batch reads return the same rows, in id order, as one Grafeo batch.
use super::*;
use crate::local::grafeo::graph_store::GraphStore as LocalGraphStore;
use grafeo::{EdgeId, NodeId, Value};

const CHUNK: usize = 3;

/// Ten nodes chained by nine edges; only some carry `name`/`kind`/`label`.
fn sparse_graph() -> (LocalGraphStore, Vec<NodeId>, Vec<EdgeId>) {
    let graph = LocalGraphStore::new(GrafeoDB::new_in_memory());
    let (nodes, edges) = graph
        .write(|tx| {
            let mut nodes = Vec::new();
            for index in 0..10 {
                let mut properties = Vec::new();
                if index % 2 == 0 {
                    properties.push(("name", Value::from(format!("node-{index}"))));
                }
                if index % 3 == 0 {
                    properties.push(("kind", Value::from(format!("kind-{index}"))));
                }
                nodes.push(tx.create_node_with_props(&["ChunkTest"], properties)?);
            }
            let mut edges = Vec::new();
            for (index, pair) in nodes.windows(2).enumerate() {
                let label =
                    (index % 2 == 0).then(|| ("label", Value::from(format!("edge-{index}"))));
                edges.push(tx.create_edge_with_props(pair[0], pair[1], "NEXT", label)?);
            }
            Ok((nodes, edges))
        })
        .unwrap();
    (graph, nodes, edges)
}

#[test]
fn chunked_batch_reads_match_one_unchunked_batch_across_chunks() {
    let (graph, nodes, edges) = sparse_graph();
    graph.read_open(|database| {
        let snapshot = database.committed_snapshot().unwrap();
        let view = snapshot.view();
        let keys = ["name".into(), "kind".into()];

        let whole = snapshot
            .node_properties_selective_batch(&nodes, &keys, view)
            .unwrap();
        let chunked = read_in_chunks_of(CHUNK, &nodes, |chunk| {
            snapshot.node_properties_selective_batch(chunk, &keys, view)
        })
        .unwrap();
        assert!(
            whole.iter().any(|row| row.is_empty()),
            "fixture has nodes without the keys"
        );
        assert_eq!(chunked, whole);

        let whole = snapshot
            .node_property_batch(&nodes, &"name".into(), view)
            .unwrap();
        let chunked = read_in_chunks_of(CHUNK, &nodes, |chunk| {
            snapshot.node_property_batch(chunk, &"name".into(), view)
        })
        .unwrap();
        assert!(
            whole.iter().any(Option::is_none),
            "fixture has nodes without name"
        );
        assert_eq!(chunked, whole);

        let whole = snapshot
            .edge_properties_selective_batch(&edges, &["label".into()], view)
            .unwrap();
        let chunked = read_in_chunks_of(CHUNK, &edges, |chunk| {
            snapshot.edge_properties_selective_batch(chunk, &["label".into()], view)
        })
        .unwrap();
        assert!(
            whole.iter().any(|row| row.is_empty()),
            "fixture has edges without label"
        );
        assert_eq!(chunked, whole);
    });
}
