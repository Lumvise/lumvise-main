//! Owns reusable syntax extraction. Query assets and Tree-sitter types stay private;
//! callers inject TreeSitterProjectParser through ProjectFileParser. Cross-file name
//! resolution and semantic identity assignment belong to subsequent scan stages.

mod captures;
mod html;
mod languages;
mod qualifiers;

use crate::source::invalid;
use crate::{IndexedDefinition, ParseStatus, ParsedFile, ProjectFileParser, ScanError};
pub use html::HtmlSectionText;
use languages::SyntaxLanguage;
use std::collections::BTreeMap;
use std::sync::Arc;
use tree_sitter::{Parser, Query, QueryCursor};

/// Bounds for the blank-line block elements of converted documents (PDF, Office,
/// HTML and similar, after Markdown conversion). Text files without a grammar are
/// indexed as one file element and never split.
/// Example: `TreeSitterProjectParser::default().with_block_settings(settings)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockSettings {
    /// Stops block children after this count; the file element stays complete.
    /// Example: a settings file with 10 000 blocks indexes only the first 50.
    pub max_blocks_per_file: usize,
    /// Files longer than this line count keep only their file element, avoiding
    /// junk children on generated or minified text.
    pub max_file_lines: usize,
}

impl Default for BlockSettings {
    fn default() -> Self {
        Self {
            max_blocks_per_file: 50,
            max_file_lines: 5000,
        }
    }
}

/// Actual parser work, separate from filesystem reads. Example: unchanged scans
/// leave both counters unchanged when this adapter is injected into ProjectIndexer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyntaxParserMetrics {
    /// Language parser/query pairs compiled once for this adapter.
    pub languages_initialized: usize,
    /// Syntax trees built, exactly one per supported textual file invocation.
    pub trees_parsed: usize,
}

/// Cached language parsers and queries, owned by a scan worker rather than globals.
/// Example: `ProjectIndexer::new(source, TreeSitterProjectParser::default())`.
#[derive(Default)]
pub struct TreeSitterProjectParser {
    engines: BTreeMap<SyntaxLanguage, SyntaxEngine>,
    metrics: SyntaxParserMetrics,
    blocks: BlockSettings,
    documents: Arc<crate::DocumentConverter>,
}

impl TreeSitterProjectParser {
    /// Shares document conversion and its lazy PDF models across parser workers.
    /// Example: `parser.with_document_converter(Arc::clone(&converter))`.
    pub fn with_document_converter(mut self, documents: Arc<crate::DocumentConverter>) -> Self {
        self.documents = documents;
        self
    }

    /// Overrides the converted-document block bounds; other fields stay default.
    /// Example: `TreeSitterProjectParser::default().with_block_settings(settings)`.
    pub fn with_block_settings(mut self, blocks: BlockSettings) -> Self {
        self.blocks = blocks;
        self
    }

    /// Reports actual initialization/parse counts. Example: `parser.metrics().trees_parsed`.
    pub fn metrics(&self) -> &SyntaxParserMetrics {
        &self.metrics
    }

    fn parse_document(
        &mut self,
        path: &str,
        document: crate::ConvertedDocument,
    ) -> Result<ParsedFile, ScanError> {
        let mut parsed = self.engine(SyntaxLanguage::Markdown)?.extract(
            path,
            &document.markdown,
            SyntaxLanguage::Markdown,
        )?;
        extend_document_definitions(&document, &self.blocks, &mut parsed.definitions);
        parsed.document = Some(document.provenance);
        self.metrics.trees_parsed += 1;
        Ok(parsed)
    }

    fn engine(&mut self, language: SyntaxLanguage) -> Result<&mut SyntaxEngine, ScanError> {
        match self.engines.entry(language) {
            std::collections::btree_map::Entry::Occupied(entry) => Ok(entry.into_mut()),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let engine = SyntaxEngine::new(language)?;
                self.metrics.languages_initialized += 1;
                Ok(entry.insert(engine))
            }
        }
    }
}

