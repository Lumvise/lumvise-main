//! Fixed-cadence delivery of graph change-hook batches to internal consumers.

use std::collections::{BTreeSet, HashMap, HashSet};

use lumvise_db_core::{
    ChangeDisposition, ChangeHookRegistration, ChangeHookScope, RelationalOperation,
    RelationalResult, SemanticOperation, SemanticResult, StoredArtifactTextVector,
    StoredSemanticElementNameVector, StoredSemanticElementTextVector,
};
#[cfg(test)]
use lumvise_plugin_protocol::{
    CURRENT_PROTOCOL_VERSION, FrameCodec, MessageBody, StorageTriggerResponse, WireMessage,
    WireOutcome,
};
use lumvise_plugin_protocol::{
    StorageTriggerChanged, StorageTriggerDisposition, StorageTriggerRequest,
};
use lumvise_plugin_runtime::{BackgroundExportKind, PublishedBackgroundExport};
use lumvise_resource_routing::InvocationControl;
use serde_json::Value;
use tracing::error;

use crate::{AppCoreError, PluginEndpoints, Result};
mod vector;
pub(super) use vector::SkippedVectors;

const STORAGE_HOOK_PREFIX: &str = "storage-trigger:";
const VECTOR_HOOK_PREFIX: &str = "vector-reindex:";
/// Change this when the embedded text changes: new hook names deliver every project again.
/// shortcut: vectors do not record their recipe, so `embedded_elements` would skip the old ones;
/// add the recipe to them and to `ElementsWithCurrentTextVectors` before the first change here.
const VECTOR_RECIPE: &str = "content1";
const HOOK_BATCH_SIZE: usize = 128;
/// How long one project may work off its embedding backlog before the other hooks get their turn.
const VECTOR_BACKLOG_TIME: std::time::Duration = std::time::Duration::from_secs(10);

