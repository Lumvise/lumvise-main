use super::*;

#[cfg(unix)]
struct FakeGenerationCli {
    folder: tempfile::TempDir,
}

#[cfg(unix)]
impl FakeGenerationCli {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().unwrap();
        for path in [
            "bin",
            "user-codex",
            "user-claude",
            "project/.codex",
            "project/.claude",
        ] {
            std::fs::create_dir_all(folder.path().join(path)).unwrap();
        }
        std::fs::write(folder.path().join("user-codex/auth.json"), "test-login").unwrap();
        std::fs::write(
            folder.path().join("user-claude/.credentials.json"),
            "test-login",
        )
        .unwrap();
        std::fs::write(folder.path().join("user-codex/config.toml"),
            "model_provider = 'test-engine'\n[mcp_servers.lovable]\nurl = 'https://mcp.lovable.dev/mcp'\n[model_providers.test-engine]\nname = 'Test'\n").unwrap();
        for path in [
            "project/.codex/config.toml",
            "project/.claude/settings.json",
            "project/.mcp.json",
        ] {
            std::fs::write(folder.path().join(path), "project-config-must-not-load").unwrap();
        }
        for name in ["codex", "claude"] {
            let path = folder.path().join("bin").join(name);
            std::fs::write(&path, include_str!("tests/generation_cli.sh")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self { folder }
    }

    fn verify_in_child(&self, test_name: &str) {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name, "--nocapture"])
            .env("LUMVISE_GENERATION_FIXTURE", self.folder.path())
            .env("TMPDIR", self.folder.path())
            .env("CODEX_HOME", self.folder.path().join("user-codex"))
            .env("CLAUDE_CONFIG_DIR", self.folder.path().join("user-claude"))
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.folder.path().join("bin").display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env_remove("LUMVISE_NATIVE_LLM_CODEX_COMMAND")
            .env_remove("LUMVISE_NATIVE_LLM_CLAUDE_COMMAND")
            .current_dir(self.folder.path().join("project"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // An active MCP connection keeps its input open for the entire generation.
        let _protocol_input = child.stdin.take().unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn generation_commands_isolate_personal_mcp_and_keep_login() {
    let Some(fixture) = std::env::var_os("LUMVISE_GENERATION_FIXTURE") else {
        return FakeGenerationCli::new().verify_in_child(
            "project_execution::tests::generation_commands_isolate_personal_mcp_and_keep_login",
        );
    };
    let fixture = PathBuf::from(fixture);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for engine in [NativeLlmEngine::Codex, NativeLlmEngine::Claude] {
        let (command, isolation) = engine
            .generation_command(
                &fixture.join("project"),
                &fixture.join("output.json"),
                "analyze source".into(),
            )
            .unwrap();
        assert_eq!(
            command.as_std().get_current_dir(),
            Some(codex_assistant_workdir().unwrap().as_path())
        );
        let home = command
            .as_std()
            .get_envs()
            .find(|(key, _)| *key == "CODEX_HOME")
            .and_then(|(_, value)| value)
            .map(PathBuf::from);
        if matches!(engine, NativeLlmEngine::Codex) {
            assert_ne!(home.as_deref(), Some(fixture.join("user-codex").as_path()));
            let config =
                std::fs::read_to_string(home.as_ref().unwrap().join("config.toml")).unwrap();
            assert!(!config.contains("mcp_servers"));
        }
        let output = runtime
            .block_on(native_command::capture_native_command(
                command,
                Duration::from_secs(5),
            ))
            .unwrap();
        assert!(
            output.status.success(),
            "{}: {}",
            engine.name(),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"{\"result\":\"generated summary\"}\n");
        drop(isolation);
        assert!(
            home.is_none_or(|path| !path.exists()),
            "isolated login directory leaked"
        );
    }
}

#[cfg(unix)]
#[test]
fn generation_clis_receive_eof_while_mcp_stdin_stays_open() {
    let Some(fixture) = std::env::var_os("LUMVISE_GENERATION_FIXTURE") else {
        return FakeGenerationCli::new().verify_in_child(
            "project_execution::tests::generation_clis_receive_eof_while_mcp_stdin_stays_open",
        );
    };
    verify_eof_generation_clis(Path::new(&fixture));
}

#[cfg(unix)]
fn verify_eof_generation_clis(fixture: &Path) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut failures = Vec::new();
    for engine in [NativeLlmEngine::Codex, NativeLlmEngine::Claude] {
        if let Err(error) = verify_eof_generation_cli(&runtime, engine, fixture) {
            failures.push(format!("{}: {error}", engine.name()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[cfg(unix)]
fn verify_eof_generation_cli(
    runtime: &tokio::runtime::Runtime,
    engine: NativeLlmEngine,
    fixture: &Path,
) -> Result<(), String> {
    let project = fixture.join("project");
    let output_path = fixture.join("output.json");
    let (command, _isolation) = engine
        .generation_command(&project, &output_path, "analyze source".into())
        .unwrap();
    let output = runtime.block_on(native_command::capture_native_command(
        command,
        // This checks EOF isolation, not shell startup speed under parallel compilation.
        Duration::from_secs(5),
    ))?;
    assert!(output.status.success(), "{}: {:?}", engine.name(), output);
    assert_eq!(output.stdout, b"{\"result\":\"generated summary\"}\n");
    Ok(())
}

#[test]
fn reconnect_backoff_doubles_to_its_cap_and_logs_each_wait_once() {
    let mut backoff = ReconnectBackoff::new(Duration::from_secs(1), Duration::from_secs(30));
    let steps: Vec<(u64, bool)> = (0..8)
        .map(|_| {
            let (wait, log) = backoff.after_failure();
            (wait.as_secs(), log)
        })
        .collect();
    assert_eq!(
        steps,
        [
            (1, true),
            (2, true),
            (4, true),
            (8, true),
            (16, true),
            (30, true),
            (30, false),
            (30, false),
        ]
    );
    backoff.reset();
    assert_eq!(backoff.after_failure(), (Duration::from_secs(1), true));
}
