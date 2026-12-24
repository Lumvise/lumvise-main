use crate::{DbError, Result, SemanticRecoveryStatus};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

pub(crate) fn latest_published_commit_version(conn: &Connection) -> Result<i64> {
    let mut statement = conn.prepare_cached(
        "SELECT COALESCE(MAX(commit_version), 0) FROM semantic_commits WHERE state = 'published'",
    )?;
    let version = statement.query_row([], |row| row.get(0))?;
    Ok(version)
}

pub(crate) fn published_commit_timestamp(conn: &Connection, commit_version: i64) -> Result<String> {
    conn.query_row(
        "SELECT published_at FROM semantic_commits
         WHERE commit_version = ?1 AND state = 'published'",
        [commit_version],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

pub(crate) fn semantic_recovery_status(
    conn: &Connection,
) -> Result<Option<SemanticRecoveryStatus>> {
    let status = conn
        .query_row(
            "SELECT commit_version, state, failure_message FROM semantic_commits
             WHERE state IN ('pending', 'failed') ORDER BY commit_version LIMIT 1",
            [],
            |row| {
                Ok(SemanticRecoveryStatus {
                    commit_version: row.get(0)?,
                    state: row.get(1)?,
                    failure_message: row.get(2)?,
                })
            },
        )
        .optional()?;
    Ok(status)
}

/// Clears only a publication whose graph transaction was explicitly rolled back.
/// For example, a validation failure before graph commit may release its reserved version.
pub(crate) fn resolve_rolled_back_commit(conn: &Connection, commit_version: i64) -> Result<()> {
    conn.execute(
        "UPDATE semantic_commits SET state = 'resolved'
         WHERE commit_version = ?1 AND state = 'pending'",
        [commit_version],
    )?;
    Ok(())
}

/// Marks an unfinished commit whose graph transaction also writes the publication marker.
/// Databases can still hold unfinished commits of older versions, which have no such proof.
const GRAPH_EVIDENCE: &str = "publication marked in the graph";
/// Optional second line in `failure_message` for archive restores that must update
/// `semantic_project_lineages` only once the graph commit is confirmed.
const RESTORE_IDENTITY_PREFIX: &str = "restore_project_identity=";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PendingProjectIdentityRestore {
    pub(crate) project_root: String,
    pub(crate) project_id: String,
}

#[derive(Debug, Clone)]
pub(crate) struct InterruptedPublication {
    pub(crate) commit_version: i64,
    pub(crate) restore_identity: Option<PendingProjectIdentityRestore>,
}

/// Returns the unfinished commit whose outcome the graph can prove.
pub(crate) fn interrupted_publication(conn: &Connection) -> Result<Option<InterruptedPublication>> {
    let row = conn
        .query_row(
            "SELECT commit_version, failure_message FROM semantic_commits
             WHERE state IN ('pending', 'failed')
               AND substr(failure_message, 1, length(?1)) = ?1",
            [GRAPH_EVIDENCE],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    let Some((commit_version, message)) = row else {
        return Ok(None);
    };
    let restore_identity = message
        .as_deref()
        .and_then(|text| text.lines().nth(1))
        .and_then(|line| line.strip_prefix(RESTORE_IDENTITY_PREFIX))
        .map(serde_json::from_str)
        .transpose()?;
    Ok(Some(InterruptedPublication {
        commit_version,
        restore_identity,
    }))
}

/// Finishes or discards the commit named by `interrupted_publication`, as the graph proves.
pub(crate) fn settle_interrupted_publication(
    conn: &Connection,
    interrupted: &InterruptedPublication,
    in_graph: bool,
) -> Result<()> {
    let (state, published_at) = if in_graph {
        ("published", Some(Utc::now().to_rfc3339()))
    } else {
        ("resolved", None)
    };
    let transaction = conn.unchecked_transaction()?;
    if in_graph && let Some(restore) = &interrupted.restore_identity {
        crate::local::sql::project_lineages::restore_project_identity(
            &transaction,
            &restore.project_root,
            &restore.project_id,
            true,
        )?;
    }
    transaction.execute(
        "UPDATE semantic_commits SET state = ?1, published_at = ?2, failure_message = NULL
         WHERE commit_version = ?3 AND state IN ('pending', 'failed')",
        params![state, published_at, interrupted.commit_version],
    )?;
    transaction.commit()?;
    Ok(())
}

pub(crate) fn begin_semantic_commit(conn: &Connection) -> Result<i64> {
    begin_semantic_commit_after(conn, 0)
}

pub(crate) fn begin_semantic_commit_after(conn: &Connection, archived_version: i64) -> Result<i64> {
    begin_semantic_commit_with_evidence(conn, archived_version, GRAPH_EVIDENCE)
}

pub(crate) fn begin_semantic_commit_for_restore(
    conn: &Connection,
    archived_version: i64,
    restore: &PendingProjectIdentityRestore,
) -> Result<i64> {
    let evidence = format!(
        "{GRAPH_EVIDENCE}\n{RESTORE_IDENTITY_PREFIX}{}",
        serde_json::to_string(restore)?
    );
    begin_semantic_commit_with_evidence(conn, archived_version, &evidence)
}

fn begin_semantic_commit_with_evidence(
    conn: &Connection,
    archived_version: i64,
    evidence: &str,
) -> Result<i64> {
    // Nothing can follow an unresolved commit, so the latest one tells for all.
    let latest = conn
        .query_row(
            "SELECT commit_version, state FROM semantic_commits
             ORDER BY commit_version DESC LIMIT 1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let latest = match latest {
        Some((version, state)) if matches!(state.as_str(), "pending" | "failed") => {
            return Err(DbError::unresolved_commit(version, state));
        }
        Some((version, _)) => version,
        None => 0,
    };
    let next = latest.max(archived_version).checked_add(1).ok_or_else(|| {
        DbError::invalid_value(
            archived_version.to_string(),
            "a semantic commit version with room for the next publication",
        )
    })?;
    let mut statement = conn.prepare_cached(
        "INSERT INTO semantic_commits(commit_version, state, failure_message, created_at)
         VALUES (?1, 'pending', ?2, ?3)",
    )?;
    statement.execute(params![next, evidence, Utc::now().to_rfc3339()])?;
    Ok(next)
}

/// Marks an unfinished commit that only deletes a removed project's history.
const HISTORY_DELETION: &str = "deleting removed project history";

/// Reserves a commit whose interruption `resolve_interrupted_history_deletions` may clear.
pub(crate) fn begin_history_deletion(conn: &Connection) -> Result<i64> {
    let version = begin_semantic_commit(conn)?;
    conn.execute(
        "UPDATE semantic_commits SET failure_message = ?1 WHERE commit_version = ?2",
        params![HISTORY_DELETION, version],
    )?;
    Ok(version)
}

/// Clears interrupted history deletions, and only those. Whether the graph kept or lost that
/// batch does not matter: both states are readable and the deletion can be repeated.
/// Every other unresolved commit still stops the database from opening.
pub(crate) fn resolve_interrupted_history_deletions(conn: &Connection) -> Result<()> {
    conn.execute(
        "UPDATE semantic_commits SET state = 'resolved'
         WHERE state IN ('pending', 'failed')
           AND substr(failure_message, 1, length(?1)) = ?1",
        [HISTORY_DELETION],
    )?;
    Ok(())
}

pub(crate) fn publish_semantic_commit(conn: &Connection, commit_version: i64) -> Result<()> {
    // A second process that opens the database may already have resolved a running deletion.
    let mut statement = conn.prepare_cached(
        "UPDATE semantic_commits SET state = 'published', published_at = ?1,
         failure_message = NULL
         WHERE commit_version = ?2 AND (state = 'pending'
           OR (state = 'resolved' AND substr(failure_message, 1, length(?3)) = ?3))",
    )?;
    statement.execute(params![
        Utc::now().to_rfc3339(),
        commit_version,
        HISTORY_DELETION
    ])?;
    Ok(())
}

pub(crate) fn fail_semantic_commit(
    conn: &Connection,
    commit_version: i64,
    failure_message: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE semantic_commits SET state = 'failed',
         failure_message = COALESCE(failure_message || char(10), '') || ?1
         WHERE commit_version = ?2 AND state = 'pending'",
        params![failure_message, commit_version],
    )?;
    Ok(())
}

pub(crate) fn reject_unresolved_commit(conn: &Connection) -> Result<()> {
    let unresolved = conn
        .query_row(
            "SELECT commit_version, state FROM semantic_commits
             WHERE state IN ('pending', 'failed') ORDER BY commit_version LIMIT 1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    match unresolved {
        Some((commit_version, state)) => Err(DbError::unresolved_commit(commit_version, state)),
        None => Ok(()),
    }
}