/// Observable result of one coordinator sweep. Delivery remains opaque to callers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChangeHookCycleReport {
    pub hooks: Vec<ChangeHookRun>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeHookRun {
    pub hook_name: String,
    pub base_revision: i64,
    pub target_revision: i64,
    pub delivered: usize,
    pub retrying: usize,
    pub dead_lettered: usize,
    pub acknowledged: bool,
}
impl PluginEndpoints<'_> {
    /// Runs one deterministic change-hook coordinator cycle. This is public so
    /// embeddings and focused tests can drive the worker without sleeping.
    pub fn run_change_hook_cycle(&self, now_unix_seconds: i64) -> Result<ChangeHookCycleReport> {
        let exports = self.app.plugin_system().background_exports()?;
        let enabled = self.app.enabled_compiled_plugin_ids()?;
        let registrations = self.ensure_internal_hooks(&exports, &enabled)?;
        self.app
            .plugin_host_services
            .skipped_vectors
            .keep_only(&registrations);
        let mut report = ChangeHookCycleReport::default();
        for registration in registrations {
            // One registration stuck on unfixable data (e.g. an artifact whose
            // owning semantic element was deleted out from under it) must never
            // starve every other project's delivery forever: isolate the
            // failure and keep sweeping the rest of the list.
            if registration.hook_name.starts_with(VECTOR_HOOK_PREFIX) {
                let Some(vectorizer) = self.plugin_vectorizer()? else {
                    continue;
                };
                // Acknowledging changes while a disk is not mounted would lose their vectors.
                let root = std::path::Path::new(&registration.scope.project_root);
                if root.is_absolute() && std::fs::read_dir(root).is_err() {
                    continue;
                }
                if let Err(error) =
                    self.retry_skipped_vectors(&registration, vectorizer.as_ref(), now_unix_seconds)
                {
                    log_hook_error(&registration.hook_name, &error.to_string());
                }
                let started = std::time::Instant::now();
                loop {
                    match self.run_vector_hook(&registration, vectorizer.as_ref(), now_unix_seconds)
                    {
                        Ok(run) => {
                            let more = run.acknowledged && run.delivered > 0;
                            report.hooks.push(run);
                            if more && started.elapsed() < VECTOR_BACKLOG_TIME {
                                continue;
                            }
                        }
                        Err(error) => log_hook_error(&registration.hook_name, &error.to_string()),
                    }
                    break;
                }
                continue;
            }
            let Some(export) = storage_hook_export(&exports, &registration) else {
                continue;
            };
            let hook_name = registration.hook_name.clone();
            match self.run_registered_hook(&exports, export, registration, now_unix_seconds) {
                Ok(run) => report.hooks.push(run),
                Err(error) => log_hook_error(&hook_name, &error.to_string()),
            }
        }
        Ok(report)
    }

    /// Brings the hook set in line with the desired scope and returns the live
    /// registrations. Unchanged hooks are not rewritten; the list is re-read only
    /// when something was registered or removed.
    fn ensure_internal_hooks(
        &self,
        exports: &[PublishedBackgroundExport],
        enabled_plugins: &[String],
    ) -> Result<Vec<ChangeHookRegistration>> {
        let roots = match self.app.semantic.execute(
            SemanticOperation::ProjectRoots,
            &InvocationControl::sixty_seconds(),
        )? {
            SemanticResult::ProjectRoots(roots) => roots,
            result => return Err(semantic_result_error("project roots", result)),
        };
        let engine = self.plugin_vector_engine()?;
        let mut desired = Vec::new();
        for root in &roots {
            if let Some(engine) = &engine {
                desired.push((
                    vector_hook_name(engine, root),
                    ChangeHookScope {
                        project_root: root.clone(),
                        entity_kinds: BTreeSet::new(),
                    },
                ));
            }
            for export in exports.iter().filter(external_storage_export) {
                let BackgroundExportKind::StorageTrigger { entity_kinds, .. } = &export.kind else {
                    continue;
                };
                desired.push((
                    format!(
                        "{STORAGE_HOOK_PREFIX}{}:{}:{}",
                        export.plugin_id, export.export_id, root
                    ),
                    ChangeHookScope {
                        project_root: root.clone(),
                        entity_kinds: entity_kinds.iter().cloned().collect(),
                    },
                ));
            }
        }
        let mut registrations = self.change_hook_registrations()?;
        let mut changed = false;
        {
            let current = registrations
                .iter()
                .map(|registration| (registration.hook_name.as_str(), &registration.scope))
                .collect::<HashMap<_, _>>();
            let mut known_refusals = self
                .app
                .plugin_host_services
                .refused_hook_roots
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let mut refused = HashSet::new();
            for (hook_name, scope) in &desired {
                if current.get(hook_name.as_str()) == Some(&scope) {
                    continue;
                }
                // Online projects refuse hooks; every other project still needs its own.
                match self.register_hook(hook_name.clone(), scope.clone()) {
                    Ok(()) => changed = true,
                    Err(error) => {
                        let root = &scope.project_root;
                        if refused.insert(root.clone()) && !known_refusals.contains(root) {
                            log_hook_error(hook_name, &error.to_string());
                        }
                    }
                }
            }
            *known_refusals = refused;
        }
        let wanted = desired
            .iter()
            .map(|(hook_name, _)| hook_name.as_str())
            .collect::<HashSet<_>>();
        for registration in &registrations {
            // Without a model, removing these would embed everything again once it is back.
            let paused = engine.is_none() && registration.hook_name.starts_with(VECTOR_HOOK_PREFIX);
            // An enabled plugin can start after this cycle or restart. Registering its hooks anew
            // would deliver the whole history of every project again.
            let starting = storage_hook_plugin(registration).is_some_and(|plugin| {
                roots.contains(&registration.scope.project_root)
                    && enabled_plugins.iter().any(|enabled| enabled == plugin)
                    && !exports.iter().any(|export| export.plugin_id == plugin)
            });
            if !paused && !starting && !wanted.contains(registration.hook_name.as_str()) {
                self.deregister_hook(registration.hook_name.clone())?;
                changed = true;
            }
        }
        if changed {
            registrations = self.change_hook_registrations()?;
        }
        Ok(registrations)
    }

    fn register_hook(&self, hook_name: String, scope: ChangeHookScope) -> Result<()> {
        let result = self.app.semantic.execute(
            SemanticOperation::RegisterChangeHook { hook_name, scope },
            &InvocationControl::sixty_seconds(),
        )?;
        if matches!(result, SemanticResult::ChangeHookRegistration(_)) {
            Ok(())
        } else {
            Err(semantic_result_error("register change hook", result))
        }
    }

    fn deregister_hook(&self, hook_name: String) -> Result<()> {
        let result = self.app.semantic.execute(
            SemanticOperation::DeregisterChangeHook { hook_name },
            &InvocationControl::sixty_seconds(),
        )?;
        if matches!(result, SemanticResult::ChangeHookDeregistered { .. }) {
            Ok(())
        } else {
            Err(semantic_result_error("deregister change hook", result))
        }
    }
    fn change_hook_registrations(&self) -> Result<Vec<ChangeHookRegistration>> {
        match self.app.semantic.execute(
            SemanticOperation::ChangeHookRegistrations,
            &InvocationControl::sixty_seconds(),
        )? {
            SemanticResult::ChangeHookRegistrations(registrations) => Ok(registrations),
            result => Err(semantic_result_error("change hook registrations", result)),
        }
    }

    fn acknowledge_change_hook(&self, batch: lumvise_db_core::ChangeBatch) -> Result<bool> {
        match self.app.semantic.execute(
            SemanticOperation::AcknowledgeChangeHook { batch },
            &InvocationControl::sixty_seconds(),
        )? {
            SemanticResult::ChangeHookAcknowledged { advanced } => Ok(advanced),
            result => Err(semantic_result_error("acknowledge change hook", result)),
        }
    }

    fn run_registered_hook(
        &self,
        exports: &[PublishedBackgroundExport],
        export: &PublishedBackgroundExport,
        registration: ChangeHookRegistration,
        now_unix_seconds: i64,
    ) -> Result<ChangeHookRun> {
        let batch = match self.app.semantic.execute(
            SemanticOperation::ChangeHookDirtyBatch {
                hook_name: registration.hook_name.clone(),
                maximum_elements: HOOK_BATCH_SIZE,
            },
            &InvocationControl::sixty_seconds(),
        )? {
            SemanticResult::ChangeHookBatch(batch) => batch,
            result => return Err(semantic_result_error("change hook dirty batch", result)),
        };
        let mut run = ChangeHookRun {
            hook_name: registration.hook_name.clone(),
            base_revision: batch.base_revision,
            target_revision: batch.target_revision,
            delivered: 0,
            retrying: 0,
            dead_lettered: 0,
            acknowledged: false,
        };
        let deliveries = if batch.changed.is_empty() {
            Vec::new()
        } else {
            let source_key = format!(
                "{}:{}:{}",
                registration.hook_name, batch.base_revision, batch.target_revision
            );
            let delivery_id = change_hook_delivery_id(export, &source_key);
            let payload = change_hook_payload(&registration.scope.project_root, &batch)?;
            vec![(source_key, delivery_id, payload)]
        };
        if !deliveries.is_empty() {
            let result = self.app.relational.execute(
                RelationalOperation::EnqueueChangeHookBatch {
                    plugin_id: export.plugin_id.clone(),
                    export_id: export.export_id.clone(),
                    now_unix_seconds,
                    deliveries: deliveries
                        .iter()
                        .map(|(source_key, _, payload)| (source_key.clone(), payload.clone()))
                        .collect(),
                },
                &InvocationControl::sixty_seconds(),
            )?;
            if !matches!(result, RelationalResult::ChangeHookBatchEnqueued { .. }) {
                return Err(relational_result_error("enqueue change-hook batch", result));
            }
            // Reuse the same 60-second invocation, lease, retry, and dead-letter
            // path as all durable background exports.
            self.process_due_background_kind(exports, now_unix_seconds, "change_hook")?;
        }
        for (_, delivery_id, _) in &deliveries {
            let delivery = match self.app.relational.execute(
                RelationalOperation::DeliveryDiagnostics {
                    delivery_id: delivery_id.clone(),
                },
                &InvocationControl::sixty_seconds(),
            )? {
                RelationalResult::BackgroundDelivery(delivery) => delivery,
                result => return Err(relational_result_error("change-hook diagnostics", result)),
            };
            match delivery.as_ref().map(|delivery| delivery.state.as_str()) {
                Some("completed") => run.delivered = batch.changed.len(),
                Some("dead_letter") => run.dead_lettered = batch.changed.len(),
                _ => run.retrying = batch.changed.len(),
            }
        }
        if run.retrying == 0 {
            let result = self.app.semantic.execute(
                SemanticOperation::AcknowledgeChangeHook { batch },
                &InvocationControl::sixty_seconds(),
            )?;
            run.acknowledged = match result {
                SemanticResult::ChangeHookAcknowledged { advanced } => advanced,
                result => return Err(semantic_result_error("acknowledge change hook", result)),
            };
        }
        Ok(run)
    }
}

