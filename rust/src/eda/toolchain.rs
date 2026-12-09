//! Open-source EDA toolchain discovery and version probing.

use crate::eda::runner::run_command;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::env;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolInfo {
    pub name: String,
    pub required: bool,
    pub available: bool,
    pub path: Option<String>,
    pub version: Option<String>,
}

const TOOL_SPECS: &[(&str, &[&str], bool)] = &[
    ("yosys", &["-V"], true),
    ("sby", &["--version"], true),
    ("bitwuzla", &["--version"], true),
    ("z3", &["--version"], false),
    ("iverilog", &["-V"], true),
    ("vvp", &["-V"], true),
    ("verilator", &["--version"], false),
    ("slang", &["--version"], false),
];

fn is_executable_file(path: &Path) -> bool {
    path.is_file()
        && path
            .metadata()
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

pub(crate) fn absolutize_preserving_filename(p: PathBuf) -> PathBuf {
    if let (Some(parent), Some(name)) = (p.parent(), p.file_name()) {
        let dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(canon_dir) = dir.canonicalize() {
            return canon_dir.join(name);
        }
    }
    std::path::absolute(&p).unwrap_or(p)
}

fn push_unique(dirs: &mut Vec<PathBuf>, p: PathBuf) {
    if !p.as_os_str().is_empty() {
        let abs = absolutize_preserving_filename(p);
        if !dirs.contains(&abs) {
            dirs.push(abs);
        }
    }
}

fn is_distro_system_bin(p: &Path) -> bool {
    matches!(
        p.to_str(),
        Some("/usr/bin" | "/bin" | "/usr/sbin" | "/sbin")
    )
}

fn default_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(oss) = env::var_os("OSS_CAD_SUITE") {
        let root = PathBuf::from(oss);
        push_unique(&mut dirs, root.join("bin"));
        push_unique(&mut dirs, root);
    }
    let path_entries: Vec<PathBuf> = env::var_os("PATH")
        .map(|v| env::split_paths(&v).collect())
        .unwrap_or_default();
    for p in &path_entries {
        if !is_distro_system_bin(p) {
            push_unique(&mut dirs, p.clone());
        }
    }
    if let Some(home) = env::var_os("HOME") {
        push_unique(
            &mut dirs,
            PathBuf::from(home).join(".local/opt/oss-cad-suite/bin"),
        );
    }
    for d in [
        "/opt/oss-cad-suite/bin",
        "/opt/yosys/bin",
        "/opt/oss-formal/bin",
        "/opt/verilator/bin",
    ] {
        push_unique(&mut dirs, PathBuf::from(d));
    }
    for p in path_entries {
        push_unique(&mut dirs, p);
    }
    for d in ["/usr/local/bin", "/usr/bin"] {
        push_unique(&mut dirs, PathBuf::from(d));
    }
    dirs
}

fn resolve_binary_in_dirs(name: &str, dirs: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    for dir in dirs {
        let cand = dir.join(name);
        if is_executable_file(&cand) {
            return Some(absolutize_preserving_filename(cand));
        }
    }
    None
}

pub fn resolve_binary(name: &str) -> Option<PathBuf> {
    resolve_binary_in_dirs(name, default_search_dirs())
}

