//! Codex CLI isolation shared by Assistant turns and background generation.
//! Callers keep the guard alive until the child exits; auth and engine settings
//! survive sanitization, while personal MCP servers and project config do not.
use super::{codex_assistant_workdir, isolated_codex_home};
use crate::error::Result;
use crate::llm_providers::LlmRequest;
use std::path::PathBuf;
use std::process::Command;

pub struct CodexCliIsolation {
    pub(super) home: PathBuf,
    pub(super) workdir: PathBuf,
}

impl CodexCliIsolation {
    /// Isolates a generation job without granting it any MCP servers.
    /// Example: `let isolation = CodexCliIsolation::for_generation()?;`
    pub fn for_generation() -> Result<Self> {
        Self::for_request(None)
    }

    pub(super) fn for_request(request: Option<&LlmRequest>) -> Result<Self> {
        Ok(Self {
            workdir: codex_assistant_workdir()?,
            home: isolated_codex_home(request)?,
        })
    }

    /// Applies the isolated config and neutral cwd before spawning Codex.
    /// Example: `isolation.apply(&mut std::process::Command::new("codex"));`
    pub fn apply(&self, command: &mut Command) {
        command
            .env("CODEX_HOME", &self.home)
            .current_dir(&self.workdir);
    }
}

impl Drop for CodexCliIsolation {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}