/// A new recipe or model is a new hook, which starts from the first revision.
fn vector_hook_name(engine: &super::VectorEngineIdentity, root: &str) -> String {
    let model = engine.model.as_deref().unwrap_or_default();
    format!(
        "{VECTOR_HOOK_PREFIX}{VECTOR_RECIPE}:{}/{model}:{root}",
        engine.engine_id
    )
}

fn log_hook_error(hook_name: &str, message: &str) {
    error!(
        target: "app-core::plugin_background_driver",
        export_kind = "change_hook_coordinator",
        hook_name = hook_name,
        message = message,
        "plugin background driver error"
    );
}
fn external_storage_export(export: &&PublishedBackgroundExport) -> bool {
    matches!(export.kind, BackgroundExportKind::StorageTrigger { .. })
}

fn storage_hook_plugin(registration: &ChangeHookRegistration) -> Option<&str> {
    let suffix = registration.hook_name.strip_prefix(STORAGE_HOOK_PREFIX)?;
    suffix.split(':').next()
}

fn storage_hook_export<'a>(
    exports: &'a [PublishedBackgroundExport],
    registration: &ChangeHookRegistration,
) -> Option<&'a PublishedBackgroundExport> {
    let suffix = registration.hook_name.strip_prefix(STORAGE_HOOK_PREFIX)?;
    let mut parts = suffix.splitn(3, ':');
    let plugin_id = parts.next()?;
    let export_id = parts.next()?;
    let root = parts.next()?;
    if root != registration.scope.project_root {
        return None;
    }
    exports.iter().find(|export| {
        export.plugin_id == plugin_id
            && export.export_id == export_id
            && matches!(export.kind, BackgroundExportKind::StorageTrigger { .. })
    })
}

