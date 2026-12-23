//! Ranking of `search` over a storage fake with fixed lexical candidates and vector scores.
use lumvise_plugin_sdk::{HostCallTransport, PluginContext, PluginError};
use serde_json::{Value, json};

const ROOT: &str = "/work/demo";

struct Stored {
    /// (name and id, kind, path)
    elements: Vec<(&'static str, &'static str, &'static str)>,
    lexical: Vec<&'static str>,
    /// Content vector hits, best first.
    content: Vec<(&'static str, f64)>,
}

impl Stored {
    fn records(&self, wanted: impl Fn(&str) -> bool) -> Value {
        let records = self.elements.iter().filter(|(name, _, _)| wanted(name));
        json!({"elements": records.map(|(name, kind, path)| json!({
            "project_root": ROOT, "semantic_element_id": name, "semantic_source_id": "source",
            "path": path, "element_kind": kind, "name": name, "parent_element_id": null,
            "content_fingerprint": null, "start_line": 1, "end_line": 9,
            "lifecycle": "active", "metadata": {},
        })).collect::<Vec<_>>()})
    }

    fn search(&mut self, mut request: Value) -> Value {
        request["project_root"] = json!(ROOT);
        super::search(request, &mut PluginContext::for_test(self)).expect("search")
    }
}

impl HostCallTransport for Stored {
    fn host_call(&mut self, capability: &str, input: Value) -> Result<Value, PluginError> {
        if capability == "neural.embed" {
            return Ok(json!({"vectors": [[1.0]], "engine_id": "engine", "model": null}));
        }
        Ok(match input["operation"].as_str().expect("operation") {
            "get_row" => json!({"row": null}),
            "search_element_candidates" => self.records(|name| self.lexical.contains(&name)),
            "elements_by_ids" => {
                let ids = input["semantic_element_ids"].as_array().expect("ids");
                self.records(|name| ids.iter().any(|id| id == name))
            }
            "search_element_name_vectors" => panic!("local projects have no current name vectors"),
            "search_element_text_vectors" => {
                let k = input["k"].as_u64().expect("k") as usize;
                let hits = self.content.iter().take(k);
                json!({"results": hits.map(|(id, score)| json!({"id": id, "score": score})).collect::<Vec<_>>()})
            }
            other => panic!("unexpected storage call {other}"),
        })
    }
}

fn ranking(response: &Value) -> Vec<(&str, f64)> {
    let results = response["results"].as_array().expect("results").iter();
    results
        .map(|result| {
            let score = result["score"].as_f64().expect("score");
            let name = result["element"]["semantic_element_id"].as_str();
            (name.expect("id"), (score * 1000.0).round() / 1000.0)
        })
        .collect()
}

#[test]
fn an_exact_name_leads_the_vector_hits_and_partial_names_fill_up_below_them() {
    let mut stored = Stored {
        elements: vec![
            ("parseTree", "function", "src/a.rs"),
            ("parseTreeNode", "function", "src/a.rs"),
            ("build_ast", "function", "src/b.rs"),
            ("walk", "function", "src/c.rs"),
        ],
        lexical: vec!["parseTreeNode", "parseTree"],
        // One hit is also the exact name, and rounding pushed the other above 1.
        content: vec![("build_ast", 1.000_01), ("walk", 0.5), ("parseTree", 0.4)],
    };
    for query in [" Parse_Tree ", "parse-tree", "parse tree", "PARSETREE"] {
        let response = stored.search(json!({"query": query}));
        assert_eq!(response["mode"], "vector");
        let ranked = ranking(&response);
        assert_eq!(
            ranked[..3],
            [("parseTree", 1.0), ("build_ast", 1.0), ("walk", 0.5)],
            "{query}"
        );
        assert_eq!(ranked.len(), 4, "{query}");
        assert_eq!(ranked[3].0, "parseTreeNode");
        assert!(ranked[3].1 < 0.4, "{query}: {ranked:?}");
    }
    let two = stored.search(json!({"query": "parse_tree", "limit": 2}));
    assert_eq!(ranking(&two), [("parseTree", 1.0), ("build_ast", 1.0)]);
}

#[test]
fn filled_up_names_stay_sorted_below_a_negative_vector_hit() {
    let mut stored = Stored {
        elements: vec![
            ("parse_tree", "function", "src/a.rs"),
            ("walk", "function", "src/c.rs"),
        ],
        lexical: vec!["parse_tree"],
        content: vec![("walk", -0.2)],
    };
    let response = stored.search(json!({"query": "parse"}));
    assert_eq!(ranking(&response), [("walk", -0.2), ("parse_tree", -0.2)]);
}

#[test]
fn test_files_rank_lower_unless_the_query_asks_for_tests() {
    let mut stored = Stored {
        elements: vec![
            ("rs_folder", "function", "crates/a/tests/parser.rs"),
            ("rs_module", "function", "src/query/tests.rs"),
            ("rs_suffix", "function", "src/live_search_tests.rs"),
            ("go_suffix", "function", "pkg/parser_test.go"),
            ("ts_spec", "function", "web/parser.spec.ts"),
            ("source", "function", "src/latest/contests/parser.rs"),
        ],
        lexical: vec![],
        content: vec![
            ("rs_folder", 0.8),
            ("rs_module", 0.8),
            ("rs_suffix", 0.8),
            ("go_suffix", 0.8),
            ("ts_spec", 0.8),
            ("source", 0.79),
        ],
    };
    let plain = stored.search(json!({"query": "the latest parser"}));
    let demoted = ranking(&plain);
    assert_eq!(demoted[0], ("source", 0.79));
    assert!(demoted[1..].iter().all(|(_, score)| *score == 0.744));

    let asked = stored.search(json!({"query": "Tests of the parser"}));
    assert_eq!(ranking(&asked)[5], ("source", 0.79));
}

#[test]
fn a_kind_filter_looks_past_the_better_hits_of_other_kinds() {
    let mut stored = Stored {
        elements: vec![
            ("noise", "file", "src/a.rs"),
            ("wanted", "function", "src/a.rs"),
        ],
        lexical: vec![],
        content: vec![("noise", 0.9); 100],
    };
    stored.content.push(("wanted", 0.3));
    let response = stored.search(json!({"query": "parser", "element_kind": "function"}));
    assert_eq!(ranking(&response), [("wanted", 0.3)]);
}
