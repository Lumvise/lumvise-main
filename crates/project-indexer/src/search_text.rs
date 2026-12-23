//! Builds the text that is embedded for one element: its own source, never only its name.

const MIN_CHARS: usize = 400;
const MAX_CHARS: usize = 600;

/// Header line plus the first characters of the element's content, or `None` when the kind
/// has no text of its own or the content is so short that name search finds it.
/// `lines` are the lines of the whole file, so a caller splits a file once for all elements.
/// Example: `element_search_text(&lines, "src/a.rs", "function", "loadGraph", 10, 42)`.
pub fn element_search_text(
    lines: &[&str],
    path: &str,
    kind: &str,
    name: &str,
    start_line: usize,
    end_line: usize,
) -> Option<String> {
    if matches!(
        kind,
        "parameter"
            | "field"
            | "folder"
            | "project"
            | "document_image"
            | "image"
            | "audio"
            | "video"
    ) {
        return None;
    }
    // The file may have shrunk since it was indexed.
    let end = end_line.min(lines.len());
    let start = match kind {
        "file" => 0,
        // In markup the line above belongs to the previous section.
        "heading" | "markdown_section" | "html_section" | "html_chrome" => {
            start_line.saturating_sub(1)
        }
        _ => leading_comment_start(lines, path, start_line.saturating_sub(1).min(end)),
    };
    let content = lines.get(start..end)?.join("\n");
    let content = content.trim();
    content.chars().nth(MIN_CHARS - 1)?;
    let shown: String = content.chars().take(MAX_CHARS).collect();
    Some(format!("{} ({kind} in {path})\n{shown}", split_name(name)))
}

/// First line of the comments, attributes and decorators directly above `start`.
fn leading_comment_start(lines: &[&str], path: &str, start: usize) -> usize {
    // A leading `#` is a comment only here; in C it starts an `#include`.
    let hash_comments = path.ends_with(".py") || path.ends_with(".pyi") || path.ends_with(".sh");
    let mut first = start;
    while first > 0 {
        let line = lines[first - 1].trim();
        if line.starts_with("//")
            || line.starts_with("#[")
            || line.starts_with('@')
            || (hash_comments && line.starts_with('#'))
            || (line.starts_with("/*") && line.ends_with("*/"))
        {
            first -= 1;
        } else if line.ends_with("*/") && !line.contains("/*") {
            match lines[..first - 1]
                .iter()
                .rposition(|line| line.contains("/*"))
            {
                Some(open) if lines[open].trim().starts_with("/*") => first = open,
                _ => break,
            }
        } else {
            break;
        }
    }
    first
}

/// `loadGraph_rows` becomes `load Graph rows`, so the words of a name are embedded.
fn split_name(name: &str) -> String {
    let mut split = String::with_capacity(name.len() + 8);
    let mut after_lowercase = false;
    for character in name.chars() {
        if after_lowercase && character.is_uppercase() {
            split.push(' ');
        }
        after_lowercase = character.is_lowercase();
        split.push(match character {
            '_' | '/' | '-' => ' ',
            other => other,
        });
    }
    split
}
