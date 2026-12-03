use super::*;
use crate::{FilesystemProjectSource, ParseStatus, SourceFileReader, TreeSitterProjectParser};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};

struct ChunkLimitedReader<'a> {
    inner: &'a mut dyn SourceFileReader,
    chunk_limit: usize,
}

impl Read for ChunkLimitedReader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        assert!(
            bytes.len() <= 64 * 1024,
            "read requested {} bytes",
            bytes.len()
        );
        let count = bytes.len().min(self.chunk_limit);
        self.inner.read(&mut bytes[..count])
    }
}

impl Seek for ChunkLimitedReader<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.inner.seek(position)
    }
}

fn binary_repository() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let mut file = std::fs::File::create(root.path().join("archive.zip")).unwrap();
    file.set_len(2 * 1024 * 1024).unwrap();
    file.seek(SeekFrom::End(0)).unwrap();
    file.write_all(b"\xffEND").unwrap();
    root
}

#[test]
fn binary_scan_reads_are_chunked_and_retain_no_body_for_the_parser_batch() {
    let root = binary_repository();
    let source = FilesystemProjectSource::open(root.path())
        .unwrap()
        .with_user_ignore(None);
    let entry = source.inventory(&ScanScope::Full).unwrap().pop().unwrap();
    source
        .with_file_reader("archive.zip", &mut |reader| {
            let mut limited = ChunkLimitedReader {
                inner: reader,
                chunk_limit: 701,
            };
            let read = FileInspection::read("archive.zip", &mut limited)?;
            assert!(read.bytes.is_none());
            assert_eq!(read.status, ParseStatus::Binary);
            Ok(())
        })
        .unwrap();
    let indexer = ProjectIndexer::new(source, TreeSitterProjectParser::default());
    let (file, pending_bytes) = indexer
        .read_entry(entry, None, &mut ScanMetrics::default())
        .unwrap();
    assert!(pending_bytes.is_none());
    assert!(file.parsed.source.is_none());
    assert_eq!(file.byte_len, 2 * 1024 * 1024 + 4);
}

#[test]
fn utf8_codepoints_split_between_short_reads_remain_exact_text() {
    let text = "fn café() { /* 🦀 */ }\n";
    let mut cursor = Cursor::new(text.as_bytes());
    let mut reader = ChunkLimitedReader {
        inner: &mut cursor,
        chunk_limit: 1,
    };
    let read = FileInspection::read("café.rs", &mut reader).unwrap();
    assert_eq!(read.bytes.as_deref(), Some(text.as_bytes()));
    assert_eq!(read.fingerprint, crate::SourceFingerprint::text(text));
}

#[test]
fn invalid_utf8_and_nuls_release_retention_even_after_a_long_text_prefix() {
    for suffix in [b"\0".as_slice(), b"\xff", b"\xf0\x9f"] {
        let mut bytes = vec![b'a'; 64 * 1024 - 1];
        bytes.extend_from_slice(suffix);
        let read = FileInspection::read("bytes.bin", &mut Cursor::new(bytes)).unwrap();
        assert!(read.bytes.is_none());
        assert_eq!(read.status, ParseStatus::Binary);
    }
}
