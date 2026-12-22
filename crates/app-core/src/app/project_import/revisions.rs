//! Import orchestration uses the common producer owner; Semantic keeps normalization.
use super::*;
use crate::index_publication::{IndexSourceBase, IndexSourceCheckout};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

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
