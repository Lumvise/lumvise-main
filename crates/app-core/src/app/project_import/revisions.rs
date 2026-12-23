//! Import orchestration uses the common producer owner; Semantic keeps normalization.
use super::*;
use crate::index_publication::{IndexSourceBase, IndexSourceCheckout};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

const BINARY_FILES_SAVE_INTERVAL: Duration = Duration::from_secs(600);

pub(super) fn prepare_checkout(
    service: &ProjectFolderImportService,
    session: &mut ProjectImportSession,
    root: &Path,
    route: &str,
    control: &InvocationControl,
) -> Result<(), HttpResponse> {
    if session.source_checkout.is_some() {
        return Ok(());
    }
    let client = service
        .index_publication_client
        .get()
        .ok_or_else(|| source_failure("missing persisted startup client identity"))?;
    let checkout = IndexSourceCheckout::open(
        service.semantic.clone(),
        service.relational.clone(),
        client,
        root,
        route,
        PROVIDER_INSTANCE_ID,
        control,
    )
    .map_err(source_failure)?
    .for_background_job();
    session.projection =
        SemanticIndexProjection::with_source(root, PROVIDER_INSTANCE_ID, checkout.source().clone())
            .map_err(scan_failure)?;
    session.source_checkout = Some(checkout);
    Ok(())
}

pub(super) fn source_failure(error: impl std::fmt::Display) -> HttpResponse {
    error_response(
        "500 Internal Server Error",
        format!("source publication failed: {error}"),
    )
}

/// Whether the files, the stored checkpoint and everything that decides a parse result are
/// the same as after the last scan that left nothing to publish.
pub(super) fn is_settled(
    session: &ProjectImportSession,
    before: &IndexSourceBase,
    control: &InvocationControl,
) -> Result<bool, HttpResponse> {
    let checkout = session
        .source_checkout
        .as_ref()
        .ok_or_else(|| source_failure("missing source checkout"))?;
    if before.requires_full_scan {
        return Ok(false);
    }
    let Some(saved) = checkout.settled_scan(control).map_err(source_failure)? else {
        return Ok(false);
    };
    let inventory = session.indexer.inventory_digest().map_err(scan_failure)?;
    Ok(settled_scan_identity(session, before, inventory).is_some_and(|scan| scan == saved))
}

/// Saves the identity `is_settled` compares, once per change.
pub(super) fn remember_settled(
    session: &mut ProjectImportSession,
    inventory: Option<[u8; 32]>,
    control: &InvocationControl,
) -> Result<(), HttpResponse> {
    let checkout = session
        .source_checkout
        .as_ref()
        .ok_or_else(|| source_failure("missing source checkout"))?;
    let before = checkout.before_scan(control).map_err(source_failure)?;
    let scan = settled_scan_identity(session, &before, inventory);
    if let Some(scan) = scan
        && session.settled_scan.as_ref() != Some(&scan)
    {
        checkout
            .remember_settled_scan(&scan, control)
            .map_err(source_failure)?;
        session.settled_scan = Some(scan);
    }
    Ok(())
}

/// Hands the saved facts to this session's first scan; later scans know more themselves.
pub(super) fn restore_binary_files(
    session: &mut ProjectImportSession,
    route: &str,
    control: &InvocationControl,
) {
    if session.binary_files_restored {
        return;
    }
    let Some(checkout) = &session.source_checkout else {
        return;
    };
    match checkout.binary_files(control) {
        Ok(Some(files)) => {
            session.indexer.restore_binary_files(files);
            session.binary_files_restored = true;
        }
        Ok(None) => {}
        // Only costs reading them again.
        Err(error) => {
            tracing::warn!(event = "project_binary_files_not_loaded", project_root = route, %error);
        }
    }
}

/// An outdated row only costs the next app start some reading, so a file that changes all
/// the time must not rewrite the row every few seconds.
pub(super) fn remember_binary_files(
    session: &mut ProjectImportSession,
    route: &str,
    control: &InvocationControl,
) {
    if session
        .binary_files_saved
        .is_some_and(|saved| saved.elapsed() < BINARY_FILES_SAVE_INTERVAL)
    {
        return;
    }
    if let Some(files) = session.indexer.changed_binary_files()
        && let Some(checkout) = &session.source_checkout
    {
        session.binary_files_saved = Some(Instant::now());
        if let Err(error) = checkout.remember_binary_files(&files, control) {
            tracing::warn!(event = "project_binary_files_not_saved", project_root = route, %error);
        }
    }
}

fn settled_scan_identity(
    session: &ProjectImportSession,
    before: &IndexSourceBase,
    inventory: Option<[u8; 32]>,
) -> Option<String> {
    let identity = (
        app_build()?,
        &before.token,
        inventory?,
        session.document_converter.environment()?,
    );
    Some(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&identity).ok()?)
    ))
}

/// Another build may parse the same file differently. The import service reads it when the
/// app starts: an update can replace the executable while the old parsers still run.
pub(super) fn app_build() -> Option<&'static str> {
    static BUILD: OnceLock<Option<String>> = OnceLock::new();
    BUILD
        .get_or_init(|| {
            let file = std::env::current_exe().ok()?.metadata().ok()?;
            Some(format!("{} {:?}", file.len(), file.modified().ok()?))
        })
        .as_deref()
}