fn change_hook_delivery_id(export: &PublishedBackgroundExport, source_key: &str) -> String {
    format!(
        "change_hook:{}:{}:{source_key}",
        export.plugin_id, export.export_id
    )
}

fn change_hook_payload(project_root: &str, batch: &lumvise_db_core::ChangeBatch) -> Result<Value> {
    let request = StorageTriggerRequest {
        project_root: project_root.to_owned(),
        base_revision: batch.base_revision,
        target_revision: batch.target_revision,
        changed: batch
            .changed
            .iter()
            .map(|changed| StorageTriggerChanged {
                entity_id: changed.element_id.clone(),
                entity_kind: changed.entity_kind.clone(),
                disposition: match changed.disposition {
                    ChangeDisposition::Upserted => StorageTriggerDisposition::Upserted,
                    ChangeDisposition::Removal => StorageTriggerDisposition::Removal,
                },
            })
            .collect(),
    };
    request.to_value().map_err(|error| {
        AppCoreError::invalid_value(error.to_string(), "valid StorageTrigger batch")
    })
}

fn semantic_result_error(operation: &str, result: SemanticResult) -> AppCoreError {
    AppCoreError::unsupported(
        operation,
        format!("unexpected semantic persistence result: {result:?}"),
    )
}

fn relational_result_error(operation: &str, result: RelationalResult) -> AppCoreError {
    AppCoreError::unsupported(
        operation,
        format!("unexpected relational persistence result: {result:?}"),
    )
}

#[cfg(test)]
mod tests;
