//! Copies a graph file's active image block by block. `GrafeoDB::save` decodes and rebuilds
//! every row instead, which takes minutes per gigabyte.
use super::graph_error;
use crate::{DbError, Result};
use grafeo::Error;
use grafeo_common::storage::{ChunkMeta, Section, SectionSink, SectionSource, SectionType};
use grafeo_storage::file::{CheckpointHeader, GrafeoFileManager};
use std::path::Path;

type SectionBlocks = (SectionType, u8, Vec<ChunkMeta>);

/// Writes the active image of `original` to a new, synced database file at `path`.
/// Example: `copy_blocks(&file, &directory.path().join("packed.grafeo"))?`.
pub(super) fn copy_blocks(original: &GrafeoFileManager, path: &Path) -> Result<()> {
    let blocks = section_blocks(original)?;
    let sections: Vec<_> = blocks
        .iter()
        .map(|(kind, version, _)| StoredSection {
            original,
            kind: *kind,
            version: *version,
        })
        .collect();
    let sections: Vec<_> = sections.iter().map(|item| item as &dyn Section).collect();
    let image = original.active_header();
    let packed = GrafeoFileManager::create(path, None).map_err(graph_error)?;
    packed
        .write_checkpoint(
            &sections,
            &CheckpointHeader {
                // A new database id starts a new WAL.
                checkpoint_lsn: 0,
                epoch: image.epoch,
                last_transaction_id: image.last_transaction_id,
                node_count: image.node_count,
                edge_count: image.edge_count,
                format_revision: image.format_revision,
            },
        )
        .map_err(graph_error)?;
    // The counts above are copied, so only the block list shows that nothing is missing.
    let copied = section_blocks(&packed)?;
    if copied != blocks {
        return Err(DbError::invalid_value(
            format!("{}: {} blocks", path.display(), count(&copied)),
            format!("the original's {} blocks", count(&blocks)),
        ));
    }
    packed.close().map_err(graph_error)
}

fn count(blocks: &[SectionBlocks]) -> usize {
    blocks.iter().map(|(_, _, chunks)| chunks.len()).sum()
}

/// Every stored block of the active image, in order, by section.
fn section_blocks(file: &GrafeoFileManager) -> Result<Vec<SectionBlocks>> {
    file.read_image(|image| {
        Ok((0..=u8::MAX)
            .filter_map(SectionType::from_u8)
            .filter_map(|kind| {
                let source = image.section_source(kind)?;
                Some((kind, source.section_version(), source.chunks().to_vec()))
            })
            .collect())
    })
    .map_err(graph_error)
}

/// One section of the original image, handed on as it is stored.
struct StoredSection<'a> {
    original: &'a GrafeoFileManager,
    kind: SectionType,
    version: u8,
}

fn copy_only() -> Error {
    Error::Internal("a stored section can only be copied".into())
}

impl Section for StoredSection<'_> {
    fn section_type(&self) -> SectionType {
        self.kind
    }

    fn version(&self) -> u8 {
        self.version
    }

    fn write_to(&self, sink: &mut dyn SectionSink) -> grafeo_common::utils::error::Result<()> {
        self.original.read_image(|image| {
            let source = image.section_source(self.kind).ok_or_else(copy_only)?;
            for (index, meta) in source.chunks().iter().enumerate() {
                // `fetch` checks the stored checksum, so a damaged block fails the copy.
                sink.write_chunk(*meta, &source.fetch(index)?)?;
            }
            Ok(())
        })
    }

    fn serialize(&self) -> grafeo_common::utils::error::Result<Vec<u8>> {
        Err(copy_only())
    }

    fn deserialize(&mut self, _data: &[u8]) -> grafeo_common::utils::error::Result<()> {
        Err(copy_only())
    }

    fn read_from(
        &mut self,
        _source: &dyn SectionSource,
    ) -> grafeo_common::utils::error::Result<()> {
        Err(copy_only())
    }

    fn is_dirty(&self) -> bool {
        false
    }

    fn mark_clean(&self) {}

    fn memory_usage(&self) -> usize {
        0
    }
}
