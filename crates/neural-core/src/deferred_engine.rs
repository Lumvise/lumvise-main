use crate::error::{NeuralError, Result};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

const DEFAULT_REQUEST_WARMUP_TIMEOUT_MS: u64 = 2_000;
/// Native speech models hold up to 1.65 GB; the next request loads them again.
const IDLE_UNLOAD: Duration = Duration::from_secs(600);

pub(crate) struct DeferredEngine<T, F>
where
    T: Send + Sync + 'static,
    F: Fn() -> Result<T> + Send + Sync,
{
    engine_id: String,
    factory: Arc<F>,
    request_warmup_timeout_ms: u64,
    idle_unload: Duration,
    state: Arc<Mutex<DeferredEngineState<T>>>,
    condvar: Arc<Condvar>,
}

enum DeferredEngineState<T> {
    NotReady,
    Initializing,
    Failed(String),
    /// The engine and when it was last requested.
    Ready(Arc<T>, Instant),
}

/// Drops the engine once nobody requested or held it for `idle`. Holds only a weak reference,
/// so replacing a speech service still releases its model at once.
fn unload_when_idle<T: Send + Sync + 'static>(
    state: Weak<Mutex<DeferredEngineState<T>>>,
    idle: Duration,
) {
    std::thread::spawn(move || {
        let mut wait = idle;
        loop {
            std::thread::sleep(wait);
            let Some(state) = state.upgrade() else { return };
            let Ok(mut state) = state.lock() else { return };
            let DeferredEngineState::Ready(engine, last_used) = &mut *state else {
                return;
            };
            if Arc::strong_count(engine) > 1 {
                *last_used = Instant::now();
            }
            wait = idle.saturating_sub(last_used.elapsed());
            if wait.is_zero() {
                *state = DeferredEngineState::NotReady;
                return;
            }
        }
    });
}

impl<T, F> DeferredEngine<T, F>
where
    T: Send + Sync + 'static,
    F: Fn() -> Result<T> + Send + Sync + 'static,
{
    pub(crate) fn new(engine_id: String, factory: F) -> Self {
        Self {
            engine_id,
            factory: Arc::new(factory),
            request_warmup_timeout_ms: DEFAULT_REQUEST_WARMUP_TIMEOUT_MS,
            idle_unload: IDLE_UNLOAD,
            state: Arc::new(Mutex::new(DeferredEngineState::NotReady)),
            condvar: Arc::new(Condvar::new()),
        }
    }

    pub(crate) fn with_warmup_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.request_warmup_timeout_ms = timeout_ms;
        self
    }

    pub(crate) fn warmup(&self) -> Result<()> {
        self.get(None).map(|_| ())
    }

    pub(crate) fn get_ready_for_request(&self) -> Result<Arc<T>> {
        let timeout = Duration::from_millis(self.request_warmup_timeout_ms);
        self.get(Some(timeout))
    }

    fn get(&self, timeout: Option<Duration>) -> Result<Arc<T>> {
        let mut state = self.state.lock().map_err(|_| NeuralError::ProviderFailed {
            provider_id: self.engine_id.clone(),
            message: "failed to lock native engine state".to_string(),
        })?;

        let deadline = timeout.map(|value| Instant::now() + value);
        loop {
            let action = match &mut *state {
                DeferredEngineState::Ready(engine, last_used) => {
                    *last_used = Instant::now();
                    return Ok(Arc::clone(engine));
                }
                DeferredEngineState::Failed(error) => {
                    let current_error = error.clone();
                    *state = DeferredEngineState::NotReady;
                    return Err(NeuralError::ProviderFailed {
                        provider_id: self.engine_id.clone(),
                        message: current_error,
                    });
                }
                DeferredEngineState::Initializing => EngineGetAction::Wait,
                DeferredEngineState::NotReady => EngineGetAction::Init,
            };

            match action {
                EngineGetAction::Wait => {
                    if let Some(deadline) = deadline {
                        let now = Instant::now();
                        if now >= deadline {
                            return Err(NeuralError::WarmingUp {
                                engine_id: self.engine_id.clone(),
                                waited_ms: self.request_warmup_timeout_ms,
                            });
                        }
                        let remaining = deadline.saturating_duration_since(now);
                        let wait_result =
                            self.condvar.wait_timeout(state, remaining).map_err(|_| {
                                NeuralError::ProviderFailed {
                                    provider_id: self.engine_id.clone(),
                                    message: "failed to wait for native engine readiness"
                                        .to_string(),
                                }
                            })?;
                        state = wait_result.0;
                        if wait_result.1.timed_out() {
                            return Err(NeuralError::WarmingUp {
                                engine_id: self.engine_id.clone(),
                                waited_ms: self.request_warmup_timeout_ms,
                            });
                        }
                        continue;
                    }
                    state = self
                        .condvar
                        .wait(state)
                        .map_err(|_| NeuralError::ProviderFailed {
                            provider_id: self.engine_id.clone(),
                            message: "failed to wait for native engine readiness".to_string(),
                        })?;
                }
                EngineGetAction::Init => {
                    if timeout.is_none() {
                        *state = DeferredEngineState::Initializing;
                        drop(state);
                        let engine = self.initialize_once();
                        let mut state =
                            self.state.lock().map_err(|_| NeuralError::ProviderFailed {
                                provider_id: self.engine_id.clone(),
                                message: "failed to restore native engine state after init"
                                    .to_string(),
                            })?;
                        match engine {
                            Ok(engine) => {
                                let ready = Arc::new(engine);
                                *state =
                                    DeferredEngineState::Ready(Arc::clone(&ready), Instant::now());
                                unload_when_idle(Arc::downgrade(&self.state), self.idle_unload);
                                self.condvar.notify_all();
                                return Ok(ready);
                            }
                            Err(error) => {
                                *state = DeferredEngineState::NotReady;
                                self.condvar.notify_all();
                                return Err(error);
                            }
                        }
                    }

                    *state = DeferredEngineState::Initializing;
                    let background_state = Arc::clone(&self.state);
                    let condvar = Arc::clone(&self.condvar);
                    let factory = Arc::clone(&self.factory);
                    let idle_unload = self.idle_unload;

                    std::thread::spawn(move || {
                        let engine = (factory)();

                        let mut state = match background_state.lock() {
                            Ok(guard) => guard,
                            Err(_) => return,
                        };

                        match engine {
                            Ok(engine) => {
                                *state =
                                    DeferredEngineState::Ready(Arc::new(engine), Instant::now());
                                unload_when_idle(Arc::downgrade(&background_state), idle_unload);
                            }
                            Err(error) => {
                                *state = DeferredEngineState::Failed(error.to_string());
                            }
                        }
                        condvar.notify_all();
                    });

                    if let Some(deadline) = deadline {
                        let now = Instant::now();
                        if now >= deadline {
                            return Err(NeuralError::WarmingUp {
                                engine_id: self.engine_id.clone(),
                                waited_ms: self.request_warmup_timeout_ms,
                            });
                        }
                        let remaining = deadline.saturating_duration_since(now);
                        let wait_result =
                            self.condvar.wait_timeout(state, remaining).map_err(|_| {
                                NeuralError::ProviderFailed {
                                    provider_id: self.engine_id.clone(),
                                    message: "failed to wait for native engine readiness"
                                        .to_string(),
                                }
                            })?;
                        state = wait_result.0;
                        if wait_result.1.timed_out() {
                            return Err(NeuralError::WarmingUp {
                                engine_id: self.engine_id.clone(),
                                waited_ms: self.request_warmup_timeout_ms,
                            });
                        }
                        continue;
                    }

                    state = self
                        .condvar
                        .wait(state)
                        .map_err(|_| NeuralError::ProviderFailed {
                            provider_id: self.engine_id.clone(),
                            message: "failed to wait for native engine readiness".to_string(),
                        })?;
                }
            }
        }
    }

    fn initialize_once(&self) -> Result<T> {
        (self.factory)()
    }
}