impl ProjectFileParser for TreeSitterProjectParser {
    fn parse(&mut self, path: &str, bytes: &[u8]) -> Result<ParsedFile, ScanError> {
        if SyntaxLanguage::for_path(path).is_none() {
            match self.documents.convert(path, bytes) {
                Ok(Some(document)) => return self.parse_document(path, document),
                Err(error) => {
                    return Ok(ParsedFile {
                        conversion_error: Some(error.to_string()),
                        status: ParseStatus::Unsupported,
                        ..ParsedFile::default()
                    });
                }
                Ok(None) => {}
            }
        }

        let text = match std::str::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => text,
            _ => {
                return Ok(ParsedFile {
                    status: ParseStatus::Binary,
                    ..ParsedFile::default()
                });
            }
        };
        let Some(language) = SyntaxLanguage::for_path(path) else {
            // Text without a grammar stays one file element: splitting it into blank-line
            // blocks turned large proof or data trees into millions of graph elements.
            let status = if text.trim().is_empty() {
                ParseStatus::Unsupported
            } else {
                ParseStatus::PlainText
            };
            return Ok(ParsedFile {
                source: Some(Arc::from(text)),
                status,
                ..ParsedFile::default()
            });
        };
        if !matches!(language, SyntaxLanguage::Markdown | SyntaxLanguage::Html) && is_minified(text)
        {
            return Ok(ParsedFile {
                source: Some(Arc::from(text)),
                status: ParseStatus::Minified,
                ..ParsedFile::default()
            });
        }
        let mut parsed = self.engine(language)?.extract(path, text, language)?;
        if language == SyntaxLanguage::Markdown {
            // A heading in a quote or list item is no outline section and must not end one.
            parsed.definitions.retain(|heading| {
                let before = &text[..heading.span.start];
                before[before.rfind('\n').map_or(0, |line| line + 1)..]
                    .trim()
                    .is_empty()
            });
            crate::documents::extend_sections(text, &mut parsed.definitions);
        }
        self.metrics.trees_parsed += 1;
        Ok(parsed)
    }
}

/// Code at least this large is checked for minification; smaller files cannot
/// flood the graph and may legitimately be one dense line.
const MINIFIED_MIN_BYTES: usize = 1024;
/// GitHub Linguist's minified-file rule: average line length above 110.
const MINIFIED_AVERAGE_LINE_BYTES: usize = 110;

/// Detects bundler/minifier output such as committed Vite chunks, which keep
/// few, very long lines. Prose (Markdown, HTML) is exempt by the caller, so minified
/// pages keep their links.
fn is_minified(text: &str) -> bool {
    text.len() >= MINIFIED_MIN_BYTES
        && text.len() / text.lines().count().max(1) > MINIFIED_AVERAGE_LINE_BYTES
}

fn extend_document_definitions(
    document: &crate::ConvertedDocument,
    settings: &BlockSettings,
    definitions: &mut Vec<IndexedDefinition>,
) {
    let heading_starts: Vec<_> = definitions.iter().map(|item| item.span.start).collect();
    let figures = &document.provenance.figures;
    let figure_spans: Vec<_> = figures.iter().map(|figure| figure.span).collect();
    crate::documents::extend_sections(&document.markdown, definitions);
    // Plain paragraphs and tables are meaningful even when a converter emits no headings.
    definitions.extend(
        text_blocks(&document.markdown, settings)
            .into_iter()
            .filter(|block| {
                !heading_starts.contains(&block.span.start) && !figure_spans.contains(&block.span)
            }),
    );
    for definition in definitions.iter_mut() {
        definition.kind = "markdown_section".into();
    }
    definitions.extend(
        figures
            .iter()
            .map(|figure| document_image_definition(&document.markdown, figure)),
    );
}

fn document_image_definition(source: &str, figure: &crate::DocumentFigure) -> IndexedDefinition {
    block_definition(
        "document_image",
        &figure.caption,
        figure.span.start,
        source[..figure.span.start]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count(),
        figure.span.end,
        source[..figure.span.end].lines().count(),
    )
}

