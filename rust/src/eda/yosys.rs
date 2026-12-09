//! Yosys elaboration frontend (preserves CDC structure: no `opt`, `abc`, or `techmap`).

use crate::config::ParamValue;
use crate::eda::runner::{run_command, RunnerError};
use crate::eda::toolchain::{resolve_binary, resolve_yosys_slang_plugin};
use indexmap::IndexMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrontendKind {
    Auto,
    Slang,
    Verilog,
}

#[derive(Debug, Clone)]
pub struct ElaborateOptions {
    pub top_module: String,
    pub rtl_files: Vec<PathBuf>,
    pub filelist: Option<PathBuf>,
    pub include_dirs: Vec<PathBuf>,
    pub defines: Vec<String>,
    pub parameters: IndexMap<String, ParamValue>,
    pub frontend: FrontendKind,
    /// Extra `read_slang` flags (appended after the built-in compatibility flags).
    pub slang_flags: Vec<String>,
    pub yosys_bin: Option<PathBuf>,
    pub slang_plugin: Option<PathBuf>,
    pub emit_rtlil: bool,
    pub timeout_sec: u64,
}

#[derive(Debug, Clone)]
pub struct ElaborateArtifacts {
    pub json_path: PathBuf,
    pub rtlil_path: Option<PathBuf>,
    pub frontend_used: String,
    pub elapsed_ms: u64,
}

#[derive(Debug, Error)]
pub enum ElaborateError {
    #[error("yosys binary not found in PATH or oss-cad-suite")]
    YosysNotFound,
    #[error("requested slang frontend but yosys-slang plugin (`slang.so`) was not found")]
    SlangPluginNotFound,
    #[error("no RTL input files or filelist provided")]
    NoInputs,
    #[error("failed to execute yosys: {0}")]
    Runner(#[from] RunnerError),
    #[error("yosys elaboration timed out after {0}s")]
    Timeout(u64),
    #[error("yosys elaboration failed (exit {exit_code}):\n{stderr_tail}")]
    YosysFailed { exit_code: i32, stderr_tail: String },
}

fn quote_yosys_arg(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '=' | '+'))
    {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

struct ExpandedFilelist {
    files: Vec<PathBuf>,
    incdirs: Vec<PathBuf>,
    defines: Vec<String>,
}

/// Parse a `.f` filelist for the fallback `read_verilog -sv` frontend.
fn expand_filelist(filelist: &Path) -> Result<ExpandedFilelist, std::io::Error> {
    let mut stack = Vec::new();
    expand_filelist_inner(filelist, &mut stack)
}

fn expand_filelist_inner(
    filelist: &Path,
    stack: &mut Vec<PathBuf>,
) -> Result<ExpandedFilelist, std::io::Error> {
    let canon = std::fs::canonicalize(filelist)?;
    if stack.contains(&canon) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("cyclic filelist include `{}`", filelist.display()),
        ));
    }
    stack.push(canon);
    let res = (|| {
        let base_dir = filelist.parent().unwrap_or_else(|| Path::new("."));
        let content = std::fs::read_to_string(filelist)?;
        let mut files = Vec::new();
        let mut incdirs = Vec::new();
        let mut defines = Vec::new();

        for raw_line in content.lines() {
            let line = raw_line
                .split("//")
                .next()
                .unwrap_or("")
                .split('#')
                .next()
                .unwrap_or("")
                .trim();
            if line.is_empty() {
                continue;
            }
            let tokens: Vec<&str> = line.split_whitespace().collect();
            let mut i = 0;
            while i < tokens.len() {
                let tok = tokens[i];
                if tok == "-I" && i + 1 < tokens.len() {
                    let p = Path::new(tokens[i + 1]);
                    incdirs.push(if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        base_dir.join(p)
                    });
                    i += 2;
                } else if let Some(rest) = tok.strip_prefix("+incdir+") {
                    let p = Path::new(rest);
                    incdirs.push(if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        base_dir.join(p)
                    });
                    i += 1;
                } else if let Some(rest) = tok.strip_prefix("-I") {
                    let p = Path::new(rest);
                    incdirs.push(if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        base_dir.join(p)
                    });
                    i += 1;
                } else if tok == "-D" && i + 1 < tokens.len() {
                    defines.push(tokens[i + 1].to_string());
                    i += 2;
                } else if let Some(rest) = tok.strip_prefix("-D") {
                    defines.push(rest.to_string());
                    i += 1;
                } else if let Some(rest) = tok.strip_prefix("+define+") {
                    defines.push(rest.to_string());
                    i += 1;
                } else if tok == "-f" || tok == "-F" {
                    if i + 1 < tokens.len() {
                        let sub = Path::new(tokens[i + 1]);
                        let sub_path = if sub.is_absolute() {
                            sub.to_path_buf()
                        } else {
                            base_dir.join(sub)
                        };
                        let sub_expanded = expand_filelist_inner(&sub_path, stack)?;
                        files.extend(sub_expanded.files);
                        incdirs.extend(sub_expanded.incdirs);
                        defines.extend(sub_expanded.defines);
                        i += 2;
                    } else {
                        i += 1;
                    }
                } else if !tok.starts_with('-') && !tok.starts_with('+') {
                    let p = Path::new(tok);
                    files.push(if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        base_dir.join(p)
                    });
                    i += 1;
                } else {
                    i += 1;
                }
            }
        }
        Ok(ExpandedFilelist {
            files,
            incdirs,
            defines,
        })
    })();
    stack.pop();
    res
}

