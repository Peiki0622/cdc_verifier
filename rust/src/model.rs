//! Shared domain types, diagnostics, CDC plan contracts, and report structures.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunProfile {
    Engineer,
    Benchmark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
    Info,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockEdge {
    Posedge,
    Negedge,
}

impl ClockEdge {
    pub fn polarity_bit(self) -> bool {
        matches!(self, ClockEdge::Posedge)
    }

    pub fn inverted(self) -> Self {
        match self {
            ClockEdge::Posedge => ClockEdge::Negedge,
            ClockEdge::Negedge => ClockEdge::Posedge,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockRelation {
    Synchronous,
    Asynchronous,
    Exclusive,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncScheme {
    FlopChain,
    GrayBus,
    AsyncFifoMem,
    McpEnable,
    Handshake,
    PulseToggle,
    ResetSync,
    KnownPrimitive,
    StaticAttr,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineStatus {
    Pass,
    Fail,
    BoundedPass,
    Timeout,
    Skip,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
    Inconclusive,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub engine: String,
    pub severity: Severity,
    pub code: String,
    pub sink: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dst_domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_loc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub witness: Option<String>,
}

impl Finding {
    pub fn setup(
        severity: Severity,
        code: impl Into<String>,
        sink: impl Into<String>,
        detail: impl Into<String>,
        src_loc: Option<String>,
    ) -> Self {
        Self {
            engine: "setup".to_string(),
            severity,
            code: code.into(),
            sink: sink.into(),
            detail: detail.into(),
            src_domain: None,
            dst_domain: None,
            source: None,
            src_loc,
            witness: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn structural(
        severity: Severity,
        code: impl Into<String>,
        src_domain: Option<String>,
        dst_domain: Option<String>,
        source: Option<String>,
        sink: impl Into<String>,
        detail: impl Into<String>,
        src_loc: Option<String>,
    ) -> Self {
        Self {
            engine: "structural".to_string(),
            severity,
            code: code.into(),
            sink: sink.into(),
            detail: detail.into(),
            src_domain,
            dst_domain,
            source,
            src_loc,
            witness: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn rdc(
        severity: Severity,
        code: impl Into<String>,
        src_domain: Option<String>,
        dst_domain: Option<String>,
        source: Option<String>,
        sink: impl Into<String>,
        detail: impl Into<String>,
        src_loc: Option<String>,
    ) -> Self {
        Self {
            engine: "rdc".to_string(),
            severity,
            code: code.into(),
            sink: sink.into(),
            detail: detail.into(),
            src_domain,
            dst_domain,
            source,
            src_loc,
            witness: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn formal(
        severity: Severity,
        code: impl Into<String>,
        src_domain: Option<String>,
        dst_domain: Option<String>,
        source: Option<String>,
        sink: impl Into<String>,
        detail: impl Into<String>,
        src_loc: Option<String>,
        witness: Option<String>,
    ) -> Self {
        Self {
            engine: "formal".to_string(),
            severity,
            code: code.into(),
            sink: sink.into(),
            detail: detail.into(),
            src_domain,
            dst_domain,
            source,
            src_loc,
            witness,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn dynamic(
        severity: Severity,
        code: impl Into<String>,
        src_domain: Option<String>,
        dst_domain: Option<String>,
        sink: impl Into<String>,
        detail: impl Into<String>,
        src_loc: Option<String>,
        witness: Option<String>,
    ) -> Self {
        Self {
            engine: "dynamic".to_string(),
            severity,
            code: code.into(),
            sink: sink.into(),
            detail: detail.into(),
            src_domain,
            dst_domain,
            source: None,
            src_loc,
            witness,
        }
    }

    /// Stable identity fingerprint used for `--baseline` incremental diffing.
    pub fn fingerprint(&self) -> String {
        serde_json::to_string(&(
            &self.code,
            &self.src_domain,
            &self.dst_domain,
            &self.source,
            &self.sink,
        ))
        .expect("serializing finding fingerprint tuple cannot fail")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncChain {
    pub chain_id: String,
    pub src_domain: String,
    pub dst_domain: String,
    pub src_name: String,
    pub src_bit_id: u32,
    pub stage_names: Vec<String>,
    pub stage_cell_ids: Vec<u32>,
    pub stage1_q_bit_id: u32,
    pub tail_q_bit_id: u32,
    pub depth: usize,
    pub scheme: SyncScheme,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_loc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncBus {
    pub bus_id: String,
    pub src_domain: String,
    pub dst_domain: String,
    pub src_base_name: String,
    pub dst_base_name: String,
    pub width: usize,
    pub src_bit_ids: Vec<u32>,
    pub tail_q_bit_ids: Vec<u32>,
    pub min_depth: usize,
    pub structural_gray_hint: bool,
    #[serde(default)]
    pub attr_only_gray_hint: bool,
    pub scheme: SyncScheme,
    pub equivalence_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadCrossing {
    pub crossing_id: String,
    pub src_kind: String, // "mem" | "ff_array" | "ff_holding" | "port"
    pub src_name: String,
    pub src_domain: String,
    pub dst_domain: String,
    pub dst_name: String,
    pub dst_cell_id: u32,
    pub width: usize,
    pub scheme: SyncScheme,
    pub qualifier_sources: Vec<String>,
    pub equivalence_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_loc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconvergencePoint {
    pub reconv_id: String,
    pub src_domain: String,
    pub dst_domain: String,
    pub sink: String,
    pub sync_groups: Vec<String>,
    pub via_mux_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_loc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnclassifiedCrossing {
    pub crossing_id: String,
    pub src_kind: String,
    pub src_name: String,
    pub src_domain: String,
    pub dst_domain: String,
    pub dst_name: String,
    pub dst_cell_id: u32,
    pub via_control_cone: bool,
    pub equivalence_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_loc: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossingSummaryRow {
    pub src_domain: String,
    pub dst_domain: String,
    pub sync_chains: usize,
    pub sync_buses: usize,
    pub payload_crossings: usize,
    pub reconvergences: usize,
    pub violations: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdcPlan {
    pub schema_version: String,
    pub top_module: String,
    pub hard_violations: Vec<Finding>,
    pub rdc_findings: Vec<Finding>,
    pub sync_chains: Vec<SyncChain>,
    pub sync_buses: Vec<SyncBus>,
    pub payload_crossings: Vec<PayloadCrossing>,
    pub reconvergences: Vec<ReconvergencePoint>,
    pub unclassified_crossings: Vec<UnclassifiedCrossing>,
    pub domain_matrix: Vec<CrossingSummaryRow>,
    pub truncated_cones: usize,
    pub structural_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuppressedFinding {
    pub finding: Finding,
    pub reason: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BaselineSummary {
    pub baseline_path: String,
    pub new_count: usize,
    pub carried_over_count: usize,
    pub resolved_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetupSummary {
    pub top_module: String,
    pub profile: RunProfile,
    pub total_wires: usize,
    pub total_wire_bits: usize,
    pub total_cells: usize,
    pub total_flops: usize,
    pub assigned_flops: usize,
    pub unassigned_flops: usize,
    pub multi_clock_flops: usize,
    pub total_latches: usize,
    pub total_memories: usize,
    pub total_blackboxes: usize,
    pub flops_by_domain: BTreeMap<String, usize>,
    pub flops_by_reset: BTreeMap<String, usize>,
    pub reset_sync_chains: usize,
    pub unconstrained_input_ports: Vec<String>,
    pub unassigned_flop_names: Vec<String>,
    pub elapsed_ms: u64,
    pub findings: Vec<Finding>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "RawCdcReport")]
pub struct CdcReport {
    pub schema_version: String,
    pub top_module: String,
    pub profile: RunProfile,
    pub verdict: Verdict,
    pub reason: String,
    pub engines: BTreeMap<String, EngineStatus>,
    pub findings: Vec<Finding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suppressed: Vec<SuppressedFinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub carried_over: Vec<Finding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<BaselineSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal: Option<crate::formal::FormalSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic: Option<crate::dynamic::DynamicSummary>,
    pub metrics: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCdcReport {
    schema_version: String,
    top_module: String,
    #[serde(default)]
    profile: Option<RunProfile>,
    verdict: Verdict,
    #[serde(default)]
    reason: Option<String>,
    engines: BTreeMap<String, EngineStatus>,
    findings: Vec<Finding>,
    #[serde(default)]
    suppressed: Vec<SuppressedFinding>,
    #[serde(default)]
    carried_over: Vec<Finding>,
    #[serde(default)]
    baseline: Option<BaselineSummary>,
    #[serde(default)]
    formal: Option<crate::formal::FormalSummary>,
    #[serde(default)]
    dynamic: Option<crate::dynamic::DynamicSummary>,
    metrics: BTreeMap<String, serde_json::Value>,
}

impl TryFrom<RawCdcReport> for CdcReport {
    type Error = String;

    fn try_from(raw: RawCdcReport) -> Result<Self, Self::Error> {
        let (profile, reason) = match raw.schema_version.as_str() {
            "0.1" => (
                raw.profile.unwrap_or(RunProfile::Engineer),
                raw.reason.unwrap_or_default(),
            ),
            "0.2" => {
                let p = raw.profile.ok_or_else(|| {
                    "missing field `profile` for schema_version `0.2`".to_string()
                })?;
                let r = raw
                    .reason
                    .ok_or_else(|| "missing field `reason` for schema_version `0.2`".to_string())?;
                (p, r)
            }
            other => {
                return Err(format!(
                    "unsupported report schema_version `{other}` (expected `0.1` or `0.2`)"
                ));
            }
        };
        for req in ["structural", "formal", "dynamic"] {
            if !raw.engines.contains_key(req) {
                return Err(format!("missing required `engines.{req}` entry"));
            }
        }
        for (eng, &st) in &raw.engines {
            let valid = match eng.as_str() {
                "setup" | "structural" => matches!(
                    st,
                    EngineStatus::Pass
                        | EngineStatus::Fail
                        | EngineStatus::Skip
                        | EngineStatus::Error
                ),
                "formal" => true,
                "dynamic" => !matches!(st, EngineStatus::BoundedPass),
                _ => {
                    return Err(format!(
                        "unknown engine `{eng}` in `engines` (expected `setup`, `structural`, `formal`, or `dynamic`)"
                    ));
                }
            };
            if !valid {
                return Err(format!("invalid status `{st:?}` for `engines.{eng}`"));
            }
        }
        Ok(Self {
            schema_version: raw.schema_version,
            top_module: raw.top_module,
            profile,
            verdict: raw.verdict,
            reason,
            engines: raw.engines,
            findings: raw.findings,
            suppressed: raw.suppressed,
            carried_over: raw.carried_over,
            baseline: raw.baseline,
            formal: raw.formal,
            dynamic: raw.dynamic,
            metrics: raw.metrics,
        })
    }
}
