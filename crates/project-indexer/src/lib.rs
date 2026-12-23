//! Owns source scanning and reusable parsed-file state for the MCP project provider.
//! Callers use `ProjectIndexer::prepare` and acknowledge successful publication with
//! `ProjectIndexer::commit`. Source/parser adapters implement the crate-root traits;
//! cached state, delta planning and invalidation remain private. No database backend
//! or authoritative semantic state belongs here.
//! Production adapters use `ProjectIndexingSession::update` to serialize publication
//! with cache acknowledgment, including across caller cancellation.

mod batch_pages;
mod documents;
mod filesystem;
mod fingerprints;
mod parallel_parser;
mod parser;
mod projection;
mod references;
mod scan;
mod search_text;
mod session;
mod source;

pub use batch_pages::{SemanticIndexPage, SemanticIndexPages};
pub use documents::{
    ConvertedDocument, DocumentConversionOptions, DocumentConverter, DocumentFigure, DocumentImage,
    DocumentPage, DocumentProvenance, convert_document, is_document_path,
};
pub use filesystem::{FilesystemProjectSource, user_ignore_file};
pub use fingerprints::SourceFingerprint;
pub use parallel_parser::ParallelTreeSitterProjectParser;
pub use parser::{
    BlockSettings, HtmlSectionText, SyntaxParserMetrics, TreeSitterProjectParser,
    html_section_texts,
};
pub use projection::{ProjectionMetrics, SemanticIndexProjection};
pub use references::{
    DefinitionSite, ReferenceFileUpdate, ReferenceTarget, ResolvedLink, ResolvedReference,
};

pub use scan::{BinaryFiles, PreparedProjectScan, ProjectIndexer, ScanMetrics, ScannedFile};
pub use search_text::element_search_text;
pub use session::{ProjectIndexingSession, ProjectUpdateReport, SemanticIndexPublisher};
pub use source::{
    DocumentLink, FileRead, FileStamp, IndexedDefinition, IndexedReference, ParseStatus,
    ParsedFile, ProjectFileParser, ProjectSource, ReferenceQualifier, ScanError, ScanScope,
    SourceEntry, SourceFileReader, SourceKind, SourceParseInput, SourceSpan,
};
