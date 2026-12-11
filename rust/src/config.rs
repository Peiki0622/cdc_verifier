//! Declarative `*.cdc.json` configuration loader and validator.
//!
//! 100% compatible with `schemas/cdc_config.schema.json` (v0.1).

use crate::model::ClockEdge;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config `{path}`: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse JSON config `{path}`: {source}")]
    Json {
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid cdc_config: {0}")]
    Validation(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyMode {
    MultiClockCdc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormalSolver {
    Bitwuzla,
    Z3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DynamicSimulator {
    #[default]
    Auto,
    Iverilog,
    Verilator,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ParamValue {
    Int(i64),
    Bool(bool),
    Str(String),
}

impl ParamValue {
    pub fn to_yosys_arg(&self) -> String {
        match self {
            ParamValue::Int(v) => v.to_string(),
            ParamValue::Bool(b) => if *b { "1" } else { "0" }.to_string(),
            ParamValue::Str(s) => s.clone(),
        }
    }
}

fn default_one() -> usize {
    1
}
fn default_posedge() -> ClockEdge {
    ClockEdge::Posedge
}
fn default_true() -> bool {
    true
}
fn default_false() -> bool {
    false
}
fn default_min_sync_stages() -> usize {
    2
}
fn default_raw_multibit_limit() -> usize {
    8
}
fn default_solver() -> FormalSolver {
    FormalSolver::Bitwuzla
}
pub const MIN_BMC_DEPTH: usize = 6;
pub const MAX_BMC_DEPTH: usize = 65_536;
pub const MIN_TIMEOUT_SEC: u64 = 5;
pub const MAX_TIMEOUT_SEC: u64 = 86_400;

fn default_bmc_depth() -> usize {
    18
}
fn default_timeout_sec() -> u64 {
    45
}
fn default_max_workers() -> usize {
    3
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClockRule {
    pub port: String,
    #[serde(default = "default_one")]
    pub width: usize,
    pub domain_prefix: String,
    #[serde(default = "default_posedge")]
    pub edge: ClockEdge,
}

impl ClockRule {
    pub fn domain_for_bit(&self, bit_index: usize) -> Result<String, ConfigError> {
        if bit_index >= self.width {
            return Err(ConfigError::Validation(format!(
                "clock bit index {bit_index} out of range for `{}[{}:0]`",
                self.port,
                self.width.saturating_sub(1)
            )));
        }
        if self.width == 1 {
            Ok(self.domain_prefix.clone())
        } else {
            Ok(format!("{}{}", self.domain_prefix, bit_index))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResetRule {
    pub port: String,
    #[serde(default = "default_one")]
    pub width: usize,
    #[serde(default)]
    pub domain_prefix: Option<String>,
    pub active_low: bool,
    #[serde(default = "default_true")]
    pub sync_release: bool,
}

impl ResetRule {
    pub fn domain_for_bit(&self, bit_index: usize) -> Option<String> {
        let prefix = self.domain_prefix.as_ref()?;
        if self.width <= 1 {
            Some(prefix.clone())
        } else {
            Some(format!("{prefix}{bit_index}"))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortDomainRule {
    pub port_prefix: String,
    pub domain_prefix: String,
    #[serde(default = "default_one")]
    pub lanes: usize,
}

impl PortDomainRule {
    pub fn domain_for_bit(&self, bit_pos: usize, port_width: usize) -> String {
        if self.lanes <= 1 {
            return self.domain_prefix.clone();
        }
        let lane_width = (port_width / self.lanes).max(1);
        let lane = (bit_pos / lane_width).min(self.lanes - 1);
        format!("{}{}", self.domain_prefix, lane)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyPolicy {
    #[serde(default = "default_min_sync_stages")]
    pub min_sync_stages: usize,
    #[serde(default = "default_raw_multibit_limit")]
    pub raw_multibit_limit: usize,
    #[serde(default = "default_true")]
    pub enable_formal_gray: bool,
    #[serde(default = "default_true")]
    pub enable_formal_stability: bool,
    #[serde(default = "default_false")]
    pub enable_formal_pulse: bool,
    #[serde(default = "default_true")]
    pub enable_meta_injection: bool,
    #[serde(default = "default_solver")]
    pub formal_solver: FormalSolver,
    #[serde(default = "default_bmc_depth")]
    pub formal_bmc_depth: usize,
    #[serde(default = "default_min_reset_edges")]
    pub formal_min_reset_edges: u32,
    #[serde(default = "default_false")]
    pub formal_common_reset: bool,
    #[serde(default = "default_timeout_sec")]
    pub formal_timeout_sec: u64,
    #[serde(default = "default_max_workers")]
    pub max_workers: usize,
    #[serde(default = "default_true")]
    pub allow_vendor_cdc_primitives: bool,
    #[serde(default)]
    pub dynamic_simulator: DynamicSimulator,
    #[serde(default = "default_dyn_cycles")]
    pub dynamic_cycles: usize,
    #[serde(default = "default_dyn_seeds")]
    pub dynamic_seeds: usize,
    #[serde(default = "default_dyn_timeout_sec")]
    pub dynamic_timeout_sec: u64,
}

fn default_dyn_cycles() -> usize {
    2000
}
fn default_dyn_seeds() -> usize {
    2
}
fn default_dyn_timeout_sec() -> u64 {
    60
}
fn default_min_reset_edges() -> u32 {
    2
}

impl Default for VerifyPolicy {
    fn default() -> Self {
        Self {
            min_sync_stages: default_min_sync_stages(),
            raw_multibit_limit: default_raw_multibit_limit(),
            enable_formal_gray: default_true(),
            enable_formal_stability: default_true(),
            enable_formal_pulse: default_false(),
            enable_meta_injection: default_true(),
            formal_solver: default_solver(),
            formal_bmc_depth: default_bmc_depth(),
            formal_min_reset_edges: default_min_reset_edges(),
            formal_common_reset: default_false(),
            formal_timeout_sec: default_timeout_sec(),
            max_workers: default_max_workers(),
            allow_vendor_cdc_primitives: default_true(),
            dynamic_simulator: DynamicSimulator::Auto,
            dynamic_cycles: default_dyn_cycles(),
            dynamic_seeds: default_dyn_seeds(),
            dynamic_timeout_sec: default_dyn_timeout_sec(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CdcConfig {
    pub schema_version: String,
    pub top_module: String,
    pub mode: VerifyMode,
    #[serde(default)]
    pub parameters: IndexMap<String, ParamValue>,
    pub clocks: Vec<ClockRule>,
    #[serde(default)]
    pub resets: Vec<ResetRule>,
    pub port_domain_rules: Vec<PortDomainRule>,
    /// Top-level input ports declared quasi-static by the sealed environment contract
    /// (changed only while idle/quiescent; exempt from dynamic CDC-004/reconvergence).
    #[serde(default)]
    pub quasi_static_ports: Vec<String>,
    #[serde(default)]
    pub policy: VerifyPolicy,
}

impl CdcConfig {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let raw = fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.display().to_string(),
            source,
        })?;
        let cfg: CdcConfig = serde_json::from_str(&raw).map_err(|source| ConfigError::Json {
            path: path.display().to_string(),
            source,
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.schema_version != "0.1" {
            return Err(ConfigError::Validation(format!(
                "unsupported schema_version `{}` (expected `0.1`)",
                self.schema_version
            )));
        }
        if self.top_module.trim().is_empty() {
            return Err(ConfigError::Validation(
                "`top_module` must be a non-empty string".into(),
            ));
        }
        if self.clocks.is_empty() {
            return Err(ConfigError::Validation(
                "`clocks` must be a non-empty list".into(),
            ));
        }
        for c in &self.clocks {
            if c.port.trim().is_empty() || c.domain_prefix.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "clock `port` and `domain_prefix` must be non-empty".into(),
                ));
            }
            if c.width < 1 {
                return Err(ConfigError::Validation(format!(
                    "clock `{}` width must be >= 1",
                    c.port
                )));
            }
        }
        for r in &self.resets {
            if r.port.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "reset `port` must be non-empty".into(),
                ));
            }
            if r.domain_prefix
                .as_deref()
                .is_some_and(|p| p.trim().is_empty())
            {
                return Err(ConfigError::Validation(
                    "reset `domain_prefix` must be non-empty when specified".into(),
                ));
            }
            if r.width < 1 {
                return Err(ConfigError::Validation(format!(
                    "reset `{}` width must be >= 1",
                    r.port
                )));
            }
        }
        if self.port_domain_rules.is_empty() {
            return Err(ConfigError::Validation(
                "`port_domain_rules` must be a non-empty list".into(),
            ));
        }
        for p in &self.port_domain_rules {
            if p.port_prefix.trim().is_empty() || p.domain_prefix.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "port_domain_rules `port_prefix` and `domain_prefix` must be non-empty".into(),
                ));
            }
            if p.lanes < 1 {
                return Err(ConfigError::Validation(format!(
                    "port_domain_rules `{}` lanes must be >= 1",
                    p.port_prefix
                )));
            }
        }
        if self.policy.min_sync_stages < 2 {
            return Err(ConfigError::Validation(
                "policy.min_sync_stages must be >= 2".into(),
            ));
        }
        if self.policy.raw_multibit_limit < 2 {
            return Err(ConfigError::Validation(
                "policy.raw_multibit_limit must be >= 2".into(),
            ));
        }
        if !(MIN_BMC_DEPTH..=MAX_BMC_DEPTH).contains(&self.policy.formal_bmc_depth) {
            return Err(ConfigError::Validation(format!(
                "policy.formal_bmc_depth must be between {MIN_BMC_DEPTH} and {MAX_BMC_DEPTH}"
            )));
        }
        if !(1..=12).contains(&self.policy.formal_min_reset_edges) {
            return Err(ConfigError::Validation(
                "policy.formal_min_reset_edges must be between 1 and 12".into(),
            ));
        }
        if !(MIN_TIMEOUT_SEC..=MAX_TIMEOUT_SEC).contains(&self.policy.formal_timeout_sec) {
            return Err(ConfigError::Validation(format!(
                "policy.formal_timeout_sec must be between {MIN_TIMEOUT_SEC} and {MAX_TIMEOUT_SEC}"
            )));
        }
        if !(1..=3).contains(&self.policy.max_workers) {
            return Err(ConfigError::Validation(
                "policy.max_workers must be between 1 and 3".into(),
            ));
        }
        if !(64..=u32::MAX as usize).contains(&self.policy.dynamic_cycles) {
            return Err(ConfigError::Validation(format!(
                "policy.dynamic_cycles must be between 64 and {}",
                u32::MAX
            )));
        }
        if !(1..=16).contains(&self.policy.dynamic_seeds) {
            return Err(ConfigError::Validation(
                "policy.dynamic_seeds must be between 1 and 16".into(),
            ));
        }
        if !(MIN_TIMEOUT_SEC..=MAX_TIMEOUT_SEC).contains(&self.policy.dynamic_timeout_sec) {
            return Err(ConfigError::Validation(format!(
                "policy.dynamic_timeout_sec must be between {MIN_TIMEOUT_SEC} and {MAX_TIMEOUT_SEC}"
            )));
        }
        Ok(())
    }

    pub fn all_domains(&self) -> Vec<String> {
        let mut out = Vec::new();
        for clk in &self.clocks {
            for idx in 0..clk.width {
                if let Ok(dom) = clk.domain_for_bit(idx) {
                    if !out.contains(&dom) {
                        out.push(dom);
                    }
                }
            }
        }
        out
    }

    pub fn clock_ports(&self) -> BTreeSet<String> {
        self.clocks.iter().map(|c| c.port.clone()).collect()
    }

    pub fn reset_ports(&self) -> BTreeSet<String> {
        self.resets.iter().map(|r| r.port.clone()).collect()
    }

    pub fn port_domain(
        &self,
        port_name: &str,
        bit_pos: usize,
        port_width: usize,
    ) -> Option<String> {
        for rule in &self.port_domain_rules {
            if port_name.starts_with(&rule.port_prefix) {
                return Some(rule.domain_for_bit(bit_pos, port_width));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    #[test]
    fn load_example_configs_and_color_lanes() {
        let xbar = CdcConfig::load(
            &repo_root().join("corpus/projects/p_xbar_golden/axi4l_async_xbar_4x4.cdc.json"),
        )
        .expect("xbar config must load");
        assert_eq!(xbar.top_module, "axi4l_async_xbar_4x4");
        assert_eq!(
            xbar.all_domains(),
            vec!["S0", "S1", "S2", "S3", "M0", "M1", "M2", "M3"]
        );
        assert_eq!(
            xbar.port_domain("s_axil_awaddr", 0, 128).as_deref(),
            Some("S0")
        );
        assert_eq!(
            xbar.port_domain("s_axil_awaddr", 96, 128).as_deref(),
            Some("S3")
        );
        assert_eq!(
            xbar.port_domain("m_axil_wdata", 64, 128).as_deref(),
            Some("M2")
        );

        let router = CdcConfig::load(
            &repo_root().join("corpus/projects/p_router_golden/gals_async_vc_router_5p.cdc.json"),
        )
        .expect("router config must load");
        assert_eq!(router.top_module, "gals_async_vc_router_5p");
        assert_eq!(router.all_domains(), vec!["P0", "P1", "P2", "P3", "P4"]);
        assert_eq!(
            router.port_domain("in_flit", 128, 160).as_deref(),
            Some("P4")
        );
        assert_eq!(router.port_domain("out_valid", 2, 5).as_deref(), Some("P2"));
    }

    #[test]
    fn reject_invalid_policy() {
        for bad_policy in [
            serde_json::json!({ "min_sync_stages": 1 }),
            serde_json::json!({ "formal_bmc_depth": 5 }),
            serde_json::json!({ "formal_bmc_depth": MAX_BMC_DEPTH + 1 }),
            serde_json::json!({ "formal_timeout_sec": MIN_TIMEOUT_SEC - 1 }),
            serde_json::json!({ "formal_timeout_sec": MAX_TIMEOUT_SEC + 1 }),
            serde_json::json!({ "dynamic_timeout_sec": MIN_TIMEOUT_SEC - 1 }),
            serde_json::json!({ "dynamic_timeout_sec": MAX_TIMEOUT_SEC + 1 }),
        ] {
            let doc = serde_json::json!({
                "schema_version": "0.1",
                "top_module": "t",
                "mode": "multi_clock_cdc",
                "clocks": [{ "port": "clk", "domain_prefix": "C" }],
                "port_domain_rules": [{ "port_prefix": "d", "domain_prefix": "C" }],
                "policy": bad_policy
            });
            let cfg: CdcConfig = serde_json::from_value(doc).unwrap();
            assert!(cfg.validate().is_err(), "{bad_policy}");
        }
    }

    #[test]
    fn minimal_config_without_resets_or_lanes_matches_loader_and_schema() {
        let minimal = serde_json::json!({
            "schema_version": "0.1",
            "top_module": "t",
            "mode": "multi_clock_cdc",
            "clocks": [{ "port": "clk", "domain_prefix": "C" }],
            "port_domain_rules": [{ "port_prefix": "d", "domain_prefix": "C" }]
        });
        let cfg: CdcConfig = serde_json::from_value(minimal.clone()).unwrap();
        cfg.validate().expect("minimal config must validate");
        assert!(cfg.resets.is_empty());
        assert_eq!(cfg.port_domain_rules[0].lanes, 1);

        let schema: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(repo_root().join("schemas/cdc_config.schema.json")).unwrap(),
        )
        .unwrap();
        let top_req: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for rk in &top_req {
            assert!(
                minimal.get(*rk).is_some(),
                "schema requires `{rk}` which loader treats as optional"
            );
        }
        let rule_req: Vec<&str> = schema["properties"]["port_domain_rules"]["items"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for rk in &rule_req {
            assert!(
                minimal["port_domain_rules"][0].get(*rk).is_some(),
                "schema port_domain_rules requires `{rk}` which loader defaults"
            );
        }
        assert_eq!(
            schema["properties"]["resets"]["default"],
            serde_json::json!([])
        );
        assert_eq!(
            schema["properties"]["port_domain_rules"]["items"]["properties"]["lanes"]["default"],
            serde_json::json!(1)
        );
    }

    #[test]
    fn rejects_unsupported_verify_modes_in_loader_and_schema() {
        let schema: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(repo_root().join("schemas/cdc_config.schema.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            schema["properties"]["mode"]["enum"],
            serde_json::json!(["multi_clock_cdc"])
        );
        for unsupported in ["clockless_qdi", "bundled_data"] {
            let doc = serde_json::json!({
                "schema_version": "0.1",
                "top_module": "t",
                "mode": unsupported,
                "clocks": [{ "port": "clk", "domain_prefix": "C" }],
                "port_domain_rules": [{ "port_prefix": "d", "domain_prefix": "C" }]
            });
            assert!(
                serde_json::from_value::<CdcConfig>(doc).is_err(),
                "unsupported mode `{unsupported}` must be rejected"
            );
        }
    }

    #[test]
    fn reset_domain_prefix_null_and_omitted_round_trip_with_schema() {
        let schema: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(repo_root().join("schemas/cdc_config.schema.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            schema["properties"]["resets"]["items"]["properties"]["domain_prefix"]["type"],
            serde_json::json!(["string", "null"])
        );

        for rst_obj in [
            serde_json::json!({ "port": "rst_n", "active_low": true }),
            serde_json::json!({ "port": "rst_n", "active_low": true, "domain_prefix": null }),
        ] {
            let doc = serde_json::json!({
                "schema_version": "0.1",
                "top_module": "t",
                "mode": "multi_clock_cdc",
                "clocks": [{ "port": "clk", "domain_prefix": "C" }],
                "resets": [rst_obj],
                "port_domain_rules": [{ "port_prefix": "d", "domain_prefix": "C" }]
            });
            let cfg: CdcConfig = serde_json::from_value(doc).unwrap();
            cfg.validate().unwrap();
            assert_eq!(cfg.resets[0].domain_prefix, None);
            let serialized = serde_json::to_value(&cfg).unwrap();
            assert!(serialized["resets"][0]["domain_prefix"].is_null());
            let round_tripped: CdcConfig = serde_json::from_value(serialized).unwrap();
            round_tripped.validate().unwrap();
            assert_eq!(round_tripped, cfg);
        }

        let empty_prefix = serde_json::json!({
            "schema_version": "0.1",
            "top_module": "t",
            "mode": "multi_clock_cdc",
            "clocks": [{ "port": "clk", "domain_prefix": "C" }],
            "resets": [{ "port": "rst_n", "active_low": true, "domain_prefix": "" }],
            "port_domain_rules": [{ "port_prefix": "d", "domain_prefix": "C" }]
        });
        let bad_cfg: CdcConfig = serde_json::from_value(empty_prefix).unwrap();
        assert!(bad_cfg.validate().is_err());
    }
}
