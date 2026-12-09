//! Qualification corpus: `case.json` contract (schema `cdc-corpus/1`), discovery, matching and
//! parallel execution. See `corpus/SCHEMA.md` for the authoritative field reference.

pub mod matcher;
pub mod runner;

use crate::config::DynamicSimulator;
use crate::model::RunProfile;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const CASE_SCHEMA: &str = "cdc-corpus/1";

#[derive(Debug, Error)]
pub enum CaseError {
    #[error("failed to read `{0}`: {1}")]
    Io(PathBuf, std::io::Error),
    #[error("invalid case file `{0}`: {1}")]
    Parse(PathBuf, serde_json::Error),
    #[error("case `{0}`: {1}")]
    Invalid(String, String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum CaseKind {
    Valid,
    Buggy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum OriginType {
    #[serde(rename = "self")]
    SelfWritten,
    Mutant,
    External,
    Project,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CaseStatus {
    #[default]
    Active,
    Skip,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    #[serde(rename = "type")]
    pub kind: OriginType,
    #[serde(default)]
    pub seed: Option<String>,
    #[serde(default)]
    pub operator: Option<String>,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub commit: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub upstream_rules: Vec<String>,
    /// Upstream rule IDs expected to fire on this fixture (for non-circular cross-oracle rule audit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_expected_rules: Option<Vec<String>>,
    /// Upstream rule IDs explicitly stated by upstream to stay silent on this fixture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_silent_rules: Option<Vec<String>>,
    /// Why our expected rule deliberately differs from the upstream mapping.
    #[serde(default)]
    pub mapping_override: Option<String>,
    /// Upstream live verdict (`"pass"` or `"fail"`) when it intentionally differs from `expect.verdict`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_verdict_override: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesignSpec {
    pub top: String,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub filelist: Option<String>,
    #[serde(default)]
    pub incdirs: Vec<String>,
    #[serde(default)]
    pub defines: Vec<String>,
    #[serde(default)]
    pub params: BTreeMap<String, serde_json::Value>,
    #[serde(default = "default_frontend")]
    pub frontend: String,
    #[serde(default)]
    pub slang_flags: Vec<String>,
    #[serde(default)]
    pub sync_primitives: Vec<String>,
}

fn default_frontend() -> String {
    "auto".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Constraints {
    #[serde(default)]
    pub sdc: Option<String>,
    #[serde(default)]
    pub config: Option<String>,
    #[serde(default)]
    pub waivers: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunOptions {
    #[serde(default)]
    pub min_sync_stages: Option<usize>,
    #[serde(default)]
    pub raw_multibit_limit: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSpec {
    #[serde(default)]
    pub profiles: Vec<RunProfile>,
    #[serde(default)]
    pub options: RunOptions,
}

/// Expected verdict: one value for all profiles, or a per-profile map.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VerdictExpect {
    All(String),
    PerProfile(BTreeMap<String, String>),
}

impl VerdictExpect {
    pub fn for_profile(&self, p: RunProfile) -> Option<&str> {
        match self {
            VerdictExpect::All(v) => Some(v.as_str()),
            VerdictExpect::PerProfile(m) => {
                let key = match p {
                    RunProfile::Engineer => "engineer",
                    RunProfile::Benchmark => "benchmark",
                };
                m.get(key).map(|s| s.as_str())
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleRequirement {
    /// Rule ID, or `|`-separated equivalence family (e.g. `CDC-001|CDC-002`).
    pub rule: String,
    #[serde(default = "one")]
    pub min: usize,
    /// Minimum severity: `error` (default) | `warning` | `info`.
    #[serde(default = "default_req_sev")]
    pub severity: String,
    #[serde(default)]
    pub sink_glob: Option<String>,
    #[serde(default)]
    pub src_domain: Option<String>,
    #[serde(default)]
    pub dst_domain: Option<String>,
    /// Restrict this requirement to one profile (`engineer` | `benchmark`).
    #[serde(default)]
    pub profile: Option<RunProfile>,
}

fn one() -> usize {
    1
}
fn default_req_sev() -> String {
    "error".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanExpect {
    #[serde(default)]
    pub min_sync_chains: Option<usize>,
    #[serde(default)]
    pub min_gray_buses: Option<usize>,
    #[serde(default)]
    pub max_gray_buses: Option<usize>,
    #[serde(default)]
    pub min_payloads: Option<usize>,
    #[serde(default)]
    pub min_reconvergences: Option<usize>,
    #[serde(default)]
    pub max_unclassified: Option<usize>,
    #[serde(default)]
    pub max_unassigned_ffs: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormalExpect {
    /// `OBL-GRAY` | `OBL-STABILITY` | `OBL-PULSE` | `OBL-HANDSHAKE` | `OBL-FIFO` | `OBL-RECONV`
    pub obligation: String,
    /// `cex` (bug must be found) | `proven`
    pub expect: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicExpect {
    /// `"pass"` | `"fail"`
    pub expect: String,
    #[serde(default)]
    pub simulator: Option<DynamicSimulator>,
    #[serde(default)]
    pub cycles: Option<usize>,
    #[serde(default)]
    pub seeds: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    pub verdict: VerdictExpect,
    #[serde(default)]
    pub require: Vec<RuleRequirement>,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub forbid: Vec<String>,
    #[serde(default)]
    pub allow_warnings: Vec<String>,
    #[serde(default)]
    pub plan: Option<PlanExpect>,
    #[serde(default)]
    pub formal: Option<FormalExpect>,
    #[serde(default)]
    pub dynamic: Option<DynamicExpect>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseSpec {
    pub schema: String,
    pub id: String,
    pub kind: CaseKind,
    pub family: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub origin: Origin,
    pub design: DesignSpec,
    #[serde(default)]
    pub constraints: Constraints,
    #[serde(default)]
    pub run: RunSpec,
    pub expect: Expect,
    #[serde(default)]
    pub status: CaseStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

/// A parsed case plus its on-disk directory.
#[derive(Debug, Clone)]
pub struct Case {
    pub spec: CaseSpec,
    pub dir: PathBuf,
}

impl Case {
    pub fn load(path: &Path) -> Result<Self, CaseError> {
        let text = fs::read_to_string(path).map_err(|e| CaseError::Io(path.to_path_buf(), e))?;
        let spec: CaseSpec =
            serde_json::from_str(&text).map_err(|e| CaseError::Parse(path.to_path_buf(), e))?;
        let case = Case {
            spec,
            dir: path.parent().unwrap_or(Path::new(".")).to_path_buf(),
        };
        case.validate()?;
        Ok(case)
    }

    pub fn resolve(&self, rel: &str) -> PathBuf {
        let p = Path::new(rel);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.dir.join(p)
        }
    }

    /// Strict structural validation of the contract (independent of running the tool).
    pub fn validate(&self) -> Result<(), CaseError> {
        let s = &self.spec;
        let bad = |m: String| Err(CaseError::Invalid(s.id.clone(), m));
        if s.schema != CASE_SCHEMA {
            return bad(format!(
                "schema must be `{CASE_SCHEMA}`, got `{}`",
                s.schema
            ));
        }
        if s.id.is_empty() || s.id.contains(char::is_whitespace) {
            return bad("id must be a non-empty natural key without whitespace".into());
        }
        if s.status == CaseStatus::Skip
            && s.skip_reason.as_deref().is_none_or(|r| r.trim().is_empty())
        {
            return bad("status `skip` requires a non-empty `skip_reason`".into());
        }
        if s.status == CaseStatus::Active && s.skip_reason.is_some() {
            return bad("`skip_reason` is only allowed when status is `skip`".into());
        }
        if s.design.files.is_empty() && s.design.filelist.is_none() {
            return bad("design.files or design.filelist is required".into());
        }
        if s.status == CaseStatus::Active && s.run.profiles.is_empty() {
            return bad("run.profiles must not be empty unless status is `skip`".into());
        }
        for (i, p) in s.run.profiles.iter().enumerate() {
            if s.run.profiles[..i].contains(p) {
                return bad(format!("duplicate profile {p:?} in `run.profiles`"));
            }
        }
        if s.kind == CaseKind::Buggy && s.status == CaseStatus::Active {
            let has_req = s.run.profiles.iter().any(|&p| {
                s.expect
                    .require
                    .iter()
                    .any(|r| r.profile.is_none() || r.profile == Some(p))
            });
            let has_formal_cex = s
                .expect
                .formal
                .as_ref()
                .is_some_and(|fe| fe.expect == "cex");
            let has_dyn_fail = s
                .expect
                .dynamic
                .as_ref()
                .is_some_and(|de| de.expect == "fail");
            if !has_req && !has_formal_cex && !has_dyn_fail {
                return bad(
                    "buggy case needs at least one defect expectation (`expect.require` matching a scheduled profile, `expect.formal.expect = \"cex\"`, or `expect.dynamic.expect = \"fail\"`)"
                        .into(),
                );
            }
        }
        if s.origin.kind == OriginType::External
            && (s.origin.repo.as_deref().is_none_or(|v| v.trim().is_empty())
                || s.origin
                    .commit
                    .as_deref()
                    .is_none_or(|v| v.trim().is_empty())
                || s.origin
                    .license
                    .as_deref()
                    .is_none_or(|v| v.trim().is_empty()))
        {
            return bad("external origin requires non-empty repo, commit, and license".into());
        }
        if let Some(ref uv) = s.origin.upstream_verdict_override {
            if !matches!(uv.as_str(), "pass" | "fail") {
                return bad(format!(
                    "origin.upstream_verdict_override must be `pass` or `fail`, got `{uv}`"
                ));
            }
        }
        if s.origin.kind == OriginType::Mutant {
            let valid_seed = s
                .origin
                .seed
                .as_deref()
                .is_some_and(|v| !v.trim().is_empty());
            let valid_op = s.origin.operator.as_deref().is_some_and(|op| {
                matches!(
                    op,
                    "M01"
                        | "M02"
                        | "M03"
                        | "M04"
                        | "M05"
                        | "M06"
                        | "M07"
                        | "M08"
                        | "M09"
                        | "M10"
                        | "M11"
                        | "M12"
                )
            });
            if !valid_seed || !valid_op {
                return bad(
                    "mutant origin requires non-empty `origin.seed` and `origin.operator` in `M01..M12`"
                        .into(),
                );
            }
        }
        if s.status == CaseStatus::Active {
            match s.origin.kind {
                OriginType::SelfWritten | OriginType::Mutant | OriginType::Project => {
                    if !s.run.profiles.contains(&RunProfile::Engineer)
                        || !s.run.profiles.contains(&RunProfile::Benchmark)
                    {
                        return bad(
                            "active self/mutant/project case must schedule both `engineer` and `benchmark` in `run.profiles`"
                                .into(),
                        );
                    }
                    if s.constraints.sdc.is_none() && s.constraints.config.is_none() {
                        return bad(
                            "active self/mutant/project case must specify `constraints.sdc` or `constraints.config`"
                                .into(),
                        );
                    }
                }
                OriginType::External => {
                    if s.run.profiles.as_slice() != [RunProfile::Engineer] {
                        return bad(
                            "active external case must schedule `[\"engineer\"]` in `run.profiles`"
                                .into(),
                        );
                    }
                }
            }
            for f in &s.design.files {
                if !self.resolve(f).is_file() {
                    return bad(format!("design file `{f}` not found"));
                }
            }
            for f in s
                .design
                .filelist
                .iter()
                .chain(s.constraints.sdc.iter())
                .chain(s.constraints.config.iter())
                .chain(s.constraints.waivers.iter())
            {
                if !self.resolve(f).is_file() {
                    return bad(format!("referenced file `{f}` not found"));
                }
            }
        }
        if !matches!(s.design.frontend.as_str(), "auto" | "slang" | "verilog") {
            return bad(format!(
                "unknown design.frontend `{}` (expected `auto`, `slang`, or `verilog`)",
                s.design.frontend
            ));
        }
        for (k, v) in &s.design.params {
            let valid = match v {
                serde_json::Value::Number(n) => n.is_i64(),
                serde_json::Value::String(_) => true,
                _ => false,
            };
            if !valid {
                return bad(format!(
                    "design.params.{k} must be a 64-bit integer or string, got `{v}`"
                ));
            }
        }
        if let Some(n) = s.run.options.min_sync_stages {
            if n < 2 {
                return bad(format!(
                    "run.options.min_sync_stages must be >= 2 (got {n})"
                ));
            }
        }
        if let Some(n) = s.run.options.raw_multibit_limit {
            if n < 2 {
                return bad(format!(
                    "run.options.raw_multibit_limit must be >= 2 (got {n})"
                ));
            }
        }
        match s.expect.verdict {
            VerdictExpect::All(ref v) => {
                if !matches!(v.as_str(), "pass" | "fail" | "inconclusive") {
                    return bad(format!("unknown verdict `{v}`"));
                }
            }
            VerdictExpect::PerProfile(ref m) => {
                if m.is_empty() {
                    return bad("expect.verdict per-profile map cannot be empty".into());
                }
                for (k, v) in m {
                    if !matches!(k.as_str(), "engineer" | "benchmark") {
                        return bad(format!("unknown profile key `{k}` in expect.verdict"));
                    }
                    if !matches!(v.as_str(), "pass" | "fail" | "inconclusive") {
                        return bad(format!("unknown verdict `{v}`"));
                    }
                }
            }
        }
        for p in &s.run.profiles {
            if s.expect.verdict.for_profile(*p).is_none() {
                return bad(format!("expect.verdict missing for profile {p:?}"));
            }
        }
        for req in &s.expect.require {
            let alts: Vec<&str> = req.rule.split('|').map(str::trim).collect();
            if alts
                .iter()
                .any(|a| a.is_empty() || a.contains(['*', '?', '[', ']']))
            {
                return bad(format!(
                    "invalid expect.require.rule `{}`: alternatives must be non-empty exact rule IDs without wildcards",
                    req.rule
                ));
            }
            if req.min == 0 {
                return bad(
                    "expect.require.min must be >= 1 (use `allow` for optional findings)"
                        .to_string(),
                );
            }
            if !matches!(req.severity.as_str(), "error" | "warning" | "info") {
                return bad(format!(
                    "unknown expect.require severity `{}` (expected `error`, `warning`, or `info`)",
                    req.severity
                ));
            }
            if let Some(ref g) = req.sink_glob {
                if let Err(err) = globset::Glob::new(g) {
                    return bad(format!("invalid expect.require.sink_glob `{g}`: {err}"));
                }
            }
        }
        if let Some(ref fe) = s.expect.formal {
            if !matches!(fe.expect.as_str(), "proven" | "cex") {
                return bad(format!(
                    "unknown expect.formal.expect `{}` (expected `proven` or `cex`)",
                    fe.expect
                ));
            }
            if s.kind == CaseKind::Valid && fe.expect != "proven" {
                return bad("valid case cannot expect formal `cex`".into());
            }
            if crate::formal::ObligationKind::from_id(&fe.obligation).is_none() {
                return bad(format!(
                    "unknown expect.formal.obligation `{}`",
                    fe.obligation
                ));
            }
        }
        if let Some(ref de) = s.expect.dynamic {
            if !matches!(de.expect.as_str(), "pass" | "fail") {
                return bad(format!(
                    "unknown expect.dynamic.expect `{}` (expected `pass` or `fail`)",
                    de.expect
                ));
            }
            if s.kind == CaseKind::Valid && de.expect != "pass" {
                return bad("valid case cannot expect dynamic `fail`".into());
            }
            if let Some(c) = de.cycles {
                if !(64..=u32::MAX as usize).contains(&c) {
                    return bad(format!(
                        "expect.dynamic.cycles must be between 64 and {}",
                        u32::MAX
                    ));
                }
            }
            if let Some(sd) = de.seeds {
                if !(1..=16).contains(&sd) {
                    return bad("expect.dynamic.seeds must be between 1 and 16".into());
                }
            }
        }
        Ok(())
    }
}

/// Recursively discover every `case.json` beneath `root` (sorted by path for determinism).
pub fn discover_cases(root: &Path) -> Result<Vec<Case>, CaseError> {
    let mut paths = Vec::new();
    collect_case_files(root, &mut paths).map_err(|e| CaseError::Io(root.to_path_buf(), e))?;
    paths.sort();
    let mut cases = Vec::with_capacity(paths.len());
    let mut seen = std::collections::HashSet::new();
    for p in paths {
        let c = Case::load(&p)?;
        if !seen.insert(c.spec.id.clone()) {
            return Err(CaseError::Invalid(
                c.spec.id.clone(),
                format!("duplicate case id (second at `{}`)", p.display()),
            ));
        }
        cases.push(c);
    }
    Ok(cases)
}

fn collect_case_files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if ft.is_dir() {
            if name.starts_with('.') || name == "mutator" || name == "tools" {
                continue;
            }
            collect_case_files(&path, out)?;
        } else if ft.is_file() && name == "case.json" {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_profiles_for_active_cases_and_validates_skip_reason() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(tmp.path().join("dut.sv"), "module t; endmodule\n").unwrap();
        let make_case = |status: &str, extra: &str, profiles: &str| {
            format!(
                r#"{{
  "schema": "cdc-corpus/1",
  "id": "t_empty_prof",
  "kind": "valid",
  "family": "single",
  "description": "profile validation test",
  "origin": {{ "type": "self" }},
  "design": {{ "top": "t", "files": ["dut.sv"] }},
  "run": {{ "profiles": [{profiles}] }},
  "expect": {{ "verdict": "pass" }},
  "status": "{status}"{extra}
}}"#
            )
        };

        let case_path = tmp.path().join("case.json");
        for (status, extra, profiles, want_err) in [
            ("active", "", "", Some("run.profiles")),
            (
                "active",
                r#", "skip_reason": "out-of-scope""#,
                r#""engineer", "benchmark""#,
                Some("only allowed when status is `skip`"),
            ),
            (
                "skip",
                r#", "skip_reason": "   ""#,
                "",
                Some("non-empty `skip_reason`"),
            ),
            ("skip", r#", "skip_reason": "vendor-hard-macro""#, "", None),
        ] {
            fs::write(&case_path, make_case(status, extra, profiles)).unwrap();
            match want_err {
                Some(needle) => {
                    let err = Case::load(&case_path).unwrap_err().to_string();
                    assert!(err.contains(needle), "expected `{needle}` in `{err}`");
                }
                None => assert!(Case::load(&case_path).is_ok()),
            }
        }
    }

    #[test]
    fn rejects_invalid_fields_and_param_types_in_case_spec() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(tmp.path().join("dut.sv"), "module t; endmodule\n").unwrap();
        fs::write(tmp.path().join("design.sdc"), "# minimal sdc\n").unwrap();
        let case_path = tmp.path().join("case.json");
        let base = serde_json::json!({
            "schema": "cdc-corpus/1",
            "id": "t_validation",
            "kind": "buggy",
            "family": "single",
            "origin": { "type": "self" },
            "design": { "top": "t", "files": ["dut.sv"], "frontend": "auto", "params": {} },
            "constraints": { "sdc": "design.sdc" },
            "run": {
                "profiles": ["engineer", "benchmark"],
                "options": { "min_sync_stages": 2, "raw_multibit_limit": 2 }
            },
            "expect": {
                "verdict": "fail",
                "require": [{ "rule": "CDC-001", "min": 1, "severity": "error", "sink_glob": "*dst*" }],
                "dynamic": { "expect": "fail", "cycles": 64, "seeds": 2 }
            }
        });
        fs::write(&case_path, serde_json::to_vec(&base).unwrap()).unwrap();
        assert!(Case::load(&case_path).is_ok());

        for (needle, ptr, bad_val) in [
            ("constraints.sdc", "/constraints", serde_json::json!({})),
            (
                "design.frontend",
                "/design/frontend",
                serde_json::json!("slang_typo"),
            ),
            (
                "expect.require.min",
                "/expect/require/0/min",
                serde_json::json!(0),
            ),
            (
                "severity",
                "/expect/require/0/severity",
                serde_json::json!("fatal"),
            ),
            (
                "expect.require.sink_glob",
                "/expect/require/0/sink_glob",
                serde_json::json!("[unclosed"),
            ),
            (
                "origin.operator",
                "/origin",
                serde_json::json!({ "type": "mutant", "seed": "v_one", "operator": "M99" }),
            ),
            (
                "origin.seed",
                "/origin",
                serde_json::json!({ "type": "mutant", "seed": "  ", "operator": "M01" }),
            ),
            (
                "min_sync_stages",
                "/run/options/min_sync_stages",
                serde_json::json!(1),
            ),
            (
                "raw_multibit_limit",
                "/run/options/raw_multibit_limit",
                serde_json::json!(1),
            ),
            (
                "expect.dynamic.cycles",
                "/expect/dynamic/cycles",
                serde_json::json!(1),
            ),
            (
                "expect.dynamic.cycles",
                "/expect/dynamic/cycles",
                serde_json::json!(4_294_967_296u64),
            ),
            (
                "expect.dynamic.seeds",
                "/expect/dynamic/seeds",
                serde_json::json!(0),
            ),
            (
                "expect.dynamic.seeds",
                "/expect/dynamic/seeds",
                serde_json::json!(17),
            ),
            (
                "design.params.EN",
                "/design/params",
                serde_json::json!({ "EN": true }),
            ),
            (
                "design.params.RATIO",
                "/design/params",
                serde_json::json!({ "RATIO": 1.5 }),
            ),
            (
                "design.params.ARR",
                "/design/params",
                serde_json::json!({ "ARR": [1, 2] }),
            ),
            (
                "design.params.OBJ",
                "/design/params",
                serde_json::json!({ "OBJ": {} }),
            ),
            (
                "design.params.NUL",
                "/design/params",
                serde_json::json!({ "NUL": null }),
            ),
        ] {
            let mut doc = base.clone();
            *doc.pointer_mut(ptr).unwrap() = bad_val;
            fs::write(&case_path, serde_json::to_vec(&doc).unwrap()).unwrap();
            let err = Case::load(&case_path).unwrap_err().to_string();
            assert!(err.contains(needle), "expected `{needle}` in `{err}`");
        }
    }

    #[test]
    fn rejects_invalid_verdict_values_even_for_unscheduled_or_skipped_profiles() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(tmp.path().join("dut.sv"), "module t; endmodule\n").unwrap();
        fs::write(tmp.path().join("design.sdc"), "# minimal sdc\n").unwrap();
        let case_path = tmp.path().join("case.json");

        for (label, doc, needle) in [
            (
                "unscheduled_benchmark_verdict",
                serde_json::json!({
                    "schema": "cdc-corpus/1",
                    "id": "t_bad_unscheduled_verdict",
                    "kind": "valid",
                    "family": "single",
                    "origin": {
                        "type": "external",
                        "repo": "https://example.invalid/repo",
                        "commit": "0123456789abcdef",
                        "license": "MIT"
                    },
                    "design": { "top": "t", "files": ["dut.sv"] },
                    "constraints": { "sdc": "design.sdc" },
                    "run": { "profiles": ["engineer"] },
                    "expect": { "verdict": { "engineer": "pass", "benchmark": "bogus" } }
                }),
                "unknown verdict `bogus`",
            ),
            (
                "skipped_scalar_verdict",
                serde_json::json!({
                    "schema": "cdc-corpus/1",
                    "id": "t_bad_skip_verdict",
                    "kind": "valid",
                    "family": "single",
                    "origin": { "type": "self" },
                    "design": { "top": "t", "files": ["dut.sv"] },
                    "run": { "profiles": [] },
                    "expect": { "verdict": "bogus" },
                    "status": "skip",
                    "skip_reason": "vendor-hard-macro"
                }),
                "unknown verdict `bogus`",
            ),
            (
                "skipped_empty_verdict_map",
                serde_json::json!({
                    "schema": "cdc-corpus/1",
                    "id": "t_empty_verdict_map",
                    "kind": "valid",
                    "family": "single",
                    "origin": { "type": "self" },
                    "design": { "top": "t", "files": ["dut.sv"] },
                    "run": { "profiles": [] },
                    "expect": { "verdict": {} },
                    "status": "skip",
                    "skip_reason": "vendor-hard-macro"
                }),
                "cannot be empty",
            ),
        ] {
            fs::write(&case_path, serde_json::to_vec(&doc).unwrap()).unwrap();
            let err = Case::load(&case_path).unwrap_err().to_string();
            assert!(
                err.contains(needle),
                "{label}: expected `{needle}` in `{err}`"
            );
        }
    }

    #[test]
    fn rejects_active_case_missing_required_origin_profiles() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(tmp.path().join("dut.sv"), "module t; endmodule\n").unwrap();
        let case_path = tmp.path().join("case.json");
        for (label, origin, run_field, needle) in [
            (
                "project_omitted_run",
                serde_json::json!({ "type": "project" }),
                None,
                "run.profiles",
            ),
            (
                "project_missing_benchmark",
                serde_json::json!({ "type": "project" }),
                Some(serde_json::json!({ "profiles": ["engineer"] })),
                "both `engineer` and `benchmark`",
            ),
            (
                "external_with_benchmark",
                serde_json::json!({
                    "type": "external",
                    "repo": "https://example.invalid/repo",
                    "commit": "0123456789abcdef",
                    "license": "MIT"
                }),
                Some(serde_json::json!({ "profiles": ["engineer", "benchmark"] })),
                "active external case must schedule",
            ),
        ] {
            let mut doc = serde_json::json!({
                "schema": "cdc-corpus/1",
                "id": label,
                "kind": "valid",
                "family": "single",
                "origin": origin,
                "design": { "top": "t", "files": ["dut.sv"] },
                "expect": { "verdict": "pass" }
            });
            if let Some(run) = run_field {
                doc["run"] = run;
            }
            fs::write(&case_path, serde_json::to_vec(&doc).unwrap()).unwrap();
            let err = Case::load(&case_path).unwrap_err().to_string();
            assert!(
                err.contains(needle),
                "{label}: expected `{needle}` in `{err}`"
            );
        }
    }

    #[test]
    fn rejects_buggy_case_without_defect_expectation() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(tmp.path().join("dut.sv"), "module t; endmodule\n").unwrap();
        fs::write(tmp.path().join("design.sdc"), "# minimal sdc\n").unwrap();
        let case_path = tmp.path().join("case.json");
        let doc = serde_json::json!({
            "schema": "cdc-corpus/1",
            "id": "t_vacuous_buggy",
            "kind": "buggy",
            "family": "single",
            "origin": { "type": "self" },
            "design": { "top": "t", "files": ["dut.sv"] },
            "constraints": { "sdc": "design.sdc" },
            "run": { "profiles": ["engineer", "benchmark"] },
            "expect": { "verdict": "pass", "require": [] }
        });
        fs::write(&case_path, serde_json::to_vec(&doc).unwrap()).unwrap();
        let err = Case::load(&case_path).unwrap_err().to_string();
        assert!(err.contains("defect expectation"), "{err}");
    }

    #[test]
    fn rejects_counterexample_or_dynamic_fail_on_valid_case() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(tmp.path().join("dut.sv"), "module t; endmodule\n").unwrap();
        fs::write(tmp.path().join("design.sdc"), "# minimal sdc\n").unwrap();
        let case_path = tmp.path().join("case.json");
        for (expect_val, needle) in [
            (
                serde_json::json!({
                    "verdict": "pass",
                    "formal": { "obligation": "OBL-GRAY", "expect": "cex" }
                }),
                "valid case cannot expect formal `cex`",
            ),
            (
                serde_json::json!({
                    "verdict": "pass",
                    "dynamic": { "expect": "fail" }
                }),
                "valid case cannot expect dynamic `fail`",
            ),
        ] {
            let doc = serde_json::json!({
                "schema": "cdc-corpus/1",
                "id": "t_bad_valid_expect",
                "kind": "valid",
                "family": "single",
                "origin": { "type": "self" },
                "design": { "top": "t", "files": ["dut.sv"] },
                "constraints": { "sdc": "design.sdc" },
                "run": { "profiles": ["engineer", "benchmark"] },
                "expect": expect_val
            });
            fs::write(&case_path, serde_json::to_vec(&doc).unwrap()).unwrap();
            let err = Case::load(&case_path).unwrap_err().to_string();
            assert!(err.contains(needle), "expected `{needle}` in `{err}`");
        }
    }

    #[test]
    fn discover_cases_ignores_directory_symlinks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let real_case = tmp.path().join("corpus/valid/v_one");
        let outside = tmp.path().join("outside_case");
        fs::create_dir_all(&real_case).unwrap();
        fs::create_dir_all(&outside).unwrap();
        for (dir, id) in [(&real_case, "v_one"), (&outside, "v_outside")] {
            fs::write(dir.join("dut.sv"), "module t; endmodule\n").unwrap();
            fs::write(dir.join("design.sdc"), "# minimal sdc\n").unwrap();
            let doc = serde_json::json!({
                "schema": "cdc-corpus/1",
                "id": id,
                "kind": "valid",
                "family": "single",
                "origin": { "type": "self" },
                "design": { "top": "t", "files": ["dut.sv"] },
                "constraints": { "sdc": "design.sdc" },
                "run": { "profiles": ["engineer", "benchmark"] },
                "expect": { "verdict": "pass" }
            });
            fs::write(dir.join("case.json"), serde_json::to_vec(&doc).unwrap()).unwrap();
        }
        std::os::unix::fs::symlink(&outside, tmp.path().join("corpus/valid/linked_outside"))
            .unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("corpus"),
            tmp.path().join("corpus/valid/cycle_self"),
        )
        .unwrap();

        let cases = discover_cases(&tmp.path().join("corpus")).expect("discover");
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0].spec.id, "v_one");
    }

    #[test]
    fn rejects_duplicate_profiles_and_accepts_either_distinct_order() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(tmp.path().join("dut.sv"), "module t; endmodule\n").unwrap();
        fs::write(tmp.path().join("design.sdc"), "# minimal sdc\n").unwrap();
        let case_path = tmp.path().join("case.json");
        let write_profiles = |profiles: serde_json::Value| {
            let doc = serde_json::json!({
                "schema": "cdc-corpus/1",
                "id": "t_prof_dup",
                "kind": "valid",
                "family": "single",
                "origin": { "type": "self" },
                "design": { "top": "t", "files": ["dut.sv"] },
                "constraints": { "sdc": "design.sdc" },
                "run": { "profiles": profiles },
                "expect": { "verdict": "pass" }
            });
            fs::write(&case_path, serde_json::to_vec(&doc).unwrap()).unwrap();
        };

        write_profiles(serde_json::json!(["benchmark", "engineer"]));
        assert!(Case::load(&case_path).is_ok());

        for dup in [
            serde_json::json!(["engineer", "benchmark", "engineer"]),
            serde_json::json!(["benchmark", "engineer", "benchmark"]),
        ] {
            write_profiles(dup);
            let err = Case::load(&case_path).unwrap_err().to_string();
            assert!(err.contains("duplicate profile"), "{err}");
        }
    }

    #[test]
    fn origin_round_trip_preserves_omitted_vs_explicit_empty_upstream_rule_lists() {
        let base = serde_json::json!({
            "type": "external",
            "repo": "https://example.invalid/repo",
            "commit": "0123456789abcdef",
            "license": "MIT",
            "upstream_rules": ["CDC-011"]
        });
        for (rule_field_val, want_parsed, want_serialized) in [
            (None, None, None),
            (
                Some(serde_json::json!([])),
                Some(Vec::<String>::new()),
                Some(serde_json::json!([])),
            ),
            (Some(serde_json::Value::Null), None, None),
        ] {
            let mut raw = base.clone();
            if let Some(v) = rule_field_val {
                let obj = raw.as_object_mut().unwrap();
                obj.insert("upstream_expected_rules".into(), v.clone());
                obj.insert("upstream_silent_rules".into(), v);
            }
            let parsed: Origin = serde_json::from_value(raw).unwrap();
            assert_eq!(parsed.upstream_expected_rules, want_parsed);
            assert_eq!(parsed.upstream_silent_rules, want_parsed);
            let out_json = serde_json::to_value(&parsed).unwrap();
            assert_eq!(
                out_json.get("upstream_expected_rules").cloned(),
                want_serialized
            );
            assert_eq!(
                out_json.get("upstream_silent_rules").cloned(),
                want_serialized
            );
        }
    }

    #[test]
    fn rejects_wildcard_or_empty_alternatives_in_require_rule() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("dut.sv"), "module t; endmodule\n").unwrap();
        std::fs::write(tmp.path().join("design.sdc"), "").unwrap();
        let case_path = tmp.path().join("case.json");
        for bad_rule in [
            "",
            "|",
            "CDC-001|",
            "|CDC-001",
            "CDC-001|*",
            "SETUP-*",
            "CDC-00?",
        ] {
            std::fs::write(
                &case_path,
                serde_json::to_string(&serde_json::json!({
                    "schema": "cdc-corpus/1",
                    "id": "b_bad_rule",
                    "kind": "buggy",
                    "family": "single",
                    "origin": { "type": "self" },
                    "design": { "top": "t", "files": ["dut.sv"] },
                    "constraints": { "sdc": "design.sdc" },
                    "run": { "profiles": ["engineer", "benchmark"] },
                    "expect": {
                        "verdict": "fail",
                        "require": [{ "rule": bad_rule }]
                    }
                }))
                .unwrap(),
            )
            .unwrap();
            let err = Case::load(&case_path).unwrap_err().to_string();
            assert!(
                err.contains("expect.require.rule"),
                "expected require.rule validation error for `{bad_rule}`, got `{err}`"
            );
        }
    }
}