enum EngineGetAction {
    Wait,
    Init,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[derive(Debug)]
    struct FakeEngine {
        marker: u32,
    }

    #[test]
    fn deferred_engine_builds_once_and_reuses_result() {
        let counter = Arc::new(AtomicUsize::new(0));
        let factory_counter = Arc::clone(&counter);
        let engine = DeferredEngine::new("fake".to_string(), move || {
            factory_counter.fetch_add(1, Ordering::SeqCst);
            Ok(FakeEngine { marker: 7 })
        })
        .with_warmup_timeout_ms(200);

        let first = engine.get_ready_for_request().unwrap();
        let second = engine.get_ready_for_request().unwrap();

        assert_eq!(first.marker, 7);
        assert_eq!(second.marker, 7);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn deferred_engine_unloads_only_when_idle_and_loads_again() {
        let loads = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&loads);
        let mut engine = DeferredEngine::new("fake".to_string(), move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(FakeEngine { marker: 7 })
        });
        engine.idle_unload = Duration::from_millis(50);
        let released = |model: &Weak<FakeEngine>| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while model.strong_count() > 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            model.strong_count() == 0
        };

        // Requested in the foreground, then in the background: both paths must unload.
        for load in 1..=2 {
            let in_use = if load == 1 {
                engine.get(None).unwrap()
            } else {
                engine.get_ready_for_request().unwrap()
            };
            std::thread::sleep(Duration::from_millis(200));
            assert!(
                Arc::ptr_eq(&in_use, &engine.get(None).unwrap()),
                "a model in use must stay loaded"
            );
            assert_eq!(loads.load(Ordering::SeqCst), load);
            let model = Arc::downgrade(&in_use);
            drop(in_use);
            assert!(released(&model), "load {load} never unloaded");
        }
    }

    #[test]
    fn deferred_engine_retries_after_failure_without_caching() {
        let attempt = Arc::new(AtomicUsize::new(0));
        let attempt_tracker = Arc::clone(&attempt);
        let engine = DeferredEngine::new("fake".to_string(), move || {
            let value = attempt_tracker.fetch_add(1, Ordering::SeqCst);
            if value == 0 {
                return Err(NeuralError::ProviderFailed {
                    provider_id: "fake".to_string(),
                    message: "first attempt fails".to_string(),
                });
            }
            Ok(FakeEngine { marker: 9 })
        })
        .with_warmup_timeout_ms(200);

        assert!(engine.get_ready_for_request().is_err());
        let second = engine.get_ready_for_request().unwrap();

        assert_eq!(second.marker, 9);
        assert_eq!(attempt.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn deferred_engine_wait_times_out_with_warming_up_signal() {
        let engine = DeferredEngine::new("fake".to_string(), || {
            std::thread::sleep(Duration::from_millis(200));
            Ok(FakeEngine { marker: 11 })
        })
        .with_warmup_timeout_ms(50);

        let result = engine.get_ready_for_request().err();

        assert!(result.is_some());
        let error = result.unwrap();
        let message = error.to_string();
        assert!(message.contains("still warming up"));
        assert!(message.contains("fake"));
    }
}
