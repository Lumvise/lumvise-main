use lumvise_project_indexer::element_search_text;

fn text(source: &str, path: &str, kind: &str, start: usize, end: usize) -> Option<String> {
    let lines: Vec<_> = source.lines().collect();
    element_search_text(&lines, path, kind, "loadGraph_rows", start, end)
}

#[test]
fn search_text_starts_with_the_split_name_and_the_comments_above_the_element() {
    let source = format!(
        "use a;\n/// Reads every row.\n#[inline]\nfn loadGraph_rows() {{\n    {}\n}}\n",
        "é".repeat(700)
    );
    let text = text(&source, "src/a.rs", "function", 4, 6).unwrap();
    let (header, content) = text.split_once('\n').unwrap();
    assert_eq!(header, "load Graph rows (function in src/a.rs)");
    assert!(content.starts_with("/// Reads every row.\n#[inline]\nfn loadGraph_rows() {\n    é"));
    assert_eq!(content.chars().count(), 600);
}

#[test]
fn only_comments_that_belong_to_the_element_are_included() {
    let body = "x".repeat(400);
    let first_content_line = |above: &str, path: &str, kind: &str| {
        let start = above.lines().count() + 1;
        let text = text(&format!("{above}\n{body}"), path, kind, start, start).unwrap();
        text.lines().nth(1).unwrap().to_owned()
    };
    let block = "int a;\n/* Reads\n   every row. */";
    assert_eq!(first_content_line(block, "a.c", "function"), "/* Reads");
    let python = "import a\n# Reads.\n@cached";
    assert_eq!(first_content_line(python, "a.py", "function"), "# Reads.");
    for (above, path, kind) in [
        ("#include <a.h>", "a.c", "function"),
        ("int a; /* unrelated */", "a.c", "function"),
        ("# Parent", "a.md", "heading"),
    ] {
        assert_eq!(first_content_line(above, path, kind), body, "{above}");
    }
}

#[test]
fn small_or_textless_elements_and_stale_lines_have_no_search_text() {
    let source = format!("  {}  \n{}\n", "a".repeat(399), "b".repeat(400));
    assert_eq!(text(&source, "a.rs", "function", 1, 1), None);
    assert!(text(&source, "a.rs", "function", 2, 2).is_some());
    assert_eq!(text(&source, "a.rs", "parameter", 2, 2), None);
    assert_eq!(text(&source, "a.rs", "function", 7, 9), None);
    // A file is described by its start, whatever its indexed lines are.
    assert!(
        text(&source, "a.rs", "file", 2, 2)
            .unwrap()
            .contains("\naaa")
    );
}
