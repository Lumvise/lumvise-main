use super::*;
use std::os::unix::fs::PermissionsExt;

struct FakeCodexLogin {
    folder: tempfile::TempDir,
}

impl FakeCodexLogin {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir(folder.path().join("personal")).unwrap();
        std::fs::create_dir(folder.path().join("claude-personal")).unwrap();
        std::fs::write(
            folder.path().join("claude-personal/.credentials.json"),
            "fixture-login",
        )
        .unwrap();
        std::fs::write(folder.path().join("personal/auth.json"), "fixture-login").unwrap();
        std::fs::write(
            folder.path().join("personal/config.toml"),
            r#"[mcp_servers.background-job]
command = "uvx"
args = ["mcp-background-job"]
[mcp_servers.background-job.env]
TOKEN = "personal-secret"
[mcp_servers.lovable]
url = "https://mcp.lovable.dev/mcp"
[mcp_servers."quoted.server"]
command = "personal-tool"
env = { TOKEN = "inline-secret" }
"#,
        )
        .unwrap();
        std::fs::write(folder.path().join("codex"), Self::script()).unwrap();
        std::fs::set_permissions(
            folder.path().join("codex"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        std::fs::copy(folder.path().join("codex"), folder.path().join("claude")).unwrap();
        Self { folder }
    }

    fn script() -> &'static str {
        r#"#!/bin/sh
set -eu
case "$0" in
  */claude)
    [ "$PWD" != "$LUMVISE_CODEX_LOGIN_FIXTURE" ] || exit 92
    [ -r "$CLAUDE_CONFIG_DIR/.credentials.json" ] || exit 93
    strict=false; empty=false
    for arg do
      [ "$arg" != '--strict-mcp-config' ] || strict=true
      [ "$arg" != '{"mcpServers":{}}' ] || empty=true
    done
    "$strict" && "$empty" || exit 94
    printf '%s\n' '{"type":"result","result":"isolated summary"}'
    exit 0
    ;;
esac
[ "$CODEX_HOME" != "$LUMVISE_CODEX_LOGIN_FIXTURE/personal" ] || { echo 'personal config exposed' >&2; exit 91; }
[ "$PWD" != "$LUMVISE_CODEX_LOGIN_FIXTURE" ] || exit 92
cmp "$CODEX_HOME/auth.json" "$LUMVISE_CODEX_LOGIN_FIXTURE/personal/auth.json" || exit 93
if grep -q 'lovable' "$CODEX_HOME/config.toml"; then exit 94; fi
cp "$CODEX_HOME/config.toml" "$LUMVISE_CODEX_LOGIN_FIXTURE/spawn-config.toml"
printf '%s\n' "$@" > "$LUMVISE_CODEX_LOGIN_FIXTURE/spawn-args"
while [ "$#" -gt 0 ]; do
  if [ "$1" = '-o' ]; then shift; printf 'isolated summary' > "$1"; fi
  shift
done
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"isolated summary"}}'
"#
    }

    fn verify_in_child(&self, test_name: &str) {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name, "--nocapture"])
            .env("LUMVISE_CODEX_LOGIN_FIXTURE", self.folder.path())
            .env("TMPDIR", self.folder.path())
            .env("CODEX_HOME", self.folder.path().join("personal"))
            .env(
                "CLAUDE_CONFIG_DIR",
                self.folder.path().join("claude-personal"),
            )
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.folder.path().display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .current_dir(self.folder.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

struct GenerationDeadline;

impl ProviderCallControl for GenerationDeadline {
    fn remaining(&self) -> Duration {
        Duration::from_secs(5)
    }
    fn is_cancelled(&self) -> bool {
        false
    }
}

#[test]
fn codex_generation_turns_isolate_personal_config_and_preserve_auth() {
    let Some(fixture) = std::env::var_os("LUMVISE_CODEX_LOGIN_FIXTURE") else {
        return FakeCodexLogin::new().verify_in_child(
            "llm_providers::codex::tests::isolation_tests::codex_generation_turns_isolate_personal_config_and_preserve_auth",
        );
    };
    let fixture = PathBuf::from(fixture);
    let mut config = test_config(String::new());
    config.spawn.as_mut().unwrap().command = fixture.join("codex").to_string_lossy().into();
    config.spawn.as_mut().unwrap().args.clear();
    let mut claude_config = config.clone();
    claude_config.kind = LlmProviderKind::Claude;
    claude_config.provider_id = "claude".into();
    claude_config.spawn.as_mut().unwrap().command = fixture.join("claude").to_string_lossy().into();
    let claude = crate::llm_providers::claude::ClaudeProvider::new(claude_config).unwrap();
    let provider = CodexProvider::new(config, Arc::new(NoHttpClient)).unwrap();
    let mut request = test_request();
    request.mcp_servers.clear();
    request.model = Some("generation-model".into());
    assert_eq!(
        provider.complete(&request).unwrap().content,
        "isolated summary"
    );
    assert_eq!(
        provider
            .complete_controlled(&request, &GenerationDeadline)
            .unwrap()
            .content,
        "isolated summary"
    );
    let events = provider
        .stream(&request, StreamControl::unbounded())
        .unwrap();
    // The fake answers only when it runs isolated; streamed turns deliver its text as a delta.
    assert!(events.contains(&LlmStreamEvent::ContentDelta {
        text: "isolated summary".into()
    }));
    assert_eq!(
        claude.complete(&request).unwrap().content,
        "isolated summary"
    );
    assert_eq!(
        claude
            .complete_controlled(&request, &GenerationDeadline)
            .unwrap()
            .content,
        "isolated summary"
    );
    assert!(
        claude
            .stream(&request, StreamControl::unbounded())
            .unwrap()
            .contains(&LlmStreamEvent::Complete)
    );
    request.model = None;
    assert_eq!(
        provider.complete(&request).unwrap().content,
        "isolated summary"
    );
}

#[test]
fn codex_spawn_config_excludes_personal_mcp_transports() {
    let Some(fixture) = std::env::var_os("LUMVISE_CODEX_LOGIN_FIXTURE") else {
        return FakeCodexLogin::new().verify_in_child(
            "llm_providers::codex::tests::isolation_tests::codex_spawn_config_excludes_personal_mcp_transports",
        );
    };
    verify_personal_codex_transports(Path::new(&fixture));
}

fn verify_personal_codex_transports(fixture: &Path) {
    let mut config = test_config(String::new());
    config.spawn.as_mut().unwrap().command = "codex".into();
    config.spawn.as_mut().unwrap().args.clear();
    let provider = CodexProvider::new(config, Arc::new(NoHttpClient)).unwrap();
    let mut request = test_request();
    request.mcp_servers.clear();
    request.model = Some("generation-model".into());
    let completion = provider.complete(&request).unwrap();
    assert_eq!(completion.content, "isolated summary");
    assert_spawn_config_has_no_personal_servers(fixture);
    provider
        .stream(&request, StreamControl::unbounded())
        .unwrap();
    assert_spawn_config_has_no_personal_servers(fixture);
}

fn assert_spawn_config_has_no_personal_servers(fixture: &Path) {
    let config = std::fs::read_to_string(fixture.join("spawn-config.toml")).unwrap();
    assert_codex_config_excludes_mcp(&config);
    let args = std::fs::read_to_string(fixture.join("spawn-args")).unwrap();
    let lines: Vec<&str> = args.lines().collect();
    for pair in lines.windows(2).filter(|pair| pair[0] == "-c") {
        assert_codex_config_excludes_mcp(pair[1]);
    }
}

fn assert_codex_config_excludes_mcp(config: &str) {
    let parsed: toml::Table = config
        .parse()
        .expect("spawned Codex config/override must parse");
    assert!(
        !parsed.contains_key("mcp_servers"),
        "personal server in spawned config/override: {config}"
    );
}
