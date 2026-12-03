use lumvise_project_indexer::{
    FilesystemProjectSource, ParallelTreeSitterProjectParser, ParseStatus, ProjectIndexer,
    ScanScope, SemanticIndexProjection,
};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};

const BINARY_BYTES: u64 = 2 * 1024 * 1024 + 4;
// Independently hashed: 2 MiB of NUL bytes followed by FF 45 4E 44, including the tail.
const BINARY_SHA256: &str = "269c6bd98b3dc8e08637dcfade70aa60d9068448de84a61feed0fec559989f5d";
const BINARY_FP1: &str = "fp1:a8c7f832281a39c5:754cab99e47582ab";

fn write_binary(path: &std::path::Path) {
    let mut file = File::create(path).unwrap();
    file.set_len(BINARY_BYTES - 4).unwrap();
    file.seek(SeekFrom::End(0)).unwrap();
    file.write_all(b"\xffEND").unwrap();
}

#[test]
fn binary_files_publish_exact_identity_beside_parsed_text_in_one_read_batch() {
    let root = tempfile::tempdir().unwrap();
    for path in ["archive.zip", "dataset.onnx", "video.mp4"] {
        write_binary(&root.path().join(path));
    }
    std::fs::write(root.path().join("sibling.rs"), "fn sibling() {}\n").unwrap();
    let source = FilesystemProjectSource::open(root.path())
        .unwrap()
        .with_user_ignore(None);
    let parser = ParallelTreeSitterProjectParser::new(2).unwrap();
    let mut indexer = ProjectIndexer::new(source, parser);
    let scan = indexer.prepare(ScanScope::Full).unwrap();
    assert!(scan.failures().is_empty());
    assert_eq!(
        (scan.metrics().files_read, scan.metrics().files_parsed),
        (4, 1)
    );
    assert_eq!(scan.metrics().bytes_read as u64, 3 * BINARY_BYTES + 16);
    assert_binary_projection(root.path(), &scan);
    indexer.commit(scan).unwrap();
    let warm = indexer.prepare(ScanScope::Full).unwrap();
    #[cfg(unix)]
    assert_eq!(warm.metrics().files_read, 0);
    assert!(!warm.needs_publication());
}

fn assert_binary_projection(
    root: &std::path::Path,
    scan: &lumvise_project_indexer::PreparedProjectScan,
) {
    let mut projection = SemanticIndexProjection::new(root, "bounded-reader").unwrap();
    let batch = projection.project(scan).unwrap();
    assert_eq!(batch.semantic_elements.len(), 5);
    for path in ["archive.zip", "dataset.onnx", "video.mp4"] {
        let file = scan
            .changed_files()
            .find(|file| file.entry.path == path)
            .unwrap();
        assert_eq!(file.parsed.status, ParseStatus::Binary);
        assert!(file.parsed.source.is_none());
        let element = batch
            .semantic_elements
            .iter()
            .find(|element| element.path == path)
            .unwrap();
        let metadata = element.metadata.as_ref().unwrap();
        assert_eq!(
            element.semantic_element_type,
            if path == "video.mp4" { "video" } else { "file" }
        );
        assert_eq!(metadata["bytes"], BINARY_BYTES);
        assert_eq!(metadata["source_digest_sha256"], BINARY_SHA256);
        assert_eq!(metadata["extraction"]["status"], "binary");
        if path != "video.mp4" {
            assert_eq!(element.content_fingerprint.as_deref(), Some(BINARY_FP1));
        }
    }
}