/// Splits any text into blank-line-separated block definitions so every text
/// extension yields content-addressable children, bounded by `settings`.
fn text_blocks(text: &str, settings: &BlockSettings) -> Vec<IndexedDefinition> {
    if text.lines().count() > settings.max_file_lines {
        return Vec::new();
    }
    let mut blocks = Vec::new();
    let mut start: Option<(usize, usize, String)> = None; // (byte, line, name)
    let mut offset = 0usize;
    let mut content_end = 0usize;
    let mut line = 0usize;
    for raw in text.split_inclusive('\n') {
        let trimmed = raw.trim_end_matches('\n');
        if trimmed.trim().is_empty() {
            if let Some((begin, begin_line, name)) = start.take() {
                blocks.push(block_definition(
                    "block",
                    &name,
                    begin,
                    begin_line,
                    content_end,
                    line,
                ));
            }
        } else {
            if start.is_none() {
                let name: String = trimmed.trim().chars().take(80).collect();
                start = Some((offset, line, name));
            }
            content_end = offset + trimmed.len();
        }
        offset += raw.len();
        line += 1;
    }
    if let Some((begin, begin_line, name)) = start.take() {
        blocks.push(block_definition(
            "block",
            &name,
            begin,
            begin_line,
            content_end,
            line,
        ));
    }
    blocks.truncate(settings.max_blocks_per_file);
    blocks
        .into_iter()
        .filter(|block| !block.name.is_empty())
        .collect()
}

fn block_definition(
    kind: &str,
    name: &str,
    start: usize,
    start_line: usize,
    end: usize,
    end_line: usize,
) -> IndexedDefinition {
    IndexedDefinition {
        kind: kind.into(),
        name: name.into(),
        start_line: start_line + 1,
        end_line: end_line.max(start_line + 1),
        span: crate::SourceSpan { start, end },
        implementation_type: None,
        html_fingerprint: None,
    }
}

struct SyntaxEngine {
    parser: Parser,
    query: Query,
    cursor: QueryCursor,
}

/// Returns the visible text and content fingerprint of every `html_section` in HTML source.
/// Nothing is persisted; the caller embeds the text and drops it.
pub fn html_section_texts(source: &str) -> Result<Vec<HtmlSectionText>, ScanError> {
    let mut engine = SyntaxEngine::new(SyntaxLanguage::Html)?;
    let tree = engine
        .parser
        .parse(source, None)
        .ok_or_else(|| invalid("html", "expected completed syntax tree"))?;
    Ok(html::section_texts(&tree, source))
}

impl SyntaxEngine {
    fn new(language: SyntaxLanguage) -> Result<Self, ScanError> {
        let grammar = language.grammar();
        let mut parser = Parser::new();
        parser.set_language(&grammar).map_err(|error| {
            invalid(
                language.name(),
                format!("expected compatible grammar: {error}"),
            )
        })?;
        let query = Query::new(&grammar, language.query()).map_err(|error| {
            invalid(
                language.name(),
                format!("expected valid embedded query: {error}"),
            )
        })?;
        Ok(Self {
            parser,
            query,
            cursor: QueryCursor::new(),
        })
    }

    fn extract(
        &mut self,
        path: &str,
        text: &str,
        language: SyntaxLanguage,
    ) -> Result<ParsedFile, ScanError> {
        let tree = self
            .parser
            .parse(text, None)
            .ok_or_else(|| invalid(path, "expected completed syntax tree"))?;
        let mut parsed = if language == SyntaxLanguage::Html {
            html::extract(&tree, text)
        } else {
            captures::extract(&self.query, &mut self.cursor, &tree, text)
        };
        if self.cursor.did_exceed_match_limit() {
            return Err(invalid(
                path,
                "expected complete query extraction; match limit exceeded",
            ));
        }
        parsed.source = Some(Arc::from(text));
        parsed.status = ParseStatus::Parsed {
            language: language.name().into(),
            has_syntax_errors: tree.root_node().has_error(),
        };
        Ok(parsed)
    }
}
