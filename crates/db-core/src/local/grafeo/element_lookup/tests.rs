use super::*;

fn indexed_names(names: &[(&str, &str, &str)]) -> SemanticElementIndex {
    let mut index = SemanticElementIndex::default();
    for (ordinal, (root, id, name)) in names.iter().enumerate() {
        let node_id = NodeId::new(ordinal as u64);
        let entry = IndexedSemanticElement::new(node_id, (*root).into(), (*id).into(), name);
        index.insert(entry).unwrap();
    }
    index
}

#[test]
fn candidate_index_preserves_exact_substring_token_and_identifier_ranking() {
    let index = indexed_names(&[
        ("/a", "z", "Run_Task"),
        ("/a", "a", "before_run_task"),
        ("/a", "b", "run"),
        ("/a", "Run_Task:ID", "unrelated"),
        ("/a", "c", "task"),
    ]);
    assert_eq!(
        index.search(Some("/a"), &SemanticElementNameQuery::new(" RUN_TASK "), 4),
        [0, 1, 2, 4].map(NodeId::new)
    );
    assert_eq!(
        index.search(None, &SemanticElementNameQuery::new("run_task"), 10),
        [0, 1, 2, 4, 3].map(NodeId::new)
    );
}

#[test]
fn candidate_index_preserves_short_unicode_punctuation_and_scope_matches() {
    let index = indexed_names(&[
        ("/a", "1", "é"),
        ("/b", "2", "é"),
        ("/a", "3", "__"),
        ("/a", "4", "漢字語"),
        ("/a", "5", "UPPER"),
    ]);
    for (query, expected) in [("é", 0), ("__", 2), ("字語", 3), ("per", 4)] {
        assert_eq!(
            index.search(Some("/a"), &SemanticElementNameQuery::new(query), 10),
            [NodeId::new(expected)]
        );
    }
    assert!(
        index
            .search(None, &SemanticElementNameQuery::new("missing"), 10)
            .is_empty()
    );
    assert!(
        index
            .search(None, &SemanticElementNameQuery::new("é"), 0)
            .is_empty()
    );
}

#[test]
fn substring_index_verifies_false_positive_grams_and_deduplicates_repeated_grams() {
    let index = indexed_names(&[
        ("/a", "1", "abc_bcd_cde"),
        ("/a", "2", "abcde"),
        ("/a", "3", "aaaaaa"),
        ("/a", "4", "ABCDEF"),
    ]);
    assert_eq!(
        index.search(None, &SemanticElementNameQuery::new("abcde"), 10),
        [1, 3].map(NodeId::new)
    );
    assert_eq!(
        index.search(None, &SemanticElementNameQuery::new("aaaa"), 10),
        [NodeId::new(2)]
    );
}

#[test]
fn selective_queries_do_not_score_every_indexed_name() {
    let mut index = indexed_names(&[("/a", "needle", "unique_needlexyz")]);
    for ordinal in 1..10_000 {
        let id = format!("ordinary-{ordinal}");
        let entry = IndexedSemanticElement::new(NodeId::new(ordinal), "/a".into(), id.clone(), &id);
        index.insert(entry).unwrap();
    }
    assert_eq!(
        index.candidate_indices(&SemanticElementNameQuery::new("needlexyz")),
        HashSet::from([0])
    );
}

#[test]
fn rebuild_keeps_inactive_elements_out_and_a_failed_build_is_never_current() {
    let graph = GrafeoDB::new_in_memory();
    let element = |id: &str, name: &str, lifecycle: &str| {
        graph
            .create_node_with_props(
                &["SemanticElement"],
                [
                    ("project_root", Value::from("/a")),
                    ("semantic_element_id", Value::from(id)),
                    ("name", Value::from(name)),
                    ("lifecycle", Value::from(lifecycle)),
                    ("semantic_source_id", Value::from("source")),
                    ("path", Value::from("a.rs")),
                    ("element_kind", Value::from("function")),
                ],
            )
            .unwrap()
    };
    let active = element("1", "parse", "active");
    element("2", "parse_retired", "inactive");
    for ordinal in 0..BUILD_CHUNK {
        element(&format!("filler-{ordinal}"), "filler", "active");
    }
    let search = |lookup: &mut SemanticElementLookup, revision| {
        lookup.select(&graph, revision, Some("/a"), "parse", 10)
    };
    let mut lookup = SemanticElementLookup::default();
    assert_eq!(search(&mut lookup, 1).unwrap(), [active]);

    // Created after the first chunk's worth of nodes, so only a second chunk read finds it.
    let late = element("3", "parse_late", "active");
    assert_eq!(search(&mut lookup, 2).unwrap(), [active, late]);

    graph.close().unwrap();
    assert!(search(&mut lookup, 3).is_err());
    assert!(lookup.index.entries.is_empty());
    // The dropped index's revision must not count as current: revision 2 has to rebuild too.
    assert!(search(&mut lookup, 2).is_err());
}
