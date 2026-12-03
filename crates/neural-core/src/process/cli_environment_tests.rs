use super::*;

struct FakeCliInstallation {
    home: tempfile::TempDir,
}

impl FakeCliInstallation {
    fn new() -> Self {
        Self {
            home: tempfile::tempdir().unwrap(),
        }
    }

    fn install(&self, relative: &str, script: &str) -> PathBuf {
        let path = self.home.path().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn command(&self, program: &str, path: &OsStr) -> Command {
        let overrides = [
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "ProgramFiles",
        ]
        .map(|key| (OsString::from(key), self.home.path().as_os_str().to_owned()));
        let mut overrides = overrides.to_vec();
        overrides.push(("PATH".into(), path.to_owned()));
        overrides.push(("PATHEXT".into(), ".EXE;.CMD;.BAT".into()));
        cli_command(program, &overrides)
    }
}

#[cfg(unix)]
#[test]
fn finder_launch_resolves_user_clis_and_env_node_interpreter() {
    for name in ["codex", "claude", "gemini"] {
        let fixture = FakeCliInstallation::new();
        let executable = fixture.install(&format!(".local/bin/{name}"), "#!/usr/bin/env node\n");
        fixture.install(
            ".local/bin/node",
            "#!/bin/sh\nprintf 'fallback interpreter works'\n",
        );
        let mut command = fixture.command(name, OsStr::new("/usr/bin:/bin:/usr/sbin:/sbin"));
        assert_eq!(command.get_program(), executable);
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"fallback interpreter works");
    }
}

#[cfg(unix)]
#[test]
fn inherited_fake_binary_wins_and_its_own_interpreter_is_prepended() {
    let fixture = FakeCliInstallation::new();
    fixture.install(".local/bin/codex", "#!/bin/sh\nprintf wrong\n");
    let executable = fixture.install("test-bin/codex", "#!/usr/bin/env node\n");
    fixture.install("test-bin/node", "#!/bin/sh\nprintf 'inherited fake wins'\n");
    let path =
        std::env::join_paths([fixture.home.path().join("test-bin"), "/usr/bin".into()]).unwrap();
    let mut command = fixture.command("codex", &path);
    assert_eq!(command.get_program(), executable);
    assert_eq!(command.output().unwrap().stdout, b"inherited fake wins");
    let search = command
        .get_envs()
        .find(|(key, _)| *key == "PATH")
        .unwrap()
        .1
        .unwrap();
    let paths: Vec<_> = std::env::split_paths(search).collect();
    assert_eq!(paths.first(), Some(&fixture.home.path().join("test-bin")));
    assert_eq!(
        paths
            .iter()
            .filter(|path| **path == fixture.home.path().join("test-bin"))
            .count(),
        1
    );
    assert!(paths.contains(&PathBuf::from("/usr/bin")));
}

#[cfg(unix)]
#[test]
fn nvm_versions_sort_numerically_and_supply_node_to_explicit_cli_paths() {
    let fixture = FakeCliInstallation::new();
    for (version, answer) in [
        ("v9.9.9", "old"),
        ("v22.9.0", "older"),
        ("v22.10.0", "newest"),
    ] {
        fixture.install(
            &format!(".nvm/versions/node/{version}/bin/node"),
            &format!("#!/bin/sh\nprintf {answer}\n"),
        );
    }
    for version in ["v9.9.9", "v22.9.0", "v22.10.0"] {
        fixture.install(
            &format!(".nvm/versions/node/{version}/bin/codex"),
            "#!/usr/bin/env node\n",
        );
    }
    let bins = unix_user_bins(fixture.home.path());
    let newest = fixture
        .home
        .path()
        .join(".nvm/versions/node/v22.10.0/bin/codex");
    assert_eq!(
        resolve_executable("codex", OsStr::new("/usr/bin:/bin"), &bins, None),
        newest
    );
    let relative_path = "./.nvm/versions/node/v22.10.0/bin/codex";
    let mut relative = fixture.command(relative_path, OsStr::new("/usr/bin:/bin"));
    assert_eq!(relative.get_program(), relative_path);
    relative.current_dir(fixture.home.path());
    assert_eq!(relative.output().unwrap().stdout, b"newest");
    let absolute = newest;
    let mut command = fixture.command(absolute.to_str().unwrap(), OsStr::new("/usr/bin:/bin"));
    assert_eq!(command.get_program(), absolute);
    assert_eq!(command.output().unwrap().stdout, b"newest");
}

#[cfg(unix)]
#[test]
fn nonexecutable_inherited_file_does_not_shadow_executable_fallback() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = FakeCliInstallation::new();
    let blocked = fixture.install("test-bin/claude", "#!/bin/sh\nprintf wrong\n");
    std::fs::set_permissions(blocked, std::fs::Permissions::from_mode(0o644)).unwrap();
    let expected = fixture.install(".local/bin/claude", "#!/bin/sh\nprintf selected\n");
    let path = std::env::join_paths([fixture.home.path().join("test-bin")]).unwrap();
    let mut command = fixture.command("claude", &path);
    assert_eq!(command.get_program(), expected);
    assert_eq!(command.output().unwrap().stdout, b"selected");
}

#[cfg(windows)]
#[test]
fn windows_user_installations_respect_pathext_and_inherited_precedence() {
    let fixture = FakeCliInstallation::new();
    let fallback = fixture.install("npm/codex.cmd", "@echo off\r\necho fallback\r\n");
    let minimal = std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join("System32"))
        .unwrap();
    let mut command = fixture.command("codex", minimal.as_os_str());
    assert_eq!(command.get_program(), fallback);
    assert_eq!(
        String::from_utf8(command.output().unwrap().stdout)
            .unwrap()
            .trim(),
        "fallback"
    );
    let inherited = fixture.install("test-bin/codex.bat", "@echo off\r\necho inherited\r\n");
    let path = std::env::join_paths([fixture.home.path().join("test-bin"), minimal]).unwrap();
    let mut command = fixture.command("codex", &path);
    assert_eq!(command.get_program(), inherited);
    assert_eq!(
        String::from_utf8(command.output().unwrap().stdout)
            .unwrap()
            .trim(),
        "inherited"
    );
}

#[cfg(unix)]
#[test]
fn explicit_parent_with_path_separator_does_not_discard_other_interpreter_bins() {
    let fixture = FakeCliInstallation::new();
    let executable = fixture.install(
        "external:bin/claude",
        "#!/usr/bin/env lumvise-fixture-node\n",
    );
    fixture.install(
        ".volta/bin/lumvise-fixture-node",
        "#!/bin/sh\nprintf 'separate interpreter bin'\n",
    );
    let mut command = fixture.command(executable.to_str().unwrap(), OsStr::new("/usr/bin:/bin"));
    assert_eq!(command.get_program(), executable);
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"separate interpreter bin");
}