/// Elaborate RTL into structure-preserving `dut_netlist.json` (and optional `dut.il`).
pub fn elaborate_rtl(
    opts: &ElaborateOptions,
    work_dir: &Path,
) -> Result<ElaborateArtifacts, ElaborateError> {
    if opts.rtl_files.is_empty() && opts.filelist.is_none() {
        return Err(ElaborateError::NoInputs);
    }

    let yosys_bin = opts
        .yosys_bin
        .clone()
        .or_else(|| resolve_binary("yosys"))
        .ok_or(ElaborateError::YosysNotFound)?;

    let plugin = opts
        .slang_plugin
        .clone()
        .or_else(|| resolve_yosys_slang_plugin(&yosys_bin));

    let use_slang = match opts.frontend {
        FrontendKind::Slang => {
            if plugin.is_none() {
                return Err(ElaborateError::SlangPluginNotFound);
            }
            true
        }
        FrontendKind::Auto => plugin.is_some(),
        FrontendKind::Verilog => false,
    };

    if opts.timeout_sec == 0 {
        return Err(ElaborateError::Timeout(0));
    }
    let elab_start = Instant::now();
    let deadline = elab_start
        .checked_add(Duration::from_secs(opts.timeout_sec))
        .ok_or_else(|| RunnerError::Spawn {
            program: yosys_bin.display().to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "elaboration timeout {}s overflows Instant",
                    opts.timeout_sec
                ),
            ),
        })?;

    let json_path = work_dir.join("dut_netlist.json");
    let rtlil_path = if opts.emit_rtlil {
        Some(work_dir.join("dut.il"))
    } else {
        None
    };

    if use_slang {
        let plug = plugin.as_ref().expect("checked above");
        match run_yosys_script(
            &yosys_bin,
            Some(plug),
            build_slang_read(opts),
            opts,
            &json_path,
            rtlil_path.as_deref(),
            deadline,
        ) {
            Ok(ms) => {
                return Ok(ElaborateArtifacts {
                    json_path,
                    rtlil_path,
                    frontend_used: "yosys+slang".into(),
                    elapsed_ms: ms,
                })
            }
            Err(e)
                if opts.frontend == FrontendKind::Auto
                    && !matches!(e, ElaborateError::Timeout(_)) =>
            {
                // Auto mode: retry with the built-in Verilog frontend (e.g. `$dffsr` with
                // multiple async loads is unsupported by yosys-slang).
                let _ = std::fs::remove_file(&json_path);
                let fallback = build_verilog_read(opts)?;
                run_yosys_script(
                    &yosys_bin,
                    None,
                    fallback,
                    opts,
                    &json_path,
                    rtlil_path.as_deref(),
                    deadline,
                )
                .map_err(|e2| match e2 {
                    ElaborateError::YosysFailed {
                        exit_code,
                        stderr_tail,
                    } => ElaborateError::YosysFailed {
                        exit_code,
                        stderr_tail: format!(
                            "slang frontend failed:\n{e}\n--- read_verilog fallback failed:\n{stderr_tail}"
                        ),
                    },
                    other => other,
                })?;
                return Ok(ElaborateArtifacts {
                    json_path,
                    rtlil_path,
                    frontend_used: "yosys-sv(fallback)".into(),
                    elapsed_ms: elab_start.elapsed().as_millis() as u64,
                });
            }
            Err(e) => return Err(e),
        }
    }

    let ms = run_yosys_script(
        &yosys_bin,
        None,
        build_verilog_read(opts)?,
        opts,
        &json_path,
        rtlil_path.as_deref(),
        deadline,
    )?;
    Ok(ElaborateArtifacts {
        json_path,
        rtlil_path,
        frontend_used: "yosys-sv".into(),
        elapsed_ms: ms,
    })
}

