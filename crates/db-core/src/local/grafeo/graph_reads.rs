//! Committed graph reads for Grafeo 0.6, where every store read takes a
//! `ReadView` and returns a `Result`. `committed_snapshot` is the one place
//! that pins a committed view; reads that need a transaction's own writes
//! use the transaction's `Session` instead.
use crate::{DbError, Result};
use grafeo::store::{Edge, Node};
use grafeo::{Direction, GrafeoDB, Snapshot};

/// Maps a Grafeo failure to the same `DbError::Grafeo` the write path reports.
pub(super) trait GrafeoResult<T> {
    fn db(self) -> Result<T>;
}

impl<T> GrafeoResult<T> for grafeo::Result<T> {
    fn db(self) -> Result<T> {
        self.map_err(|error| DbError::Grafeo(error.to_string()))
    }
}

/// Most ids one Grafeo batch property read covers.
const READ_BATCH_CHUNK: usize = 128;

/// Runs a per-id Grafeo batch read (`node_properties_selective_batch`,
/// `node_property_batch`, `edge_properties_selective_batch`) in id-ordered
/// chunks; the caller's closure keeps every chunk on its one snapshot view.
pub(super) fn read_in_chunks<I, T>(
    ids: &[I],
    read: impl FnMut(&[I]) -> grafeo::Result<Vec<T>>,
) -> grafeo::Result<Vec<T>> {
    read_in_chunks_of(READ_BATCH_CHUNK, ids, read)
}

/// Fails once the invocation that wants a long read has expired or was cancelled.
pub(crate) type ActiveCheck<'a> = &'a dyn Fn() -> Result<()>;

/// For reads small enough to finish regardless of their invocation.
pub(crate) const UNCHECKED: ActiveCheck<'static> = &|| Ok(());

/// `read_in_chunks` for long reads: stops before the next chunk when `check` fails.
pub(super) fn read_in_active_chunks<I, T>(
    ids: &[I],
    check: ActiveCheck<'_>,
    mut read: impl FnMut(&[I]) -> grafeo::Result<Vec<T>>,
) -> Result<Vec<T>> {
    let mut rows = Vec::with_capacity(ids.len());
    for part in ids.chunks(READ_BATCH_CHUNK) {
        check()?;
        rows.extend(read(part).db()?);
    }
    Ok(rows)
}

fn read_in_chunks_of<I, T>(
    chunk: usize,
    ids: &[I],
    mut read: impl FnMut(&[I]) -> grafeo::Result<Vec<T>>,
) -> grafeo::Result<Vec<T>> {
    // A cold part load restarts the whole Grafeo batch from its first id; chunks bound the restart.
    let mut rows = Vec::with_capacity(ids.len());
    for part in ids.chunks(chunk) {
        rows.extend(read(part)?);
    }
    Ok(rows)
}

// GRAFEO06-REVIEW(34): every `GrafeoDB::find_nodes_by_property/get_node/get_edge/get_node_edges`
// call in the prepare_*/read paths is the 0.6 direct API, a committed reader at the current epoch.
// See GRAFEO06-READS.md "Direct API reads".
pub(super) trait CommittedGraph {
    /// The committed state at the current epoch, pinned while the snapshot lives.
    fn committed_snapshot(&self) -> Result<Snapshot>;
    /// Every committed node, by ascending id.
    fn all_nodes(&self) -> Result<Vec<Node>>;
    /// Every committed edge, each listed once from its source node.
    fn all_edges(&self) -> Result<Vec<Edge>>;
}

impl CommittedGraph for GrafeoDB {
    fn committed_snapshot(&self) -> Result<Snapshot> {
        self.snapshot().db()
    }

    fn all_nodes(&self) -> Result<Vec<Node>> {
        let snapshot = self.committed_snapshot()?;
        let view = snapshot.view();
        let mut nodes = Vec::new();
        for id in snapshot.node_ids(view).db()? {
            nodes.extend(snapshot.node(id, view).db()?);
        }
        Ok(nodes)
    }

    fn all_edges(&self) -> Result<Vec<Edge>> {
        let snapshot = self.committed_snapshot()?;
        let view = snapshot.view();
        let mut edges = Vec::new();
        for id in snapshot.node_ids(view).db()? {
            for (_, edge) in snapshot.edges(id, Direction::Outgoing, &[], view).db()? {
                edges.extend(snapshot.edge(edge, view).db()?);
            }
        }
        Ok(edges)
    }
}

#[cfg(test)]
mod tests;
