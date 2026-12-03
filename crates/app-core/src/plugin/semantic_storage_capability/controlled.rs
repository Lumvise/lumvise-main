//! Carries the parent plugin deadline through every semantic storage operation.
use crate::plugin::{
    plugin_host_capabilities::invocation_control, semantic_snapshot_writes::SemanticSnapshotWrites,
};
use lumvise_db_core::{SemanticOperation, SemanticPersistence, SemanticReadiness, SemanticResult};
use lumvise_plugin_runtime::{HostCapabilityError, PluginInvocationContext};
use lumvise_resource_routing::InvocationControl;
use serde_json::Value;

pub(in crate::plugin) fn invoke_controlled(
    semantic: &dyn SemanticPersistence,
    writes: &SemanticSnapshotWrites,
    plugin_id: &str,
    input: Value,
    context: &PluginInvocationContext,
    authority: &crate::plugin::knowledge_authority::KnowledgeAuthority,
) -> Result<Value, HostCapabilityError> {
    let bridge = invocation_control(context);
    let scoped = InvocationSemanticPersistence {
        semantic,
        control: bridge.control(),
        context,
        authority,
    };
    super::invoke_admitted(&scoped, writes, plugin_id, input)
}

pub(super) fn require_recovery_context(input: &Value) -> Result<(), HostCapabilityError> {
    if matches!(
        input["operation"].as_str(),
        Some("inspect_revision_integrity" | "recover_revision_integrity")
    ) {
        return Err(HostCapabilityError::new(
            "storage.semantic",
            "recovery_context_required",
            "unscoped integrity request; expected a controlled direct owner or bound MCP invocation",
            false,
        ));
    }
    Ok(())
}

// Snapshot staging and ordinary reads both pass through this same adapter.
// Their local defaults must never replace the caller's deadline or cancellation.
struct InvocationSemanticPersistence<'a> {
    semantic: &'a dyn SemanticPersistence,
    control: InvocationControl,
    context: &'a PluginInvocationContext,
    authority: &'a crate::plugin::knowledge_authority::KnowledgeAuthority,
}
impl SemanticPersistence for InvocationSemanticPersistence<'_> {
    fn execute(
        &self,
        operation: SemanticOperation,
        _control: &InvocationControl,
    ) -> lumvise_db_core::Result<SemanticResult> {
        crate::plugin::knowledge_authority::semantic_access::KnowledgeSemanticAccess {
            semantic: self.semantic,
            authority: self.authority,
            context: self.context,
            control: &self.control,
        }
        .execute(operation)
    }
    fn readiness(&self) -> lumvise_db_core::Result<SemanticReadiness> {
        self.semantic.readiness()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lumvise_plugin_runtime::PluginInvocationClass;
    use serde_json::json;
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };

    struct BlockingSemanticPersistence {
        started: mpsc::Sender<InvocationControl>,
    }
    impl SemanticPersistence for BlockingSemanticPersistence {
        fn execute(
            &self,
            _operation: SemanticOperation,
            control: &InvocationControl,
        ) -> lumvise_db_core::Result<SemanticResult> {
            self.started.send(control.clone()).unwrap();
            let guard = Instant::now() + Duration::from_secs(2);
            while !control.is_cancelled() && !control.is_expired() && Instant::now() < guard {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(
                control.is_cancelled(),
                "storage must observe parent cancellation before the operation returns"
            );
            Ok(SemanticResult::Element(None))
        }
        fn readiness(&self) -> lumvise_db_core::Result<SemanticReadiness> {
            Ok(SemanticReadiness { ready: true })
        }
    }

    #[test]
    fn storage_inherits_parent_cancellation_and_deadline() {
        let (started_tx, started_rx) = mpsc::channel();
        let persistence = BlockingSemanticPersistence {
            started: started_tx,
        };
        let writes = SemanticSnapshotWrites::new();
        let authority = crate::plugin::knowledge_authority::KnowledgeAuthority::new(
            std::sync::Arc::new(lumvise_db_core::LocalPersistence::in_memory().unwrap()),
            std::sync::Arc::default(),
        );
        // Database setup must not consume the budget for observing in-flight cancellation.
        let context = PluginInvocationContext::new(
            "request",
            "owner",
            PluginInvocationClass::Foreground,
            Instant::now() + Duration::from_secs(5),
        );
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                invoke_controlled(
                    &persistence,
                    &writes,
                    "builtin.semantic",
                    json!({"operation":"element", "semantic_element_id":"test"}),
                    &context,
                    &authority,
                )
            });
            let control = started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(control.deadline(), context.deadline());
            assert!(
                !control.is_expired(),
                "storage must enter before its parent deadline"
            );
            context.cancellation().cancel();
            worker.join().unwrap().unwrap();
            assert!(
                control.is_cancelled(),
                "storage must observe cancellation of its parent plugin invocation"
            );
        });
    }
}

#[cfg(test)]
mod generation_tests;
