//! Private ownership of persistent Codex app-server turns for both provider interfaces.
//! Completion and streaming share process, thread, deadline, and failure cleanup.
use super::{CodexAppServerSession, CodexProvider, CodexTurnOutput, codex_app_server_key};
use crate::error::{NeuralError, Result};
use crate::llm_providers::LlmRequest;
use crate::llm_providers::contract::{LlmStreamEventSink, ProviderCallControl};
use crate::process::StreamControl;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

type CodexSessionSlot = Mutex<Option<CodexAppServerSession>>;
pub(super) type CodexSessions = HashMap<String, CodexSessionEntry>;
const MAX_IDLE_CODEX_SERVERS: usize = 8;

pub(super) struct CodexSessionEntry {
    slot: Arc<CodexSessionSlot>,
    last_used: Instant,
}

pub(super) struct CodexInvocation<'a> {
    started: Instant,
    timeout: Duration,
    caller: Option<&'a dyn ProviderCallControl>,
    pub(super) stream: StreamControl,
}

impl<'a> CodexInvocation<'a> {
    pub(super) fn new(
        timeout: Duration,
        caller: Option<&'a dyn ProviderCallControl>,
        stream: StreamControl,
    ) -> Self {
        Self {
            started: Instant::now(),
            // Background assistant turns have their own provider budget. The
            // caller still enforces a shorter foreground invocation deadline.
            timeout,
            caller,
            stream,
        }
    }

    pub(super) fn check(&self, command: &str) -> Result<()> {
        if self.stream.is_cancelled() || self.caller.is_some_and(|caller| caller.is_cancelled()) {
            return Err(NeuralError::ProcessCancelled {
                command: command.into(),
            });
        }
        if self
            .stream
            .remaining()
            .is_some_and(|remaining| remaining.is_zero())
            || self.started.elapsed() >= self.timeout
            || self.caller.is_some_and(|caller| caller.is_expired())
        {
            return Err(NeuralError::ProcessTimeout {
                command: command.into(),
                timeout_ms: self.timeout.as_millis() as u64,
            });
        }
        Ok(())
    }

    pub(super) fn write(
        &self,
        stdin: &mut Option<std::process::ChildStdin>,
        bytes: Vec<u8>,
        command: &str,
    ) -> Result<()> {
        self.check(command)?;
        let pipe = stdin.take().ok_or_else(|| super::missing_pipe("stdin"))?;
        let writer = crate::process::write_stdin(pipe, bytes);
        *stdin = Some(crate::process::await_pipe(
            &writer,
            command,
            "writable Codex stdin",
            || {
                self.check(command)?;
                Ok(Duration::from_millis(5))
            },
        )?);
        Ok(())
    }
}

impl CodexProvider {
    pub(super) fn app_server_turn(
        &self,
        request: &LlmRequest,
        caller: Option<&dyn ProviderCallControl>,
        stream: StreamControl,
        on_event: &mut LlmStreamEventSink<'_>,
    ) -> Result<CodexTurnOutput> {
        let timeout = self
            .config
            .spawn
            .as_ref()
            .ok_or_else(|| super::missing_spawn("codex"))?
            .timeout();
        let invocation = CodexInvocation::new(timeout, caller, stream);
        let invocation = &invocation;
        invocation.check(&self.config.provider_id)?;
        if request
            .conversation_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
        {
            // A one-shot owns its process locally, including failures during initialization.
            let mut session = CodexAppServerSession::spawn(&self.config, request, invocation)?;
            return session.run_turn(request, invocation, on_event);
        }
        let key = codex_app_server_key(request);
        let slot = self.app_server_session_slot(&key)?;
        let result = (|| {
            let mut session = self.lock_app_server_session(&slot, invocation)?;
            self.prepare_app_server_session(&mut session, request, invocation)?;
            let result = session
                .as_mut()
                .ok_or_else(|| missing_session(&key))?
                .run_turn(request, invocation, on_event);
            if result.is_err() {
                session.take();
            }
            result
        })();
        drop(slot);
        self.release_app_server_session(&key, result.is_err())?;
        result
    }

    fn app_server_session_slot(&self, key: &str) -> Result<Arc<CodexSessionSlot>> {
        // One conversation keeps one app-server (and its thread). A replaced
        // scoped URL recycles that slot's process, never adds a new one.
        // Never retain the registry lock during provider I/O or process cleanup.
        let mut sessions = self
            .app_server_sessions
            .lock()
            .map_err(|_| missing_session("poisoned session registry"))?;
        let entry = sessions
            .entry(key.into())
            .or_insert_with(|| CodexSessionEntry {
                slot: Arc::new(Mutex::new(None)),
                last_used: Instant::now(),
            });
        Ok(Arc::clone(&entry.slot))
    }

    fn release_app_server_session(&self, key: &str, failed: bool) -> Result<()> {
        let evicted = {
            let mut sessions = self
                .app_server_sessions
                .lock()
                .map_err(|_| missing_session("poisoned session registry"))?;
            if let Some(entry) = sessions.get_mut(key) {
                entry.last_used = Instant::now();
            }
            evict_idle_sessions(&mut sessions, failed.then_some(key))
        };
        // Dropping an evicted entry kills/reaps its child outside the registry lock.
        drop(evicted);
        Ok(())
    }