/// Built-in compatibility flags for real-world RTL accepted by commercial simulators.
const SLANG_COMPAT_FLAGS: &[&str] = &["--allow-use-before-declare"];

fn build_slang_read(opts: &ElaborateOptions) -> Vec<String> {
    let mut read_cmd = vec!["read_slang".to_string()];
    for f in SLANG_COMPAT_FLAGS {
        read_cmd.push((*f).to_string());
    }
    for f in &opts.slang_flags {
        if !SLANG_COMPAT_FLAGS.contains(&f.as_str()) {
            read_cmd.push(quote_yosys_arg(f));
        }
    }
    read_cmd.push("--top".into());
    read_cmd.push(quote_yosys_arg(&opts.top_module));
    for (k, v) in &opts.parameters {
        read_cmd.push("-G".into());
        read_cmd.push(quote_yosys_arg(&format!("{k}={}", v.to_yosys_arg())));
    }
    for inc in &opts.include_dirs {
        read_cmd.push("-I".into());
        read_cmd.push(quote_yosys_arg(&inc.display().to_string()));
    }
    for def in &opts.defines {
        read_cmd.push("-D".into());
        read_cmd.push(quote_yosys_arg(def));
    }
    if let Some(ref fl) = opts.filelist {
        // `-F` resolves paths relative to the filelist's own directory.
        read_cmd.push("-F".into());
        read_cmd.push(quote_yosys_arg(&fl.display().to_string()));
    }
    for f in &opts.rtl_files {
        read_cmd.push(quote_yosys_arg(&f.display().to_string()));
    }
    vec![read_cmd.join(" ")]
}

fn build_verilog_read(opts: &ElaborateOptions) -> Result<Vec<String>, ElaborateError> {
    let mut files = opts.rtl_files.clone();
    let mut incdirs = opts.include_dirs.clone();
    let mut defines = opts.defines.clone();
    if let Some(ref fl) = opts.filelist {
        let expanded = expand_filelist(fl).map_err(|e| ElaborateError::YosysFailed {
            exit_code: 2,
            stderr_tail: format!("failed to read filelist `{}`: {e}", fl.display()),
        })?;
        files.extend(expanded.files);
        incdirs.extend(expanded.incdirs);
        defines.extend(expanded.defines);
    }

    let mut cmds = Vec::new();
    let mut read_cmd = vec!["read_verilog".to_string(), "-sv".to_string()];
    for inc in &incdirs {
        read_cmd.push(format!("-I{}", quote_yosys_arg(&inc.display().to_string())));
    }
    for def in &defines {
        read_cmd.push(format!("-D{}", quote_yosys_arg(def)));
    }
    for f in &files {
        read_cmd.push(quote_yosys_arg(&f.display().to_string()));
    }
    cmds.push(read_cmd.join(" "));
    for (k, v) in &opts.parameters {
        cmds.push(format!(
            "chparam -set {} {} {}",
            quote_yosys_arg(k),
            quote_yosys_arg(&v.to_yosys_arg()),
            quote_yosys_arg(&opts.top_module)
        ));
    }
    Ok(cmds)
}