/// Locate the `yosys-slang` plugin (`slang.so`) if installed alongside Yosys or via env var.
pub fn resolve_yosys_slang_plugin(yosys_bin: &Path) -> Option<PathBuf> {
    if let Ok(explicit) = env::var("YOSYS_SLANG_PLUGIN") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(absolutize_preserving_filename(p));
        }
    }
    let abs_yosys = absolutize_preserving_filename(yosys_bin.to_path_buf());
    if let Some(bin_dir) = abs_yosys.parent() {
        if let Some(prefix) = bin_dir.parent() {
            let cand = prefix.join("share/yosys/plugins/slang.so");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn probe_tool(binary: &Path, flags: &[&str], timeout: Duration) -> (bool, Option<String>) {
    let flag_args: Vec<String> = flags.iter().map(|s| (*s).to_string()).collect();
    match run_command(&binary.to_string_lossy(), &flag_args, None, timeout) {
        Ok(res) if !res.timed_out && res.exit_code == 0 => {
            let first_line = res
                .stdout
                .lines()
                .chain(res.stderr.lines())
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(ToOwned::to_owned);
            (true, first_line)
        }
        _ => (false, None),
    }
}

pub fn discover_toolchain() -> IndexMap<String, ToolInfo> {
    let mut found = IndexMap::new();
    let mut yosys_path: Option<PathBuf> = None;

    for &(name, flags, required) in TOOL_SPECS {
        let Some(binary) = resolve_binary(name) else {
            found.insert(
                name.to_string(),
                ToolInfo {
                    name: name.to_string(),
                    required,
                    available: false,
                    path: None,
                    version: None,
                },
            );
            continue;
        };

        if name == "yosys" {
            yosys_path = Some(binary.clone());
        }

        let (available, version) = probe_tool(&binary, flags, Duration::from_secs(5));

        found.insert(
            name.to_string(),
            ToolInfo {
                name: name.to_string(),
                required,
                available,
                path: Some(binary.display().to_string()),
                version,
            },
        );
    }

    // Probe optional yosys-slang plugin (`slang.so`).
    let plugin = yosys_path.as_deref().and_then(resolve_yosys_slang_plugin);
    found.insert(
        "yosys-slang".to_string(),
        ToolInfo {
            name: "yosys-slang".to_string(),
            required: false,
            available: plugin.is_some(),
            path: plugin.as_ref().map(|p| p.display().to_string()),
            version: plugin.as_ref().map(|_| "plugin:slang.so".to_string()),
        },
    );

    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_installed_oss_eda_tools() {
        let tools = discover_toolchain();
        for req in ["yosys", "sby", "bitwuzla", "iverilog", "vvp"] {
            assert!(
                tools.get(req).map(|t| t.available).unwrap_or(false),
                "missing required OSS EDA tool: {req}"
            );
        }
    }

    #[test]
    fn probe_tool_rejects_nonzero_exit_and_timeout_even_with_diagnostic_output() {
        use std::fs;

        let tmp = tempfile::tempdir().expect("tempdir");
        for (name, body, want) in [
            (
                "ok_tool",
                "#!/bin/sh\nprintf 'mock-tool 1.2.3\\n'\nexit 0\n",
                (true, Some("mock-tool 1.2.3".to_string())),
            ),
            (
                "broken_tool",
                "#!/bin/sh\nprintf 'error while loading shared libraries: libfoo.so\\n' >&2\nexit 127\n",
                (false, None),
            ),
            (
                "hung_tool",
                "#!/bin/sh\nprintf 'starting...\\n'\nsleep 5\n",
                (false, None),
            ),
        ] {
            let p = tmp.path().join(name);
            fs::write(&p, body).unwrap();
            let mut perms = fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&p, perms).unwrap();
            assert_eq!(
                probe_tool(&p, &["--version"], Duration::from_millis(120)),
                want,
                "{name}"
            );
        }
    }

    #[test]
    fn resolve_binary_absolutizes_relative_search_dir_and_preserves_symlink_name() {
        use std::fs;
        use std::os::unix::fs::symlink;
        use std::path::Component;

        let tmp = tempfile::tempdir().expect("tempdir");
        let libexec = tmp.path().join("libexec");
        let bin_dir = tmp.path().join("bin");
        let other_workdir = tmp.path().join("proof_work");
        fs::create_dir_all(&libexec).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&other_workdir).unwrap();

        let target = libexec.join("launcher_impl");
        fs::write(&target, "#!/bin/sh\nprintf '%s\\n' \"$0\"\n").unwrap();
        let mut perms = fs::metadata(&target).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&target, perms).unwrap();
        symlink("../libexec/launcher_impl", bin_dir.join("sby_wrap")).unwrap();

        let cwd = env::current_dir().unwrap();
        let up_count = cwd
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count();
        let mut rel_bin: PathBuf = std::iter::repeat_n("..", up_count).collect();
        rel_bin.push(tmp.path().strip_prefix("/").unwrap());
        rel_bin.push("bin");
        assert!(!rel_bin.is_absolute());

        let resolved = resolve_binary_in_dirs("sby_wrap", [rel_bin]).expect("resolved");
        assert!(resolved.is_absolute(), "{resolved:?}");
        assert!(
            !resolved
                .components()
                .any(|c| matches!(c, Component::CurDir | Component::ParentDir)),
            "{resolved:?}"
        );
        assert_eq!(
            resolved.file_name().and_then(|n| n.to_str()),
            Some("sby_wrap")
        );
        assert!(resolved
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());

        let out = run_command(
            &resolved.to_string_lossy(),
            &[],
            Some(&other_workdir),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(out.exit_code, 0);
        assert!(
            out.stdout.trim().ends_with("/bin/sby_wrap"),
            "got {}",
            out.stdout
        );
    }
}
