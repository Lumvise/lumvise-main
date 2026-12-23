use crate::{DbError, Result, SemanticRecoveryStatus};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};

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

pub(crate) fn begin_semantic_commit(conn: &Connection) -> Result<i64> {
    begin_semantic_commit_after(conn, 0)
}

pub(crate) fn begin_semantic_commit_after(conn: &Connection, archived_version: i64) -> Result<i64> {
    reject_unresolved_commit(conn)?;
    let next = latest_commit_version(conn)?
        .max(archived_version)
        .checked_add(1)
        .ok_or_else(|| {
            DbError::invalid_value(
                archived_version.to_string(),
                "a semantic commit version with room for the next publication",
            )
        })?;
    let mut statement = conn.prepare_cached(
        "INSERT INTO semantic_commits(commit_version, state, created_at)
         VALUES (?1, 'pending', ?2)",
    )?;
    statement.execute(params![next, Utc::now().to_rfc3339()])?;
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
         failure_message = COALESCE(failure_message || ': ', '') || ?1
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

fn latest_commit_version(conn: &Connection) -> Result<i64> {
    let version = conn.query_row(
        "SELECT COALESCE(MAX(commit_version), 0) FROM semantic_commits",
        [],
        |row| row.get(0),
    )?;
    Ok(version)
}