/// Run the structure-preserving pipeline after the given read commands. Returns elapsed ms.
fn run_yosys_script(
    yosys_bin: &Path,
    plugin: Option<&Path>,
    read_cmds: Vec<String>,
    opts: &ElaborateOptions,
    json_path: &Path,
    rtlil_path: Option<&Path>,
    deadline: Instant,
) -> Result<u64, ElaborateError> {
    let mut yosys_args: Vec<String> = vec!["-q".into()];
    if let Some(plug) = plugin {
        yosys_args.push("-m".into());
        yosys_args.push(plug.display().to_string());
    }
    let mut script_cmds = read_cmds;
    // Strictly structure-preserving pipeline: NO `opt`, NO `abc`, NO `techmap`.
    script_cmds.push(format!(
        "hierarchy -check -top {}",
        quote_yosys_arg(&opts.top_module)
    ));
    script_cmds.push("proc".into());
    script_cmds.push("memory -nomap".into());
    script_cmds.push("setattr -mod -unset keep_hierarchy *".into());
    script_cmds.push("setattr -unset keep_hierarchy *".into());
    script_cmds.push("flatten -scopename".into());
    script_cmds.push("opt_clean".into());
    if let Some(il) = rtlil_path {
        script_cmds.push(format!(
            "write_rtlil {}",
            quote_yosys_arg(&il.display().to_string())
        ));
    }
    script_cmds.push(format!(
        "write_json {}",
        quote_yosys_arg(&json_path.display().to_string())
    ));
    yosys_args.push("-p".into());
    yosys_args.push(script_cmds.join("; "));

    let Some(remaining) = deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
    else {
        return Err(ElaborateError::Timeout(opts.timeout_sec));
    };
    let res = run_command(&yosys_bin.to_string_lossy(), &yosys_args, None, remaining)?;
    if res.timed_out {
        return Err(ElaborateError::Timeout(opts.timeout_sec));
    }
    if res.exit_code != 0 || !json_path.is_file() {
        let combined = format!("{}\n{}", res.stdout, res.stderr);
        let tail: Vec<&str> = combined
            .lines()
            .rev()
            .take(30)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        return Err(ElaborateError::YosysFailed {
            exit_code: res.exit_code,
            stderr_tail: tail.join("\n"),
        });
    }
    Ok(res.elapsed_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn elaborate_rtl_enforces_one_second_shared_deadline_across_auto_fallback() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let rtl = tmp.path().join("top.sv");
        std::fs::write(&rtl, "module top; endmodule\n").unwrap();
        let fake_plugin = tmp.path().join("fake_slang.so");
        std::fs::write(&fake_plugin, "").unwrap();
        let fake_yosys = tmp.path().join("fake_yosys.sh");
        std::fs::write(
            &fake_yosys,
            "#!/usr/bin/env bash\n\
             if [[ \"$1\" == \"-q\" && \"$2\" == \"-m\" ]]; then\n\
               sleep 0.5\n\
               exit 1\n\
             fi\n\
             sleep 3\n\
             exit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_yosys, std::fs::Permissions::from_mode(0o755)).unwrap();

        let opts = ElaborateOptions {
            top_module: "top".into(),
            rtl_files: vec![rtl],
            filelist: None,
            include_dirs: Vec::new(),
            defines: Vec::new(),
            parameters: IndexMap::new(),
            frontend: FrontendKind::Auto,
            slang_flags: Vec::new(),
            yosys_bin: Some(fake_yosys),
            slang_plugin: Some(fake_plugin),
            emit_rtlil: false,
            timeout_sec: 1,
        };
        let t0 = Instant::now();
        let err = elaborate_rtl(&opts, tmp.path()).expect_err("expected 1s shared timeout");
        let elapsed = t0.elapsed();
        assert!(
            matches!(err, ElaborateError::Timeout(1)),
            "expected Timeout(1), got {err:?}"
        );
        assert!(
            elapsed < Duration::from_millis(2500),
            "expected shared 1s deadline instead of >=10s floor, took {elapsed:?}"
        );
    }

    #[test]
    fn expand_filelist_rejects_cyclic_include() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cyc_a = tmp.path().join("cyc_a.f");
        let cyc_b = tmp.path().join("cyc_b.f");
        std::fs::write(&cyc_a, "-f cyc_b.f\n").unwrap();
        std::fs::write(&cyc_b, "-F cyc_a.f\n").unwrap();
        let err = expand_filelist(&cyc_a)
            .err()
            .expect("expected cycle rejection");
        assert!(
            err.to_string().contains("cyclic filelist include"),
            "got {err}"
        );
    }

    #[test]
    fn expand_filelist_allows_diamond_includes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let leaf = tmp.path().join("leaf.f");
        let leg1 = tmp.path().join("leg1.f");
        let leg2 = tmp.path().join("leg2.f");
        let top = tmp.path().join("top.f");
        std::fs::write(&leaf, "common.sv\n").unwrap();
        std::fs::write(&leg1, "-f leaf.f\na.sv\n").unwrap();
        std::fs::write(&leg2, "-f leaf.f\nb.sv\n").unwrap();
        std::fs::write(&top, "-f leg1.f\n-f leg2.f\n").unwrap();
        let expanded = expand_filelist(&top).expect("diamond include must succeed");
        assert_eq!(expanded.files.len(), 4);
    }
}
