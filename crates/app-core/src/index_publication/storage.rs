//! Logical rows only; DB Core owns transactions, SQL, resource encoding and authorization.
use super::*;
use lumvise_db_core::{
    DbError, PluginDataExpectedValue, PluginDataMutation, RelationalOperation,
    RelationalPersistence, RelationalResult,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use sha2::{Digest, Sha256};

const OWNER: &str = "app.index-publication";
const TABLE: &str = "source-publications";
const UNFINISHED_KEY: &str = "unfinished-import";
pub(crate) const PRODUCER_PREFIX: &str = "producer:";

#[derive(Clone)]
pub(super) struct CheckpointRows {
    relational: Arc<dyn RelationalPersistence>,
    prefix: String,
    invocations: IndexPublicationInvocations,
}

impl CheckpointRows {
    pub(super) fn producer_selection_id(&self) -> String {
        format!("{PRODUCER_PREFIX}{}", self.prefix.trim_end_matches('/'))
    }

    pub(super) fn new(
        relational: Arc<dyn RelationalPersistence>,
        binding: &IndexCheckoutBinding,
    ) -> Result<Self> {
        Self::namespace(relational, binding)
    }

    pub(super) fn source_route(
        relational: Arc<dyn RelationalPersistence>,
        binding: &IndexCheckoutBinding,
    ) -> Result<Self> {
        Self::namespace(
            relational,
            &(
                "logical-source-route-1",
                &binding.client_instance_id,
                &binding.checkout_id,
                &binding.project_id,
                &binding.provider_instance_id,
                &binding.selection_id,
                &binding.source_context,
            ),
        )
    }

    fn namespace(
        relational: Arc<dyn RelationalPersistence>,
        identity: &impl Serialize,
    ) -> Result<Self> {
        let bytes = serde_json::to_vec(identity).map_err(DbError::from)?;
        Ok(Self {
            relational,
            prefix: format!("{:x}/", Sha256::digest(bytes)),
            invocations: IndexPublicationInvocations::Inherited,
        })
    }

    pub(super) fn use_invocations(&mut self, invocations: IndexPublicationInvocations) {
        self.invocations = invocations;
    }

    /// Remembers across app starts whether parts of a first import are still to be stored.
    pub(super) fn set_unfinished(
        &self,
        unfinished: bool,
        control: &InvocationControl,
    ) -> Result<()> {
        if self.get::<bool>(UNFINISHED_KEY, control)?.is_some() == unfinished {
            return Ok(());
        }
        let row = if unfinished {
            self.put(UNFINISHED_KEY, &true)?
        } else {
            self.delete(UNFINISHED_KEY)
        };
        self.apply(vec![row], control)
    }

    pub(super) fn ensure(&self, control: &InvocationControl) -> Result<()> {
        self.execute(
            RelationalOperation::EnsurePluginDataTable {
                plugin_id: OWNER.into(),
                table_name: TABLE.into(),
                schema: json!({"owner":"source-publication-checkpoint"}),
            },
            control,
        )?;
        Ok(())
    }

    pub(super) fn get<T: DeserializeOwned>(
        &self,
        suffix: &str,
        control: &InvocationControl,
    ) -> Result<Option<T>> {
        let result = self.execute(
            RelationalOperation::GetPluginData {
                plugin_id: OWNER.into(),
                table_name: TABLE.into(),
                row_key: self.key(suffix),
            },
            control,
        )?;
        let RelationalResult::PluginDataRow(row) = result else {
            return Err(invalid_checkpoint(suffix, "a portable plugin row result"));
        };
        row.map(|row| {
            serde_json::from_value(row.value)
                .map_err(|_| invalid_checkpoint(suffix, std::any::type_name::<T>()))
        })
        .transpose()
    }

    pub(super) fn scan<T: DeserializeOwned>(
        &self,
        suffix: &str,
        control: &InvocationControl,
    ) -> Result<Vec<T>> {
        let mut after_key = None;
        let mut rows = Vec::new();
        loop {
            let result = self.execute(
                RelationalOperation::PagePluginData {
                    plugin_id: OWNER.into(),
                    table_name: TABLE.into(),
                    key_prefix: Some(self.key(suffix)),
                    after_key,
                    limit: 1000,
                },
                control,
            )?;
            let RelationalResult::PluginDataPage(page) = result else {
                return Err(invalid_checkpoint(suffix, "a portable plugin row page"));
            };
            for row in page.rows {
                rows.push(
                    serde_json::from_value(row.value)
                        .map_err(|_| invalid_checkpoint(row.row_key, std::any::type_name::<T>()))?,
                );
            }
            after_key = page.next_after_key;
            if after_key.is_none() {
                return Ok(rows);
            }
        }
    }

    pub(super) fn put(&self, suffix: &str, value: &impl Serialize) -> Result<PluginDataMutation> {
        Ok(PluginDataMutation::Put {
            table_name: TABLE.into(),
            row_key: self.key(suffix),
            value: serde_json::to_value(value).map_err(DbError::from)?,
        })
    }

    pub(super) fn delete(&self, suffix: &str) -> PluginDataMutation {
        PluginDataMutation::Delete {
            table_name: TABLE.into(),
            row_key: self.key(suffix),
        }
    }

    pub(super) fn require(&self, header: Option<&CheckpointHeader>) -> Result<PluginDataMutation> {
        self.require_value("header", header)
    }

    pub(super) fn require_value<T: Serialize>(
        &self,
        suffix: &str,
        value: Option<&T>,
    ) -> Result<PluginDataMutation> {
        let expected = value
            .map(serde_json::to_value)
            .transpose()
            .map_err(DbError::from)?
            .map_or(
                PluginDataExpectedValue::Absent,
                PluginDataExpectedValue::Present,
            );
        Ok(PluginDataMutation::RequireValue {
            table_name: TABLE.into(),
            row_key: self.key(suffix),
            expected,
        })
    }

    pub(super) fn apply(
        &self,
        mutations: Vec<PluginDataMutation>,
        control: &InvocationControl,
    ) -> Result<()> {
        let result = self.execute(
            RelationalOperation::ApplyMutations {
                plugin_id: OWNER.into(),
                mutations,
            },
            control,
        )?;
        if !matches!(result, RelationalResult::PluginDataMutations(_)) {
            return Err(invalid_checkpoint(
                TABLE,
                "an atomic plugin row mutation result",
            ));
        }
        Ok(())
    }

    fn execute(
        &self,
        operation: RelationalOperation,
        control: &InvocationControl,
    ) -> Result<RelationalResult> {
        let control = self.invocations.operation(control);
        Ok(self.relational.execute(operation, &control)?)
    }

    fn key(&self, suffix: &str) -> String {
        format!("{}{suffix}", self.prefix)
    }
}

/// Forgets what the checkout behind an emptied producer pin published; its next import
/// attaches like a new checkout.
pub(crate) fn forget_checkout(
    relational: Arc<dyn RelationalPersistence>,
    producer_selection_id: &str,
) -> Result<()> {
    let digest = producer_selection_id.trim_start_matches(PRODUCER_PREFIX);
    forget_rows(relational, format!("{digest}/"))
}

/// Forgets every checkout and source route of a deleted project, also those whose producer
/// pin is already gone. A left-over checkpoint would make a later import conflict.
pub(crate) fn forget_project_checkouts(
    relational: Arc<dyn RelationalPersistence>,
    project_id: &str,
) -> Result<()> {
    each_checkout(&relational, |rows, owner| {
        if owner == Some(project_id) {
            forget_rows(relational.clone(), rows.prefix.clone())?;
        }
        Ok(())
    })
}

/// Whether a first import of this project stored some of its parts and still has to store the rest.
/// A checkout that stored nothing does not count: it may never be imported again.
/// Example: an upload of the project waits until this is `false`.
pub(crate) fn import_unfinished(
    relational: &Arc<dyn RelationalPersistence>,
    project_id: &str,
) -> Result<bool> {
    let control = InvocationControl::sixty_seconds();
    let mut unfinished = false;
    each_checkout(relational, |rows, owner| {
        unfinished |= owner == Some(project_id)
            && rows.get::<bool>(UNFINISHED_KEY, &control)?.is_some()
            && rows
                .get::<CheckpointHeader>("header", &control)?
                .is_some_and(|header| header.producer_generation > 0);
        Ok(())
    })?;
    Ok(unfinished)
}

/// Visits every checkout with the project it belongs to, without reading its other rows.
fn each_checkout(
    relational: &Arc<dyn RelationalPersistence>,
    mut visit: impl FnMut(&CheckpointRows, Option<&str>) -> Result<()>,
) -> Result<()> {
    let control = InvocationControl::sixty_seconds();
    let mut after_key = None;
    loop {
        let result = relational.execute(
            RelationalOperation::PagePluginData {
                plugin_id: OWNER.into(),
                table_name: TABLE.into(),
                key_prefix: None,
                after_key,
                limit: 1,
            },
            &control,
        )?;
        let RelationalResult::PluginDataPage(page) = result else {
            return Err(invalid_checkpoint(TABLE, "a portable plugin row page"));
        };
        let Some(first) = page.rows.into_iter().next() else {
            return Ok(());
        };
        let Some((digest, _)) = first.row_key.split_once('/') else {
            return Err(invalid_checkpoint(first.row_key, "a checkpoint row key"));
        };
        let rows = CheckpointRows {
            relational: relational.clone(),
            prefix: format!("{digest}/"),
            invocations: IndexPublicationInvocations::AppOwned,
        };
        let owner = match rows.get::<CheckpointHeader>("header", &control)? {
            Some(header) => Some(header.binding.project_id),
            None => rows
                .get::<IndexCheckoutBinding>("binding", &control)?
                .map(|binding| binding.project_id),
        };
        visit(&rows, owner.as_deref())?;
        // '0' follows '/', so this skips the remaining rows of this checkout.
        after_key = Some(format!("{digest}0"));
    }
}

fn forget_rows(relational: Arc<dyn RelationalPersistence>, prefix: String) -> Result<()> {
    let control = InvocationControl::sixty_seconds();
    let rows = CheckpointRows {
        relational,
        prefix,
        invocations: IndexPublicationInvocations::AppOwned,
    };
    rows.ensure(&control)?;
    let mut changes = Vec::new();
    let mut after_key = None;
    loop {
        let result = rows.execute(
            RelationalOperation::PagePluginData {
                plugin_id: OWNER.into(),
                table_name: TABLE.into(),
                key_prefix: Some(rows.prefix.clone()),
                after_key,
                limit: 1000,
            },
            &control,
        )?;
        let RelationalResult::PluginDataPage(page) = result else {
            return Err(invalid_checkpoint(TABLE, "a portable plugin row page"));
        };
        changes.extend(page.rows.into_iter().map(|row| PluginDataMutation::Delete {
            table_name: TABLE.into(),
            row_key: row.row_key,
        }));
        after_key = page.next_after_key;
        if after_key.is_none() {
            break;
        }
    }
    if changes.is_empty() {
        return Ok(());
    }
    rows.apply(changes, &control)
}

pub(super) fn path_key(path: &str) -> String {
    format!("path/{path}")
}
pub(super) fn parser_key(id: &str) -> String {
    format!("parser/{:x}", Sha256::digest(id.as_bytes()))
}
pub(super) fn pending_key(digest: &str, suffix: &str) -> String {
    format!("pending/{digest}/{suffix}")
}
