//! Private CLI launch policy. All neural CLI adapters call `cli_command` so GUI
//! launches resolve both the executable and its shebang interpreter consistently.
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) fn cli_command(program: &str, overrides: &[(OsString, OsString)]) -> Command {
    let environment = |name: &str| {
        overrides
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var_os(name))
    };
    let inherited = environment("PATH").unwrap_or_default();
    let candidates = installation_bins(&environment);
    let executable = resolve_executable(program, &inherited, &candidates, environment("PATHEXT"));
    let mut command = Command::new(&executable);
    command.envs(overrides.iter().cloned());
    let paths = child_search_path(&executable, &inherited, &candidates);
    if let Ok(path) = std::env::join_paths(paths) {
        command.env("PATH", path);
    }
    command
}

fn installation_bins(environment: &impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    #[cfg(unix)]
    {
        let home = environment("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .or_else(dirs::home_dir);
        let mut bins = home.as_deref().map(unix_user_bins).unwrap_or_default();
        let insertion = usize::from(!bins.is_empty());
        bins.splice(
            insertion..insertion,
            ["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin"].map(PathBuf::from),
        );
        bins.retain(|path| path.is_dir());
        bins
    }
    #[cfg(windows)]
    {
        windows_bins(environment)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = environment;
        Vec::new()
    }
}

#[cfg(unix)]
fn unix_user_bins(home: &Path) -> Vec<PathBuf> {
    let mut bins = [
        ".local/bin",
        ".cargo/bin",
        ".volta/bin",
        ".bun/bin",
        ".npm-global/bin",
        ".fnm/current/bin",
        ".local/share/fnm/aliases/default/bin",
        ".asdf/shims",
        ".local/share/mise/shims",
    ]
    .map(|path| home.join(path))
    .to_vec();
    let mut versions = std::fs::read_dir(home.join(".nvm/versions/node"))
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    versions.sort_by_key(|path| node_version(path));
    bins.extend(versions.into_iter().rev().map(|path| path.join("bin")));
    bins
}

#[cfg(unix)]
fn node_version(path: &Path) -> (Vec<u64>, OsString) {
    let name = path.file_name().unwrap_or_default();
    let numbers = name
        .to_string_lossy()
        .trim_start_matches('v')
        .split('.')
        .map(|part| part.parse().unwrap_or(0))
        .collect();
    (numbers, name.to_owned())
}

#[cfg(windows)]
fn windows_bins(environment: &impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    [
        ("APPDATA", "npm"),
        ("LOCALAPPDATA", "Programs/claude"),
        ("LOCALAPPDATA", "Microsoft/WinGet/Links"),
        ("USERPROFILE", ".local/bin"),
        ("USERPROFILE", ".cargo/bin"),
        ("ProgramFiles", "nodejs"),
    ]
    .into_iter()
    .filter_map(|(key, suffix)| environment(key).map(|root| PathBuf::from(root).join(suffix)))
    .filter(|path| path.is_dir())
    .collect()
}

fn resolve_executable(
    program: &str,
    inherited: &OsStr,
    bins: &[PathBuf],
    pathext: Option<OsString>,
) -> PathBuf {
    if program.contains('/') || (cfg!(windows) && program.contains('\\')) {
        return PathBuf::from(program);
    }
    let names = executable_names(program, pathext);
    std::env::split_paths(inherited)
        .chain(bins.iter().cloned())
        .find_map(|bin| {
            names
                .iter()
                .map(|name| bin.join(name))
                .find(|path| executable_file(path))
        })
        .map(|path| absolute_search_result(&path))
        .unwrap_or_else(|| program.into())
}

fn executable_names(program: &str, pathext: Option<OsString>) -> Vec<OsString> {
    let mut names = vec![OsString::from(program)];
    if cfg!(windows) && Path::new(program).extension().is_none() {
        let extensions = pathext.unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into());
        names.extend(
            extensions
                .to_string_lossy()
                .split(';')
                .filter(|ext| !ext.is_empty())
                .map(|ext| OsString::from(format!("{program}{ext}"))),
        );
    }
    names
}

fn absolute_search_result(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_owned();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_owned())
}

fn executable_file(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn child_search_path(executable: &Path, inherited: &OsStr, bins: &[PathBuf]) -> Vec<PathBuf> {
    let parent = executable
        .parent()
        .filter(|path| !path.as_os_str().is_empty());
    let mut paths = Vec::new();
    for path in parent
        .into_iter()
        .map(Path::to_owned)
        .chain(bins.iter().cloned())
        .chain(std::env::split_paths(inherited))
    {
        // One unrepresentable explicit parent must not discard every usable interpreter path.
        if std::env::join_paths([&path]).is_err() {
            continue;
        }
        if !paths
            .iter()
            .any(|existing: &PathBuf| same_path(existing, &path))
        {
            paths.push(path);
        }
    }
    paths
}

fn same_path(left: &Path, right: &Path) -> bool {
    if cfg!(windows) {
        return left
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy());
    }
    left == right
}

#[cfg(test)]
#[path = "cli_environment_tests.rs"]
mod tests;