    fn lock_app_server_session<'a>(
        &self,
        slot: &'a CodexSessionSlot,
        invocation: &CodexInvocation<'_>,
    ) -> Result<MutexGuard<'a, Option<CodexAppServerSession>>> {
        loop {
            invocation.check(&self.config.provider_id)?;
            match slot.try_lock() {
                Ok(session) => return Ok(session),
                Err(TryLockError::Poisoned(_)) => {
                    return Err(missing_session("poisoned Codex conversation"));
                }
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    fn prepare_app_server_session(
        &self,
        session: &mut Option<CodexAppServerSession>,
        request: &LlmRequest,
        invocation: &CodexInvocation<'_>,
    ) -> Result<()> {
        if session
            .as_ref()
            .is_some_and(|session| session.is_compatible(&self.config, request))
        {
            return Ok(());
        }
        session.take();
        *session = Some(CodexAppServerSession::spawn(
            &self.config,
            request,
            invocation,
        )?);
        Ok(())
    }
}

fn evict_idle_sessions(
    sessions: &mut CodexSessions,
    failed: Option<&str>,
) -> Vec<CodexSessionEntry> {
    let mut evicted = Vec::new();
    if let Some(key) = failed.filter(|key| {
        sessions
            .get(*key)
            .is_some_and(|entry| Arc::strong_count(&entry.slot) == 1)
    }) {
        evicted.extend(sessions.remove(key));
    }
    // A borrowed Arc includes queued callers, so eviction cannot split one conversation.
    let mut idle = sessions
        .iter()
        .filter(|(_, entry)| Arc::strong_count(&entry.slot) == 1)
        .map(|(key, entry)| (entry.last_used, key.clone()))
        .collect::<Vec<_>>();
    idle.sort();
    let excess = idle.len().saturating_sub(MAX_IDLE_CODEX_SERVERS);
    evicted.extend(
        idle.into_iter()
            .take(excess)
            .filter_map(|(_, key)| sessions.remove(&key)),
    );
    evicted
}

fn missing_session(value: &str) -> NeuralError {
    NeuralError::InvalidValue {
        value: value.into(),
        expected: "available persistent Codex app-server session".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scoped_request(conversation_id: Option<&str>, epoch: u64) -> LlmRequest {
        LlmRequest {
            messages: Vec::new(),
            stream: true,
            provider_id: Some("codex".into()),
            model: None,
            conversation_id: conversation_id.map(str::to_owned),
            provider_session_id: None,
            mcp_servers: vec![crate::llm_providers::LlmMcpServerConfig {
                name: "lumvise-assistant".into(),
                url: format!(
                    "http://127.0.0.1:4180/api/scoped-plugin-mcp/messages/assistant_session/builtin.assistant/session-a/{epoch}"
                ),
            }],
            modality_inputs: Vec::new(),
            options: Default::default(),
        }
    }

    #[test]
    fn app_server_key_survives_epoch_change_within_one_conversation() {
        let first = codex_app_server_key(&scoped_request(Some("session-a"), 1));
        let next_epoch = codex_app_server_key(&scoped_request(Some("session-a"), 2));
        let other_conversation = codex_app_server_key(&scoped_request(Some("session-b"), 1));

        assert_eq!(first, next_epoch);
        assert_ne!(first, other_conversation);
    }

    #[test]
    fn app_server_key_uses_scoped_urls_only_without_a_conversation() {
        let first = codex_app_server_key(&scoped_request(None, 1));
        let next_epoch = codex_app_server_key(&scoped_request(None, 2));

        assert_ne!(first, next_epoch);
    }

    #[test]
    fn background_turn_uses_configured_deadline_beyond_sixty_seconds() {
        let mut invocation =
            CodexInvocation::new(Duration::from_secs(180), None, StreamControl::unbounded());
        invocation.started = Instant::now() - Duration::from_secs(61);
        assert!(
            invocation.check("codex").is_ok(),
            "active background turn must survive 60s"
        );
        invocation.started = Instant::now() - Duration::from_secs(181);
        assert!(matches!(
            invocation.check("codex"),
            Err(NeuralError::ProcessTimeout {
                timeout_ms: 180_000,
                ..
            })
        ));
    }
}

#[cfg(test)]
mod eviction_regressions {
    use super::*;

    fn idle_slots() -> CodexSessions {
        (0..9)
            .map(|index| {
                (
                    index.to_string(),
                    CodexSessionEntry {
                        slot: Arc::new(Mutex::new(None)),
                        last_used: Instant::now() - Duration::from_secs(9 - index),
                    },
                )
            })
            .collect()
    }

    #[test]
    fn borrowed_or_queued_slot_cannot_be_evicted_until_its_last_caller_releases_it() {
        let mut sessions = idle_slots();
        let queued = Arc::clone(&sessions["0"].slot);
        assert!(evict_idle_sessions(&mut sessions, None).is_empty());
        assert_eq!(sessions.len(), 9);
        drop(queued);
        assert_eq!(evict_idle_sessions(&mut sessions, None).len(), 1);
        assert_eq!(sessions.len(), 8);
        assert!(!sessions.contains_key("0"));
    }

    #[test]
    fn failed_slot_cleanup_keeps_all_eight_healthy_idle_conversations() {
        let mut sessions = idle_slots();
        assert_eq!(evict_idle_sessions(&mut sessions, Some("8")).len(), 1);
        assert_eq!(sessions.len(), 8);
        assert!(sessions.contains_key("0"));
        assert!(!sessions.contains_key("8"));
    }
}
