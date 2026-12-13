//! Structural CDC/RDC and reporting pipeline integration tests:
//! - Zero false positives on multi-clock golden designs (`gals_async_vc_router_5p`, `axi4l_async_xbar_4x4`)
//! - Zero false negatives on CDC mutants (`cdc-single-stage-pointer`, `cdc-binary-pointer-crossing`)
//! - Paired good/bad rule coverage for `CDC-001..009` and `RDC-001..004`
//! - Waivers (`engineer` vs `benchmark`), `--baseline` diffing, SARIF 2.1.0, Graphviz DOT, and CLI `lint`/`analyze`

use cdc_verifier::config::CdcConfig;
use cdc_verifier::ir::netlist::Netlist;
use cdc_verifier::model::{CdcPlan, CdcReport, RunProfile, Severity, SyncScheme, Verdict};
use cdc_verifier::pipeline::baseline::BaselineFilter;
use cdc_verifier::pipeline::report::{format_dot, format_sarif};
use cdc_verifier::pipeline::run::{run_lint, LintOutcome, LintRequest};
use cdc_verifier::pipeline::verdict::{synthesize_structural_report, VerdictOptions};
use cdc_verifier::pipeline::waiver::{WaiverEngine, WaiverEntry, WaiverFile};
use cdc_verifier::setup::sdc::SdcConstraints;
use cdc_verifier::structural::classifier::run_structural_analysis;
use cdc_verifier::structural::sync_detect::StructuralOptions;
use std::fs;
use std::path::PathBuf;

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn run_inline_structural(
    top: &str,
    sv: &str,
    sdc_text: &str,
    profile: RunProfile,
) -> (CdcPlan, CdcReport) {
    let tmp = tempfile::Builder::new()
        .prefix("cdc-struct-")
        .tempdir()
        .unwrap();
    let sv_path = tmp.path().join(format!("{top}.sv"));
    fs::write(&sv_path, sv).unwrap();
    let sdc = SdcConstraints::parse(sdc_text).unwrap();
    let out = run_lint(
        &LintRequest {
            top: Some(top.to_string()),
            rtl_files: vec![sv_path],
            sdc: Some(sdc),
            profile,
            timeout_sec: 30,
            ..LintRequest::default()
        },
        None,
        None,
    )
    .expect("lint inline SV");
    (out.plan, out.report)
}

fn run_project_lint(cfg_rel: &str, fl_rel: &str, profile: RunProfile) -> LintOutcome {
    let cfg = CdcConfig::load(&crate_root().join(cfg_rel)).unwrap();
    let fl_path = crate_root().join(fl_rel);
    assert!(
        fl_path.is_file(),
        "expected filelist at {}",
        fl_path.display()
    );
    run_lint(
        &LintRequest {
            filelist: Some(fl_path),
            config: Some(cfg),
            profile,
            timeout_sec: 60,
            ..LintRequest::default()
        },
        None,
        None,
    )
    .expect("lint project fixture")
}

#[test]
fn real_golden_gals_router_has_zero_hard_violations_and_detects_gray_and_payloads() {
    let out = run_project_lint(
        "corpus/projects/p_router_golden/gals_async_vc_router_5p.cdc.json",
        "corpus/projects/p_router_golden/rtl/filelist.f",
        RunProfile::Benchmark,
    );
    let (setup, plan, report) = (&out.setup, &out.plan, &out.report);

    assert!(
        plan.hard_violations.is_empty(),
        "golden router must have 0 hard violations, got: {:?}",
        plan.hard_violations
    );
    assert!(
        plan.rdc_findings.is_empty(),
        "golden router must have 0 RDC violations, got: {:?}",
        plan.rdc_findings
    );
    assert_eq!(report.verdict, Verdict::Pass, "reason: {}", report.reason);
    // 40 crosspoint FIFOs * 2 directions = 80 Gray pointer buses (each 3-bit = 240 sync chains)
    assert_eq!(
        plan.sync_buses.len(),
        80,
        "expected 80 Gray pointer SyncBuses"
    );
    assert!(
        plan.sync_buses.iter().all(|b| b.structural_gray_hint),
        "all 80 Gray pointer buses should have structural_gray_hint=true"
    );
    assert!(
        !plan.payload_crossings.is_empty(),
        "expected qualified FIFO mem_q payload crossings"
    );
    let budget_ms = if cfg!(debug_assertions) { 1500 } else { 300 };
    assert!(
        setup.summary.elapsed_ms + plan.structural_ms < budget_ms,
        "setup+structural took {}ms (budget < {budget_ms}ms)",
        setup.summary.elapsed_ms + plan.structural_ms
    );
}

#[test]
fn real_golden_axi4l_xbar_has_zero_hard_violations_and_detects_gray_and_payloads() {
    let out = run_project_lint(
        "corpus/projects/p_xbar_golden/axi4l_async_xbar_4x4.cdc.json",
        "corpus/projects/p_xbar_golden/rtl/filelist.f",
        RunProfile::Benchmark,
    );
    let (setup, plan, report) = (&out.setup, &out.plan, &out.report);

    assert!(
        plan.hard_violations.is_empty(),
        "golden xbar must have 0 hard violations, got: {:?}",
        plan.hard_violations
    );
    assert!(
        plan.rdc_findings.is_empty(),
        "golden xbar must have 0 RDC findings, got: {:?}",
        plan.rdc_findings
    );
    assert_eq!(report.verdict, Verdict::Pass, "reason: {}", report.reason);
    assert!(
        plan.sync_buses.len() >= 32,
        "expected >= 32 Gray pointer buses in 4x4 xbar, got {}",
        plan.sync_buses.len()
    );
    assert!(
        plan.sync_buses.iter().all(|b| b.structural_gray_hint),
        "all xbar Gray pointer buses should be recognized"
    );
    assert!(
        !plan.payload_crossings.is_empty(),
        "expected qualified FIFO rd_data_q payload crossings"
    );
    let budget_ms = if cfg!(debug_assertions) { 2500 } else { 500 };
    assert!(
        setup.summary.elapsed_ms + plan.structural_ms < budget_ms,
        "setup+structural took {}ms (budget < {budget_ms}ms)",
        setup.summary.elapsed_ms + plan.structural_ms
    );
}

fn run_router_mutant_structural(rel_filelist: &str) -> cdc_verifier::model::CdcPlan {
    run_project_lint(
        "corpus/projects/p_router_golden/gals_async_vc_router_5p.cdc.json",
        rel_filelist,
        RunProfile::Engineer,
    )
    .plan
}

#[test]
fn real_repo_single_stage_pointer_mutant_is_caught() {
    let plan = run_router_mutant_structural(
        "corpus/projects/p_router_cdc_single_stage_pointer/rtl/filelist.f",
    );
    assert!(
        plan.hard_violations.iter().any(|f| f.code == "CDC-002"),
        "expected CDC-002 on cdc-single-stage-pointer, got: {:?}",
        plan.hard_violations
    );
}

#[test]
fn real_repo_binary_pointer_mutant_is_caught() {
    let plan = run_router_mutant_structural(
        "corpus/projects/p_router_cdc_binary_pointer_crossing/rtl/filelist.f",
    );
    assert!(
        plan.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "expected CDC-004 on cdc-binary-pointer-crossing, got: {:?}",
        plan.hard_violations
    );
}

const CDC_SUITE_SDC: &str = r#"
    create_clock -name CLK_A -period 10.0 [get_ports clk_a]
    create_clock -name CLK_B -period 7.0  [get_ports clk_b]
    set_clock_groups -asynchronous -group {CLK_A} -group {CLK_B}
    set_input_delay -clock CLK_A 1.0 [get_ports {d_a* en_a rst_a_n}]
    set_input_delay -clock CLK_B 1.0 [get_ports {rst_b_n}]
"#;

const CDC_SUITE_SV: &str = r#"
module cdc_suite_bad(
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_a_n,
    input  logic       rst_b_n,
    input  logic       en_a,
    input  logic [3:0] d_a,
    output logic       q_cdc001,
    output logic       q_cdc002,
    output logic       q_cdc003,
    output logic       q_cdc005_a,
    output logic       q_cdc005_b,
    output logic       q_cdc006,
    output logic [3:0] q_mcp,
    output logic       q_latch
);
    logic [3:0] src_a;
    logic flag1_a, flag2_a;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            src_a <= 4'd0; flag1_a <= 1'b0; flag2_a <= 1'b0;
        end else begin
            src_a <= d_a; flag1_a <= en_a; flag2_a <= d_a[0];
        end
    end

    // CDC-001: combinational logic from clk_a directly captured in clk_b
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) q_cdc001 <= 1'b0;
        else q_cdc001 <= src_a[0] & src_a[1];
    end

    // CDC-002: 1-FF direct sync
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) q_cdc002 <= 1'b0;
        else q_cdc002 <= src_a[2];
    end

    // CDC-003: combinational gate right before 2-FF sync chain
    logic c3_s1, c3_s2;
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin c3_s1 <= 1'b0; c3_s2 <= 1'b0; end
        else begin c3_s1 <= src_a[0] ^ src_a[3]; c3_s2 <= c3_s1; end
    end
    assign q_cdc003 = c3_s2;

    // CDC-005: stage-1 multi-fanout
    logic c5_s1, c5_s2;
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin c5_s1 <= 1'b0; c5_s2 <= 1'b0; end
        else begin c5_s1 <= src_a[3]; c5_s2 <= c5_s1; end
    end
    assign q_cdc005_a = c5_s1;
    assign q_cdc005_b = c5_s2;

    // Valid 2-FF sync #1 (flag1_a) & valid 2-FF sync #2 (flag2_a) -> reconverge in q_cdc006 (CDC-006)
    logic f1_s1, f1_s2, f2_s1, f2_s2;
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            f1_s1 <= 1'b0; f1_s2 <= 1'b0;
            f2_s1 <= 1'b0; f2_s2 <= 1'b0;
        end else begin
            f1_s1 <= flag1_a; f1_s2 <= f1_s1;
            f2_s1 <= flag2_a; f2_s2 <= f2_s1;
        end
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) q_cdc006 <= 1'b0;
        else q_cdc006 <= f1_s2 & f2_s2;
    end

    // CDC-007 (valid qualified MCP payload): src_a captured under synchronized qualifier f1_s2
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) q_mcp <= 4'd0;
        else if (f1_s2) q_mcp <= src_a;
    end

    // CDC-009: async domains converging on level-sensitive latch
    always_latch begin
        if (f1_s2) q_latch = src_a[1];
    end
endmodule
"#;

#[test]
fn hard_cdc_rules_001_002_003_005_and_009_fail_verdict() {
    let (plan, report) = run_inline_structural(
        "cdc_suite_bad",
        CDC_SUITE_SV,
        CDC_SUITE_SDC,
        RunProfile::Engineer,
    );
    for (code, expected_sink) in [
        ("CDC-001", "q_cdc001"),
        ("CDC-002", "q_cdc002"),
        ("CDC-003", "c3_s1"),
        ("CDC-005", "c5_s1"),
        ("CDC-009", "q_latch"),
    ] {
        assert!(
            plan.hard_violations
                .iter()
                .any(|f| f.code == code && f.sink == expected_sink),
            "expected hard violation ({code}, {expected_sink}), got: {:?}",
            plan.hard_violations
        );
    }
    assert_eq!(report.verdict, Verdict::Fail);
}

#[test]
fn synchronized_flags_reconverging_on_register_record_reconvergence() {
    let (plan, _) = run_inline_structural(
        "cdc_suite_bad",
        CDC_SUITE_SV,
        CDC_SUITE_SDC,
        RunProfile::Engineer,
    );
    assert!(
        plan.reconvergences.iter().any(|r| r.sink == "q_cdc006"),
        "expected CDC-006 reconvergence on q_cdc006, got: {:?}",
        plan.reconvergences
    );
}

#[test]
fn synchronized_enable_qualifying_multibit_bus_classifies_as_mcp_payload() {
    let (plan, _) = run_inline_structural(
        "cdc_suite_bad",
        CDC_SUITE_SV,
        CDC_SUITE_SDC,
        RunProfile::Engineer,
    );
    assert!(
        plan.payload_crossings
            .iter()
            .any(|p| p.dst_name == "q_mcp" && p.scheme == SyncScheme::McpEnable),
        "expected MCP qualified payload on q_mcp, got: {:?}",
        plan.payload_crossings
    );
    assert!(
        !plan.hard_violations.iter().any(|f| f.sink == "q_mcp"),
        "q_mcp must NOT be flagged as a hard violation"
    );
}

#[test]
fn cdc_008_diagnoses_clock_as_data_and_combinational_clock_gate_sinks() {
    let sdc = r#"
        create_clock -name CLK_A -period 10.0 [get_ports clk_a]
        create_clock -name CLK_B -period 8.0  [get_ports clk_b]
        set_clock_groups -asynchronous -group {CLK_A} -group {CLK_B}
        set_input_delay -clock CLK_A 1.0 [get_ports {d_in sel}]
    "#;
    let sv_bad = r#"
module clk_bad(
    input  logic clk_a,
    input  logic clk_b,
    input  logic sel,
    input  logic d_in,
    output logic q_cad,
    output logic q_glitch
);
    always_ff @(posedge clk_b) q_cad <= clk_a;
    wire bad_clk = clk_a & sel;
    always_ff @(posedge bad_clk) q_glitch <= d_in;
endmodule
"#;
    let (plan, _) = run_inline_structural("clk_bad", sv_bad, sdc, RunProfile::Engineer);
    for want_sink in ["q_cad", "q_glitch"] {
        assert!(
            plan.hard_violations
                .iter()
                .any(|f| f.code == "CDC-008" && f.sink == want_sink),
            "expected CDC-008 on `{want_sink}`, got: {:?}",
            plan.hard_violations
        );
    }
}

const RDC_SUITE_SV: &str = r#"
module rdc_suite(
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_a_n,
    input  logic rst_alt_n,
    input  logic d_a,
    output logic q_rdc001,
    output logic q_rdc002,
    output logic q_rdc003,
    output logic q_rdc004,
    output logic q_clean_sync_rst
);
    // RDC-001: same clock clk_a, src reset by rst_a_n, dst reset by rst_alt_n
    logic src_r1;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) src_r1 <= 1'b0;
        else src_r1 <= d_a;
    end
    always_ff @(posedge clk_a or negedge rst_alt_n) begin
        if (!rst_alt_n) q_rdc001 <= 1'b0;
        else q_rdc001 <= src_r1;
    end

    // RDC-002: rst_a_n (domain A) directly resets clk_b FF without reset synchronizer
    always_ff @(posedge clk_b or negedge rst_a_n) begin
        if (!rst_a_n) q_rdc002 <= 1'b0;
        else q_rdc002 <= 1'b1;
    end

    // RDC-003: combinational logic driving async reset
    wire bad_rst_n = rst_a_n & d_a;
    always_ff @(posedge clk_a or negedge bad_rst_n) begin
        if (!bad_rst_n) q_rdc003 <= 1'b0;
        else q_rdc003 <= d_a;
    end

    // RDC-004: rst_a_n declared active_low, used active_high
    always_ff @(posedge clk_a or posedge rst_a_n) begin
        if (rst_a_n) q_rdc004 <= 1'b0;
        else q_rdc004 <= d_a;
    end

    // Clean 2-stage reset synchronizer in clk_b -> q_clean_sync_rst should NOT trigger RDC-002
    logic rs1, rs2;
    always_ff @(posedge clk_b or negedge rst_a_n) begin
        if (!rst_a_n) begin rs1 <= 1'b0; rs2 <= 1'b0; end
        else begin rs1 <= 1'b1; rs2 <= rs1; end
    end
    always_ff @(posedge clk_b or negedge rs2) begin
        if (!rs2) q_clean_sync_rst <= 1'b0;
        else q_clean_sync_rst <= 1'b1;
    end
endmodule
"#;

const RDC_SUITE_CFG_JSON: &str = r#"{
  "schema_version": "0.1",
  "top_module": "rdc_suite",
  "mode": "multi_clock_cdc",
  "clocks": [
    { "port": "clk_a", "domain_prefix": "A" },
    { "port": "clk_b", "domain_prefix": "B" }
  ],
  "resets": [
    { "port": "rst_a_n", "domain_prefix": "A", "active_low": true, "sync_release": false },
    { "port": "rst_alt_n", "domain_prefix": "A", "active_low": true, "sync_release": false }
  ],
  "port_domain_rules": [
    { "port_prefix": "d_a", "domain_prefix": "A", "lanes": 1 },
    { "port_prefix": "q_", "domain_prefix": "A", "lanes": 1 }
  ]
}"#;

fn run_rdc_suite_plan() -> cdc_verifier::model::CdcPlan {
    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("rdc_suite.sv");
    fs::write(&sv_path, RDC_SUITE_SV).unwrap();
    let cfg: CdcConfig = serde_json::from_str(RDC_SUITE_CFG_JSON).unwrap();
    run_lint(
        &LintRequest {
            rtl_files: vec![sv_path],
            config: Some(cfg),
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap()
    .plan
}

#[test]
fn rdc_001_002_003_004_report_expected_rule_and_sink_pairs() {
    let plan = run_rdc_suite_plan();
    for (code, want_sink) in [
        ("RDC-001", "q_rdc001"),
        ("RDC-002", "q_rdc002"),
        ("RDC-003", "q_rdc003"),
        ("RDC-004", "q_rdc004"),
    ] {
        assert!(
            plan.rdc_findings
                .iter()
                .any(|f| f.code == code && f.sink == want_sink),
            "expected ({code}, {want_sink}), got: {:?}",
            plan.rdc_findings
        );
    }
}

#[test]
fn clean_two_stage_reset_synchronizer_does_not_emit_rdc_findings() {
    let plan = run_rdc_suite_plan();
    assert!(
        !plan
            .rdc_findings
            .iter()
            .any(|f| f.sink == "q_clean_sync_rst"),
        "synchronized reset output must not trigger RDC findings: {:?}",
        plan.rdc_findings
    );
}

fn elaborate_pipe_demo() -> (
    tempfile::TempDir,
    Netlist,
    cdc_verifier::setup::census::SetupResult,
    cdc_verifier::model::CdcPlan,
) {
    let sdc = r#"
        create_clock -name CLK_A -period 10.0 [get_ports clk_a]
        create_clock -name CLK_B -period 7.0  [get_ports clk_b]
        set_clock_groups -asynchronous -group {CLK_A} -group {CLK_B}
        set_input_delay -clock CLK_A 1.0 [get_ports d_a]
    "#;
    let sv = r#"
module pipe_demo(input logic clk_a, clk_b, d_a, output logic q_b);
    logic r_a;
    always_ff @(posedge clk_a) r_a <= d_a;
    always_ff @(posedge clk_b) q_b <= r_a;
endmodule
"#;
    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("pipe_demo.sv");
    fs::write(&sv_path, sv).unwrap();
    let out = run_lint(
        &LintRequest {
            top: Some("pipe_demo".into()),
            rtl_files: vec![sv_path],
            sdc: Some(SdcConstraints::parse(sdc).unwrap()),
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    (tmp, out.netlist, out.setup, out.plan)
}

fn demo_waivers() -> WaiverEngine {
    WaiverEngine::compile(WaiverFile {
        waivers: vec![WaiverEntry {
            rule_id: "CDC-001".into(),
            src_domain: Some("CLK_A".into()),
            dst_domain: Some("CLK_B".into()),
            source: None,
            sink: Some("q_b*".into()),
            reason: "Quasi-static debug strap".into(),
            owner: Some("cdc-team".into()),
        }],
    })
    .unwrap()
}

#[test]
fn waivers_suppress_in_engineer_and_are_ignored_in_benchmark() {
    let (_tmp, _nl, setup, plan) = elaborate_pipe_demo();
    let waivers = demo_waivers();
    for (label, profile, waiver_set, want_verdict, want_suppressed, want_cdc_001) in [
        (
            "unwaived_engineer",
            RunProfile::Engineer,
            None,
            Verdict::Fail,
            0usize,
            true,
        ),
        (
            "waived_engineer",
            RunProfile::Engineer,
            Some(&waivers),
            Verdict::Pass,
            1usize,
            false,
        ),
        (
            "waived_benchmark",
            RunProfile::Benchmark,
            Some(&waivers),
            Verdict::Fail,
            0usize,
            true,
        ),
    ] {
        let rep = synthesize_structural_report(
            &setup.summary,
            &plan,
            waiver_set,
            None,
            VerdictOptions {
                profile,
                ..VerdictOptions::default()
            },
        );
        assert_eq!(rep.verdict, want_verdict, "{label}");
        assert_eq!(rep.suppressed.len(), want_suppressed, "{label}");
        assert_eq!(
            rep.findings
                .iter()
                .any(|f| f.code == "CDC-001" && f.severity == Severity::Error),
            want_cdc_001,
            "{label}: findings={:?}",
            rep.findings
        );
    }
}

#[test]
fn baseline_diff_carries_over_known_findings() {
    let (tmp, _nl, setup, plan) = elaborate_pipe_demo();
    let unwaived =
        synthesize_structural_report(&setup.summary, &plan, None, None, VerdictOptions::default());
    let base_path = tmp.path().join("baseline.json");
    fs::write(&base_path, serde_json::to_string_pretty(&unwaived).unwrap()).unwrap();
    let base = BaselineFilter::load(&base_path).unwrap();
    let diffed = synthesize_structural_report(
        &setup.summary,
        &plan,
        None,
        Some(&base),
        VerdictOptions::default(),
    );
    assert_eq!(diffed.verdict, Verdict::Pass);
    assert_eq!(diffed.findings.len(), 0);
    assert_eq!(diffed.carried_over.len(), 1);
}

fn mismatched_top_baseline_fixture() -> (tempfile::TempDir, BaselineFilter, LintRequest) {
    let mk_top = |top: &str| {
        format!(
            "module {top} (input logic clk_a, clk_b, rst_n, d_in, output logic dst_q);\n\
             logic src_q;\n\
             always_ff @(posedge clk_a or negedge rst_n) if (!rst_n) src_q <= 1'b0; else src_q <= d_in;\n\
             always_ff @(posedge clk_b or negedge rst_n) if (!rst_n) dst_q <= 1'b0; else dst_q <= src_q;\n\
             endmodule\n"
        )
    };
    let sdc_text = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
                    create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
                    set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
                    set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_in}]\n\
                    set_output_delay -clock clk_b 1.0 [get_ports dst_q]\n";
    let tmp = tempfile::tempdir().unwrap();
    let alpha_sv = tmp.path().join("alpha.sv");
    let beta_sv = tmp.path().join("beta.sv");
    fs::write(&alpha_sv, mk_top("top_alpha")).unwrap();
    fs::write(&beta_sv, mk_top("top_beta")).unwrap();
    let sdc = SdcConstraints::parse(sdc_text).unwrap();

    let alpha_out = run_lint(
        &LintRequest {
            top: Some("top_alpha".into()),
            rtl_files: vec![alpha_sv],
            sdc: Some(sdc.clone()),
            profile: RunProfile::Engineer,
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(alpha_out.report.verdict, Verdict::Fail);
    let base_path = tmp.path().join("alpha_baseline.json");
    fs::write(
        &base_path,
        serde_json::to_string_pretty(&alpha_out.report).unwrap(),
    )
    .unwrap();
    let alpha_base = BaselineFilter::load(&base_path).unwrap();
    let beta_req = LintRequest {
        top: Some("top_beta".into()),
        rtl_files: vec![beta_sv],
        sdc: Some(sdc),
        profile: RunProfile::Engineer,
        ..LintRequest::default()
    };
    (tmp, alpha_base, beta_req)
}

#[test]
fn run_lint_rejects_baseline_with_mismatched_top_module() {
    let (_tmp, alpha_base, beta_req) = mismatched_top_baseline_fixture();
    let err = run_lint(&beta_req, None, Some(&alpha_base))
        .err()
        .expect("mismatched baseline top_module must be rejected");
    assert!(
        err.contains("top_alpha") && err.contains("top_beta"),
        "got {err}"
    );
}

#[test]
fn synthesize_structural_report_emits_setup_002_on_mismatched_baseline_top() {
    let (_tmp, alpha_base, beta_req) = mismatched_top_baseline_fixture();
    let beta_unfiltered = run_lint(&beta_req, None, None).unwrap();
    let synth = synthesize_structural_report(
        &beta_unfiltered.setup.summary,
        &beta_unfiltered.plan,
        None,
        Some(&alpha_base),
        VerdictOptions::default(),
    );
    assert_eq!(synth.verdict, Verdict::Fail);
    assert!(synth.carried_over.is_empty());
    assert!(synth.findings.iter().any(|f| f.code == "CDC-001"));
    assert!(synth.findings.iter().any(|f| f.code == "SETUP-002"));
}

#[test]
fn sarif_serializes_waived_report() {
    let (_tmp, _nl, setup, plan) = elaborate_pipe_demo();
    let waivers = demo_waivers();
    let waived = synthesize_structural_report(
        &setup.summary,
        &plan,
        Some(&waivers),
        None,
        VerdictOptions {
            profile: RunProfile::Engineer,
            ..VerdictOptions::default()
        },
    );
    let sarif_str = format_sarif(&waived);
    let sarif_val: serde_json::Value = serde_json::from_str(&sarif_str).unwrap();
    assert_eq!(sarif_val["version"], "2.1.0");
    assert_eq!(sarif_val["runs"][0]["results"][0]["ruleId"], "CDC-001");
    assert_eq!(
        sarif_val["runs"][0]["results"][0]["suppressions"][0]["kind"],
        "external"
    );
}

#[test]
fn dot_serializes_crossing_graph() {
    let (_tmp, _nl, setup, plan) = elaborate_pipe_demo();
    let dot = format_dot(&setup.summary, &plan);
    assert!(dot.contains("digraph \"pipe_demo\""));
    assert!(dot.contains("\"CLK_A\" -> \"CLK_B\""));
}

#[test]
fn cli_lint_exports_netlist_plan_dot_and_sarif_on_real_router() {
    use assert_cmd::Command;

    let fl_path = crate_root().join("corpus/projects/p_router_golden/rtl/filelist.f");
    let tmp = tempfile::tempdir().unwrap();
    let json_nl = tmp.path().join("router.json");
    let plan_out = tmp.path().join("plan.json");
    let dot_out = tmp.path().join("graph.dot");
    let sarif_out = tmp.path().join("report.sarif");

    Command::cargo_bin("cdc-verify")
        .unwrap()
        .args([
            "lint",
            "--config",
            crate_root()
                .join("corpus/projects/p_router_golden/gals_async_vc_router_5p.cdc.json")
                .to_str()
                .unwrap(),
            "-F",
            fl_path.to_str().unwrap(),
            "--profile",
            "benchmark",
            "--keep-json",
            json_nl.to_str().unwrap(),
            "--emit-plan",
            plan_out.to_str().unwrap(),
            "--emit-dot",
            dot_out.to_str().unwrap(),
            "--format",
            "sarif",
            "--output",
            sarif_out.to_str().unwrap(),
        ])
        .assert()
        .success();

    assert!(json_nl.is_file() && plan_out.is_file() && dot_out.is_file() && sarif_out.is_file());
}

#[test]
fn cli_analyze_accepts_pre_elaborated_netlist() {
    use assert_cmd::Command;
    use cdc_verifier::pipeline::run::load_or_elaborate;

    let fl_path = crate_root().join("corpus/projects/p_router_golden/rtl/filelist.f");
    let cfg_path =
        crate_root().join("corpus/projects/p_router_golden/gals_async_vc_router_5p.cdc.json");
    let cfg = CdcConfig::load(&cfg_path).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let json_path = tmp.path().join("router.json");
    load_or_elaborate(&LintRequest {
        filelist: Some(fl_path),
        config: Some(cfg),
        keep_json: Some(json_path.clone()),
        ..LintRequest::default()
    })
    .expect("elaborate router netlist fixture");

    Command::cargo_bin("cdc-verify")
        .unwrap()
        .args([
            "analyze",
            "--netlist",
            json_path.to_str().unwrap(),
            "--config",
            cfg_path.to_str().unwrap(),
            "--profile",
            "benchmark",
            "--format",
            "md",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("`PASS`"));
}

const ASYNC_EVT_FIFO_CLEAN_SV: &str = r#"
module async_evt_fifo_clean (
    input  logic        wr_clk,
    input  logic        wr_rst_n,
    input  logic        rd_clk,
    input  logic        rd_rst_n,
    input  logic        wr_en,
    input  logic [2:0]  wr_data,
    output logic        wr_full,
    output logic        ok_pulse,
    output logic [15:0] ok_cnt,
    output logic [15:0] drop_cnt,
    output logic [15:0] ovf_cnt,
    output logic [15:0] chain_cnt,
    output logic [15:0] demorgan_cnt,
    output logic [15:0] regflag_cnt,
    output logic [15:0] srst_cnt,
    output logic [4:0]  shared_rptr
);
    logic [2:0] mem [0:15];
    logic [4:0] wr_bin, wr_gray;
    logic [4:0] rd_bin, rd_gray;
    logic [4:0] wr_sync1, wr_sync2;
    logic [4:0] rd_sync1, rd_sync2;
    assign wr_full = (wr_gray == {~rd_sync2[4:3], rd_sync2[2:0]});

    always_ff @(posedge wr_clk) begin
        if (wr_en) begin
            mem[wr_bin[3:0]] <= wr_data;
        end
    end

    always_ff @(posedge wr_clk or negedge wr_rst_n) begin
        if (!wr_rst_n) begin
            wr_bin  <= '0;
            wr_gray <= '0;
        end else if (wr_en) begin
            wr_bin  <= wr_bin + 5'd1;
            // Inline duplicated `(wr_bin + 5'd1)` produces two separate `$add` cells before CSE.
            wr_gray <= (wr_bin + 5'd1) ^ ((wr_bin + 5'd1) >> 1);
        end
    end

    always_ff @(posedge rd_clk or negedge rd_rst_n) begin
        if (!rd_rst_n) begin
            wr_sync1 <= '0;
            wr_sync2 <= '0;
        end else begin
            wr_sync1 <= wr_gray;
            wr_sync2 <= wr_sync1;
        end
    end

    always_ff @(posedge wr_clk or negedge wr_rst_n) begin
        if (!wr_rst_n) begin
            rd_sync1 <= '0;
            rd_sync2 <= '0;
        end else begin
            rd_sync1 <= rd_gray;
            rd_sync2 <= rd_sync1;
        end
    end

    wire       empty  = (rd_gray == wr_sync2);
    wire       pop    = !empty;
    wire [2:0] rdata  = mem[rd_bin[3:0]];
    wire       ok_ev  = pop && rdata[0];
    wire       ovf_ev = pop ? rdata[2] : 1'b0;
    wire       slot_free = (ok_cnt[0] == 1'b0) || (drop_cnt[0] == 1'b0);
    wire       cand_ev   = slot_free & pop & ~rdata[0] & (rd_bin[0] == rdata[1]);
    wire       proc_ev   = cand_ev & (~rdata[2] | slot_free);
    wire       drop_ev   = slot_free & pop & rdata[0] & (ovf_cnt != 16'hFFFF);
    wire       rempty    = (wr_sync2 == rd_gray);
    wire       demorgan_ev = !(rempty || !slot_free) && rdata[2];
    logic      valid_q;
    wire       regflag_ev  = slot_free & valid_q & rdata[0];

    always_ff @(posedge rd_clk or negedge rd_rst_n) begin
        if (!rd_rst_n) begin
            rd_bin       <= '0;
            rd_gray      <= '0;
            valid_q      <= 1'b0;
            ok_pulse     <= 1'b0;
            ok_cnt       <= 16'd0;
            drop_cnt     <= 16'd0;
            ovf_cnt      <= 16'd0;
            chain_cnt    <= 16'd0;
            demorgan_cnt <= 16'd0;
            regflag_cnt  <= 16'd0;
            srst_cnt     <= 16'd0;
            shared_rptr  <= 5'd0;
        end else begin
            valid_q <= pop;
            ok_pulse <= ok_ev;
            if (pop) begin
                rd_bin  <= rd_bin + 5'd1;
                rd_gray <= (rd_bin + 5'd1) ^ ((rd_bin + 5'd1) >> 1);
                if (rdata[1] && (drop_cnt != 16'hFFFF))
                    drop_cnt <= drop_cnt + 16'd1;
            end
            if (ok_ev && (ok_cnt != 16'hFFFF))
                ok_cnt <= ok_cnt + 16'd1;
            if (ovf_ev && (ovf_cnt != 16'hFFFF))
                ovf_cnt <= ovf_cnt + 16'd1;
            if (proc_ev) begin
                if (rdata[2])
                    chain_cnt <= chain_cnt + 16'd1;
            end else if (drop_ev) begin
                chain_cnt <= chain_cnt + 16'd2;
            end
            if (demorgan_ev)
                demorgan_cnt <= demorgan_cnt + 16'd1;
            if (regflag_ev)
                regflag_cnt <= regflag_cnt + 16'd1;
            if (proc_ev) begin
                if (rdata[2]) srst_cnt <= 16'd0;
                else          srst_cnt <= srst_cnt + 16'd1;
            end
            if (proc_ev) begin
                if (rdata[2]) begin
                    if (rd_bin[0] == rdata[1])
                        shared_rptr <= shared_rptr + 5'd1;
                end
            end else if (drop_ev) begin
                shared_rptr <= shared_rptr + 5'd1;
            end
        end
    end
endmodule
"#;

const ASYNC_EVT_FIFO_CLEAN_SDC: &str = r#"
create_clock -name WR -period 10.0 [get_ports wr_clk]
create_clock -name RD -period 13.0 [get_ports rd_clk]
set_clock_groups -asynchronous -group [get_clocks WR] -group [get_clocks RD]
set_input_delay -clock WR 1.0 [get_ports {wr_en wr_data}]
set_false_path -from [get_ports {wr_rst_n rd_rst_n}]
"#;

const ASYNC_EVT_FIFO_BAD_SV: &str = r#"
module async_evt_fifo_bad (
    input  logic        wr_clk,
    input  logic        wr_rst_n,
    input  logic        other_clk,
    input  logic        other_rst_n,
    input  logic        rd_clk,
    input  logic        rd_rst_n,
    input  logic        wr_en,
    input  logic [2:0]  wr_data,
    input  logic        other_in,
    output logic [15:0] bad_or_cnt,
    output logic [15:0] bad_dual_cnt,
    output logic [15:0] bad_dom_cnt,
    output logic [15:0] bad_or_and_cnt,
    output logic [15:0] bad_clean_or_cnt,
    output logic [15:0] bad_outer_or_cnt,
    output logic [15:0] bad_ctr_qual_cnt,
    output logic [15:0] bad_else_cnt,
    output logic [4:0]  bad_xor_out
);
    logic [2:0] mem [0:15];
    logic [4:0] wr_bin, wr_gray, fake_gray;
    logic [4:0] wr_sync1, wr_sync2;
    logic [4:0] fake_sync1, fake_sync2;
    logic       other_reg;

    always_ff @(posedge other_clk or negedge other_rst_n) begin
        if (!other_rst_n) other_reg <= 1'b0;
        else              other_reg <= other_in;
    end

    always_ff @(posedge wr_clk or negedge wr_rst_n) begin
        if (!wr_rst_n) begin
            wr_bin    <= '0;
            wr_gray   <= '0;
            fake_gray <= '0;
        end else if (wr_en) begin
            mem[wr_bin[3:0]] <= wr_data;
            wr_bin    <= wr_bin + 5'd1;
            wr_gray   <= (wr_bin + 5'd1) ^ ((wr_bin + 5'd1) >> 1);
            fake_gray <= (wr_bin + 5'd1) ^ ((wr_bin + 5'd2) >> 1);
        end
    end

    always_ff @(posedge rd_clk or negedge rd_rst_n) begin
        if (!rd_rst_n) begin
            wr_sync1   <= '0;
            wr_sync2   <= '0;
            fake_sync1 <= '0;
            fake_sync2 <= '0;
        end else begin
            wr_sync1   <= wr_gray;
            wr_sync2   <= wr_sync1;
            fake_sync1 <= fake_gray;
            fake_sync2 <= fake_sync1;
        end
    end

    assign bad_xor_out = fake_sync2;

    logic [4:0] rd_bin;
    wire        pop   = (wr_sync2 != 5'd0);
    wire [2:0]  rdata = mem[rd_bin[3:0]];
    wire        en_bad_or       = pop || rdata[0];
    wire        en_bad_dual     = (pop && rdata[1]) || rdata[1];
    wire        en_bad_dom      = pop && other_reg;
    wire        en_bad_or_and   = (pop || rdata[0]) && (rd_bin[0] == 1'b0);
    wire        local_flag      = (bad_or_cnt[0] == 1'b0);
    wire        en_bad_clean_or = (pop || local_flag) && rdata[0];
    wire        en_bad_ctr_qual = (rd_bin == 5'd3) && rdata[2];

    always_ff @(posedge rd_clk or negedge rd_rst_n) begin
        if (!rd_rst_n) begin
            rd_bin           <= '0;
            bad_or_cnt       <= '0;
            bad_dual_cnt     <= '0;
            bad_dom_cnt      <= '0;
            bad_or_and_cnt   <= '0;
            bad_clean_or_cnt <= '0;
            bad_outer_or_cnt <= '0;
            bad_ctr_qual_cnt <= '0;
            bad_else_cnt     <= '0;
        end else begin
            if (pop) rd_bin <= rd_bin + 5'd1;
            if (en_bad_or)       bad_or_cnt       <= bad_or_cnt + 16'd1;
            if (en_bad_dual)     bad_dual_cnt     <= bad_dual_cnt + 16'd1;
            if (en_bad_dom)      bad_dom_cnt      <= bad_dom_cnt + 16'd1;
            if (en_bad_or_and)   bad_or_and_cnt   <= bad_or_and_cnt + 16'd1;
            if (en_bad_clean_or) bad_clean_or_cnt <= bad_clean_or_cnt + 16'd1;
            if (en_bad_ctr_qual) bad_ctr_qual_cnt <= bad_ctr_qual_cnt + 16'd1;
            if (pop || local_flag) begin
                if (rdata[2])
                    bad_outer_or_cnt <= bad_outer_or_cnt + 16'd1;
            end
            if (local_flag && pop) bad_else_cnt <= bad_else_cnt + 16'd1;
            else if (rdata[2])     bad_else_cnt <= bad_else_cnt + 16'd2;
        end
    end
endmodule
"#;

const ASYNC_EVT_FIFO_BAD_SDC: &str = r#"
create_clock -name WR    -period 10.0 [get_ports wr_clk]
create_clock -name OTHER -period 11.0 [get_ports other_clk]
create_clock -name RD    -period 13.0 [get_ports rd_clk]
set_clock_groups -asynchronous -group [get_clocks WR] -group [get_clocks OTHER] -group [get_clocks RD]
"#;

const BAD_EVT_SINKS: [&str; 8] = [
    "bad_or_cnt",
    "bad_dual_cnt",
    "bad_dom_cnt",
    "bad_or_and_cnt",
    "bad_clean_or_cnt",
    "bad_outer_or_cnt",
    "bad_ctr_qual_cnt",
    "bad_else_cnt",
];

fn run_benchmark_fifo_fixture(
    top: &str,
    sv: &str,
    sdc: &str,
    use_opt_dff: bool,
) -> cdc_verifier::model::CdcPlan {
    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("dut.sv");
    fs::write(&sv_path, sv).unwrap();
    if use_opt_dff {
        let opt_json = tmp.path().join("dut_opt_dff.json");
        let yosys_bin =
            cdc_verifier::eda::toolchain::resolve_binary("yosys").expect("yosys installed");
        let status = std::process::Command::new(&yosys_bin)
            .current_dir(tmp.path())
            .args([
                "-q",
                "-p",
                &format!(
                    "read_verilog -sv dut.sv; hierarchy -check -top {top}; proc; opt_clean; flatten; opt_clean; memory -nomap; opt_dff; opt_clean; write_json dut_opt_dff.json"
                ),
            ])
            .status()
            .expect("run yosys opt_dff");
        assert!(status.success(), "yosys opt_dff failed");
        run_lint(
            &LintRequest {
                top: Some(top.into()),
                netlist_json: Some(opt_json),
                sdc: Some(SdcConstraints::parse(sdc).unwrap()),
                profile: RunProfile::Benchmark,
                ..LintRequest::default()
            },
            None,
            None,
        )
        .unwrap()
        .plan
    } else {
        run_lint(
            &LintRequest {
                top: Some(top.into()),
                rtl_files: vec![sv_path],
                sdc: Some(SdcConstraints::parse(sdc).unwrap()),
                profile: RunProfile::Benchmark,
                ..LintRequest::default()
            },
            None,
            None,
        )
        .unwrap()
        .plan
    }
}

#[test]
fn inline_duplicated_gray_expr_and_masked_fifo_control_readout_pass() {
    let plan = run_benchmark_fifo_fixture(
        "async_evt_fifo_clean",
        ASYNC_EVT_FIFO_CLEAN_SV,
        ASYNC_EVT_FIFO_CLEAN_SDC,
        false,
    );
    let errs: Vec<_> = plan
        .hard_violations
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .collect();
    assert!(
        errs.is_empty(),
        "expected zero hard violations, got: {errs:#?}"
    );
    assert!(
        plan.sync_buses
            .iter()
            .filter(|b| b.scheme == SyncScheme::GrayBus)
            .count()
            >= 2
    );
    assert!(plan.payload_crossings.len() >= 3);
}

#[test]
fn inline_duplicated_gray_expr_and_masked_fifo_control_readout_pass_after_opt_dff() {
    let plan = run_benchmark_fifo_fixture(
        "async_evt_fifo_clean",
        ASYNC_EVT_FIFO_CLEAN_SV,
        ASYNC_EVT_FIFO_CLEAN_SDC,
        true,
    );
    assert!(
        plan.hard_violations.is_empty(),
        "expected zero hard violations after Yosys opt_dff CNF folding, got: {:?}",
        plan.hard_violations
    );
}

fn assert_unmasked_control_cone_and_fake_gray_caught(run_opt_dff: bool) {
    let plan = run_benchmark_fifo_fixture(
        "async_evt_fifo_bad",
        ASYNC_EVT_FIFO_BAD_SV,
        ASYNC_EVT_FIFO_BAD_SDC,
        run_opt_dff,
    );
    assert!(plan
        .hard_violations
        .iter()
        .any(|f| f.code == "CDC-004" && f.source.as_deref() == Some("fake_gray")));
    for sink in BAD_EVT_SINKS {
        assert!(
            plan.hard_violations
                .iter()
                .any(|f| f.code == "CDC-001" && f.sink == sink),
            "expected CDC-001 on `{sink}` (opt_dff={run_opt_dff}), got: {:?}",
            plan.hard_violations
        );
    }
}

#[test]
fn unmasked_control_cone_and_fake_gray_bypasses_are_caught() {
    assert_unmasked_control_cone_and_fake_gray_caught(false);
}

#[test]
fn unmasked_control_cone_and_fake_gray_bypasses_are_caught_after_opt_dff() {
    assert_unmasked_control_cone_and_fake_gray_caught(true);
}

fn elaborate_wide_rdc_upper_bit_fixture(
) -> (Netlist, cdc_verifier::setup::census::SetupResult, CdcPlan) {
    let sv = r#"
module wide_rdc_upper_bit (
    input  logic        clk,
    input  logic        rst_a_n,
    input  logic        rst_b_n,
    input  logic [15:0] d_in,
    input  logic        mask_in,
    output logic [15:0] dst_q
);
    // Synchronized reset generators so `rst_a_sync_n` and `rst_b_sync_n` are clean local resets,
    // isolating RDC-001 to bit 12 of the 16-bit destination register `dst_q`.
    (* keep = "true" *) logic ra1, ra2, rb1, rb2;
    always_ff @(posedge clk or negedge rst_a_n)
        if (!rst_a_n) begin ra1 <= 1'b0; ra2 <= 1'b0; end
        else          begin ra1 <= 1'b1; ra2 <= ra1;  end
    always_ff @(posedge clk or negedge rst_b_n)
        if (!rst_b_n) begin rb1 <= 1'b0; rb2 <= 1'b0; end
        else          begin rb1 <= 1'b1; rb2 <= rb1;  end

    logic [15:0] same_dom_q;
    logic        foreign_rst_bit_q;
    always_ff @(posedge clk or negedge ra2)
        if (!ra2) same_dom_q <= 16'd0; else same_dom_q <= d_in;
    always_ff @(posedge clk or negedge rb2)
        if (!rb2) foreign_rst_bit_q <= 1'b0; else foreign_rst_bit_q <= d_in[12];

    wire [15:0] next_dst = {
        same_dom_q[15:13],
        ~(foreign_rst_bit_q & mask_in),
        same_dom_q[11:0]
    };
    always_ff @(posedge clk or negedge ra2)
        if (!ra2) dst_q <= 16'd0; else dst_q <= next_dst;
endmodule
"#;
    let sdc = "create_clock -name CLK -period 10.0 [get_ports clk]\n\
               set_input_delay -clock CLK 1.0 [get_ports {d_in* mask_in}]\n";
    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("wide_rdc.sv");
    fs::write(&sv_path, sv).unwrap();
    let out = run_lint(
        &LintRequest {
            top: Some("wide_rdc_upper_bit".into()),
            rtl_files: vec![sv_path],
            sdc: Some(SdcConstraints::parse(sdc).unwrap()),
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    (out.netlist, out.setup, out.plan)
}

#[test]
fn rdc_001_detects_upper_bit_crossing_on_wide_register() {
    let (_, _, plan) = elaborate_wide_rdc_upper_bit_fixture();
    assert_eq!(plan.truncated_cones, 0);
    assert!(
        plan.rdc_findings
            .iter()
            .any(|f| f.code == "RDC-001" && f.sink == "dst_q"),
        "expected RDC-001 on bit 12 of wide register `dst_q`, got: {:?}",
        plan.rdc_findings
    );
    assert!(
        plan.domain_matrix
            .iter()
            .any(|r| r.src_domain == "CLK" && r.dst_domain == "CLK" && r.violations == 1),
        "expected RDC-001 counted in domain_matrix, got: {:?}",
        plan.domain_matrix
    );
}

#[test]
fn rdc_001_truncated_cone_marks_verdict_inconclusive() {
    let (nl, setup, _) = elaborate_wide_rdc_upper_bit_fixture();
    let trunc_plan = run_structural_analysis(
        &nl,
        &setup,
        &StructuralOptions {
            max_cone_depth: 1,
            ..StructuralOptions::default()
        },
    );
    assert!(
        trunc_plan.truncated_cones > 0,
        "expected truncated RDC cone count > 0"
    );
    let rep = synthesize_structural_report(
        &setup.summary,
        &trunc_plan,
        None,
        None,
        VerdictOptions::default(),
    );
    assert_eq!(rep.verdict, Verdict::Inconclusive);
}

#[test]
fn false_path_through_does_not_waive_parallel_bypass_branch() {
    let sv = r#"
module fp_through_parallel_bypass (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    input  logic sel,
    output logic dst_via_q,
    output logic dst_bypass_q
);
    logic src_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) src_q <= 1'b0;
        else        src_q <= d_in;

    (* keep = "true" *) wire thr_net = ~src_q;

    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            dst_via_q    <= 1'b0;
            dst_bypass_q <= 1'b0;
        end else begin
            dst_via_q    <= thr_net;
            dst_bypass_q <= (thr_net & sel) | (src_q & ~sel);
        end
    end
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_in}]\n\
               set_input_delay -clock clk_b 1.0 [get_ports {sel}]\n\
               set_false_path -through [get_nets thr_net]\n";
    let (plan, _rep) =
        run_inline_structural("fp_through_parallel_bypass", sv, sdc, RunProfile::Engineer);

    assert!(
        plan.hard_violations
            .iter()
            .any(|f| f.code == "CDC-SDC" && f.sink == "dst_via_q"),
        "expected CDC-SDC exemption on path dominated by thr_net: {:?}",
        plan.hard_violations
    );
    assert!(
        !plan
            .hard_violations
            .iter()
            .any(|f| f.code == "CDC-001" && f.sink == "dst_via_q"),
        "dominated path dst_via_q must not emit CDC-001: {:?}",
        plan.hard_violations
    );
    assert!(
        plan.hard_violations
            .iter()
            .any(|f| f.code == "CDC-001" && f.sink == "dst_bypass_q"),
        "parallel branch bypassing thr_net must still trigger CDC-001 on dst_bypass_q: {:?}",
        plan.hard_violations
    );
}

#[test]
fn output_reconvergence_correlates_groups_beyond_64_lanes() {
    let sv = r#"
module wide_output_reconv_66 (
    input  logic        clk_a,
    input  logic        clk_b,
    input  logic        rst_n,
    input  logic        en,
    input  logic [63:0] indep_in,
    output logic [65:0] out_bus
);
    logic [63:0] indep_src_q;
    logic        shared_q, corr_a_q, corr_b_q;

    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            indep_src_q <= 64'd0;
            shared_q    <= 1'b0;
            corr_a_q    <= 1'b0;
            corr_b_q    <= 1'b0;
        end else begin
            indep_src_q <= indep_in;
            shared_q    <= ~shared_q ^ en;
            corr_a_q    <= shared_q & en;
            corr_b_q    <= shared_q ^ en;
        end
    end

    genvar i;
    generate
        for (i = 0; i < 64; i = i + 1) begin : g_indep
            (* keep = "true" *) logic s1, s2;
            always_ff @(posedge clk_b or negedge rst_n) begin
                if (!rst_n) begin s1 <= 1'b0; s2 <= 1'b0; end
                else        begin s1 <= indep_src_q[i]; s2 <= s1; end
            end
            assign out_bus[i] = s2;
        end
    endgenerate

    (* keep = "true" *) logic c1_a, c2_a, c1_b, c2_b;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            c1_a <= 1'b0; c2_a <= 1'b0;
            c1_b <= 1'b0; c2_b <= 1'b0;
        end else begin
            c1_a <= corr_a_q; c2_a <= c1_a;
            c1_b <= corr_b_q; c2_b <= c1_b;
        end
    end
    assign out_bus[64] = c2_a;
    assign out_bus[65] = c2_b;
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n en indep_in*}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {out_bus*}]\n";
    let (plan, _rep) =
        run_inline_structural("wide_output_reconv_66", sv, sdc, RunProfile::Benchmark);

    assert_eq!(plan.truncated_cones, 0);
    assert!(
        plan.reconvergences
            .iter()
            .any(|r| r.sink == "out_bus" && r.sync_groups.len() >= 2),
        "expected correlated output reconvergence across lanes 64..65 on out_bus, got: {:?}",
        plan.reconvergences
    );
}

#[test]
fn output_reconvergence_source_support_tracks_truncated_cones() {
    let sv = r#"
module deep_src_output_reconv (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic [3:0] d_in,
    output logic [1:0] out_pair
);
    logic [3:0] src_state_q;
    logic       lane0_q, lane1_q;
    wire c1 = src_state_q[0] ^ src_state_q[1];
    wire c2 = c1 & src_state_q[2];
    wire c3 = c2 ^ src_state_q[3];

    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            src_state_q <= 4'd0;
            lane0_q     <= 1'b0;
            lane1_q     <= 1'b0;
        end else begin
            src_state_q <= d_in;
            lane0_q     <= c3;
            lane1_q     <= ~c3;
        end
    end

    (* keep = "true" *) logic s1_0, s2_0, s1_1, s2_1;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            s1_0 <= 1'b0; s2_0 <= 1'b0;
            s1_1 <= 1'b0; s2_1 <= 1'b0;
        end else begin
            s1_0 <= lane0_q; s2_0 <= s1_0;
            s1_1 <= lane1_q; s2_1 <= s1_1;
        end
    end
    assign out_pair = {s2_1, s2_0};
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_in*}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {out_pair*}]\n";
    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("deep_src_output_reconv.sv");
    fs::write(&sv_path, sv).unwrap();
    let out = run_lint(
        &LintRequest {
            top: Some("deep_src_output_reconv".into()),
            rtl_files: vec![sv_path],
            sdc: Some(SdcConstraints::parse(sdc).unwrap()),
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();

    let trunc_plan = run_structural_analysis(
        &out.netlist,
        &out.setup,
        &StructuralOptions {
            max_cone_depth: 1,
            ..StructuralOptions::default()
        },
    );
    assert!(
        trunc_plan.truncated_cones > 0,
        "expected group_source_support cone truncation to increment truncated_cones"
    );
}

#[test]
fn object_level_false_path_exempts_in_engineer_and_is_disabled_in_benchmark() {
    let sv = r#"
module fp_profile_gate (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    output logic dst_q
);
    logic src_q;
    (* async_reg = "true" *) logic sync1_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) src_q <= 1'b0; else src_q <= d_in;
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) sync1_q <= 1'b0; else sync1_q <= src_q;
    assign dst_q = sync1_q;
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_in}]\n\
               set_false_path -from [get_cells src_q] -to [get_cells sync1_q]\n";

    let (eng_plan, eng_rep) =
        run_inline_structural("fp_profile_gate", sv, sdc, RunProfile::Engineer);
    assert_eq!(eng_rep.verdict, Verdict::Pass);
    assert!(eng_plan.hard_violations.iter().any(|f| f.code == "CDC-SDC"));
    assert!(!eng_plan.hard_violations.iter().any(|f| f.code == "CDC-002"));

    let (bm_plan, bm_rep) =
        run_inline_structural("fp_profile_gate", sv, sdc, RunProfile::Benchmark);
    assert_eq!(bm_rep.verdict, Verdict::Fail);
    assert!(!bm_plan.hard_violations.iter().any(|f| f.code == "CDC-SDC"));
    assert!(bm_plan.hard_violations.iter().any(|f| f.code == "CDC-002"));
}

#[test]
fn cli_rejects_min_sync_stages_below_two() {
    use assert_cmd::Command;

    let good_dir = crate_root().join("corpus/valid/v_mcp_gated_bus_hold");
    Command::cargo_bin("cdc-verify")
        .unwrap()
        .args([
            "lint",
            "--min-sync-stages",
            "1",
            "--top",
            "v_mcp_gated_bus_hold",
            "--sdc",
            good_dir.join("design.sdc").to_str().unwrap(),
            good_dir.join("dut.sv").to_str().unwrap(),
        ])
        .assert()
        .code(2);
}

#[test]
fn request_rejects_min_sync_stages_below_two() {
    use cdc_verifier::pipeline::run::{load_or_elaborate, LintRequest};

    let good_dir = crate_root().join("corpus/valid/v_mcp_gated_bus_hold");
    let err = match load_or_elaborate(&LintRequest {
        top: Some("v_mcp_gated_bus_hold".into()),
        rtl_files: vec![good_dir.join("dut.sv")],
        min_sync_stages: Some(1),
        ..LintRequest::default()
    }) {
        Ok(_) => panic!("expected min_sync_stages < 2 rejection"),
        Err(e) => e,
    };
    assert!(err.contains("min_sync_stages"), "{err}");
}

#[test]
fn keep_json_write_failure_returns_error() {
    use cdc_verifier::pipeline::run::{load_or_elaborate, LintRequest};

    let good_dir = crate_root().join("corpus/valid/v_mcp_gated_bus_hold");
    let tmp = tempfile::tempdir().unwrap();
    let bad_dest = tmp.path().join("missing_parent").join("netlist.json");
    let err = match load_or_elaborate(&LintRequest {
        top: Some("v_mcp_gated_bus_hold".into()),
        rtl_files: vec![good_dir.join("dut.sv")],
        keep_json: Some(bad_dest),
        ..LintRequest::default()
    }) {
        Ok(_) => panic!("expected --keep-json copy failure to return an error"),
        Err(e) => e,
    };
    assert!(err.contains("failed to copy netlist JSON"), "{err}");
}

#[test]
fn latch_crossing_cone_truncation_marks_verdict_inconclusive() {
    let sv = r#"
module deep_latch_crossing (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic [2:0] d_a,
    input  logic en_b,
    output logic latch_q
);
    logic [2:0] src_a_q;
    logic       en_b_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) src_a_q <= 3'd0; else src_a_q <= d_a;
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) en_b_q <= 1'b0; else en_b_q <= en_b;

    wire c1 = src_a_q[0] ^ src_a_q[1];
    wire c2 = c1 & src_a_q[2];
    wire c3 = ~c2;

    always_latch begin
        if (en_b_q) latch_q = c3;
    end
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_a*}]\n\
               set_input_delay -clock clk_b 1.0 [get_ports {en_b}]\n";
    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("deep_latch.sv");
    fs::write(&sv_path, sv).unwrap();
    let out = run_lint(
        &LintRequest {
            top: Some("deep_latch_crossing".into()),
            rtl_files: vec![sv_path],
            sdc: Some(SdcConstraints::parse(sdc).unwrap()),
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    assert!(out.plan.hard_violations.iter().any(|f| f.code == "CDC-009"));

    let trunc_plan = run_structural_analysis(
        &out.netlist,
        &out.setup,
        &StructuralOptions {
            max_cone_depth: 1,
            ..StructuralOptions::default()
        },
    );
    assert!(
        trunc_plan.truncated_cones > 0,
        "expected latch cone truncation to increment truncated_cones"
    );
    let rep = synthesize_structural_report(
        &out.setup.summary,
        &trunc_plan,
        None,
        None,
        VerdictOptions::default(),
    );
    assert_eq!(rep.verdict, Verdict::Inconclusive);
}

#[test]
fn rdc_001_detects_resettable_source_to_resetless_sink_and_exempts_timed_reset() {
    let sv = r#"
module resettable_to_resetless (
    input  logic clk,
    input  logic rst_n,
    input  logic d_in,
    output logic dst_q
);
    logic src_q;
    always_ff @(posedge clk or negedge rst_n)
        if (!rst_n) src_q <= 1'b0;
        else        src_q <= d_in;
    always_ff @(posedge clk)
        dst_q <= src_q;
endmodule
"#;
    for (label, sdc, want_verdict, want_rdc_001) in [
        (
            "untimed_async_reset",
            "create_clock -name clk -period 10.0 [get_ports clk]\n\
             set_input_delay -clock clk 1.0 [get_ports d_in]\n",
            Verdict::Fail,
            true,
        ),
        (
            "synchronously_timed_reset",
            "create_clock -name clk -period 10.0 [get_ports clk]\n\
             set_input_delay -clock clk 1.0 [get_ports {d_in rst_n}]\n",
            Verdict::Pass,
            false,
        ),
    ] {
        let (plan, rep) =
            run_inline_structural("resettable_to_resetless", sv, sdc, RunProfile::Engineer);
        assert_eq!(rep.verdict, want_verdict, "{label}");
        assert_eq!(
            plan.rdc_findings
                .iter()
                .any(|f| f.code == "RDC-001" && f.sink == "dst_q"),
            want_rdc_001,
            "{label}: rdc_findings={:?}",
            plan.rdc_findings
        );
    }
}

const VEC_FALSE_PATH_SV: &str = r#"
module vec_fp_single_lane (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic [1:0] d_in,
    output logic [1:0] dst_q
);
    logic [1:0] src_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) src_q <= 2'b00;
        else        src_q <= d_in;
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) dst_q <= 2'b00;
        else        dst_q <= src_q;
endmodule
"#;

const VEC_FALSE_PATH_BASE_SDC: &str = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
                                       create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
                                       set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
                                       set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_in*}]\n";

#[test]
fn single_lane_false_path_on_vector_flop_does_not_waive_sibling_lane() {
    let lane0_only_sdc =
        format!("{VEC_FALSE_PATH_BASE_SDC}set_false_path -to [get_cells dst_q[0]]\n");
    let (lane0_plan, lane0_rep) = run_inline_structural(
        "vec_fp_single_lane",
        VEC_FALSE_PATH_SV,
        &lane0_only_sdc,
        RunProfile::Engineer,
    );
    assert_eq!(lane0_rep.verdict, Verdict::Fail);
    assert!(
        lane0_plan
            .hard_violations
            .iter()
            .any(|f| f.code == "CDC-SDC" && f.sink == "dst_q"),
        "lane 0 must emit CDC-SDC exemption: {:?}",
        lane0_plan.hard_violations
    );
    assert!(
        lane0_plan
            .hard_violations
            .iter()
            .any(|f| f.code == "CDC-001" && f.sink == "dst_q[1]"),
        "unexempted sibling lane 1 on vector flop dst_q must still emit CDC-001: {:?}",
        lane0_plan.hard_violations
    );
}

#[test]
fn whole_cell_false_path_on_vector_flop_waives_all_lanes() {
    let whole_cell_sdc = format!("{VEC_FALSE_PATH_BASE_SDC}set_false_path -to [get_cells dst_q]\n");
    let (whole_plan, whole_rep) = run_inline_structural(
        "vec_fp_single_lane",
        VEC_FALSE_PATH_SV,
        &whole_cell_sdc,
        RunProfile::Engineer,
    );
    assert_eq!(whole_rep.verdict, Verdict::Pass);
    assert!(!whole_plan
        .hard_violations
        .iter()
        .any(|f| f.code == "CDC-001"));
}

#[test]
fn misspelled_clock_in_sdc_constraints_emits_setup_002_and_blocks_benchmark_pass() {
    let sv = r#"
module typo_clk_group (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    output logic dst_q
);
    logic src_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) src_q <= 1'b0; else src_q <= d_in;
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) dst_q <= 1'b0; else dst_q <= src_q;
endmodule
"#;
    for (label, constraint_line) in [
        (
            "empty_group",
            "set_clock_groups -asynchronous -group {clk_a} -group {clk_b_typo}",
        ),
        (
            "nonempty_group_with_typo",
            "set_clock_groups -asynchronous -group {clk_a clk_b_typo} -group {clk_a}",
        ),
        (
            "clock_false_path_typo",
            "set_false_path -from [get_clocks clk_a] -to [get_clocks clk_b_typo]",
        ),
        (
            "clock_max_delay_typo",
            "set_max_delay 10.0 -datapath_only -from [get_clocks clk_a_typo] -to [get_clocks clk_b]",
        ),
    ] {
        let sdc = format!(
            "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
             create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
             {constraint_line}\n\
             set_input_delay -clock clk_a 1.0 [get_ports {{rst_n d_in}}]\n\
             set_output_delay -clock clk_b 1.0 [get_ports dst_q]\n"
        );
        let (_plan, bm_rep) =
            run_inline_structural("typo_clk_group", sv, &sdc, RunProfile::Benchmark);
        assert_eq!(bm_rep.verdict, Verdict::Inconclusive, "{label}");
        assert!(
            bm_rep
                .findings
                .iter()
                .any(|f| f.code == "SETUP-002" && f.severity == Severity::Error),
            "{label}: expected blocking SETUP-002 error in Benchmark mode: {:?}",
            bm_rep.findings
        );
    }
}

#[test]
fn cli_rejects_malformed_param_override() {
    use assert_cmd::Command;

    for bad_param in ["WIDTH", "=8", "1BAD=8"] {
        Command::cargo_bin("cdc-verify")
            .unwrap()
            .args(["lint", "--top", "t", "-G", bad_param])
            .assert()
            .code(2);
    }
}

#[test]
fn inter_stage_combinational_logic_distinguishes_data_pin_from_control_pin() {
    use cdc_verifier::ir::netlist::Netlist;
    use cdc_verifier::setup::census::{run_setup, SetupOptions};
    use cdc_verifier::structural::classifier::run_structural_analysis;
    use cdc_verifier::structural::sync_detect::StructuralOptions;
    use serde_json::json;

    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports d_in]\n\
         set_input_delay -clock clk_b 1.0 [get_ports local_b]\n\
         set_output_delay -clock clk_b 1.0 [get_ports q_out]\n",
    )
    .unwrap();

    for (label, stage2_cell, want_code) in [
        (
            "inter_stage_data_pin",
            json!({
                "type": "$dff",
                "parameters": { "CLK_POLARITY": "1", "WIDTH": "1" },
                "attributes": { "cdc_sync": "true" },
                "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
                "connections": { "CLK": [3], "D": [8], "Q": [5] }
            }),
            "CDC-005",
        ),
        (
            "stage2_enable_control_pin",
            json!({
                "type": "$dffe",
                "parameters": { "CLK_POLARITY": "1", "EN_POLARITY": "1", "WIDTH": "1" },
                "attributes": { "cdc_sync": "true" },
                "port_directions": { "CLK": "input", "EN": "input", "D": "input", "Q": "output" },
                "connections": { "CLK": [3], "EN": [8], "D": [9], "Q": [5] }
            }),
            "CDC-002",
        ),
    ] {
        let doc = json!({
            "modules": {
                "sync_pin_top": {
                    "attributes": { "top": "1" },
                    "ports": {
                        "clk_a":   { "direction": "input",  "bits": [2] },
                        "clk_b":   { "direction": "input",  "bits": [3] },
                        "d_in":    { "direction": "input",  "bits": [4] },
                        "local_b": { "direction": "input",  "bits": [9] },
                        "q_out":   { "direction": "output", "bits": [5] }
                    },
                    "cells": {
                        "src_ff": {
                            "type": "$dff",
                            "parameters": { "CLK_POLARITY": "1", "WIDTH": "1" },
                            "attributes": {},
                            "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
                            "connections": { "CLK": [2], "D": [4], "Q": [6] }
                        },
                        "sync_s1": {
                            "type": "$dff",
                            "parameters": { "CLK_POLARITY": "1", "WIDTH": "1" },
                            "attributes": { "cdc_sync": "true" },
                            "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
                            "connections": { "CLK": [3], "D": [6], "Q": [7] }
                        },
                        "u_inv": {
                            "type": "$not",
                            "parameters": { "A_SIGNED": "0", "A_WIDTH": "1", "Y_WIDTH": "1" },
                            "attributes": {},
                            "port_directions": { "A": "input", "Y": "output" },
                            "connections": { "A": [7], "Y": [8] }
                        },
                        "sync_s2": stage2_cell
                    },
                    "netnames": {
                        "sync_s1": { "bits": [7], "attributes": { "cdc_sync": "true" } },
                        "sync_s2": { "bits": [5], "attributes": { "cdc_sync": "true" } }
                    }
                }
            }
        });
        let nl =
            Netlist::from_yosys_json_str(&doc.to_string(), "inline", Some("sync_pin_top")).unwrap();
        let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
        let plan = run_structural_analysis(&nl, &setup, &StructuralOptions::default());
        assert!(
            plan.hard_violations
                .iter()
                .any(|f| f.code == want_code && f.sink == "sync_s1"),
            "{label}: expected `{want_code}` on sync_s1, got {:?}",
            plan.hard_violations
        );
        if want_code != "CDC-005" {
            assert!(
                !plan.hard_violations.iter().any(|f| f.code == "CDC-005"),
                "{label}: control-pin fanout must not be misclassified as CDC-005: {:?}",
                plan.hard_violations
            );
        }
    }
}

#[test]
fn cli_rejects_invalid_precision_threshold() {
    use assert_cmd::Command;

    for bad_prec in ["NaN", "inf", "-0.1", "1.5"] {
        Command::cargo_bin("cdc-verify")
            .unwrap()
            .args(["qualify", "--min-external-precision", bad_prec])
            .assert()
            .code(2);
    }
}

#[test]
fn transition_qualified_false_path_emits_setup_002_and_does_not_waive_crossing() {
    let sv = r#"
module rise_fp_crossing (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    output logic dst_q
);
    logic src_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) src_q <= 1'b0; else src_q <= d_in;
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) dst_q <= 1'b0; else dst_q <= src_q;
endmodule
"#;
    for fp_line in [
        "set_false_path -rise_from [get_cells src_q] -to [get_cells dst_q]",
        "set_false_path -hold -from [get_cells src_q] -to [get_cells dst_q]",
        "set_false_path -setup -from [get_cells src_q] -to [get_cells dst_q]",
        "set_false_path -unknown_opt -from [get_cells src_q] -to [get_cells dst_q]",
        "set_false_path -from [get_cells src_q] -to",
    ] {
        let sdc = format!(
            "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
             create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
             set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
             set_input_delay -clock clk_a 1.0 [get_ports {{rst_n d_in}}]\n\
             {fp_line}\n",
            clk_a = "{clk_a}",
            clk_b = "{clk_b}",
        );

        let (eng_plan, eng_rep) =
            run_inline_structural("rise_fp_crossing", sv, &sdc, RunProfile::Engineer);
        assert_eq!(eng_rep.verdict, Verdict::Fail, "line: {fp_line}");
        assert!(
            eng_rep.findings.iter().any(|f| f.code == "SETUP-002"),
            "expected SETUP-002 warning diagnosing `{fp_line}`, got: {:?}",
            eng_rep.findings
        );
        assert!(
            !eng_plan.hard_violations.iter().any(|f| f.code == "CDC-SDC"),
            "partial or malformed false path `{fp_line}` must not emit CDC-SDC waiver"
        );
        assert!(
            eng_plan.hard_violations.iter().any(|f| f.code == "CDC-001"),
            "crossing must still emit CDC-001 for `{fp_line}`"
        );
    }
}

#[test]
fn filtered_sdc_exception_selector_emits_setup_002_and_does_not_suppress_crossing() {
    let sv = r#"
module filtered_fp_crossing (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    output logic dst_q
);
    logic src_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) src_q <= 1'b0; else src_q <= d_in;
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) dst_q <= 1'b0; else dst_q <= src_q;
endmodule
"#;
    for exc_line in [
        "set_false_path -from [get_clocks clk_a] -to [get_cells -filter {is_quasi_static==true} *]",
        "set_false_path -from [get_cells src_q] -to [get_pins -of_objects [get_cells other_reg]]",
        "set_max_delay 5.0 -datapath_only -from [get_clocks clk_a] -to [get_cells -filter {name=~other*} *]",
    ] {
        let sdc = format!(
            "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
             create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
             set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
             set_input_delay -clock clk_a 1.0 [get_ports {{rst_n d_in}}]\n\
             {exc_line}\n",
            clk_a = "{clk_a}",
            clk_b = "{clk_b}",
        );
        let (eng_plan, eng_rep) =
            run_inline_structural("filtered_fp_crossing", sv, &sdc, RunProfile::Engineer);
        assert_eq!(eng_rep.verdict, Verdict::Fail, "line: {exc_line}");
        assert!(
            eng_rep.findings.iter().any(|f| f.code == "SETUP-002"),
            "expected SETUP-002 warning for `{exc_line}`, got: {:?}",
            eng_rep.findings
        );
        assert!(!eng_plan.hard_violations.iter().any(|f| f.code == "CDC-SDC"));
        assert!(
            eng_plan
                .hard_violations
                .iter()
                .any(|f| f.code == "CDC-001" && f.sink == "dst_q"),
            "sink outside unevaluated filter must still be reported as CDC-001 for `{exc_line}`"
        );
    }
}

#[test]
fn ten_stage_synchronizer_passes_min_sync_stages_ten() {
    let sv = r#"
module sync10_top (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out
);
    logic src_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) src_q <= 1'b0; else src_q <= d_in;

    (* async_reg = "true" *) logic s1, s2, s3, s4, s5, s6, s7, s8, s9, s10;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            {s10, s9, s8, s7, s6, s5, s4, s3, s2, s1} <= 10'd0;
        end else begin
            {s10, s9, s8, s7, s6, s5, s4, s3, s2, s1} <= {s9, s8, s7, s6, s5, s4, s3, s2, s1, src_q};
        end
    end
    assign q_out = s10;
endmodule
"#;
    let sdc_text = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
                    create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
                    set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
                    set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_in}]\n\
                    set_output_delay -clock clk_b 1.0 [get_ports q_out]\n";

    let tmp = tempfile::Builder::new()
        .prefix("cdc-sync10-")
        .tempdir()
        .unwrap();
    let sv_path = tmp.path().join("sync10_top.sv");
    fs::write(&sv_path, sv).unwrap();
    let plan = run_lint(
        &LintRequest {
            top: Some("sync10_top".into()),
            rtl_files: vec![sv_path],
            sdc: Some(SdcConstraints::parse(sdc_text).unwrap()),
            min_sync_stages: Some(10),
            ..LintRequest::default()
        },
        None,
        None,
    )
    .expect("lint sync10_top")
    .plan;
    assert!(
        plan.hard_violations.is_empty(),
        "10-stage synchronizer must satisfy min_sync_stages=10: {:?}",
        plan.hard_violations
    );
    assert_eq!(plan.sync_chains.len(), 1);
    assert_eq!(plan.sync_chains[0].stage_names.len(), 10);
}

#[test]
fn deep_cascaded_async_reset_does_not_poison_rdc_memo_and_marks_truncation() {
    let sv = r#"
module deep_rdc_chain (
    input  logic clk,
    input  logic rst_raw_n,
    input  logic d_in,
    output logic deep_out,
    output logic sink_out
);
    logic f00, f01, f02, f03, f04, f05, f06, f07, f08, f09, f10;
    logic sink_q;

    // f00 sorts before f01..f10, so f00 is visited at depth 0 while assert_memo is empty,
    // reaching f08 at depth 8 and truncating at f09 (depth 9).
    always_ff @(posedge clk or negedge f01) if (!f01) f00 <= 1'b0; else f00 <= d_in;
    always_ff @(posedge clk or negedge f02) if (!f02) f01 <= 1'b0; else f01 <= d_in;
    always_ff @(posedge clk or negedge f03) if (!f03) f02 <= 1'b0; else f02 <= d_in;
    always_ff @(posedge clk or negedge f04) if (!f04) f03 <= 1'b0; else f03 <= d_in;
    always_ff @(posedge clk or negedge f05) if (!f05) f04 <= 1'b0; else f04 <= d_in;
    always_ff @(posedge clk or negedge f06) if (!f06) f05 <= 1'b0; else f05 <= d_in;
    always_ff @(posedge clk or negedge f07) if (!f07) f06 <= 1'b0; else f06 <= d_in;
    always_ff @(posedge clk or negedge f08) if (!f08) f07 <= 1'b0; else f07 <= d_in;
    always_ff @(posedge clk or negedge f09) if (!f09) f08 <= 1'b0; else f08 <= d_in;
    always_ff @(posedge clk or negedge f10) if (!f10) f09 <= 1'b0; else f09 <= d_in;
    always_ff @(posedge clk or negedge rst_raw_n) if (!rst_raw_n) f10 <= 1'b0; else f10 <= 1'b1;

    always_ff @(posedge clk) sink_q <= f08 ^ d_in;

    assign deep_out = f00;
    assign sink_out = sink_q;
endmodule
"#;
    let sdc = "create_clock -name clk -period 10.0 [get_ports clk]\n\
               set_input_delay -clock clk 1.0 [get_ports d_in]\n\
               set_output_delay -clock clk 1.0 [get_ports {deep_out sink_out}]\n";

    let (plan, _rep) = run_inline_structural("deep_rdc_chain", sv, sdc, RunProfile::Engineer);
    assert!(
        plan.truncated_cones > 0,
        "11-deep async reset chain must record truncation instead of silently dropping roots"
    );
    assert!(
        plan.rdc_findings
            .iter()
            .any(|f| f.code == "RDC-001" && f.detail.contains("rst_raw_n")),
        "f08 -> sink_q must still detect untimed rst_raw_n root via unpoisoned assert_set: {:?}",
        plan.rdc_findings
    );
}

#[test]
fn reversed_multi_through_false_path_emits_setup_002_and_does_not_waive_crossing() {
    let sv = r#"
module reversed_multi_through (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    input  logic mask_a,
    input  logic mask_b,
    output logic dst_q
);
    logic src_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) src_q <= 1'b0; else src_q <= d_in;

    (* keep = "true" *) wire thr_a = src_q & mask_a;
    (* keep = "true" *) wire thr_b = thr_a ^ mask_b;

    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) dst_q <= 1'b0; else dst_q <= thr_b;
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_in mask_a mask_b}]\n\
               set_false_path -through [get_nets thr_b] -through [get_nets thr_a]\n";

    let (plan, rep) =
        run_inline_structural("reversed_multi_through", sv, sdc, RunProfile::Engineer);
    assert_eq!(rep.verdict, Verdict::Fail);
    assert!(
        rep.findings.iter().any(|f| f.code == "SETUP-002"),
        "expected SETUP-002 diagnosing unsupported multiple -through clauses: {:?}",
        rep.findings
    );
    assert!(
        !plan.hard_violations.iter().any(|f| f.code == "CDC-SDC"),
        "reversed multi-through false path must not waive crossing"
    );
    assert!(
        plan.hard_violations.iter().any(|f| f.code == "CDC-001"),
        "crossing must still emit CDC-001"
    );
}

#[test]
fn standalone_cdc_gray_chains_still_trigger_reconvergence_in_benchmark_mode() {
    let sv = r#"
module standalone_gray_reconv (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic a_in,
    input  logic b_in,
    output logic dst_q
);
    (* cdc_gray *) logic ga_q;
    (* cdc_gray *) logic gb_q;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin ga_q <= 1'b0; gb_q <= 1'b0; end
        else        begin ga_q <= a_in; gb_q <= b_in; end
    end

    logic ga_s1, ga_s2, gb_s1, gb_s2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            ga_s1 <= 1'b0; ga_s2 <= 1'b0;
            gb_s1 <= 1'b0; gb_s2 <= 1'b0;
            dst_q <= 1'b0;
        end else begin
            ga_s1 <= ga_q; ga_s2 <= ga_s1;
            gb_s1 <= gb_q; gb_s2 <= gb_s1;
            dst_q <= ga_s2 ^ gb_s2;
        end
    end
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n a_in b_in}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports dst_q]\n";

    let (bm_plan, _bm_rep) =
        run_inline_structural("standalone_gray_reconv", sv, sdc, RunProfile::Benchmark);
    assert!(
        bm_plan.sync_buses.is_empty(),
        "distinct 1-bit sync chains do not form a multi-bit SyncBus"
    );
    assert_eq!(
        bm_plan.reconvergences.len(),
        1,
        "Benchmark mode must not exempt standalone 1-bit (* cdc_gray *) sync chains from reconvergence"
    );
}

#[test]
fn reconvergence_of_sixteen_sync_chains_on_single_bit_retains_all_groups() {
    let mut decls = String::new();
    let mut src_seq = String::new();
    let mut dst_seq = String::new();
    let mut xor_terms = Vec::new();
    for i in 0..16 {
        decls.push_str(&format!("    logic src_{i}, s1_{i}, s2_{i};\n"));
        src_seq.push_str(&format!("        src_{i} <= d_in[{i}];\n"));
        dst_seq.push_str(&format!("        s1_{i} <= src_{i}; s2_{i} <= s1_{i};\n"));
        xor_terms.push(format!("s2_{i}"));
    }
    let sv = format!(
        "module reconv16 (\n\
             input  logic        clk_a,\n\
             input  logic        clk_b,\n\
             input  logic [15:0] d_in,\n\
             output logic        dst_q\n\
         );\n\
         {decls}\
             always_ff @(posedge clk_a) begin\n\
         {src_seq}\
             end\n\
             always_ff @(posedge clk_b) begin\n\
         {dst_seq}\
                 dst_q <= {};\n\
             end\n\
         endmodule\n",
        xor_terms.join(" ^ ")
    );
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {d_in*}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports dst_q]\n";

    let (plan, _rep) = run_inline_structural("reconv16", &sv, sdc, RunProfile::Benchmark);
    assert_eq!(plan.reconvergences.len(), 1);
    assert_eq!(plan.reconvergences[0].sync_groups.len(), 16);
}

#[test]
fn defer_reconvergence_only_applies_to_benchmark_profile() {
    use cdc_verifier::pipeline::run::{load_or_elaborate, run_lint_on_netlist, LintRequest};

    let tmp = tempfile::tempdir().expect("tempdir");
    let sv_path = tmp.path().join("reconv_defer_profile.sv");
    fs::write(
        &sv_path,
        r#"
module reconv_defer_profile (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic a_in,
    input  logic b_in,
    output logic dst_q
);
    logic src_a, src_b;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin src_a <= 1'b0; src_b <= 1'b0; end
        else        begin src_a <= a_in; src_b <= b_in; end
    end
    (* cdc_sync = "true" *) logic a_s1, a_s2, b_s1, b_s2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            a_s1 <= 1'b0; a_s2 <= 1'b0;
            b_s1 <= 1'b0; b_s2 <= 1'b0;
            dst_q <= 1'b0;
        end else begin
            a_s1 <= src_a; a_s2 <= a_s1;
            b_s1 <= src_b; b_s2 <= b_s1;
            dst_q <= a_s2 ^ b_s2;
        end
    end
endmodule
"#,
    )
    .unwrap();
    let base_req = LintRequest {
        top: Some("reconv_defer_profile".into()),
        rtl_files: vec![sv_path],
        sdc: Some(
            SdcConstraints::parse(
                "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
                 create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
                 set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
                 set_input_delay -clock clk_a 1.0 [get_ports {rst_n a_in b_in}]\n\
                 set_output_delay -clock clk_b 1.0 [get_ports dst_q]\n",
            )
            .unwrap(),
        ),
        defer_reconvergence: true,
        ..LintRequest::default()
    };
    let (nl, _, _, _) = load_or_elaborate(&base_req).unwrap();

    for (profile, strict, want_verdict, want_cdc_006) in [
        (RunProfile::Engineer, true, Verdict::Fail, true),
        (RunProfile::Benchmark, false, Verdict::Pass, false),
    ] {
        let mut req = base_req.clone();
        req.profile = profile;
        req.strict = strict;
        let (setup, plan, rep) = run_lint_on_netlist(&nl, &req, None, None).unwrap();
        assert_eq!(rep.verdict, want_verdict, "{profile:?}: {:?}", rep.findings);
        assert_eq!(
            rep.findings.iter().any(|f| f.code == "CDC-006"),
            want_cdc_006,
            "{profile:?}: {:?}",
            rep.findings
        );
        if profile == RunProfile::Benchmark {
            use cdc_verifier::dynamic::{DynamicOutcome, DynamicSummary};
            use cdc_verifier::formal::FormalSummary;
            use cdc_verifier::pipeline::report::format_stage_report;
            use cdc_verifier::pipeline::verdict::synthesize_full_report;

            assert_eq!(
                rep.metrics.get("reconvergence_deferred"),
                Some(&serde_json::json!(1))
            );
            let dyn_pass = DynamicSummary {
                outcome: DynamicOutcome::Pass,
                simulator: "verilator".into(),
                cycles: 64,
                seeds_run: 1,
                jitter_chains: 2,
                x_windows: 0,
                monitors: 1,
                activity_hits: 4,
                covered_obligations: std::collections::BTreeSet::new(),
                violations: Vec::new(),
                log_tail: String::new(),
                elapsed_ms: 5,
            };
            let defer_opts = VerdictOptions {
                profile: RunProfile::Benchmark,
                strict: false,
                report_reconvergence: false,
            };
            let dyn_only = synthesize_full_report(
                &setup.summary,
                &plan,
                None,
                Some(&dyn_pass),
                None,
                None,
                defer_opts,
            );
            assert_eq!(dyn_only.verdict, Verdict::Pass);
            assert_eq!(
                dyn_only.metrics.get("reconvergence_deferred"),
                Some(&serde_json::json!(1))
            );
            assert!(
                dyn_only
                    .reason
                    .contains("formal proof deferred: reconvergence=1"),
                "{}",
                dyn_only.reason
            );
            let stage = format_stage_report(
                &dyn_only,
                &setup.summary,
                &plan,
                "cdc",
                "CDC-XRAY",
                "SYN-002",
            );
            assert!(
                stage.contains("1 reconvergence(s) deferred to formal"),
                "{stage}"
            );

            let empty_formal = FormalSummary::from_results(Vec::new(), 0, 0, 1);
            let partial_formal = synthesize_full_report(
                &setup.summary,
                &plan,
                Some(&empty_formal),
                Some(&dyn_pass),
                None,
                None,
                defer_opts,
            );
            assert_eq!(partial_formal.verdict, Verdict::Inconclusive);
        }
    }
}

#[test]
fn strict_engineer_formal_without_meta_injection_retains_structural_cdc_006() {
    use cdc_verifier::formal::FormalRunOptions;
    use cdc_verifier::pipeline::run::{run_lint, LintRequest};

    let tmp = tempfile::tempdir().expect("tempdir");
    let sv_path = tmp.path().join("reconv_no_meta_strict.sv");
    fs::write(
        &sv_path,
        r#"
module reconv_no_meta_strict (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic a_in,
    input  logic b_in,
    output logic dst_q
);
    logic src_a, src_b;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin src_a <= 1'b0; src_b <= 1'b0; end
        else        begin src_a <= a_in; src_b <= b_in; end
    end
    (* cdc_sync = "true" *) logic a_s1, a_s2, b_s1, b_s2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            a_s1 <= 1'b0; a_s2 <= 1'b0;
            b_s1 <= 1'b0; b_s2 <= 1'b0;
            dst_q <= 1'b0;
        end else begin
            a_s1 <= src_a; a_s2 <= a_s1;
            b_s1 <= src_b; b_s2 <= b_s1;
            dst_q <= a_s2 ^ b_s2;
        end
    end
endmodule
"#,
    )
    .unwrap();
    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports {rst_n a_in b_in}]\n\
         set_output_delay -clock clk_b 1.0 [get_ports dst_q]\n",
    )
    .unwrap();

    let out = run_lint(
        &LintRequest {
            top: Some("reconv_no_meta_strict".into()),
            rtl_files: vec![sv_path],
            sdc: Some(sdc),
            profile: RunProfile::Engineer,
            strict: true,
            formal: Some(FormalRunOptions {
                meta_injection: false,
                ..FormalRunOptions::default()
            }),
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        out.report.verdict,
        Verdict::Fail,
        "{:?}",
        out.report.findings
    );
    assert!(
        out.report
            .findings
            .iter()
            .any(|f| f.code == "CDC-006" && f.engine == "structural"),
        "unchecked reconvergence must retain structural CDC-006 under strict engineer formal: {:?}",
        out.report.findings
    );
}

#[test]
fn run_formal_rejects_unrepresentable_timeout_budgets_without_panicking() {
    use cdc_verifier::formal::{run_formal, FormalOutcome, FormalRunOptions};

    let tmp = tempfile::tempdir().expect("tempdir");
    let sv_path = tmp.path().join("t.sv");
    fs::write(
        &sv_path,
        "module t(input logic clk, input logic d, output logic q); always_ff @(posedge clk) q <= d; endmodule\n",
    )
    .unwrap();
    let sdc = SdcConstraints::parse(
        "create_clock -name clk -period 10 [get_ports clk]\n\
         set_input_delay -clock clk 1 [get_ports d]\n\
         set_output_delay -clock clk 1 [get_ports q]\n",
    )
    .unwrap();
    let out = run_lint(
        &LintRequest {
            top: Some("t".into()),
            rtl_files: vec![sv_path],
            sdc: Some(sdc),
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();

    for bad_opts in [
        FormalRunOptions {
            timeout_sec: u64::MAX,
            ..FormalRunOptions::default()
        },
        FormalRunOptions {
            total_budget_sec: u64::MAX,
            ..FormalRunOptions::default()
        },
    ] {
        let sum = run_formal(&out.netlist, &out.setup, &out.plan, &bad_opts);
        assert_eq!(sum.tool_errors, 1, "{sum:?}");
        assert_eq!(sum.results[0].outcome, FormalOutcome::ToolError);
    }
}

#[test]
fn reset_synchronizer_stuck_deassertion_catches_literal_and_inverted_reset_heads() {
    let sdc = "create_clock -name clk -period 10.0 [get_ports clk]\n\
               set_input_delay -clock clk 1.0 [get_ports {raw_rst_n d_in}]\n\
               set_output_delay -clock clk 1.0 [get_ports q_out]\n";
    for (label, head_expr, want_rdc_005) in [
        ("stuck_literal_zero", "1'b0", true),
        ("stuck_inverted_reset", "~raw_rst_n", true),
        ("clean_literal_one", "1'b1", false),
        ("clean_direct_reset", "raw_rst_n", false),
    ] {
        let sv = format!(
            r#"
module rst_sync_case (
    input  logic clk,
    input  logic raw_rst_n,
    input  logic d_in,
    output logic q_out
);
    logic rs1, rs2;
    always_ff @(posedge clk or negedge raw_rst_n) begin
        if (!raw_rst_n) begin
            rs1 <= 1'b0;
            rs2 <= 1'b0;
        end else begin
            rs1 <= {head_expr};
            rs2 <= rs1;
        end
    end

    always_ff @(posedge clk or negedge rs2) begin
        if (!rs2) q_out <= 1'b0;
        else      q_out <= d_in;
    end
endmodule
"#
        );
        let (plan, _) = run_inline_structural("rst_sync_case", &sv, sdc, RunProfile::Engineer);
        assert_eq!(
            plan.rdc_findings.iter().any(|f| f.code == "RDC-005"),
            want_rdc_005,
            "{label}: rdc_findings={:?}",
            plan.rdc_findings
        );
    }
}

#[test]
fn unknown_xpm_prefix_and_unparseable_primitive_depth_emit_cdc_bbx() {
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_in}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports q_out]\n";
    for (label, mod_decl, inst_decl) in [
        (
            "unknown_xpm_prefix",
            "(* blackbox *) module xpm_cdc_bogus(input logic src_clk, src_in, dest_clk, output logic dest_out); endmodule",
            "xpm_cdc_bogus u_prim (.src_clk(clk_a), .src_in(src_q), .dest_clk(clk_b), .dest_out(synced));",
        ),
        (
            "unparseable_dest_sync_ff",
            "(* blackbox *) module xpm_cdc_single #(parameter DEST_SYNC_FF = \"bogus\") (input logic src_clk, src_in, dest_clk, output logic dest_out); endmodule",
            "xpm_cdc_single #(.DEST_SYNC_FF(\"bogus\")) u_prim (.src_clk(clk_a), .src_in(src_q), .dest_clk(clk_b), .dest_out(synced));",
        ),
    ] {
        let sv = format!(
            r#"
{mod_decl}
module prim_guard_top (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out
);
    logic src_q, synced;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) src_q <= 1'b0; else src_q <= d_in;
    {inst_decl}
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) q_out <= 1'b0; else q_out <= synced;
endmodule
"#
        );
        let (plan, _) =
            run_inline_structural("prim_guard_top", &sv, sdc, RunProfile::Benchmark);
        assert!(
            plan.hard_violations.iter().any(|f| f.code == "CDC-BBX"),
            "{label}: expected CDC-BBX, got {:?}",
            plan.hard_violations
        );
    }
}

#[test]
fn icg_latch_polarity_accepts_closed_phase_and_flags_open_phase_for_and_or_gates() {
    let sdc = "create_clock -name clk -period 10.0 [get_ports clk]\n\
               set_input_delay -clock clk 1.0 [get_ports {en d}]\n\
               set_output_delay -clock clk 1.0 [get_ports q]\n";
    for (label, latch_cond, gate_expr, want_cdc_008) in [
        ("safe_low_latch_and_gate", "!clk", "clk & en_lat", false),
        ("unsafe_high_latch_and_gate", "clk", "clk & en_lat", true),
        ("safe_high_latch_or_gate", "clk", "clk | en_lat", false),
        ("unsafe_low_latch_or_gate", "!clk", "clk | en_lat", true),
        (
            "unsafe_low_latch_inverted_clk_and_gate",
            "!clk",
            "(~clk) & en_lat",
            true,
        ),
    ] {
        let sv = format!(
            r#"
module icg_case (
    input  logic clk,
    input  logic en,
    input  logic d,
    output logic q
);
    logic en_lat;
    always_latch begin
        if ({latch_cond}) en_lat <= en;
    end
    wire gclk = {gate_expr};
    always_ff @(posedge gclk) q <= d;
endmodule
"#
        );
        let (plan, _) = run_inline_structural("icg_case", &sv, sdc, RunProfile::Engineer);
        assert_eq!(
            plan.hard_violations.iter().any(|f| f.code == "CDC-008"),
            want_cdc_008,
            "{label}: hard_violations={:?}",
            plan.hard_violations
        );
    }
}

#[test]
fn over_depth_clocked_ram_port_emits_setup_001_and_blocks_pass() {
    use cdc_verifier::pipeline::run::{run_lint, LintRequest};
    use cdc_verifier::setup::sdc::SdcConstraints;

    let tmp = tempfile::Builder::new()
        .prefix("cdc-ram-depth-")
        .tempdir()
        .unwrap();
    let sv_depth = r#"
module ram_over_depth (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       we,
    input  logic [2:0] waddr,
    input  logic [2:0] raddr,
    input  logic [7:0] wdata,
    output logic [7:0] rdata
);
    (* keep = "true" *) wire c1 = ~clk_a;
    (* keep = "true" *) wire c2 = ~c1;
    (* keep = "true" *) wire c3 = ~c2;
    (* keep = "true" *) wire c4 = ~c3;
    logic [7:0] mem [0:7];
    always_ff @(posedge c4) begin
        if (we) mem[waddr] <= wdata;
    end
    always_ff @(posedge clk_b) begin
        rdata <= mem[raddr];
    end
endmodule
"#;
    let sv_depth_path = tmp.path().join("ram_over_depth.sv");
    std::fs::write(&sv_depth_path, sv_depth).unwrap();
    let sdc_depth = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports {we waddr* wdata*}]\n\
         set_input_delay -clock clk_b 1.0 [get_ports {raddr*}]\n\
         set_output_delay -clock clk_b 1.0 [get_ports {rdata*}]\n",
    )
    .unwrap();
    let out_depth = run_lint(
        &LintRequest {
            top: Some("ram_over_depth".into()),
            rtl_files: vec![sv_depth_path],
            sdc: Some(sdc_depth),
            profile: RunProfile::Benchmark,
            clock_trace_depth: 2,
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    assert!(
        out_depth
            .setup
            .summary
            .findings
            .iter()
            .any(|f| f.code == "SETUP-001" && f.sink.contains("mem.wr")),
        "expected SETUP-001 on over-depth RAM write port, got {:?}",
        out_depth.setup.summary.findings
    );
    assert_eq!(out_depth.report.verdict, Verdict::Inconclusive);
}

#[test]
fn multidomain_clocked_ram_port_emits_setup_004_and_preserves_crossings() {
    use cdc_verifier::pipeline::run::{run_lint, LintRequest};
    use cdc_verifier::setup::sdc::SdcConstraints;

    let tmp = tempfile::Builder::new()
        .prefix("cdc-ram-mux-")
        .tempdir()
        .unwrap();
    let raw_multi_mem = r#"{
      "modules": {
        "ram_mux_clk": {
          "ports": {
            "clk_a": {"direction": "input", "bits": [2]},
            "clk_b": {"direction": "input", "bits": [3]},
            "sel":   {"direction": "input", "bits": [4]},
            "din_a": {"direction": "input", "bits": [5]},
            "addr":  {"direction": "input", "bits": [6]},
            "dout":  {"direction": "output", "bits": [7]}
          },
          "cells": {
            "u_cmux": {
              "hide_name": 0,
              "type": "$mux",
              "parameters": {"WIDTH": "00000000000000000000000000000001"},
              "attributes": {},
              "port_directions": {"A": "input", "B": "input", "S": "input", "Y": "output"},
              "connections": {"A": [2], "B": [3], "S": [4], "Y": [8]}
            },
            "u_mem": {
              "hide_name": 0,
              "type": "$mem_v2",
              "parameters": {
                "MEMID": "\\mem",
                "ABITS": "00000000000000000000000000000001",
                "WIDTH": "00000000000000000000000000000001",
                "SIZE": "00000000000000000000000000000010",
                "WR_PORTS": "00000000000000000000000000000001",
                "WR_CLK_ENABLE": "1",
                "WR_CLK_POLARITY": "1",
                "RD_PORTS": "00000000000000000000000000000001",
                "RD_CLK_ENABLE": "0",
                "RD_CLK_POLARITY": "0"
              },
              "attributes": {},
              "port_directions": {
                "WR_CLK": "input", "WR_EN": "input", "WR_ADDR": "input", "WR_DATA": "input",
                "RD_CLK": "input", "RD_EN": "input", "RD_ADDR": "input", "RD_ARST": "input", "RD_SRST": "input",
                "RD_DATA": "output"
              },
              "connections": {
                "WR_CLK": [8], "WR_EN": ["1"], "WR_ADDR": [6], "WR_DATA": [5],
                "RD_CLK": ["0"], "RD_EN": ["1"], "RD_ADDR": [6], "RD_ARST": ["0"], "RD_SRST": ["0"],
                "RD_DATA": [7]
              }
            }
          },
          "netnames": {}
        }
      }
    }"#;
    let nl_path = tmp.path().join("ram_mux_clk.json");
    std::fs::write(&nl_path, raw_multi_mem).unwrap();
    let sdc_mux = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports {sel din_a addr}]\n",
    )
    .unwrap();
    let out_mux = run_lint(
        &LintRequest {
            top: Some("ram_mux_clk".into()),
            netlist_json: Some(nl_path),
            sdc: Some(sdc_mux),
            profile: RunProfile::Engineer,
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    assert!(
        out_mux
            .setup
            .summary
            .findings
            .iter()
            .any(|f| f.code == "SETUP-004" && f.sink == "mem.wr0"),
        "expected SETUP-004 on multi-domain RAM write port: {:?}",
        out_mux.setup.summary.findings
    );
    assert!(
        out_mux
            .plan
            .hard_violations
            .iter()
            .any(|f| f.code == "CDC-001" && f.sink == "mem.wr0"),
        "expected CDC-001 crossing on clk_b domain leg of multi-domain RAM write port: {:?}",
        out_mux.plan.hard_violations
    );
}

#[test]
fn glitch_free_clock_mux_requires_matching_leg_clocks_and_mutual_interlock() {
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 13.0 [get_ports clk_b]\n\
               set_clock_groups -logically_exclusive -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n sel_in fake_clk d_in}]\n\
               set_output_delay -clock clk_a 1.0 [get_ports q_out]\n";
    for (label, en_b_clk, en_a_rhs, en_b_rhs, gclk_expr, want_cdc_008) in [
        (
            "valid_interlocked_mux",
            "clk_b",
            "~sel_in & ~en_b",
            "sel_in & ~en_a",
            "(clk_a & en_a) | (clk_b & en_b)",
            false,
        ),
        (
            "wrong_clock_on_second_enable_ff",
            "clk_a",
            "~sel_in & ~en_b",
            "sel_in & ~en_a",
            "(clk_a & en_a) | (clk_b & en_b)",
            true,
        ),
        (
            "missing_mutual_interlock",
            "clk_b",
            "~sel_in",
            "sel_in",
            "(clk_a & en_a) | (clk_b & en_b)",
            true,
        ),
        (
            "non_clock_operand_in_and_leg",
            "clk_b",
            "~sel_in & ~en_b",
            "sel_in & ~en_a",
            "(fake_clk & en_a) | (clk_b & en_b)",
            true,
        ),
    ] {
        let sv = format!(
            r#"
module cmux_guard (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic sel_in,
    input  logic fake_clk,
    input  logic d_in,
    output logic q_out
);
    logic en_a, en_b;
    always_ff @(negedge clk_a or negedge rst_n)
        if (!rst_n) en_a <= 1'b1; else en_a <= {en_a_rhs};
    always_ff @(negedge {en_b_clk} or negedge rst_n)
        if (!rst_n) en_b <= 1'b0; else en_b <= {en_b_rhs};
    wire gclk = {gclk_expr};
    always_ff @(posedge gclk or negedge rst_n)
        if (!rst_n) q_out <= 1'b0; else q_out <= d_in;
endmodule
"#
        );
        let (plan, _) = run_inline_structural("cmux_guard", &sv, sdc, RunProfile::Engineer);
        assert_eq!(
            plan.hard_violations
                .iter()
                .any(|f| f.code == "CDC-008" && f.sink == "q_out"),
            want_cdc_008,
            "{label}: hard_violations={:?}",
            plan.hard_violations
        );
    }
}

#[test]
fn pin_scoped_enable_false_path_does_not_waive_foreign_data_crossing() {
    let sv = r#"
module pin_fp_top (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic en_in,
    input  logic d_in,
    output logic dst
);
    logic en_a, d_a;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            en_a <= 1'b0;
            d_a  <= 1'b0;
        end else begin
            en_a <= en_in;
            d_a  <= d_in;
        end
    end

    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n)      dst <= 1'b0;
        else if (en_a)   dst <= d_a;
    end
endmodule
"#;
    let base_sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
                    create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
                    set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
                    set_input_delay -clock clk_a 1.0 [get_ports {rst_n en_in d_in}]\n\
                    set_output_delay -clock clk_b 1.0 [get_ports dst]\n";
    for (pin_pat, want_remaining_src) in [("dst_reg/EN", "d_a"), ("dst_reg/D", "en_a")] {
        let sdc = format!("{base_sdc}set_false_path -to [get_pins {pin_pat}]\n");
        let (plan, rep) = run_inline_structural("pin_fp_top", sv, &sdc, RunProfile::Engineer);
        assert_eq!(rep.verdict, Verdict::Fail, "{pin_pat}");
        assert!(
            plan.hard_violations.iter().any(|f| {
                f.code == "CDC-001"
                    && f.sink == "dst"
                    && f.source.as_deref() == Some(want_remaining_src)
            }),
            "{pin_pat}: expected CDC-001 on `{want_remaining_src}` -> `dst`, got {:?}",
            plan.hard_violations
        );
        assert!(
            plan.hard_violations
                .iter()
                .any(|f| f.code == "CDC-SDC" && f.sink == "dst"),
            "{pin_pat}: expected CDC-SDC audit record on exempted pin, got {:?}",
            plan.hard_violations
        );
    }
}

#[test]
fn pin_scoped_enable_false_path_does_not_waive_sibling_sink_sharing_enable() {
    let sv = r#"
module shared_en_fp_top (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       en_in,
    input  logic       d_b0,
    input  logic       d_b1,
    output logic       dst_exempt,
    output logic       dst_live,
    output logic [1:0] vec_dst
);
    logic en_a;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) en_a <= 1'b0;
        else        en_a <= en_in;
    end

    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            dst_exempt <= 1'b0;
            dst_live   <= 1'b0;
            vec_dst    <= 2'b00;
        end else if (en_a) begin
            dst_exempt <= d_b0;
            dst_live   <= d_b1;
            vec_dst    <= {d_b1, d_b0};
        end
    end
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n en_in}]\n\
               set_input_delay -clock clk_b 1.0 [get_ports {d_b0 d_b1}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {dst_exempt dst_live vec_dst*}]\n\
               set_false_path -to [get_pins {dst_exempt_reg/EN vec_dst_reg[0]/EN}]\n";
    let (plan, rep) = run_inline_structural("shared_en_fp_top", sv, sdc, RunProfile::Engineer);
    assert_eq!(rep.verdict, Verdict::Fail);
    assert!(
        !plan
            .hard_violations
            .iter()
            .any(|f| f.code == "CDC-001" && f.sink == "dst_exempt"),
        "exempted sink `dst_exempt` must not emit CDC-001: {:?}",
        plan.hard_violations
    );
    assert!(
        plan.hard_violations
            .iter()
            .any(|f| f.code == "CDC-001" && f.sink == "dst_live"),
        "sibling sink `dst_live` sharing `en_a` must still emit CDC-001: {:?}",
        plan.hard_violations
    );
    assert!(
        plan.hard_violations
            .iter()
            .any(|f| f.code == "CDC-001" && f.sink == "vec_dst"),
        "unexempted lane `vec_dst[1]` sharing `en_a` must still emit CDC-001: {:?}",
        plan.hard_violations
    );
}

#[test]
fn vector_clock_gate_flags_unsafe_upper_lane_without_flagging_safe_lower_lane() {
    use cdc_verifier::setup::census::{run_setup, SetupOptions};

    let raw_json = r#"{
      "modules": {
        "vec_icg_top": {
          "attributes": { "top": "1" },
          "ports": {
            "clk":   { "direction": "input",  "bits": [2] },
            "en_in": { "direction": "input",  "bits": [3] },
            "din":   { "direction": "input",  "bits": [4] },
            "q_ok":  { "direction": "output", "bits": [9] },
            "q_bad": { "direction": "output", "bits": [10] }
          },
          "cells": {
            "safe_lat": {
              "hide_name": 0,
              "type": "$dlatch",
              "parameters": { "WIDTH": "1", "EN_POLARITY": "0" },
              "attributes": {},
              "port_directions": { "EN": "input", "D": "input", "Q": "output" },
              "connections": { "EN": [2], "D": [3], "Q": [5] }
            },
            "unsafe_ff": {
              "hide_name": 0,
              "type": "$dff",
              "parameters": { "WIDTH": "1", "CLK_POLARITY": "1" },
              "attributes": {},
              "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
              "connections": { "CLK": [2], "D": [3], "Q": [6] }
            },
            "vec_gclk_and": {
              "hide_name": 0,
              "type": "$and",
              "parameters": { "A_SIGNED": "0", "B_SIGNED": "0", "A_WIDTH": "2", "B_WIDTH": "2", "Y_WIDTH": "2" },
              "attributes": {},
              "port_directions": { "A": "input", "B": "input", "Y": "output" },
              "connections": { "A": [2, 2], "B": [5, 6], "Y": [7, 8] }
            },
            "ff_safe": {
              "hide_name": 0,
              "type": "$dff",
              "parameters": { "WIDTH": "1", "CLK_POLARITY": "1" },
              "attributes": {},
              "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
              "connections": { "CLK": [7], "D": [4], "Q": [9] }
            },
            "ff_unsafe": {
              "hide_name": 0,
              "type": "$dff",
              "parameters": { "WIDTH": "1", "CLK_POLARITY": "1" },
              "attributes": {},
              "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
              "connections": { "CLK": [8], "D": [4], "Q": [10] }
            }
          },
          "netnames": {
            "q_ok":  { "hide_name": 0, "bits": [9],  "attributes": {} },
            "q_bad": { "hide_name": 0, "bits": [10], "attributes": {} }
          }
        }
      }
    }"#;
    let nl = Netlist::from_yosys_json_str(raw_json, "vec_icg", Some("vec_icg_top")).unwrap();
    let sdc = SdcConstraints::parse(
        "create_clock -name clk -period 10.0 [get_ports clk]\n\
         set_input_delay -clock clk 1.0 [get_ports {en_in din}]\n\
         set_output_delay -clock clk 1.0 [get_ports {q_ok q_bad}]\n",
    )
    .unwrap();
    let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
    let plan = run_structural_analysis(&nl, &setup, &StructuralOptions::default());
    let cdc_008_sinks: Vec<&str> = plan
        .hard_violations
        .iter()
        .filter(|f| f.code == "CDC-008")
        .map(|f| f.sink.as_str())
        .collect();
    assert_eq!(
        cdc_008_sinks,
        vec!["q_bad"],
        "only unsafe lane 1 (`q_bad`) must emit CDC-008, got {:?}",
        plan.hard_violations
    );
}

#[test]
fn benchmark_rdc_findings_are_invariant_to_reset_sync_rtl_attributes() {
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n en_in}]\n\
               set_input_delay -clock clk_b 1.0 [get_ports d_in]\n\
               set_output_delay -clock clk_b 1.0 [get_ports dst_q]\n";
    let mk_sv = |attr: &str| {
        format!(
            r#"
module rdc_attr_top (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic en_in,
    input  logic d_in,
    output logic dst_q
);
    {attr} logic gen_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) gen_q <= 1'b0;
        else        gen_q <= en_in;

    always_ff @(posedge clk_b or posedge gen_q)
        if (gen_q) dst_q <= 1'b0;
        else       dst_q <= d_in;
endmodule
"#
        )
    };
    let fingerprint_set = |plan: &cdc_verifier::model::CdcPlan| -> Vec<String> {
        let mut codes: Vec<String> = plan
            .rdc_findings
            .iter()
            .map(|f| format!("{}:{}", f.code, f.sink))
            .collect();
        codes.sort();
        codes
    };

    let (base_bench_plan, _) =
        run_inline_structural("rdc_attr_top", &mk_sv(""), sdc, RunProfile::Benchmark);
    let base_bench_codes = fingerprint_set(&base_bench_plan);
    assert!(
        !base_bench_codes.iter().any(|c| c.starts_with("RDC-004:")),
        "data-driven flop without structural reset-generator shape must not emit RDC-004: {base_bench_codes:?}"
    );
    for (attr, profile, want_rdc_004) in [
        ("(* reset_sync = \"true\" *)", RunProfile::Engineer, true),
        ("(* rst_sync = \"true\" *)", RunProfile::Engineer, true),
        ("(* reset_sync = \"true\" *)", RunProfile::Benchmark, false),
        ("(* rst_sync = \"true\" *)", RunProfile::Benchmark, false),
    ] {
        let (plan, _) = run_inline_structural("rdc_attr_top", &mk_sv(attr), sdc, profile);
        let codes = fingerprint_set(&plan);
        assert_eq!(
            codes.iter().any(|c| c.starts_with("RDC-004:")),
            want_rdc_004,
            "profile={profile:?} attr={attr}: codes={codes:?}"
        );
        if profile == RunProfile::Benchmark {
            assert_eq!(codes, base_bench_codes, "attr={attr}");
        }
    }
}

#[test]
fn buffered_stage1_export_to_output_port_triggers_cdc_005() {
    let raw_json = r#"{
      "modules": {
        "buf_s1_leak": {
          "ports": {
            "clk_a":    { "direction": "input",  "bits": [2] },
            "clk_b":    { "direction": "input",  "bits": [3] },
            "d_in":     { "direction": "input",  "bits": [4] },
            "leak_out": { "direction": "output", "bits": [7] },
            "q_out":    { "direction": "output", "bits": [8] }
          },
          "cells": {
            "ff_src": {
              "hide_name": 0,
              "type": "$dff",
              "parameters": { "WIDTH": "00000000000000000000000000000001", "CLK_POLARITY": "1" },
              "attributes": {},
              "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
              "connections": { "CLK": [2], "D": [4], "Q": [5] }
            },
            "ff_sync1": {
              "hide_name": 0,
              "type": "$dff",
              "parameters": { "WIDTH": "00000000000000000000000000000001", "CLK_POLARITY": "1" },
              "attributes": {},
              "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
              "connections": { "CLK": [3], "D": [5], "Q": [6] }
            },
            "u_leak_buf": {
              "hide_name": 0,
              "type": "$_BUF_",
              "parameters": {},
              "attributes": {},
              "port_directions": { "A": "input", "Y": "output" },
              "connections": { "A": [6], "Y": [7] }
            },
            "ff_sync2": {
              "hide_name": 0,
              "type": "$dff",
              "parameters": { "WIDTH": "00000000000000000000000000000001", "CLK_POLARITY": "1" },
              "attributes": {},
              "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
              "connections": { "CLK": [3], "D": [6], "Q": [8] }
            }
          },
          "netnames": {
            "src_q":   { "hide_name": 0, "bits": [5], "attributes": {} },
            "sync1_q": { "hide_name": 0, "bits": [6], "attributes": {} },
            "leak_out":{ "hide_name": 0, "bits": [7], "attributes": {} },
            "q_out":   { "hide_name": 0, "bits": [8], "attributes": {} }
          }
        }
      }
    }"#;
    let tmp = tempfile::tempdir().unwrap();
    let nl_path = tmp.path().join("buf_s1_leak.json");
    fs::write(&nl_path, raw_json).unwrap();
    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports d_in]\n\
         set_output_delay -clock clk_b 1.0 [get_ports {leak_out q_out}]\n",
    )
    .unwrap();
    let out = run_lint(
        &LintRequest {
            top: Some("buf_s1_leak".into()),
            netlist_json: Some(nl_path),
            sdc: Some(sdc),
            profile: RunProfile::Benchmark,
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(out.report.verdict, Verdict::Fail);
    assert!(
        out.plan
            .hard_violations
            .iter()
            .any(|f| f.code == "CDC-005" && f.sink == "sync1_q"),
        "buffered stage-1 export to output port must trigger CDC-005, got {:?}",
        out.plan.hard_violations
    );
}

#[test]
fn mux_reconvergence_distinguishes_pure_local_selector_from_prior_arm_merge() {
    use cdc_verifier::formal::obligations::{generate_obligations, ObligationOptions};
    use cdc_verifier::formal::ObligationKind;

    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports {rst_n in_a in_b}]\n\
         set_input_delay -clock clk_b 1.0 [get_ports sel_b]\n\
         set_output_delay -clock clk_b 1.0 [get_ports dst_q]\n",
    )
    .unwrap();
    for (label, rhs_expr, want_via_mux_only, want_reconv_obls, want_verdict) in [
        (
            "pure_local_selector",
            "sel_b ? a_s2 : b_s2",
            true,
            0usize,
            Verdict::Pass,
        ),
        (
            "prior_merge_inside_mux_arm",
            "sel_b ? (a_s2 ^ b_s2) : 1'b0",
            false,
            1usize,
            Verdict::Inconclusive,
        ),
        (
            "foreign_sync_group_driving_mux_select",
            "a_s2 ? b_s2 : 1'b0",
            false,
            1usize,
            Verdict::Inconclusive,
        ),
    ] {
        let sv = format!(
            r#"
module mux_reconv_case (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic in_a,
    input  logic in_b,
    input  logic sel_b,
    output logic dst_q
);
    logic src_a, src_b;
    logic a_s1, a_s2, b_s1, b_s2;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin src_a <= 1'b0; src_b <= 1'b0; end
        else        begin src_a <= in_a; src_b <= in_b; end
    end
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            a_s1 <= 1'b0; a_s2 <= 1'b0;
            b_s1 <= 1'b0; b_s2 <= 1'b0;
            dst_q <= 1'b0;
        end else begin
            a_s1 <= src_a; a_s2 <= a_s1;
            b_s1 <= src_b; b_s2 <= b_s1;
            dst_q <= {rhs_expr};
        end
    end
endmodule
"#
        );
        let tmp = tempfile::tempdir().unwrap();
        let sv_path = tmp.path().join("mux_reconv_case.sv");
        fs::write(&sv_path, sv).unwrap();
        let out = run_lint(
            &LintRequest {
                top: Some("mux_reconv_case".into()),
                rtl_files: vec![sv_path],
                sdc: Some(sdc.clone()),
                profile: RunProfile::Benchmark,
                ..LintRequest::default()
            },
            None,
            None,
        )
        .unwrap();
        assert_eq!(out.plan.reconvergences.len(), 1, "{label}");
        assert_eq!(
            out.plan.reconvergences[0].via_mux_only, want_via_mux_only,
            "{label}"
        );
        let reconv_obls = generate_obligations(
            &out.netlist,
            &out.setup,
            &out.plan,
            ObligationOptions::default(),
        )
        .into_iter()
        .filter(|o| o.kind == ObligationKind::Reconvergence)
        .count();
        assert_eq!(reconv_obls, want_reconv_obls, "{label}");
        assert_eq!(out.report.verdict, want_verdict, "{label}");
    }
}

#[test]
fn clean_mask_qualifier_is_invariant_across_64_and_65_clock_domains() {
    for num_doms in [64usize, 65usize] {
        let src_idx = num_doms - 2;
        let dst_idx = num_doms - 1;
        let mut clk_ports = Vec::with_capacity(num_doms);
        let mut idle_ffs = String::new();
        let mut sdc_lines = String::new();
        let mut groups = Vec::with_capacity(num_doms);
        for i in 0..num_doms {
            clk_ports.push(format!("input logic clk_{i}"));
            sdc_lines.push_str(&format!(
                "create_clock -name clk_{i} -period 10.0 [get_ports clk_{i}]\n"
            ));
            groups.push(format!("-group {{clk_{i}}}"));
            if i < src_idx {
                idle_ffs.push_str(&format!(
                    "    (* keep = \"true\" *) logic idle_{i};\n    always_ff @(posedge clk_{i}) idle_{i} <= ~idle_{i};\n"
                ));
            }
        }
        sdc_lines.push_str(&format!(
            "set_clock_groups -asynchronous {}\n\
             set_input_delay -clock clk_{src_idx} 1.0 [get_ports {{en_in payload_in}}]\n\
             set_output_delay -clock clk_{dst_idx} 1.0 [get_ports dst_q]\n",
            groups.join(" ")
        ));
        let sv = format!(
            "module many_dom_mask (\n    {},\n    input logic en_in,\n    input logic payload_in,\n    output logic dst_q\n);\n\
             {idle_ffs}\
                 logic en_src, payload_src, sync_s1, sync_s2;\n\
                 always_ff @(posedge clk_{src_idx}) begin\n\
                     en_src <= en_in;\n\
                     payload_src <= payload_in;\n\
                 end\n\
                 always_ff @(posedge clk_{dst_idx}) begin\n\
                     sync_s1 <= en_src;\n\
                     sync_s2 <= sync_s1;\n\
                     if (sync_s2 && payload_src) dst_q <= ~dst_q;\n\
                 end\n\
             endmodule\n",
            clk_ports.join(",\n    ")
        );
        let (plan, rep) =
            run_inline_structural("many_dom_mask", &sv, &sdc_lines, RunProfile::Benchmark);
        assert_eq!(
            rep.verdict,
            Verdict::Pass,
            "num_doms={num_doms}: findings={:?}",
            rep.findings
        );
        assert!(
            plan.hard_violations.is_empty(),
            "num_doms={num_doms}: hard_violations={:?}",
            plan.hard_violations
        );
        assert_eq!(plan.payload_crossings.len(), 1, "num_doms={num_doms}");
    }
}

#[test]
fn dffsr_reset_synchronizer_does_not_exempt_independent_set_control_from_rdc_checks() {
    let base_sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
                    create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
                    set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
                    set_input_delay -clock clk_a 1.0 [get_ports {d_in set_a set_b}]\n\
                    set_input_delay -clock clk_b 1.0 [get_ports {por_b_n set_b_in}]\n\
                    set_output_delay -clock clk_a 1.0 [get_ports q_out]\n";

    for (label, set_expr, want_code) in [
        ("comb_driven_set", "!(set_a & set_b)", "RDC-003"),
        ("foreign_domain_set", "set_b_q_n", "RDC-002"),
    ] {
        let sv = format!(
            r#"
module dffsr_indep_set_case (
    input  logic clk_a,
    input  logic clk_b,
    input  logic arst_n,
    input  logic por_b_n,
    input  logic set_a,
    input  logic set_b,
    input  logic set_b_in,
    input  logic d_in,
    output logic q_out
);
    logic set_b_q_n;
    always_ff @(posedge clk_b or negedge por_b_n) begin
        if (!por_b_n) set_b_q_n <= 1'b1;
        else          set_b_q_n <= set_b_in;
    end

    wire bad_set_n = {set_expr};
    logic s1, s2;
    always_ff @(posedge clk_a or negedge arst_n or negedge bad_set_n) begin
        if (!arst_n)         begin s1 <= 1'b0; s2 <= 1'b0; end
        else if (!bad_set_n) begin s1 <= 1'b1; s2 <= 1'b1; end
        else                 begin s1 <= 1'b1; s2 <= s1;   end
    end

    always_ff @(posedge clk_a or negedge s2) begin
        if (!s2) q_out <= 1'b0;
        else     q_out <= d_in;
    end
endmodule
"#
        );
        let (plan, rep) =
            run_inline_structural("dffsr_indep_set_case", &sv, base_sdc, RunProfile::Benchmark);
        assert_eq!(
            rep.verdict,
            Verdict::Fail,
            "{label}: {:?}",
            plan.rdc_findings
        );
        assert!(
            plan.rdc_findings.iter().any(|f| f.code == want_code),
            "{label}: expected `{want_code}` on independent SET pin of `$dffsr` stage, got {:?}",
            plan.rdc_findings
        );
    }
}

#[test]
fn muxed_gray_and_binary_source_arms_are_not_certified_as_structural_gray() {
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n en sel raw_in*}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {q_out*}]\n";

    for (label, attr, rhs_assign, want_cdc004, want_attr_only, want_verdict) in [
        (
            "unannotated_gray_or_binary_mux",
            "",
            "src_q <= sel ? ((bin_n >> 1) ^ bin_n) : raw_in;",
            true,
            false,
            Verdict::Fail,
        ),
        (
            "attr_marked_gray_or_binary_mux_requires_obl_gray",
            "(* cdc_gray = \"true\" *)",
            "src_q <= sel ? ((bin_n >> 1) ^ bin_n) : raw_in;",
            false,
            true,
            Verdict::Inconclusive,
        ),
        (
            "unrelated_lower_gray_slice_does_not_exempt_upper_binary_slice",
            "",
            "packed_q[1:0] <= (bin_n[1:0] >> 1) ^ bin_n[1:0]; packed_q[5:2] <= raw_in; src_q <= packed_q[5:2];",
            true,
            false,
            Verdict::Fail,
        ),
    ] {
        let sv = format!(
            r#"
module muxed_gray_bypass_case (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       en,
    input  logic       sel,
    input  logic [3:0] raw_in,
    output logic [3:0] q_out
);
    logic [3:0] bin_q;
    logic [5:0] packed_q;
    {attr} logic [3:0] src_q;
    logic [3:0] s1_q, s2_q;
    wire  [3:0] bin_n = bin_q + 4'd1;

    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            bin_q    <= 4'd0;
            packed_q <= 6'd0;
            src_q    <= 4'd0;
        end else if (en) begin
            bin_q <= bin_n;
            {rhs_assign}
        end
    end

    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            s1_q <= 4'd0;
            s2_q <= 4'd0;
        end else begin
            s1_q <= src_q;
            s2_q <= s1_q;
        end
    end

    assign q_out = s2_q;
endmodule
"#
        );
        let (plan, rep) =
            run_inline_structural("muxed_gray_bypass_case", &sv, sdc, RunProfile::Benchmark);
        assert_eq!(rep.verdict, want_verdict, "{label}: {:?}", rep.findings);
        assert_eq!(
            plan.hard_violations.iter().any(|f| f.code == "CDC-004"),
            want_cdc004,
            "{label}: {:?}",
            plan.hard_violations
        );
        assert_eq!(plan.sync_buses.len(), 1, "{label}");
        assert_eq!(
            plan.sync_buses[0].attr_only_gray_hint, want_attr_only,
            "{label}: {:?}",
            plan.sync_buses[0]
        );
    }
}

#[test]
fn qualified_output_mux_suppresses_cdc_011_across_domain_id_63_and_64() {
    for (src_idx, qualified, want_cdc011) in
        [(63usize, true, false), (64, true, false), (64, false, true)]
    {
        let num_doms = 65usize;
        let mut clk_ports = Vec::with_capacity(num_doms);
        let mut sdc_lines = String::new();
        let mut groups = Vec::with_capacity(num_doms);
        let mut idle_ffs = String::new();
        for i in 0..num_doms {
            clk_ports.push(format!("input logic clk_{i}"));
            sdc_lines.push_str(&format!(
                "create_clock -name clk_{i} -period {}.0 [get_ports clk_{i}]\n",
                10 + (i % 7)
            ));
            groups.push(format!("-group {{clk_{i}}}"));
            if i != 0 && i != src_idx {
                idle_ffs.push_str(&format!(
                    "    logic idle_{i} = 1'b0;\n    always_ff @(posedge clk_{i}) idle_{i} <= ~idle_{i};\n"
                ));
            }
        }
        sdc_lines.push_str(&format!(
            "set_clock_groups -asynchronous {}\n\
             set_input_delay -clock clk_{src_idx} 1.0 [get_ports {{en_in payload_in}}]\n\
             set_input_delay -clock clk_0 1.0 [get_ports {{local_in unqual_sel}}]\n\
             set_output_delay -clock clk_0 1.0 [get_ports out_y]\n",
            groups.join(" ")
        ));
        let sel_sig = if qualified { "sync_s2" } else { "unqual_sel" };
        let sv = format!(
            "module out_qmux_many_dom (\n    {},\n    input logic en_in,\n    input logic payload_in,\n    input logic local_in,\n    input logic unqual_sel,\n    output logic out_y\n);\n\
             {idle_ffs}\
                 logic en_src, payload_src, local_q, sync_s1, sync_s2;\n\
                 always_ff @(posedge clk_{src_idx}) begin\n\
                     en_src <= en_in;\n\
                     payload_src <= payload_in;\n\
                 end\n\
                 always_ff @(posedge clk_0) begin\n\
                     local_q <= local_in;\n\
                     sync_s1 <= en_src;\n\
                     sync_s2 <= sync_s1;\n\
                 end\n\
                 assign out_y = {sel_sig} ? payload_src : local_q;\n\
             endmodule\n",
            clk_ports.join(",\n    ")
        );
        let (_, rep) =
            run_inline_structural("out_qmux_many_dom", &sv, &sdc_lines, RunProfile::Engineer);
        assert_eq!(
            rep.findings.iter().any(|f| f.code == "CDC-011"),
            want_cdc011,
            "src_idx={src_idx}, qualified={qualified}: {:?}",
            rep.findings
        );
    }
}

#[test]
fn quasi_static_port_exempts_cdc_004_and_reconvergence_in_benchmark_mode() {
    let sv = r#"
module qstatic_cfg_test (
    input  logic       cfg_clk,
    input  logic       cfg_rst_n,
    input  logic [7:0] cfg_thresh,
    input  logic       data_clk,
    input  logic       data_rst_n,
    input  logic [7:0] data_in,
    output logic       hit_out
);
    logic [7:0] thresh_s1, thresh_s2;
    logic       hit_q;

    always_ff @(posedge data_clk or negedge data_rst_n) begin
        if (!data_rst_n) begin
            thresh_s1 <= 8'd0;
            thresh_s2 <= 8'd0;
            hit_q     <= 1'b0;
        end else begin
            thresh_s1 <= cfg_thresh;
            thresh_s2 <= thresh_s1;
            hit_q     <= (data_in >= thresh_s2);
        end
    end
    assign hit_out = hit_q;
endmodule
"#;
    let cfg_json = r#"{
        "schema_version": "0.1",
        "top_module": "qstatic_cfg_test",
        "mode": "multi_clock_cdc",
        "clocks": [
            {"port": "cfg_clk", "width": 1, "domain_prefix": "CFG_CLK", "edge": "posedge"},
            {"port": "data_clk", "width": 1, "domain_prefix": "DATA_CLK", "edge": "posedge"}
        ],
        "resets": [
            {"port": "cfg_rst_n", "width": 1, "domain_prefix": "CFG_CLK", "active_low": true, "sync_release": true},
            {"port": "data_rst_n", "width": 1, "domain_prefix": "DATA_CLK", "active_low": true, "sync_release": true}
        ],
        "port_domain_rules": [
            {"port_prefix": "cfg_thresh", "domain_prefix": "CFG_CLK", "lanes": 1},
            {"port_prefix": "data_in", "domain_prefix": "DATA_CLK", "lanes": 1},
            {"port_prefix": "hit_out", "domain_prefix": "DATA_CLK", "lanes": 1}
        ],
        "quasi_static_ports": ["cfg_thresh"]
    }"#;
    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("qstatic.sv");
    fs::write(&sv_path, sv).unwrap();
    let cfg: CdcConfig = serde_json::from_str(cfg_json).unwrap();
    let out = run_lint(
        &LintRequest {
            top: Some("qstatic_cfg_test".into()),
            rtl_files: vec![sv_path],
            config: Some(cfg),
            profile: RunProfile::Benchmark,
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    assert!(
        out.plan.hard_violations.is_empty(),
        "quasi-static port should not emit CDC-004/CDC-001: {:?}",
        out.plan.hard_violations
    );
    assert!(
        out.plan.reconvergences.is_empty(),
        "quasi-static port should not emit reconvergences: {:?}",
        out.plan.reconvergences
    );
}

#[test]
fn multi_branch_fsm_gray_pointer_passes_without_cdc_004() {
    let sv = r#"
module fsm_gray_ptr (
    input  logic       clk_a,
    input  logic       rst_a_n,
    input  logic       clk_b,
    input  logic       rst_b_n,
    input  logic [1:0] st_in,
    output logic [2:0] gray_out
);
    logic [2:0] bin_q, gray_q;
    logic [2:0] s1_q, s2_q;
    function automatic [2:0] b2g(input [2:0] v);
        b2g = v ^ (v >> 1);
    endfunction
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            bin_q  <= 3'd0;
            gray_q <= 3'd0;
        end else begin
            case (st_in)
                2'd0: begin
                    bin_q  <= bin_q + 3'd1;
                    gray_q <= b2g(bin_q + 3'd1);
                end
                2'd1: begin
                    bin_q  <= bin_q + 3'd1;
                    gray_q <= b2g(bin_q + 3'd1);
                end
                2'd2: begin
                    bin_q  <= bin_q;
                    gray_q <= gray_q;
                end
                default: begin
                    bin_q  <= 3'd0;
                    gray_q <= 3'd0;
                end
            endcase
        end
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            s1_q <= 3'd0;
            s2_q <= 3'd0;
        end else begin
            s1_q <= gray_q;
            s2_q <= s1_q;
        end
    end
    assign gray_out = s2_q;
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 13.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports st_in*]\n\
               set_output_delay -clock clk_b 1.0 [get_ports gray_out*]\n";
    let (plan, _) = run_inline_structural("fsm_gray_ptr", sv, sdc, RunProfile::Benchmark);
    assert!(
        !plan.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "multi-branch FSM Gray pointer must not emit CDC-004: {:?}",
        plan.hard_violations
    );
    assert_eq!(plan.sync_buses.len(), 1);
    assert!(plan.sync_buses[0].structural_gray_hint);
}

#[test]
fn data_path_reset_release_flag_does_not_trigger_rdc_002_bypass() {
    let sv = r#"
module rst_release_flag (
    input  logic clk,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out,
    output logic rdy_out
);
    logic [1:0] alive_pipe;
    logic       q_reg;
    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) alive_pipe <= 2'b00;
        else        alive_pipe <= {alive_pipe[0], 1'b1};
    end
    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) q_reg <= 1'b0;
        else        q_reg <= d_in;
    end
    assign q_out   = q_reg;
    assign rdy_out = alive_pipe[1];
endmodule
"#;
    let sdc = "create_clock -name clk -period 10.0 [get_ports clk]\n\
               set_input_delay -clock clk 1.0 [get_ports d_in]\n\
               set_output_delay -clock clk 1.0 [get_ports {q_out rdy_out}]\n";
    let (plan, _) = run_inline_structural("rst_release_flag", sv, sdc, RunProfile::Benchmark);
    assert!(
        !plan.rdc_findings.iter().any(|f| f.code == "RDC-002"),
        "data-path reset-release flag (not driving ARST) must not emit RDC-002: {:?}",
        plan.rdc_findings
    );
}

#[test]
fn reset_gated_unreset_fifo_mem_does_not_emit_rdc_001() {
    let sv = r#"
module unreset_fifo_mem_ok (
    input  logic       clk,
    input  logic       rst_n,
    input  logic       wr_en,
    input  logic [7:0] d_in,
    input  logic [1:0] rd_idx,
    output logic [7:0] rd_data
);
    logic [7:0] src_q;
    logic [1:0] wptr_q;
    logic [7:0] mem [0:3];
    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            src_q  <= 8'd0;
            wptr_q <= 2'd0;
        end else begin
            src_q <= d_in;
            if (wr_en) begin
                mem[wptr_q] <= src_q;
                wptr_q      <= wptr_q + 2'd1;
            end
        end
    end
    assign rd_data = mem[rd_idx];
endmodule
"#;
    let sdc = "create_clock -name clk -period 10.0 [get_ports clk]\n\
               set_input_delay -clock clk 1.0 [get_ports {wr_en d_in* rd_idx*}]\n\
               set_output_delay -clock clk 1.0 [get_ports rd_data*]\n";
    let (plan, _) = run_inline_structural("unreset_fifo_mem_ok", sv, sdc, RunProfile::Benchmark);
    assert!(
        !plan.rdc_findings.iter().any(|f| f.code == "RDC-001"),
        "reset-gated unreset FIFO mem array must not emit RDC-001: {:?}",
        plan.rdc_findings
    );
}

#[test]
fn nested_if_with_sync_clear_qualifies_async_fifo_payload_after_opt_dff() {
    let sv = r#"
module nested_fifo_stat_cnt (
    input  logic       wclk,
    input  logic       wrst_n,
    input  logic       wpush,
    input  logic       wovf,
    input  logic       rclk,
    input  logic       rrst_n,
    input  logic       stat_clr,
    output logic [7:0] ovf_cnt
);
    logic [1:0] wbin, wgray, rbin, rgray;
    logic [1:0] wgray_s1, wgray_s2, rgray_s1, rgray_s2;
    logic       mem [0:1];
    wire        wfull  = (wgray == ~rgray_s2);
    wire        rvalid = (rgray != wgray_s2);
    wire        rdata  = mem[rbin[0]];

    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) begin
            wbin <= 2'd0; wgray <= 2'd0; rgray_s1 <= 2'd0; rgray_s2 <= 2'd0;
        end else begin
            rgray_s1 <= rgray;
            rgray_s2 <= rgray_s1;
            if (wpush && !wfull) begin
                mem[wbin[0]] <= wovf;
                wbin  <= wbin + 2'd1;
                wgray <= (wbin + 2'd1) ^ ((wbin + 2'd1) >> 1);
            end
        end
    end

    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) begin
            rbin <= 2'd0; rgray <= 2'd0; wgray_s1 <= 2'd0; wgray_s2 <= 2'd0;
            ovf_cnt <= 8'd0;
        end else begin
            wgray_s1 <= wgray;
            wgray_s2 <= wgray_s1;
            if (rvalid) begin
                rbin  <= rbin + 2'd1;
                rgray <= (rbin + 2'd1) ^ ((rbin + 2'd1) >> 1);
            end
            if (stat_clr) begin
                ovf_cnt <= 8'd0;
            end else if (rvalid) begin
                if (rdata && (ovf_cnt != 8'hff))
                    ovf_cnt <= ovf_cnt + 8'd1;
            end
        end
    end
endmodule
"#;
    let sdc = "create_clock -name wclk -period 10.0 [get_ports wclk]\n\
               create_clock -name rclk -period 13.0 [get_ports rclk]\n\
               set_clock_groups -asynchronous -group {wclk} -group {rclk}\n\
               set_input_delay -clock wclk 1.0 [get_ports {wpush wovf}]\n\
               set_input_delay -clock rclk 1.0 [get_ports stat_clr]\n\
               set_output_delay -clock rclk 1.0 [get_ports ovf_cnt*]\n";
    let (plan, _) = run_inline_structural("nested_fifo_stat_cnt", sv, sdc, RunProfile::Benchmark);
    assert!(
        !plan.hard_violations.iter().any(|f| f.code == "CDC-001"),
        "nested-if async FIFO payload with sync clear must qualify as CDC-007, not CDC-001: {:?}",
        plan.hard_violations
    );
    assert!(
        !plan.payload_crossings.is_empty(),
        "expected qualified async FIFO payload crossing"
    );
}

#[test]
fn packed_shift_register_synchronizer_with_combinational_input_emits_cdc_003() {
    let sv = r#"
module packed_comb_before_sync (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic in_0,
    input  logic in_1,
    output logic dst_q
);
    logic src_0, src_1;
    logic [1:0] sync_pipe;

    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            src_0 <= 1'b0;
            src_1 <= 1'b0;
        end else begin
            src_0 <= in_0;
            src_1 <= in_1;
        end
    end

    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) sync_pipe <= 2'b00;
        else        sync_pipe <= {sync_pipe[0], src_0 & src_1};
    end

    assign dst_q = sync_pipe[1];
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n in_0 in_1}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports dst_q]\n";
    let (plan, rep) =
        run_inline_structural("packed_comb_before_sync", sv, sdc, RunProfile::Benchmark);
    assert_eq!(rep.verdict, Verdict::Fail);
    assert!(
        plan.hard_violations.iter().any(|f| f.code == "CDC-003"),
        "expected CDC-003 on packed shift synchronizer with combinational stage-1 input, got {:?}",
        plan.hard_violations
    );
}

#[test]
fn run_lint_on_netlist_rejects_invalid_structural_thresholds() {
    use cdc_verifier::pipeline::run::{
        load_or_elaborate, run_lint_on_netlist, structural_options, LintRequest,
    };

    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("one_ff.sv");
    std::fs::write(
        &sv_path,
        "module one_ff (\n\
             input  logic clk_a,\n\
             input  logic clk_b,\n\
             input  logic d_in,\n\
             output logic q_out\n\
         );\n\
             logic src_q;\n\
             always_ff @(posedge clk_a) src_q <= d_in;\n\
             always_ff @(posedge clk_b) q_out <= src_q;\n\
         endmodule\n",
    )
    .unwrap();
    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports d_in]\n\
         set_output_delay -clock clk_b 1.0 [get_ports q_out]\n",
    )
    .unwrap();
    let base_req = LintRequest {
        top: Some("one_ff".into()),
        rtl_files: vec![sv_path],
        sdc: Some(sdc),
        ..LintRequest::default()
    };
    let (nl, _, _, _) = load_or_elaborate(&base_req).unwrap();

    for (min_sync_stages, raw_multibit_limit, expected_err) in [
        (Some(1), None, "min_sync_stages must be >= 2"),
        (Some(0), None, "min_sync_stages must be >= 2"),
        (None, Some(1), "raw_multibit_limit must be >= 2"),
    ] {
        let bad_req = LintRequest {
            min_sync_stages,
            raw_multibit_limit,
            ..base_req.clone()
        };
        assert!(structural_options(&bad_req).is_err_and(|e| e.contains(expected_err)));
        assert!(
            run_lint_on_netlist(&nl, &bad_req, None, None).is_err_and(|e| e.contains(expected_err))
        );
    }
}

#[test]
fn structural_analysis_never_certifies_single_flop_crossing() {
    use cdc_verifier::pipeline::run::{load_or_elaborate, LintRequest};
    use cdc_verifier::setup::census::{run_setup, SetupOptions};
    use cdc_verifier::structural::classifier::run_structural_analysis;
    use cdc_verifier::structural::sync_detect::{detect_synchronizers, StructuralOptions};

    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("one_ff_clamp.sv");
    std::fs::write(
        &sv_path,
        "module one_ff_clamp (\n\
             input  logic clk_a,\n\
             input  logic clk_b,\n\
             input  logic d_in,\n\
             output logic q_out\n\
         );\n\
             logic src_q;\n\
             always_ff @(posedge clk_a) src_q <= d_in;\n\
             always_ff @(posedge clk_b) q_out <= src_q;\n\
         endmodule\n",
    )
    .unwrap();
    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports d_in]\n\
         set_output_delay -clock clk_b 1.0 [get_ports q_out]\n",
    )
    .unwrap();
    let (nl, _, _, _) = load_or_elaborate(&LintRequest {
        top: Some("one_ff_clamp".into()),
        rtl_files: vec![sv_path],
        sdc: Some(sdc.clone()),
        ..LintRequest::default()
    })
    .unwrap();
    let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
    let low_opts = StructuralOptions {
        min_sync_stages: 1,
        ..StructuralOptions::default()
    };
    let syncs = detect_synchronizers(&nl, &setup, &low_opts);
    assert!(syncs.sync_chains.is_empty());
    assert!(syncs.hard_violations.iter().any(|f| f.code == "CDC-001"));
    let plan = run_structural_analysis(&nl, &setup, &low_opts);
    assert!(plan.sync_chains.is_empty());
    assert!(plan.hard_violations.iter().any(|f| f.code == "CDC-001"));
}

fn reset_buffer_netlist(cyclic: bool) -> cdc_verifier::ir::netlist::Netlist {
    use cdc_verifier::ir::netlist::Netlist;
    use serde_json::json;

    // Bit IDs: 2=clk, 3=rst_n, 4=d_in, 5=q_out, 6..=25 = 20-stage buffer/even-inverter chain.
    let mut cells = serde_json::Map::new();
    for idx in 0..20usize {
        let in_bit = if idx == 0 {
            if cyclic {
                25
            } else {
                3
            }
        } else {
            5 + idx
        };
        let out_bit = 6 + idx;
        let cell_type = if idx % 2 == 0 { "$pos" } else { "$not" };
        cells.insert(
            format!("u_rst_buf_{idx}"),
            json!({
                "type": cell_type,
                "parameters": { "A_SIGNED": "0", "A_WIDTH": "1", "Y_WIDTH": "1" },
                "attributes": {},
                "port_directions": { "A": "input", "Y": "output" },
                "connections": { "A": [in_bit], "Y": [out_bit] }
            }),
        );
    }
    cells.insert(
        "u_ff".into(),
        json!({
            "type": "$adff",
            "parameters": {
                "ARST_POLARITY": "0",
                "ARST_VALUE": "0",
                "CLK_POLARITY": "1",
                "WIDTH": "1"
            },
            "attributes": {},
            "port_directions": { "ARST": "input", "CLK": "input", "D": "input", "Q": "output" },
            "connections": { "ARST": [25], "CLK": [2], "D": [4], "Q": [5] }
        }),
    );
    let doc = json!({
        "modules": {
            "deep_rst_buf_top": {
                "attributes": { "top": "1" },
                "ports": {
                    "clk":   { "direction": "input",  "bits": [2] },
                    "rst_n": { "direction": "input",  "bits": [3] },
                    "d_in":  { "direction": "input",  "bits": [4] },
                    "q_out": { "direction": "output", "bits": [5] }
                },
                "cells": cells,
                "netnames": {
                    "clk":   { "bits": [2] },
                    "rst_n": { "bits": [3] },
                    "d_in":  { "bits": [4] },
                    "q_out": { "bits": [5] }
                }
            }
        }
    });
    Netlist::from_yosys_json_str(&doc.to_string(), "inline", Some("deep_rst_buf_top")).unwrap()
}

#[test]
fn pre_elaborated_deep_reset_buffer_chain_traces_cleanly_and_reports_incomplete_limits() {
    use cdc_verifier::pipeline::verdict::{synthesize_full_report, VerdictOptions};
    use cdc_verifier::setup::census::{run_setup, SetupOptions};
    use cdc_verifier::structural::classifier::run_structural_analysis;
    use cdc_verifier::structural::sync_detect::StructuralOptions;

    let profile = RunProfile::Benchmark;
    let sdc = SdcConstraints::parse(
        "create_clock -name clk -period 10.0 [get_ports clk]\n\
         set_input_delay -clock clk 1.0 [get_ports {rst_n d_in}]\n\
         set_output_delay -clock clk 1.0 [get_ports q_out]\n",
    )
    .unwrap();

    for (label, max_cone_depth, cyclic, want_truncated, want_verdict) in [
        (
            "twenty_buffers_full_budget",
            512usize,
            false,
            false,
            Verdict::Pass,
        ),
        (
            "twenty_buffers_capped_at_ten",
            10usize,
            false,
            true,
            Verdict::Inconclusive,
        ),
        (
            "buffer_ring_cycle",
            512usize,
            true,
            true,
            Verdict::Inconclusive,
        ),
    ] {
        let nl = reset_buffer_netlist(cyclic);
        let setup = run_setup(
            &nl,
            None,
            Some(&sdc),
            SetupOptions {
                profile,
                ..SetupOptions::default()
            },
        );
        let plan = run_structural_analysis(
            &nl,
            &setup,
            &StructuralOptions {
                profile,
                max_cone_depth,
                ..StructuralOptions::default()
            },
        );
        assert!(
            !plan.rdc_findings.iter().any(|f| f.code == "RDC-003"),
            "{label}: transparent reset buffers must never emit RDC-003: {:?}",
            plan.rdc_findings
        );
        assert_eq!(plan.truncated_cones > 0, want_truncated, "{label}");
        let rep = synthesize_full_report(
            &setup.summary,
            &plan,
            None,
            None,
            None,
            None,
            VerdictOptions {
                profile,
                strict: false,
                report_reconvergence: true,
            },
        );
        assert_eq!(rep.verdict, want_verdict, "{label}: {:?}", rep.findings);
    }
}

fn write_param_sync_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("param_sync.sv");
    std::fs::write(
        &sv_path,
        r#"
module param_sync #(
    parameter int SYNC_STAGES = 1
) (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out
);
    logic src_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) src_q <= 1'b0;
        else        src_q <= d_in;

    generate
        if (SYNC_STAGES < 2) begin : g_one
            always_ff @(posedge clk_b or negedge rst_n)
                if (!rst_n) q_out <= 1'b0;
                else        q_out <= src_q;
        end else begin : g_two
            logic s1;
            always_ff @(posedge clk_b or negedge rst_n) begin
                if (!rst_n) begin
                    s1    <= 1'b0;
                    q_out <= 1'b0;
                end else begin
                    s1    <= src_q;
                    q_out <= s1;
                end
            end
        end
    endgenerate
endmodule
"#,
    )
    .unwrap();
    let cfg_path = tmp.path().join("param_sync.cdc.json");
    std::fs::write(
        &cfg_path,
        r#"{
  "schema_version": "0.1",
  "top_module": "param_sync",
  "mode": "multi_clock_cdc",
  "parameters": { "SYNC_STAGES": 2 },
  "clocks": [
    { "port": "clk_a", "domain_prefix": "A" },
    { "port": "clk_b", "domain_prefix": "B" }
  ],
  "resets": [
    { "port": "rst_n", "active_low": true, "sync_release": false }
  ],
  "port_domain_rules": [
    { "port_prefix": "d_in", "domain_prefix": "A", "lanes": 1 },
    { "port_prefix": "q_out", "domain_prefix": "B", "lanes": 1 }
  ]
}"#,
    )
    .unwrap();
    (tmp, sv_path, cfg_path)
}

#[test]
fn config_non_default_parameter_drives_pre_elaborated_netlist_fixture() {
    use assert_cmd::Command;
    use cdc_verifier::pipeline::run::load_or_elaborate;

    let (tmp, sv_path, cfg_path) = write_param_sync_fixture();
    let cfg = CdcConfig::load(&cfg_path).unwrap();
    let nl_path = tmp.path().join("param_sync.json");
    load_or_elaborate(&LintRequest {
        rtl_files: vec![sv_path],
        config: Some(cfg),
        keep_json: Some(nl_path.clone()),
        ..LintRequest::default()
    })
    .unwrap();

    Command::cargo_bin("cdc-verify")
        .unwrap()
        .args([
            "analyze",
            "--netlist",
            nl_path.to_str().unwrap(),
            "--config",
            cfg_path.to_str().unwrap(),
            "--profile",
            "benchmark",
        ])
        .assert()
        .success();
}

#[test]
fn cli_param_override_takes_precedence_over_config_parameter() {
    use assert_cmd::Command;

    let (_tmp, sv_path, cfg_path) = write_param_sync_fixture();
    Command::cargo_bin("cdc-verify")
        .unwrap()
        .args([
            "lint",
            "--config",
            cfg_path.to_str().unwrap(),
            "--profile",
            "benchmark",
            "-G",
            "SYNC_STAGES=1",
            sv_path.to_str().unwrap(),
        ])
        .assert()
        .code(1);
}

#[test]
fn pulse_toggle_classification_requires_delayed_tail_feeding_same_xor() {
    use cdc_verifier::model::SyncScheme;

    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_in}]\n\
               set_input_delay -clock clk_b 1.0 [get_ports local_b]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {q_reg xor_out}]\n";

    let template = r#"
module __TOP__ (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    input  logic local_b,
    output logic q_reg,
    output logic xor_out
);
    logic src_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) src_q <= 1'b0;
        else        src_q <= d_in;

    logic s1, s2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            s1    <= 1'b0;
            s2    <= 1'b0;
            q_reg <= 1'b0;
        end else begin
            s1    <= src_q;
            s2    <= s1;
            q_reg <= s2;
        end
    end
    assign xor_out = s2 ^ __RHS__;
endmodule
"#;
    for (top, rhs, want_scheme) in [
        ("unrelated_xor_sync", "local_b", SyncScheme::FlopChain),
        ("real_pulse_xor_sync", "q_reg", SyncScheme::PulseToggle),
    ] {
        let sv = template.replace("__TOP__", top).replace("__RHS__", rhs);
        let (plan, _) = run_inline_structural(top, &sv, sdc, RunProfile::Engineer);
        assert_eq!(plan.sync_chains.len(), 1, "{top}");
        assert_eq!(plan.sync_chains[0].scheme, want_scheme, "{top}");
    }
}

#[test]
fn uncontracted_free_running_counter_output_emits_cdc_011_when_other_outputs_contracted() {
    let sv = r#"
module counter_out_missing_contract (
    input  logic       clk_a,
    input  logic       rst_n,
    input  logic       d_in,
    output logic       q_contracted,
    output logic [3:0] cnt_uncontracted
);
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            q_contracted     <= 1'b0;
            cnt_uncontracted <= 4'd0;
        end else begin
            q_contracted     <= d_in;
            cnt_uncontracted <= cnt_uncontracted + 4'd1;
        end
    end
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_in}]\n\
               set_output_delay -clock clk_a 1.0 [get_ports q_contracted]\n";
    let (plan, rep) = run_inline_structural(
        "counter_out_missing_contract",
        sv,
        sdc,
        RunProfile::Benchmark,
    );
    assert_eq!(rep.verdict, Verdict::Fail, "{:?}", rep.findings);
    assert!(
        plan.hard_violations
            .iter()
            .any(|f| f.code == "CDC-011" && f.sink == "cnt_uncontracted"),
        "free-running data counter without declared or observed clock use must emit CDC-011: {:?}",
        plan.hard_violations
    );
}

#[test]
fn nonzero_offset_and_ascending_vector_ports_report_hdl_indices_in_diagnostics() {
    let sv = r#"
module offset_port_diag (
    input  logic         clk_a,
    input  logic         clk_b,
    input  logic [9:8]   clk_ext,
    (* reset_polarity = "high" *)
    input  logic [11:10] rst_ext_n,
    input  logic [15:8]  data_in,
    input  logic [4:7]   asc_in,
    output logic         q_dir,
    output logic         q_comb,
    output logic         q_asc,
    output logic         q_ext_clk,
    output logic [2:3]   reconv_out
);
    always_ff @(posedge clk_b or negedge rst_ext_n[10]) begin
        if (!rst_ext_n[10]) begin
            q_dir  <= 1'b0;
            q_comb <= 1'b0;
            q_asc  <= 1'b0;
        end else begin
            q_dir  <= data_in[8];
            q_comb <= data_in[9] ^ data_in[15];
            q_asc  <= asc_in[4];
        end
    end
    always_ff @(posedge clk_ext[8]) q_ext_clk <= 1'b0;

    logic s0_s1, s0_s2, s1_s1, s1_s2;
    always_ff @(posedge clk_b) begin
        s0_s1 <= data_in[10];
        s0_s2 <= s0_s1;
        s1_s1 <= data_in[11];
        s1_s2 <= s1_s1;
    end
    assign reconv_out[2] = s0_s2 ^ s1_s2;
    assign reconv_out[3] = 1'b0;
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_ext_n* data_in* asc_in*}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {q_dir q_comb q_asc reconv_out*}]\n";
    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("offset_port_diag.sv");
    fs::write(&sv_path, sv).unwrap();
    let out = run_lint(
        &LintRequest {
            top: Some("offset_port_diag".into()),
            rtl_files: vec![sv_path],
            sdc: Some(SdcConstraints::parse(sdc).unwrap()),
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    for code in ["SETUP-001", "SETUP-002"] {
        assert!(
            out.setup
                .summary
                .findings
                .iter()
                .any(|f| f.code == code && f.detail.contains("clk_ext[8]")),
            "expected `{code}` to report HDL index `clk_ext[8]`: {:?}",
            out.setup.summary.findings
        );
    }
    assert!(
        out.setup
            .summary
            .flops_by_reset
            .contains_key("async:rst_ext_n[10]"),
        "expected reset census key `async:rst_ext_n[10]`: {:?}",
        out.setup.summary.flops_by_reset
    );
    assert!(
        out.plan
            .rdc_findings
            .iter()
            .any(|f| f.code == "RDC-004" && f.source.as_deref() == Some("rst_ext_n[10]")),
        "expected HDL index `rst_ext_n[10]`: {:?}",
        out.plan.rdc_findings
    );
    for want_src in ["data_in[8]", "asc_in[4]"] {
        assert!(
            out.plan
                .hard_violations
                .iter()
                .any(|f| f.code == "CDC-001" && f.source.as_deref() == Some(want_src)),
            "expected HDL index `{want_src}`: {:?}",
            out.plan.hard_violations
        );
    }
    assert!(
        out.plan.hard_violations.iter().any(|f| {
            f.code == "CDC-001"
                && f.source.as_deref() == Some("data_in")
                && (f.detail.contains("`data_in[9]`") || f.detail.contains("`data_in[15]`"))
        }),
        "expected HDL index `data_in[9]` or `data_in[15]` in detail: {:?}",
        out.plan.hard_violations
    );
    assert!(
        out.plan
            .reconvergences
            .iter()
            .any(|r| r.sink == "reconv_out[2]"),
        "expected ascending output port HDL index `reconv_out[2]`: {:?}",
        out.plan.reconvergences
    );
}

#[test]
fn clock_as_data_through_combinational_logic_and_opposite_polarity_clock_mux_emit_cdc_008() {
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {sel_in d_in}]\n";
    let cases = [
        (
            "cad_direct",
            "always_ff @(posedge clk_b) q_out <= clk_a;",
            true,
        ),
        (
            "cad_inverted",
            "wire clk_inv; (* keep *) assign clk_inv = ~clk_a; always_ff @(posedge clk_b) q_out <= clk_inv;",
            true,
        ),
        (
            "cad_xor_combo",
            "always_ff @(posedge clk_b) q_out <= clk_a ^ d_in;",
            true,
        ),
        (
            "mux_opposite_polarity_same_root",
            "logic sel_q; always_ff @(posedge clk_a) sel_q <= sel_in;\n\
             wire clk_m = sel_q ? ~clk_a : clk_a;\n\
             always_ff @(posedge clk_m) q_out <= d_in;",
            true,
        ),
        (
            "mux_identical_polarity_same_root",
            "logic sel_q; always_ff @(posedge clk_a) sel_q <= sel_in;\n\
             wire clk_buf; (* keep *) assign clk_buf = ~(~clk_a);\n\
             wire clk_m = sel_q ? clk_buf : clk_a;\n\
             always_ff @(posedge clk_m) q_out <= d_in;",
            false,
        ),
    ];
    for (top, body, expect_cdc008) in cases {
        let sv = format!(
            "module {top}(\n\
                 input logic clk_a,\n\
                 input logic clk_b,\n\
                 input logic sel_in,\n\
                 input logic d_in,\n\
                 output logic q_out\n\
             );\n\
             {body}\n\
             endmodule\n"
        );
        let (plan, _) = run_inline_structural(top, &sv, sdc, RunProfile::Benchmark);
        let has_cdc008 = plan.hard_violations.iter().any(|f| f.code == "CDC-008");
        assert_eq!(
            has_cdc008, expect_cdc008,
            "{top}: expected CDC-008={expect_cdc008}, got {:?}",
            plan.hard_violations
        );
    }
}

#[test]
fn exported_unclassified_crossings_receive_distinct_nonempty_ids() {
    let sv = r#"
module two_unclassified_ctrl (
    input  logic clk_a,
    input  logic clk_b,
    input  logic en0_a,
    input  logic en1_a,
    input  logic d0_b,
    input  logic d1_b,
    output logic q0_b,
    output logic q1_b
);
    logic en0_q, en1_q;
    always_ff @(posedge clk_a) begin
        en0_q <= en0_a;
        en1_q <= en1_a;
    end
    always_ff @(posedge clk_b) begin
        if (en0_q) q0_b <= d0_b;
        if (en1_q) q1_b <= d1_b;
    end
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {en0_a en1_a}]\n\
               set_input_delay -clock clk_b 1.0 [get_ports {d0_b d1_b}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {q0_b q1_b}]\n";
    let (plan, _) = run_inline_structural("two_unclassified_ctrl", sv, sdc, RunProfile::Engineer);
    assert_eq!(
        plan.unclassified_crossings.len(),
        2,
        "{:?}",
        plan.unclassified_crossings
    );
    let id0 = &plan.unclassified_crossings[0].crossing_id;
    let id1 = &plan.unclassified_crossings[1].crossing_id;
    assert!(
        !id0.is_empty() && !id1.is_empty() && id0 != id1,
        "{id0} vs {id1}"
    );
}

#[test]
fn disabled_cdc_static_and_async_reg_attributes_do_not_exempt_or_reclassify_crossing() {
    use cdc_verifier::ir::netlist::{attr_value_is_enabled, Netlist};
    use cdc_verifier::setup::census::{run_setup, SetupOptions};

    for (raw, want) in [
        ("", false),
        (" ", false),
        ("0", false),
        ("0 ", false),
        ("00000000000000000000000000000000", false),
        ("false", false),
        ("FALSE", false),
        ("no", false),
        ("OFF", false),
        ("1", true),
        ("1 ", true),
        ("true", true),
        ("level_2ff", true),
        (
            "00000000000000000000000000000000000000000000000100000000000000000000000000000000",
            true,
        ),
    ] {
        assert_eq!(attr_value_is_enabled(raw), want, "raw={raw:?}");
    }

    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports d_in]\n";
    for (top, src_attr, dst_attr, want_code) in [
        ("static_zero", "(* cdc_static = 0 *)", "", Some("CDC-001")),
        (
            "static_str_zero",
            "(* cdc_static = \"0\" *)",
            "",
            Some("CDC-001"),
        ),
        (
            "static_false",
            "(* cdc_static = \"FALSE\" *)",
            "(* ASYNC_REG = \"FALSE\" *)",
            Some("CDC-001"),
        ),
        ("static_one", "(* cdc_static = 1 *)", "", None),
    ] {
        let sv = format!(
            "module {top}(\n\
                 input logic clk_a,\n\
                 input logic clk_b,\n\
                 input logic d_in,\n\
                 output logic q_out\n\
             );\n\
                 {src_attr} logic src_q;\n\
                 {dst_attr} logic dst_q;\n\
                 always_ff @(posedge clk_a) src_q <= d_in;\n\
                 always_ff @(posedge clk_b) dst_q <= src_q;\n\
                 assign q_out = dst_q;\n\
             endmodule\n"
        );
        let (plan, _) = run_inline_structural(top, &sv, sdc, RunProfile::Engineer);
        let got = plan
            .hard_violations
            .iter()
            .find(|f| f.sink == "dst_q")
            .map(|f| f.code.as_str());
        assert_eq!(got, want_code, "{top}: {:?}", plan.hard_violations);
    }

    let sdc_parsed = SdcConstraints::parse(sdc).unwrap();
    for (cell_attr_val, want_cdc001) in [
        ("00000000000000000000000000000000", true),
        ("FALSE", true),
        ("00000000000000000000000000000001", false),
    ] {
        let raw_json = serde_json::json!({
            "modules": {
                "cell_attr_top": {
                    "attributes": { "top": "1" },
                    "ports": {
                        "clk_a": { "direction": "input", "bits": [2] },
                        "clk_b": { "direction": "input", "bits": [3] },
                        "d_in":  { "direction": "input", "bits": [4] },
                        "q_out": { "direction": "output", "bits": [6] }
                    },
                    "cells": {
                        "u_src": {
                            "type": "$dff",
                            "parameters": { "CLK_POLARITY": "1", "WIDTH": "1" },
                            "attributes": { "cdc_static": cell_attr_val },
                            "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
                            "connections": { "CLK": [2], "D": [4], "Q": [5] }
                        },
                        "u_dst": {
                            "type": "$dff",
                            "parameters": { "CLK_POLARITY": "1", "WIDTH": "1" },
                            "attributes": { "cdc_sync": "FALSE" },
                            "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
                            "connections": { "CLK": [3], "D": [5], "Q": [6] }
                        }
                    },
                    "netnames": {}
                }
            }
        });
        let nl =
            Netlist::from_yosys_json_str(&raw_json.to_string(), "inline", Some("cell_attr_top"))
                .unwrap();
        let setup = run_setup(&nl, None, Some(&sdc_parsed), SetupOptions::default());
        let plan = run_structural_analysis(&nl, &setup, &StructuralOptions::default());
        assert_eq!(
            plan.hard_violations.iter().any(|f| f.code == "CDC-001"),
            want_cdc001,
            "cell_attr_val={cell_attr_val}: {:?}",
            plan.hard_violations
        );
    }
}

#[test]
fn johnson_self_toggle_and_delayed_shadow_gray_counters_pass_without_cdc_004() {
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n step_en}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {out_j* out_t* out_s*}]\n";
    let sv = r#"
module gray_variants_top (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       step_en,
    output logic [3:0] out_j,
    output logic [2:0] out_t,
    output logic [2:0] out_s
);
    // 1. 4-bit Johnson counter
    logic [3:0] johnson_q, j_s1, j_s2;
    // 2. 3-bit per-bit self-toggle Gray counter
    logic [2:0] tog_q, t_s1, t_s2;
    // 3. Delayed shadow copy of a standard Gray counter
    logic [2:0] bin_q, gray_q, shadow_q, s_s1, s_s2;
    wire  [2:0] bin_n = bin_q + 3'd1;

    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            johnson_q <= 4'd0;
            tog_q     <= 3'd0;
            bin_q     <= 3'd0;
            gray_q    <= 3'd0;
            shadow_q  <= 3'd0;
        end else begin
            if (step_en) begin
                johnson_q <= {johnson_q[2:0], ~johnson_q[3]};
                tog_q[0]  <= ~tog_q[0];
                if (tog_q[0])               tog_q[1] <= ~tog_q[1];
                if (tog_q[1] && !tog_q[0])  tog_q[2] <= ~tog_q[2];
                bin_q     <= bin_n;
                gray_q    <= bin_n ^ (bin_n >> 1);
            end
            shadow_q <= gray_q;
        end
    end

    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            j_s1 <= 4'd0; j_s2 <= 4'd0;
            t_s1 <= 3'd0; t_s2 <= 3'd0;
            s_s1 <= 3'd0; s_s2 <= 3'd0;
        end else begin
            j_s1 <= johnson_q; j_s2 <= j_s1;
            t_s1 <= tog_q;     t_s2 <= t_s1;
            s_s1 <= shadow_q;  s_s2 <= s_s1;
        end
    end

    assign out_j = j_s2;
    assign out_t = t_s2;
    assign out_s = s_s2;
endmodule
"#;
    let (plan, _) = run_inline_structural("gray_variants_top", sv, sdc, RunProfile::Benchmark);
    assert!(
        !plan.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "Johnson, self-toggle, and delayed-shadow Gray buses must not emit CDC-004: {:?}",
        plan.hard_violations
    );
    assert_eq!(plan.sync_buses.len(), 3, "{:?}", plan.sync_buses);
    assert!(plan.sync_buses.iter().all(|b| b.structural_gray_hint));
}

#[test]
fn native_sync_release_reset_port_does_not_emit_rdc_002_unsynced_group() {
    let sv = r#"
module native_sync_rst_ok (
    input  logic clk,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out
);
    logic [1:0] internal_rst_sync;
    logic       q_a, q_b;
    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) internal_rst_sync <= 2'b00;
        else        internal_rst_sync <= {internal_rst_sync[0], 1'b1};
    end
    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) q_a <= 1'b0;
        else        q_a <= d_in;
    end
    always_ff @(posedge clk or negedge internal_rst_sync[1]) begin
        if (!internal_rst_sync[1]) q_b <= 1'b0;
        else                       q_b <= q_a;
    end
    assign q_out = q_b;
endmodule
"#;
    let cfg_json = r#"{
        "schema_version": "0.1",
        "top_module": "native_sync_rst_ok",
        "mode": "multi_clock_cdc",
        "clocks": [
            {"port": "clk", "width": 1, "domain_prefix": "CLK", "edge": "posedge"}
        ],
        "resets": [
            {"port": "rst_n", "width": 1, "domain_prefix": "CLK", "active_low": true, "sync_release": true}
        ],
        "port_domain_rules": [
            {"port_prefix": "d_in", "domain_prefix": "CLK", "lanes": 1},
            {"port_prefix": "q_out", "domain_prefix": "CLK", "lanes": 1}
        ]
    }"#;
    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("native_sync_rst_ok.sv");
    fs::write(&sv_path, sv).unwrap();
    let cfg: CdcConfig = serde_json::from_str(cfg_json).unwrap();
    let out = run_lint(
        &LintRequest {
            top: Some("native_sync_rst_ok".into()),
            rtl_files: vec![sv_path],
            config: Some(cfg),
            profile: RunProfile::Benchmark,
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    assert!(
        !out.plan.rdc_findings.iter().any(|f| f.code == "RDC-002"),
        "native sync_release=true reset port in its expected domain must not emit RDC-002: {:?}",
        out.plan.rdc_findings
    );
}

#[test]
fn enabled_same_domain_quasi_static_shadow_register_is_exempt() {
    let sv = r#"
module qstatic_shadow_test (
    input  logic       cfg_clk,
    input  logic       cfg_rst_n,
    input  logic       cfg_latch_en,
    input  logic [7:0] cfg_thresh,
    input  logic       data_clk,
    input  logic       data_rst_n,
    input  logic [7:0] data_in,
    output logic       hit_out
);
    logic [7:0] cfg_q, thresh_s1, thresh_s2;
    logic       hit_q;

    always_ff @(posedge cfg_clk or negedge cfg_rst_n) begin
        if (!cfg_rst_n)        cfg_q <= 8'd0;
        else if (cfg_latch_en) cfg_q <= cfg_thresh;
    end
    always_ff @(posedge data_clk or negedge data_rst_n) begin
        if (!data_rst_n) begin
            thresh_s1 <= 8'd0;
            thresh_s2 <= 8'd0;
            hit_q     <= 1'b0;
        end else begin
            thresh_s1 <= cfg_q;
            thresh_s2 <= thresh_s1;
            hit_q     <= (data_in >= thresh_s2);
        end
    end
    assign hit_out = hit_q;
endmodule
"#;
    let cfg_json = r#"{
        "schema_version": "0.1",
        "top_module": "qstatic_shadow_test",
        "mode": "multi_clock_cdc",
        "clocks": [
            {"port": "cfg_clk", "width": 1, "domain_prefix": "CFG_CLK", "edge": "posedge"},
            {"port": "data_clk", "width": 1, "domain_prefix": "DATA_CLK", "edge": "posedge"}
        ],
        "resets": [
            {"port": "cfg_rst_n", "width": 1, "domain_prefix": "CFG_CLK", "active_low": true, "sync_release": true},
            {"port": "data_rst_n", "width": 1, "domain_prefix": "DATA_CLK", "active_low": true, "sync_release": true}
        ],
        "port_domain_rules": [
            {"port_prefix": "cfg_", "domain_prefix": "CFG_CLK", "lanes": 1},
            {"port_prefix": "data_in", "domain_prefix": "DATA_CLK", "lanes": 1},
            {"port_prefix": "hit_out", "domain_prefix": "DATA_CLK", "lanes": 1}
        ],
        "quasi_static_ports": ["cfg_thresh"]
    }"#;
    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("qstatic_shadow_test.sv");
    fs::write(&sv_path, sv).unwrap();
    let cfg: CdcConfig = serde_json::from_str(cfg_json).unwrap();
    let out = run_lint(
        &LintRequest {
            top: Some("qstatic_shadow_test".into()),
            rtl_files: vec![sv_path],
            config: Some(cfg),
            profile: RunProfile::Benchmark,
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    assert!(
        out.plan.hard_violations.is_empty(),
        "enabled same-domain shadow of quasi-static port must not emit CDC-004/CDC-001: {:?}",
        out.plan.hard_violations
    );
}

#[test]
fn qualified_sdff_and_sdffe_capture_classify_as_payload_not_cdc_001() {
    let sv = r#"
module qualified_sdff_mcp (
    input  logic       clk_a,
    input  logic       rst_a_n,
    input  logic       req_in,
    input  logic [7:0] data_in,
    input  logic       clk_b,
    input  logic       rst_b_n,
    input  logic       sel_b,
    output logic [7:0] out_sdff,
    output logic [7:0] out_sdffe
);
    logic       req_tog;
    logic [7:0] hold_data;
    logic       s1, s2, s3;
    wire        take_pulse = s2 ^ s3;

    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            req_tog   <= 1'b0;
            hold_data <= 8'd0;
        end else if (req_in) begin
            req_tog   <= ~req_tog;
            hold_data <= data_in;
        end
    end

    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            s1        <= 1'b0;
            s2        <= 1'b0;
            s3        <= 1'b0;
            out_sdff  <= 8'd0;
            out_sdffe <= 8'd0;
        end else begin
            s1 <= req_tog;
            s2 <= s1;
            s3 <= s2;
            // Synthesizes to $sdff: SRST = !take_pulse
            out_sdff <= take_pulse ? hold_data : 8'd0;
            // Synthesizes to $sdffe (SRST_OVER_CE=0): EN = take_pulse, SRST = !sel_b
            if (take_pulse)
                out_sdffe <= sel_b ? hold_data : 8'd0;
        end
    end
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {req_in data_in*}]\n\
               set_input_delay -clock clk_b 1.0 [get_ports sel_b]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {out_sdff* out_sdffe*}]\n";
    let (plan, _) = run_inline_structural("qualified_sdff_mcp", sv, sdc, RunProfile::Benchmark);
    assert!(
        plan.hard_violations.is_empty(),
        "qualified $sdff/$sdffe MCP capture must not emit CDC-001/CDC-002: {:?}",
        plan.hard_violations
    );
    assert!(
        plan.payload_crossings.len() >= 2,
        "expected both out_sdff and out_sdffe to classify as payload crossings: {:?}",
        plan.payload_crossings
    );
}

#[test]
fn disjunctive_or_and_ne_clean_masks_qualify_control_payload_and_catch_unmasked() {
    let sdc = "create_clock -name wclk -period 10.0 [get_ports wclk]\n\
               create_clock -name rclk -period 13.0 [get_ports rclk]\n\
               set_clock_groups -asynchronous -group {wclk} -group {rclk}\n\
               set_input_delay -clock wclk 1.0 [get_ports {wpush wprio*}]\n\
               set_input_delay -clock rclk 1.0 [get_ports {local_req local_prio*}]\n\
               set_output_delay -clock rclk 1.0 [get_ports win_out]\n";
    for (label, guard_expr, want_cdc001) in [
        ("masked_by_not_rvalid", "!rvalid || (local_prio >= rdata)", false),
        ("unmasked_by_local_only", "!local_req || (local_prio >= rdata)", true),
    ] {
        let sv = format!(
            r#"
module disj_mask_arb (
    input  logic       wclk,
    input  logic       wrst_n,
    input  logic       wpush,
    input  logic [3:0] wprio,
    input  logic       rclk,
    input  logic       rrst_n,
    input  logic       local_req,
    input  logic [3:0] local_prio,
    output logic       win_out
);
    logic [1:0] wbin, wgray, rbin, rgray;
    logic [1:0] wgray_s1, wgray_s2, rgray_s1, rgray_s2;
    logic [3:0] mem [0:1];
    wire        wfull  = (wgray == ~rgray_s2);
    wire        rvalid = (rgray != wgray_s2);
    wire  [3:0] rdata  = mem[rbin[0]];

    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) begin
            wbin <= 2'd0; wgray <= 2'd0; rgray_s1 <= 2'd0; rgray_s2 <= 2'd0;
        end else begin
            rgray_s1 <= rgray;
            rgray_s2 <= rgray_s1;
            if (wpush && !wfull) begin
                mem[wbin[0]] <= wprio;
                wbin  <= wbin + 2'd1;
                wgray <= (wbin + 2'd1) ^ ((wbin + 2'd1) >> 1);
            end
        end
    end

    wire local_wins = local_req && ({guard_expr});
    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) begin
            rbin <= 2'd0; rgray <= 2'd0; wgray_s1 <= 2'd0; wgray_s2 <= 2'd0;
            win_out <= 1'b0;
        end else begin
            wgray_s1 <= wgray;
            wgray_s2 <= wgray_s1;
            if (rvalid) begin
                rbin  <= rbin + 2'd1;
                rgray <= (rbin + 2'd1) ^ ((rbin + 2'd1) >> 1);
            end
            if (local_wins) win_out <= 1'b1;
            else            win_out <= 1'b0;
        end
    end
endmodule
"#
        );
        let (plan, _) = run_inline_structural("disj_mask_arb", &sv, sdc, RunProfile::Benchmark);
        assert_eq!(
            plan.hard_violations.iter().any(|f| f.code == "CDC-001"),
            want_cdc001,
            "{label}: expected CDC-001={want_cdc001}, got {:?}",
            plan.hard_violations
        );
    }
}

#[test]
fn packed_2d_gray_array_splits_into_gray_sync_buses() {
    let sv = r#"
module packed_2d_gray_test (
    input  logic       clk_a,
    input  logic       rst_a_n,
    input  logic [3:0] inc_a,
    input  logic       clk_b,
    input  logic       rst_b_n,
    output logic [3:0] evt_b
);
    logic [3:0][3:0] bin_a, gray_a;
    logic [3:0][3:0] gray_s1, gray_s2, seen_b;

    genvar k;
    generate
        for (k = 0; k < 4; k = k + 1) begin : g_lane
            wire [3:0] bin_next = bin_a[k] + 4'd1;
            wire [3:0] gray_next = (bin_next >> 1) ^ bin_next;
            always_ff @(posedge clk_a or negedge rst_a_n) begin
                if (!rst_a_n) begin
                    bin_a[k]  <= 4'd0;
                    gray_a[k] <= 4'd0;
                end else if (inc_a[k]) begin
                    bin_a[k]  <= bin_next;
                    gray_a[k] <= gray_next;
                end
            end
            always_ff @(posedge clk_b or negedge rst_b_n) begin
                if (!rst_b_n) begin
                    gray_s1[k] <= 4'd0;
                    gray_s2[k] <= 4'd0;
                    seen_b[k]  <= 4'd0;
                    evt_b[k]   <= 1'b0;
                end else begin
                    gray_s1[k] <= gray_a[k];
                    gray_s2[k] <= gray_s1[k];
                    seen_b[k]  <= gray_s2[k];
                    evt_b[k]   <= (gray_s2[k] != seen_b[k]);
                end
            end
        end
    endgenerate
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 13.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports inc_a*]\n\
               set_output_delay -clock clk_b 1.0 [get_ports evt_b*]\n";
    let (plan, _) = run_inline_structural("packed_2d_gray_test", sv, sdc, RunProfile::Benchmark);
    assert!(
        !plan.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "2D packed independent Gray array must not emit CDC-004: {:?}",
        plan.hard_violations
    );
    let gray_buses: Vec<_> = plan
        .sync_buses
        .iter()
        .filter(|b| b.structural_gray_hint && b.width == 4)
        .collect();
    assert_eq!(
        gray_buses.len(),
        4,
        "expected 4 independent 4-bit Gray SyncBuses, got {:?}",
        plan.sync_buses
    );
}

#[test]
fn packed_independent_1bit_flags_skip_cdc_004_while_correlated_vector_catches_it() {
    let sv_indep = r#"
module packed_indep_flags (
    input  logic clk_a,
    input  logic rst_a_n,
    input  logic trig0,
    input  logic trig1,
    input  logic clk_b,
    input  logic rst_b_n,
    output logic [1:0] flags_b
);
    logic c0, c1;
    logic [1:0] flags_a, flags_s1, flags_s2;

    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            c0 <= 1'b0;
            c1 <= 1'b0;
            flags_a <= 2'b00;
        end else begin
            c0 <= trig0;
            c1 <= trig1;
            flags_a[0] <= c0;
            flags_a[1] <= c1;
        end
    end

    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            flags_s1 <= 2'b00;
            flags_s2 <= 2'b00;
        end else begin
            flags_s1 <= flags_a;
            flags_s2 <= flags_s1;
        end
    end
    assign flags_b = flags_s2;
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 13.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {trig0 trig1}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports flags_b*]\n";
    let (plan_indep, _) =
        run_inline_structural("packed_indep_flags", sv_indep, sdc, RunProfile::Benchmark);
    assert!(
        !plan_indep.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "independent 1-bit flags packed in vector must not emit CDC-004: {:?}",
        plan_indep.hard_violations
    );

    // Correlated 2-bit binary counter in the exact same vector shape MUST still emit CDC-004.
    let sv_corr = r#"
module packed_corr_cnt (
    input  logic clk_a,
    input  logic rst_a_n,
    input  logic trig0,
    input  logic trig1,
    input  logic clk_b,
    input  logic rst_b_n,
    output logic [1:0] flags_b
);
    logic [1:0] flags_a, flags_s1, flags_s2;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) flags_a <= 2'b00;
        else if (trig0 | trig1) flags_a <= flags_a + 2'd1;
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            flags_s1 <= 2'b00;
            flags_s2 <= 2'b00;
        end else begin
            flags_s1 <= flags_a;
            flags_s2 <= flags_s1;
        end
    end
    assign flags_b = flags_s2;
endmodule
"#;
    let (plan_corr, _) =
        run_inline_structural("packed_corr_cnt", sv_corr, sdc, RunProfile::Benchmark);
    assert!(
        plan_corr.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "correlated 2-bit counter must still emit CDC-004: {:?}",
        plan_corr.hard_violations
    );
}

#[test]
fn one_bit_event_fifo_enabling_counter_resolves_storage_capacity() {
    let sv = r#"
module event_fifo_1b (
    input  logic clk_w,
    input  logic rst_w_n,
    input  logic push,
    input  logic ev_flag,
    input  logic clk_r,
    input  logic rst_r_n,
    output logic [7:0] flag_cnt
);
    logic       mem [0:3];
    logic [2:0] wbin, wgray, rbin, rgray;
    logic [2:0] wgray_s1, wgray_s2, rgray_s1, rgray_s2;
    wire        wfull  = (wgray == {~rgray_s2[2:1], rgray_s2[0]});
    wire        rempty = (rgray == wgray_s2);
    wire        rd_flag = mem[rbin[1:0]];

    always_ff @(posedge clk_w) begin
        if (push && !wfull) mem[wbin[1:0]] <= ev_flag;
    end
    always_ff @(posedge clk_w or negedge rst_w_n) begin
        if (!rst_w_n) begin
            wbin <= 3'd0; wgray <= 3'd0; rgray_s1 <= 3'd0; rgray_s2 <= 3'd0;
        end else begin
            rgray_s1 <= rgray;
            rgray_s2 <= rgray_s1;
            if (push && !wfull) begin
                wbin  <= wbin + 3'd1;
                wgray <= (wbin + 3'd1) ^ ((wbin + 3'd1) >> 1);
            end
        end
    end
    always_ff @(posedge clk_r or negedge rst_r_n) begin
        if (!rst_r_n) begin
            rbin <= 3'd0; rgray <= 3'd0; wgray_s1 <= 3'd0; wgray_s2 <= 3'd0;
            flag_cnt <= 8'd0;
        end else begin
            wgray_s1 <= wgray;
            wgray_s2 <= wgray_s1;
            if (!rempty) begin
                rbin  <= rbin + 3'd1;
                rgray <= (rbin + 3'd1) ^ ((rbin + 3'd1) >> 1);
                if (rd_flag) flag_cnt <= flag_cnt + 8'd1;
            end
        end
    end
endmodule
"#;
    let sdc = "create_clock -name clk_w -period 10.0 [get_ports clk_w]\n\
               create_clock -name clk_r -period 13.0 [get_ports clk_r]\n\
               set_clock_groups -asynchronous -group {clk_w} -group {clk_r}\n\
               set_input_delay -clock clk_w 1.0 [get_ports {push ev_flag}]\n\
               set_output_delay -clock clk_r 1.0 [get_ports flag_cnt*]\n";
    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("event_fifo_1b.sv");
    fs::write(&sv_path, sv).unwrap();
    let parsed_sdc = SdcConstraints::parse(sdc).unwrap();
    let lint_out = run_lint(
        &LintRequest {
            top: Some("event_fifo_1b".into()),
            rtl_files: vec![sv_path],
            sdc: Some(parsed_sdc),
            profile: RunProfile::Benchmark,
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    let obls = cdc_verifier::formal::obligations::generate_obligations(
        &lint_out.netlist,
        &lint_out.setup,
        &lint_out.plan,
        cdc_verifier::formal::obligations::ObligationOptions::default(),
    );
    let fifo_obls: Vec<_> = obls
        .iter()
        .filter(|o| o.kind == cdc_verifier::formal::ObligationKind::Fifo)
        .collect();
    assert_eq!(fifo_obls.len(), 1, "expected 1 OBL-FIFO, got {:?}", obls);
    match &fifo_obls[0].spec {
        cdc_verifier::formal::ObligationSpec::Fifo { max_occupancy, .. } => {
            assert_eq!(
                *max_occupancy,
                Some(4),
                "expected 1-bit event FIFO backing storage capacity Some(4)"
            );
        }
        other => panic!("unexpected spec: {other:?}"),
    }
}

#[test]
fn combined_reset_domain_unreset_fifo_mem_exempts_rdc_001_while_partial_reset_fails() {
    let good_sv = r#"
module combined_rst_fifo_mem (
    input  logic       clk,
    input  logic       rst_a_n,
    input  logic       rst_b_n,
    input  logic       wr_en,
    input  logic [7:0] d_in,
    input  logic [1:0] rd_idx,
    output logic [7:0] rd_data
);
    wire all_rst_n = rst_a_n & rst_b_n;
    logic r1, r2;
    always_ff @(posedge clk or negedge all_rst_n) begin
        if (!all_rst_n) begin
            r1 <= 1'b0;
            r2 <= 1'b0;
        end else begin
            r1 <= 1'b1;
            r2 <= r1;
        end
    end
    logic [7:0] src_q;
    logic [1:0] wptr_q;
    wire [31:0] cell_flat;
    always_ff @(posedge clk or negedge r2) begin
        if (!r2) begin
            src_q  <= 8'd0;
            wptr_q <= 2'd0;
        end else begin
            src_q <= d_in;
            if (wr_en) wptr_q <= wptr_q + 2'd1;
        end
    end
    genvar gi;
    generate
        for (gi = 0; gi < 4; gi = gi + 1) begin : g_cell
            logic [7:0] entry;
            always_ff @(posedge clk) begin
                if (wr_en && (wptr_q == gi[1:0])) entry <= src_q;
            end
            assign cell_flat[gi*8 +: 8] = entry;
        end
    endgenerate
    assign rd_data = cell_flat[rd_idx*8 +: 8];
endmodule
"#;
    let bad_sv = r#"
module partial_rst_fifo_mem (
    input  logic       clk,
    input  logic       rst_a_n,
    input  logic       rst_b_n,
    input  logic       wr_en,
    input  logic [7:0] d_in,
    input  logic [1:0] rd_idx,
    output logic [7:0] rd_data
);
    logic [7:0] src_q;
    logic [1:0] wptr_q;
    wire [31:0] cell_flat;
    always_ff @(posedge clk or negedge rst_b_n) begin
        if (!rst_b_n) src_q <= 8'd0;
        else          src_q <= d_in;
    end
    always_ff @(posedge clk or negedge rst_a_n) begin
        if (!rst_a_n) wptr_q <= 2'd0;
        else if (wr_en) wptr_q <= wptr_q + 2'd1;
    end
    genvar gi;
    generate
        for (gi = 0; gi < 4; gi = gi + 1) begin : g_cell
            logic [7:0] entry;
            always_ff @(posedge clk) begin
                if (wr_en && (wptr_q == gi[1:0])) entry <= src_q;
            end
            assign cell_flat[gi*8 +: 8] = entry;
        end
    endgenerate
    assign rd_data = cell_flat[rd_idx*8 +: 8];
endmodule
"#;
    let sdc = "create_clock -name clk -period 10.0 [get_ports clk]\n\
               set_input_delay -clock clk 1.0 [get_ports {wr_en d_in* rd_idx*}]\n\
               set_output_delay -clock clk 1.0 [get_ports rd_data*]\n";
    let (good_plan, _) =
        run_inline_structural("combined_rst_fifo_mem", good_sv, sdc, RunProfile::Benchmark);
    assert!(
        !good_plan.rdc_findings.iter().any(|f| f.code == "RDC-001"),
        "combined-reset gated unreset FIFO mem must not emit RDC-001: {:?}",
        good_plan.rdc_findings
    );

    let (bad_plan, _) =
        run_inline_structural("partial_rst_fifo_mem", bad_sv, sdc, RunProfile::Benchmark);
    assert!(
        bad_plan.rdc_findings.iter().any(|f| f.code == "RDC-001"),
        "partial-reset unreset FIFO mem whose enable omits rst_b_n must still emit RDC-001: {:?}",
        bad_plan.rdc_findings
    );
}

#[test]
fn async_fifo_payload_fsm_control_through_proc_mux_dontcare_avoids_cdc_001() {
    let mk_sv = |mod_name: &str, qualify_empty: bool| {
        let cond = if qualify_empty {
            "!req_empty && !busy_in"
        } else {
            "!busy_in"
        };
        format!(
            r#"
module {mod_name} (
    input  logic       wclk,
    input  logic       wrst_n,
    input  logic       wpush,
    input  logic [1:0] wflags,
    input  logic       rclk,
    input  logic       rrst_n,
    input  logic       busy_in,
    input  logic       done_in,
    output logic [1:0] st_out
);
    logic [2:0] wbin, wgray, rbin, rgray;
    logic [2:0] wgray_s1, wgray_s2, rgray_s1, rgray_s2;
    logic [1:0] mem [0:3];
    wire        wfull     = (wgray == {{~rgray_s2[2:1], rgray_s2[0]}});
    wire        req_empty = (rgray == wgray_s2);
    wire  [1:0] req_rdata = mem[rbin[1:0]];
    wire        req_blocked = req_rdata[0];
    wire        req_we      = req_rdata[1];

    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) begin
            wbin  <= 3'd0;
            wgray <= 3'd0;
            rgray_s1 <= 3'd0;
            rgray_s2 <= 3'd0;
        end else begin
            rgray_s1 <= rgray;
            rgray_s2 <= rgray_s1;
            if (wpush && !wfull) begin
                mem[wbin[1:0]] <= wflags;
                wbin  <= wbin + 3'd1;
                wgray <= (wbin + 3'd1) ^ ((wbin + 3'd1) >> 1);
            end
        end
    end

    localparam [1:0] ST_IDLE = 2'd0, ST_WR = 2'd1, ST_RD = 2'd2;
    logic [1:0] st_q;
    logic       req_rd_en;

    always_comb begin
        req_rd_en = 1'b0;
        case (st_q)
            ST_IDLE: if ({cond}) req_rd_en = 1'b1;
            default: req_rd_en = 1'b0;
        endcase
    end

    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) begin
            rbin     <= 3'd0;
            rgray    <= 3'd0;
            wgray_s1 <= 3'd0;
            wgray_s2 <= 3'd0;
            st_q     <= ST_IDLE;
        end else begin
            wgray_s1 <= wgray;
            wgray_s2 <= wgray_s1;
            if (req_rd_en) begin
                rbin  <= rbin + 3'd1;
                rgray <= (rbin + 3'd1) ^ ((rbin + 3'd1) >> 1);
            end
            case (st_q)
                ST_IDLE: begin
                    if (req_rd_en) begin
                        if (req_blocked) begin
                            // hold ST_IDLE
                        end else if (req_we) begin
                            st_q <= ST_WR;
                        end else begin
                            st_q <= ST_RD;
                        end
                    end
                end
                ST_WR, ST_RD: begin
                    if (done_in) st_q <= ST_IDLE;
                end
                default: st_q <= ST_IDLE;
            endcase
        end
    end
    assign st_out = st_q;
endmodule
"#
        )
    };
    let sdc = "create_clock -name wclk -period 10.0 [get_ports wclk]\n\
               create_clock -name rclk -period 13.0 [get_ports rclk]\n\
               set_clock_groups -asynchronous -group {wclk} -group {rclk}\n\
               set_input_delay -clock wclk 1.0 [get_ports {wpush wflags*}]\n\
               set_input_delay -clock rclk 1.0 [get_ports {busy_in done_in}]\n\
               set_output_delay -clock rclk 1.0 [get_ports st_out*]\n";

    let (good_plan, _) = run_inline_structural(
        "fifo_fsm_dontcare_ok",
        &mk_sv("fifo_fsm_dontcare_ok", true),
        sdc,
        RunProfile::Benchmark,
    );
    assert!(
        !good_plan.hard_violations.iter().any(|f| f.code == "CDC-001"),
        "qualified FIFO payload entering FSM control cone via proc_mux must not emit CDC-001: {:?}",
        good_plan.hard_violations
    );

    let (bad_plan, _) = run_inline_structural(
        "fifo_fsm_dontcare_bad",
        &mk_sv("fifo_fsm_dontcare_bad", false),
        sdc,
        RunProfile::Benchmark,
    );
    assert!(
        bad_plan.hard_violations.iter().any(|f| f.code == "CDC-001"),
        "unqualified FIFO payload entering FSM control cone must still emit CDC-001: {:?}",
        bad_plan.hard_violations
    );
}

#[test]
fn constant_select_mux_before_sync_stage1_folds_without_cdc_003() {
    // Pre-elaborated Yosys JSON netlist containing a dead constant-select `$mux` (S == 1'b1)
    // in front of stage-1 and stage-2 of a 2-FF synchronizer (as left by unoptimized sync-reset branches).
    let netlist_json = r#"{
  "creator": "Yosys test",
  "modules": {
    "const_mux_sync": {
      "attributes": { "top": "00000000000000000000000000000001" },
      "ports": {
        "clk_a": { "direction": "input", "bits": [2] },
        "clk_b": { "direction": "input", "bits": [3] },
        "rst_n": { "direction": "input", "bits": [4] },
        "d_in":  { "direction": "input", "bits": [5] },
        "q_out": { "direction": "output", "bits": [9] }
      },
      "cells": {
        "$src_ff": {
          "type": "$adff",
          "parameters": { "ARST_POLARITY": "0", "ARST_VALUE": "0", "CLK_POLARITY": "1", "WIDTH": "00000000000000000000000000000001" },
          "port_directions": { "ARST": "input", "CLK": "input", "D": "input", "Q": "output" },
          "connections": { "ARST": [4], "CLK": [2], "D": [5], "Q": [6] }
        },
        "$const_mux_s1": {
          "type": "$mux",
          "parameters": { "WIDTH": "00000000000000000000000000000001" },
          "port_directions": { "A": "input", "B": "input", "S": "input", "Y": "output" },
          "connections": { "A": ["0"], "B": [6], "S": ["1"], "Y": [7] }
        },
        "$sync_s1": {
          "type": "$adff",
          "parameters": { "ARST_POLARITY": "0", "ARST_VALUE": "0", "CLK_POLARITY": "1", "WIDTH": "00000000000000000000000000000001" },
          "port_directions": { "ARST": "input", "CLK": "input", "D": "input", "Q": "output" },
          "connections": { "ARST": [4], "CLK": [3], "D": [7], "Q": [8] }
        },
        "$const_mux_s2": {
          "type": "$mux",
          "parameters": { "WIDTH": "00000000000000000000000000000001" },
          "port_directions": { "A": "input", "B": "input", "S": "input", "Y": "output" },
          "connections": { "A": ["0"], "B": [8], "S": ["1"], "Y": [10] }
        },
        "$sync_s2": {
          "type": "$adff",
          "parameters": { "ARST_POLARITY": "0", "ARST_VALUE": "0", "CLK_POLARITY": "1", "WIDTH": "00000000000000000000000000000001" },
          "port_directions": { "ARST": "input", "CLK": "input", "D": "input", "Q": "output" },
          "connections": { "ARST": [4], "CLK": [3], "D": [10], "Q": [9] }
        }
      },
      "netnames": {
        "clk_a":   { "bits": [2] },
        "clk_b":   { "bits": [3] },
        "rst_n":   { "bits": [4] },
        "d_in":    { "bits": [5] },
        "src_q":   { "bits": [6] },
        "d_s1":    { "bits": [7] },
        "sync_s1": { "bits": [8] },
        "q_out":   { "bits": [9] },
        "d_s2":    { "bits": [10] }
      }
    }
  }
}"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 13.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports d_in]\n\
               set_output_delay -clock clk_b 1.0 [get_ports q_out]\n";
    let tmp = tempfile::tempdir().unwrap();
    let nl_path = tmp.path().join("const_mux_sync.json");
    fs::write(&nl_path, netlist_json).unwrap();
    let nl = cdc_verifier::ir::netlist::Netlist::from_yosys_json_file(&nl_path, None).unwrap();
    let parsed_sdc = SdcConstraints::parse(sdc).unwrap();
    let (_setup, plan, _rep) = cdc_verifier::pipeline::run::run_lint_on_netlist(
        &nl,
        &LintRequest {
            sdc: Some(parsed_sdc),
            profile: RunProfile::Benchmark,
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        plan.sync_chains.len(),
        1,
        "constant-select mux aliases must fold so the 2-FF sync chain is recognized"
    );
    assert!(
        !plan
            .hard_violations
            .iter()
            .any(|f| f.code == "CDC-003" || f.code == "CDC-001"),
        "constant-select mux before sync stage-1 must not emit CDC-003/CDC-001: {:?}",
        plan.hard_violations
    );
}

#[test]
fn glitch_free_reset_sync_bypass_gate_avoids_rdc_003_while_unsafe_variants_fail() {
    let good_low_sv = r#"
module rst_sync_bypass_low (
    input  logic clk,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out
);
    logic rst_meta_q, rst_sync_q;
    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            rst_meta_q <= 1'b0;
            rst_sync_q <= 1'b0;
        end else begin
            rst_meta_q <= 1'b1;
            rst_sync_q <= rst_meta_q;
        end
    end
    wire rst_sync_n = rst_n & rst_sync_q;
    always_ff @(posedge clk or negedge rst_sync_n) begin
        if (!rst_sync_n) q_out <= 1'b0;
        else             q_out <= d_in;
    end
endmodule
"#;
    let good_high_sv = r#"
module rst_sync_bypass_high (
    input  logic clk,
    input  logic rst,
    input  logic d_in,
    output logic q_out
);
    logic rst_meta_q, rst_sync_q;
    always_ff @(posedge clk or posedge rst) begin
        if (rst) begin
            rst_meta_q <= 1'b1;
            rst_sync_q <= 1'b1;
        end else begin
            rst_meta_q <= 1'b0;
            rst_sync_q <= rst_meta_q;
        end
    end
    wire rst_sync = rst | rst_sync_q;
    always_ff @(posedge clk or posedge rst_sync) begin
        if (rst_sync) q_out <= 1'b0;
        else          q_out <= d_in;
    end
endmodule
"#;
    let bad_polarity_sv = r#"
module rst_sync_bypass_bad_pol (
    input  logic clk,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out
);
    logic rst_meta_q, rst_sync_q;
    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            rst_meta_q <= 1'b0;
            rst_sync_q <= 1'b0;
        end else begin
            rst_meta_q <= 1'b1;
            rst_sync_q <= rst_meta_q;
        end
    end
    // WRONG: OR releases asynchronously on rst_n 0->1!
    wire rst_bad_n = rst_n | rst_sync_q;
    always_ff @(posedge clk or negedge rst_bad_n) begin
        if (!rst_bad_n) q_out <= 1'b0;
        else            q_out <= d_in;
    end
endmodule
"#;
    let bad_mismatch_sv = r#"
module rst_sync_bypass_mismatch (
    input  logic clk,
    input  logic rst_n,
    input  logic rst_other_n,
    input  logic d_in,
    output logic q_out
);
    logic rst_meta_q, rst_sync_q;
    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            rst_meta_q <= 1'b0;
            rst_sync_q <= 1'b0;
        end else begin
            rst_meta_q <= 1'b1;
            rst_sync_q <= rst_meta_q;
        end
    end
    wire rst_bad_n = rst_other_n & rst_sync_q;
    always_ff @(posedge clk or negedge rst_bad_n) begin
        if (!rst_bad_n) q_out <= 1'b0;
        else            q_out <= d_in;
    end
endmodule
"#;
    let bad_foreign_sv = r#"
module rst_sync_bypass_foreign (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out
);
    logic rst_meta_q, rst_sync_q;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            rst_meta_q <= 1'b0;
            rst_sync_q <= 1'b0;
        end else begin
            rst_meta_q <= 1'b1;
            rst_sync_q <= rst_meta_q;
        end
    end
    wire rst_sync_a_n = rst_n & rst_sync_q;
    always_ff @(posedge clk_b or negedge rst_sync_a_n) begin
        if (!rst_sync_a_n) q_out <= 1'b0;
        else               q_out <= d_in;
    end
endmodule
"#;
    let sdc1 = "create_clock -name clk -period 10.0 [get_ports clk]\n\
                set_input_delay -clock clk 1.0 [get_ports d_in]\n\
                set_output_delay -clock clk 1.0 [get_ports q_out]\n";
    let (p_low, r_low) =
        run_inline_structural("rst_sync_bypass_low", good_low_sv, sdc1, RunProfile::Benchmark);
    assert!(
        p_low.rdc_findings.is_empty() && r_low.verdict == Verdict::Pass,
        "active-low rst_n & rst_sync_q must pass cleanly: {:?}",
        p_low.rdc_findings
    );

    let (p_hi, r_hi) = run_inline_structural(
        "rst_sync_bypass_high",
        good_high_sv,
        sdc1,
        RunProfile::Benchmark,
    );
    assert!(
        p_hi.rdc_findings.is_empty() && r_hi.verdict == Verdict::Pass,
        "active-high rst | rst_sync_q must pass cleanly: {:?}",
        p_hi.rdc_findings
    );

    let (p_pol, _) = run_inline_structural(
        "rst_sync_bypass_bad_pol",
        bad_polarity_sv,
        sdc1,
        RunProfile::Benchmark,
    );
    assert!(
        p_pol.rdc_findings.iter().any(|f| f.code == "RDC-003"),
        "wrong-polarity rst_n | rst_sync_q must still emit RDC-003: {:?}",
        p_pol.rdc_findings
    );

    let (p_mis, _) = run_inline_structural(
        "rst_sync_bypass_mismatch",
        bad_mismatch_sv,
        sdc1,
        RunProfile::Benchmark,
    );
    assert!(
        p_mis.rdc_findings.iter().any(|f| f.code == "RDC-003"),
        "mismatched raw reset rst_other_n & rst_sync_q must still emit RDC-003: {:?}",
        p_mis.rdc_findings
    );

    let sdc2 = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
                create_clock -name clk_b -period 13.0 [get_ports clk_b]\n\
                set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
                set_input_delay -clock clk_b 1.0 [get_ports d_in]\n\
                set_output_delay -clock clk_b 1.0 [get_ports q_out]\n";
    let (p_for, _) = run_inline_structural(
        "rst_sync_bypass_foreign",
        bad_foreign_sv,
        sdc2,
        RunProfile::Benchmark,
    );
    assert!(
        p_for.rdc_findings.iter().any(|f| f.code == "RDC-002"),
        "clk_a bypass reset driving clk_b flop must still emit RDC-002: {:?}",
        p_for.rdc_findings
    );
}

#[test]
fn combined_reset_sync_bypass_accepts_monotone_port_and_rejects_multi_sync_or_data_port() {
    let good_combined_sv = r#"
module combined_rst_bypass_good (
    input  logic clk,
    input  logic rst_a_n,
    input  logic rst_b_n,
    input  logic d_in,
    output logic q_out,
    output logic q_sub
);
    wire all_rst_n = rst_a_n & rst_b_n;
    logic [1:0] rst_sync_q;
    always_ff @(posedge clk or negedge all_rst_n) begin
        if (!all_rst_n) rst_sync_q <= 2'b00;
        else            rst_sync_q <= {rst_sync_q[0], 1'b1};
    end
    wire dom_rst_n = all_rst_n & rst_sync_q[1];
    wire sub_rst_n = rst_a_n   & rst_sync_q[1];
    always_ff @(posedge clk or negedge dom_rst_n) begin
        if (!dom_rst_n) q_out <= 1'b0;
        else            q_out <= d_in;
    end
    always_ff @(posedge clk or negedge sub_rst_n) begin
        if (!sub_rst_n) q_sub <= 1'b0;
        else            q_sub <= d_in;
    end
endmodule
"#;
    let bad_multi_sync_sv = r#"
module combined_rst_bypass_two_syncs (
    input  logic clk,
    input  logic rst_a_n,
    input  logic rst_b_n,
    input  logic d_in,
    output logic q_out
);
    logic [1:0] sync_a, sync_b;
    always_ff @(posedge clk or negedge rst_a_n) begin
        if (!rst_a_n) sync_a <= 2'b00;
        else          sync_a <= {sync_a[0], 1'b1};
    end
    always_ff @(posedge clk or negedge rst_b_n) begin
        if (!rst_b_n) sync_b <= 2'b00;
        else          sync_b <= {sync_b[0], 1'b1};
    end
    wire bad_rst_n = sync_a[1] & sync_b[1];
    always_ff @(posedge clk or negedge bad_rst_n) begin
        if (!bad_rst_n) q_out <= 1'b0;
        else            q_out <= d_in;
    end
endmodule
"#;
    let bad_data_port_sv = r#"
module combined_rst_bypass_data_port (
    input  logic clk,
    input  logic rst_a_n,
    input  logic sw_en,
    input  logic d_in,
    output logic q_out
);
    wire comb_n = rst_a_n & sw_en;
    logic [1:0] rst_sync_q;
    always_ff @(posedge clk or negedge comb_n) begin
        if (!comb_n) rst_sync_q <= 2'b00;
        else         rst_sync_q <= {rst_sync_q[0], 1'b1};
    end
    wire dom_rst_n = comb_n & rst_sync_q[1];
    always_ff @(posedge clk or negedge dom_rst_n) begin
        if (!dom_rst_n) q_out <= 1'b0;
        else            q_out <= d_in;
    end
endmodule
"#;
    let mk_cfg_ab = |top: &str| {
        format!(
            r#"{{
        "schema_version": "0.1",
        "top_module": "{top}",
        "mode": "multi_clock_cdc",
        "clocks": [{{"port": "clk", "width": 1, "domain_prefix": "CLK", "edge": "posedge"}}],
        "resets": [
            {{"port": "rst_a_n", "width": 1, "domain_prefix": "CLK", "active_low": true, "sync_release": false}},
            {{"port": "rst_b_n", "width": 1, "domain_prefix": "CLK", "active_low": true, "sync_release": false}}
        ],
        "port_domain_rules": [
            {{"port_prefix": "d_", "domain_prefix": "CLK"}},
            {{"port_prefix": "q_", "domain_prefix": "CLK"}},
            {{"port_prefix": "sw_", "domain_prefix": "CLK"}},
            {{"port_prefix": "wr_", "domain_prefix": "CLK"}}
        ]
    }}"#
        )
    };
    let mk_cfg_data = |top: &str| {
        format!(
            r#"{{
        "schema_version": "0.1",
        "top_module": "{top}",
        "mode": "multi_clock_cdc",
        "clocks": [{{"port": "clk", "width": 1, "domain_prefix": "CLK", "edge": "posedge"}}],
        "resets": [
            {{"port": "rst_a_n", "width": 1, "domain_prefix": "CLK", "active_low": true, "sync_release": false}}
        ],
        "port_domain_rules": [
            {{"port_prefix": "d_", "domain_prefix": "CLK"}},
            {{"port_prefix": "q_", "domain_prefix": "CLK"}},
            {{"port_prefix": "sw_", "domain_prefix": "CLK"}},
            {{"port_prefix": "wr_", "domain_prefix": "CLK"}}
        ]
    }}"#
        )
    };

    let run_cfg = |name: &str, sv: &str, cfg_json: &str| {
        let dir = tempfile::Builder::new().prefix("cdc-comb-rst-").tempdir().unwrap();
        let sv_p = dir.path().join(format!("{name}.sv"));
        let cfg_p = dir.path().join(format!("{name}.cdc.json"));
        std::fs::write(&sv_p, sv).unwrap();
        std::fs::write(&cfg_p, cfg_json).unwrap();
        let cfg = CdcConfig::load(&cfg_p).unwrap();
        let out = run_lint(
            &LintRequest {
                rtl_files: vec![sv_p],
                top: Some(name.to_string()),
                config: Some(cfg),
                profile: RunProfile::Benchmark,
                timeout_sec: 30,
                ..LintRequest::default()
            },
            None,
            None,
        )
        .unwrap();
        (out.plan, out.report)
    };

    let (p_good, r_good) = run_cfg(
        "combined_rst_bypass_good",
        good_combined_sv,
        &mk_cfg_ab("combined_rst_bypass_good"),
    );
    assert!(
        p_good.rdc_findings.is_empty() && r_good.verdict == Verdict::Pass,
        "combined declared-reset bypass gate must pass without RDC-003: {:?}",
        p_good.rdc_findings
    );

    let (p_two, _) = run_cfg(
        "combined_rst_bypass_two_syncs",
        bad_multi_sync_sv,
        &mk_cfg_ab("combined_rst_bypass_two_syncs"),
    );
    assert!(
        p_two.rdc_findings.iter().any(|f| f.code == "RDC-003"),
        "AND of two independent reset synchronizer outputs must emit RDC-003: {:?}",
        p_two.rdc_findings
    );

    let (p_data, _) = run_cfg(
        "combined_rst_bypass_data_port",
        bad_data_port_sv,
        &mk_cfg_data("combined_rst_bypass_data_port"),
    );
    assert!(
        p_data.rdc_findings.iter().any(|f| f.code == "RDC-003"),
        "bypass combining a reset port with an ordinary data input port must emit RDC-003: {:?}",
        p_data.rdc_findings
    );
}

#[test]
fn sat_control_cone_masking_qualifies_multidomain_muxed_fifo_and_catches_unqualified_arm() {
    let mk_sv = |mod_name: &str, qualify_s1: bool| {
        let pick1_expr = if qualify_s1 {
            "f1_avail && !pick0"
        } else {
            "!pick0"
        };
        format!(
            r#"
module {mod_name} (
    input  logic       s0_clk,
    input  logic       s0_rst_n,
    input  logic       s1_clk,
    input  logic       s1_rst_n,
    input  logic       m_clk,
    input  logic       m_rst_n,
    input  logic       s0_push,
    input  logic [3:0] s0_seq,
    input  logic       s1_push,
    input  logic [3:0] s1_seq,
    output logic       m_valid_q,
    output logic [3:0] m_seq_q
);
    // S0 async FIFO (depth 4)
    logic [2:0] w0_bin, w0_gray, r0_bin, r0_gray, w0_s1, w0_s2;
    logic [3:0] mem0 [0:3];
    always_ff @(posedge s0_clk) begin
        if (s0_push) mem0[w0_bin[1:0]] <= s0_seq;
    end
    always_ff @(posedge s0_clk or negedge s0_rst_n) begin
        if (!s0_rst_n) begin
            w0_bin  <= 3'd0;
            w0_gray <= 3'd0;
        end else if (s0_push) begin
            w0_bin  <= w0_bin + 3'd1;
            w0_gray <= (w0_bin + 3'd1) ^ ((w0_bin + 3'd1) >> 1);
        end
    end
    always_ff @(posedge m_clk or negedge m_rst_n) begin
        if (!m_rst_n) begin
            w0_s1 <= 3'd0;
            w0_s2 <= 3'd0;
        end else begin
            w0_s1 <= w0_gray;
            w0_s2 <= w0_s1;
        end
    end
    wire f0_avail = (r0_gray != w0_s2);
    wire [3:0] s0_rdata = mem0[r0_bin[1:0]];

    // S1 async FIFO (depth 4)
    logic [2:0] w1_bin, w1_gray, r1_bin, r1_gray, w1_s1, w1_s2;
    logic [3:0] mem1 [0:3];
    always_ff @(posedge s1_clk) begin
        if (s1_push) mem1[w1_bin[1:0]] <= s1_seq;
    end
    always_ff @(posedge s1_clk or negedge s1_rst_n) begin
        if (!s1_rst_n) begin
            w1_bin  <= 3'd0;
            w1_gray <= 3'd0;
        end else if (s1_push) begin
            w1_bin  <= w1_bin + 3'd1;
            w1_gray <= (w1_bin + 3'd1) ^ ((w1_bin + 3'd1) >> 1);
        end
    end
    always_ff @(posedge m_clk or negedge m_rst_n) begin
        if (!m_rst_n) begin
            w1_s1 <= 3'd0;
            w1_s2 <= 3'd0;
        end else begin
            w1_s1 <= w1_gray;
            w1_s2 <= w1_s1;
        end
    end
    wire f1_avail = (r1_gray != w1_s2);
    wire [3:0] s1_rdata = mem1[r1_bin[1:0]];

    // 2-domain arbiter + muxed payload entering arithmetic/comparison control cone
    logic rr_q;
    logic [3:0] next_seq_q;
    wire pick0 = f0_avail && (!f1_avail || !rr_q);
    wire pick1 = {pick1_expr};
    wire pop   = pick0 | pick1;
    wire [3:0] pop_seq   = pick0 ? s0_rdata : s1_rdata;
    wire [3:0] pop_delta = pop_seq - next_seq_q;
    wire pop_store       = pop && (pop_delta < 4'd4);

    always_ff @(posedge m_clk or negedge m_rst_n) begin
        if (!m_rst_n) begin
            r0_bin     <= 3'd0;
            r0_gray    <= 3'd0;
            r1_bin     <= 3'd0;
            r1_gray    <= 3'd0;
            rr_q       <= 1'b0;
            next_seq_q <= 4'd0;
            m_valid_q  <= 1'b0;
            m_seq_q    <= 4'd0;
        end else begin
            if (pick0) begin
                r0_bin  <= r0_bin + 3'd1;
                r0_gray <= (r0_bin + 3'd1) ^ ((r0_bin + 3'd1) >> 1);
            end
            if (pick1) begin
                r1_bin  <= r1_bin + 3'd1;
                r1_gray <= (r1_bin + 3'd1) ^ ((r1_bin + 3'd1) >> 1);
            end
            if (pop) rr_q <= pick0;
            if (pop_store) begin
                m_valid_q  <= 1'b1;
                m_seq_q    <= pop_seq;
                next_seq_q <= next_seq_q + 4'd1;
            end
        end
    end
endmodule
"#
        )
    };
    let sdc = "create_clock -name s0_clk -period 10.0 [get_ports s0_clk]\n\
               create_clock -name s1_clk -period 11.0 [get_ports s1_clk]\n\
               create_clock -name m_clk  -period 13.0 [get_ports m_clk]\n\
               set_clock_groups -asynchronous -group {s0_clk} -group {s1_clk} -group {m_clk}\n\
               set_input_delay -clock s0_clk 1.0 [get_ports {s0_push s0_seq*}]\n\
               set_input_delay -clock s1_clk 1.0 [get_ports {s1_push s1_seq*}]\n\
               set_output_delay -clock m_clk 1.0 [get_ports {m_valid_q m_seq_q*}]\n";

    let (p_good, r_good) = run_inline_structural(
        "merge_mux_fifo_good",
        &mk_sv("merge_mux_fifo_good", true),
        sdc,
        RunProfile::Benchmark,
    );
    assert!(
        !p_good.hard_violations.iter().any(|f| f.code == "CDC-001")
            && r_good.verdict == Verdict::Pass,
        "qualified 2-domain muxed FIFO payload through arithmetic control cone must pass: {:?}",
        p_good.hard_violations
    );

    let (p_bad, _) = run_inline_structural(
        "merge_mux_fifo_bad",
        &mk_sv("merge_mux_fifo_bad", false),
        sdc,
        RunProfile::Benchmark,
    );
    assert!(
        p_bad
            .hard_violations
            .iter()
            .any(|f| f.code == "CDC-001" && f.src_domain.as_deref() == Some("s1_clk")),
        "unqualified s1 arm in 2-domain merge mux must still emit CDC-001 for s1_clk: {:?}",
        p_bad.hard_violations
    );
}

#[test]
fn rdc_001_en_reset_gated_verifies_polarity_and_catches_inverted_or_disjunctive_enable() {
    let mk_sv = |mod_name: &str, en_expr: &str| {
        format!(
            r#"
module {mod_name} (
    input  logic       clk,
    input  logic       rst_a_n,
    input  logic       rst_b_n,
    input  logic       wr_en,
    input  logic [7:0] d_in,
    output logic [7:0] q_out
);
    wire all_rst_n = rst_a_n & rst_b_n;
    logic [1:0] rst_sync_q;
    always_ff @(posedge clk or negedge all_rst_n) begin
        if (!all_rst_n) rst_sync_q <= 2'b00;
        else            rst_sync_q <= {{rst_sync_q[0], 1'b1}};
    end
    wire dom_rst_n = all_rst_n & rst_sync_q[1];
    logic [7:0] src_q;
    logic       ready_q;
    always_ff @(posedge clk or negedge dom_rst_n) begin
        if (!dom_rst_n) begin
            src_q   <= 8'd0;
            ready_q <= 1'b0;
        end else begin
            src_q   <= d_in;
            ready_q <= 1'b1;
        end
    end
    logic [7:0] store_q;
    always_ff @(posedge clk) begin
        if ({en_expr}) store_q <= src_q;
    end
    assign q_out = store_q;
endmodule
"#
        )
    };
    let run_cfg = |name: &str, en_expr: &str| {
        let dir = tempfile::Builder::new().prefix("cdc-rdc-pol-").tempdir().unwrap();
        let sv_p = dir.path().join(format!("{name}.sv"));
        let cfg_p = dir.path().join(format!("{name}.cdc.json"));
        let cfg_str = format!(
            r#"{{
        "schema_version": "0.1",
        "top_module": "{name}",
        "mode": "multi_clock_cdc",
        "clocks": [{{"port": "clk", "width": 1, "domain_prefix": "CLK", "edge": "posedge"}}],
        "resets": [
            {{"port": "rst_a_n", "width": 1, "domain_prefix": "CLK", "active_low": true, "sync_release": false}},
            {{"port": "rst_b_n", "width": 1, "domain_prefix": "CLK", "active_low": true, "sync_release": false}}
        ],
        "port_domain_rules": [
            {{"port_prefix": "d_", "domain_prefix": "CLK"}},
            {{"port_prefix": "q_", "domain_prefix": "CLK"}},
            {{"port_prefix": "sw_", "domain_prefix": "CLK"}},
            {{"port_prefix": "wr_", "domain_prefix": "CLK"}}
        ]
    }}"#
        );
        std::fs::write(&sv_p, mk_sv(name, en_expr)).unwrap();
        std::fs::write(&cfg_p, cfg_str).unwrap();
        let cfg_obj = CdcConfig::load(&cfg_p).unwrap();
        let out = run_lint(
            &LintRequest {
                rtl_files: vec![sv_p],
                top: Some(name.to_string()),
                config: Some(cfg_obj),
                profile: RunProfile::Benchmark,
                timeout_sec: 30,
                ..LintRequest::default()
            },
            None,
            None,
        )
        .unwrap();
        (out.plan, out.report)
    };

    let (p_good, r_good) = run_cfg("rdc_en_pol_good", "wr_en && ready_q");
    assert!(
        p_good.rdc_findings.is_empty() && r_good.verdict == Verdict::Pass,
        "properly reset-disabled enable (wr_en && ready_q with ready_q->0) must pass: {:?}",
        p_good.rdc_findings
    );

    let (p_inv, _) = run_cfg("rdc_en_pol_inv", "wr_en && !ready_q");
    assert!(
        p_inv.rdc_findings.iter().any(|f| f.code == "RDC-001"),
        "inverted polarity enable (wr_en && !ready_q active during reset) must emit RDC-001: {:?}",
        p_inv.rdc_findings
    );

    let (p_or, _) = run_cfg("rdc_en_pol_or", "wr_en || ready_q");
    assert!(
        p_or.rdc_findings.iter().any(|f| f.code == "RDC-001"),
        "disjunctive enable (wr_en || ready_q unmasked during reset) must emit RDC-001: {:?}",
        p_or.rdc_findings
    );
}

#[test]
fn cdc_006_tracks_reconvergence_through_pure_pipeline_register_without_flagging_edge_detector() {
    let bad_pipe_reconv_sv = r#"
module pipe_reconv_bad (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic in_a,
    input  logic in_b,
    output logic out_y
);
    logic a_q, b_q;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            a_q <= 1'b0;
            b_q <= 1'b0;
        end else begin
            a_q <= in_a;
            b_q <= in_b;
        end
    end
    logic s1_a, s2_a, s3_a;
    logic s1_b, s2_b, s3_b;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            s1_a <= 1'b0; s2_a <= 1'b0; s3_a <= 1'b0;
            s1_b <= 1'b0; s2_b <= 1'b0; s3_b <= 1'b0;
            out_y <= 1'b0;
        end else begin
            s1_a <= a_q;
            s2_a <= s1_a;
            s3_a <= ~s2_a; // inverted pipeline register (breaks 3-FF chain merge)
            s1_b <= b_q;
            s2_b <= s1_b;
            s3_b <= ~s2_b;
            out_y <= s3_a & s3_b;
        end
    end
endmodule
"#;
    let good_edge_det_sv = r#"
module single_edge_det_good (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic in_a,
    output logic pulse_y
);
    logic a_q;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) a_q <= 1'b0;
        else        a_q <= in_a;
    end
    logic s1_a, s2_a, prev_a;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            s1_a    <= 1'b0;
            s2_a    <= 1'b0;
            prev_a  <= 1'b0;
            pulse_y <= 1'b0;
        end else begin
            s1_a    <= a_q;
            s2_a    <= s1_a;
            prev_a  <= s2_a;
            pulse_y <= s2_a ^ prev_a;
        end
    end
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 13.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports in_*]\n\
               set_output_delay -clock clk_b 1.0 [get_ports *_y]\n";

    let (p_bad, _) = run_inline_structural(
        "pipe_reconv_bad",
        bad_pipe_reconv_sv,
        sdc,
        RunProfile::Benchmark,
    );
    assert!(
        p_bad
            .reconvergences
            .iter()
            .any(|r| r.sink == "out_y" && r.sync_groups.len() >= 2),
        "reconvergence after inverted/pure pipeline registers must still emit CDC-006: {:?}",
        p_bad.reconvergences
    );

    let (p_good, r_good) = run_inline_structural(
        "single_edge_det_good",
        good_edge_det_sv,
        sdc,
        RunProfile::Benchmark,
    );
    assert!(
        p_good.reconvergences.is_empty() && r_good.verdict == Verdict::Pass,
        "single-chain edge detector (s2 ^ prev) must not emit false CDC-006: {:?}",
        p_good.reconvergences
    );
}

#[test]
fn direct_gray_step_and_clear_reseed_pass_while_non_gray_epoch_fails() {
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 13.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {inc clr_a}]\n\
               set_input_delay -clock clk_b 1.0 [get_ports {b_en}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {g_out*}]\n";

    // Positive 1 (C2a): 3-bit combinational `gray_step()` gated by `$ne` comparator
    // (causes Yosys `opt_dff` to slice into 3 per-bit `$adffe`s with `EN = en & q0` / `en & ~q0`).
    let good_step_sv = r#"
module direct_gray_step_ok (
    input  logic       clk_a,
    input  logic       rst_a_n,
    input  logic       inc,
    input  logic       clr_a,
    input  logic       clk_b,
    input  logic       rst_b_n,
    input  logic       b_en,
    output logic [2:0] g_out
);
    function automatic logic [2:0] gray_step(input logic [2:0] ptr);
        gray_step = {ptr[0] ? ptr[2] : ptr[1],
                     ptr[0] ? ~ptr[2] : ptr[1],
                     ~(ptr[2] ^ ptr[1])};
    endfunction
    logic [2:0] tx_g, s1, s2, ack_g, a1, a2;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            tx_g <= 3'd0; a1 <= 3'd0; a2 <= 3'd0;
        end else begin
            a1 <= ack_g; a2 <= a1;
            if (inc && (tx_g == a2) && !clr_a)
                tx_g <= gray_step(tx_g);
        end
    end
    wire need_ack = (s2 != ack_g);
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            s1 <= 3'd0; s2 <= 3'd0; ack_g <= 3'd0;
        end else begin
            s1 <= tx_g; s2 <= s1;
            if (need_ack && b_en)
                ack_g <= gray_step(ack_g);
        end
    end
    assign g_out = s2;
endmodule
"#;
    let (p_step, _) = run_inline_structural("direct_gray_step_ok", good_step_sv, sdc, RunProfile::Benchmark);
    assert!(
        !p_step.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "direct combinational gray_step() must not emit CDC-004: {:?}",
        p_step.hard_violations
    );

    // Positive 2 (C2b): Direct-Gray `gray ^ step_mask` with synchronous clear-to-{7'b0, ev_bit}.
    let good_reseed_sv = r#"
module direct_gray_reseed_ok (
    input  logic       clk_a,
    input  logic       rst_a_n,
    input  logic       inc,
    input  logic       clr_a,
    input  logic       clk_b,
    input  logic       rst_b_n,
    input  logic       b_en,
    output logic [7:0] g_out
);
    logic [7:0] gray_q, s1, s2;
    logic odd_q;
    wire [6:0] lowest_one = gray_q[6:0] & (~gray_q[6:0] + 7'd1);
    wire [7:0] step_mask  = odd_q ? {lowest_one, 1'b0} : 8'd1;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            gray_q <= 8'd0;
            odd_q  <= 1'b0;
        end else if (clr_a) begin
            gray_q <= {7'b0, inc};
            odd_q  <= inc;
        end else if (inc) begin
            gray_q <= gray_q ^ step_mask;
            odd_q  <= !odd_q || !(|gray_q[6:0]);
        end
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin s1 <= 8'd0; s2 <= 8'd0; end
        else          begin s1 <= gray_q; s2 <= s1; end
    end
    assign g_out = b_en ? s2 : 8'd0;
endmodule
"#;
    let (p_reseed, _) = run_inline_structural("direct_gray_reseed_ok", good_reseed_sv, sdc, RunProfile::Benchmark);
    assert!(
        !p_reseed.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "direct-Gray counter with clear-to-{{0,1}} arm must not emit CDC-004: {:?}",
        p_reseed.hard_violations
    );

    // Negative: non-Gray 3-bit feedback counter `{ ~fb, epoch[0], ~epoch[1] }` (2-bit jump 000->101).
    let bad_epoch_sv = r#"
module non_gray_epoch_bad (
    input  logic       clk_a,
    input  logic       rst_a_n,
    input  logic       inc,
    input  logic       clr_a,
    input  logic       clk_b,
    input  logic       rst_b_n,
    input  logic       b_en,
    output logic [2:0] g_out
);
    logic [2:0] epoch, s1, s2;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n)     epoch <= 3'd0;
        else if (inc && !clr_a) epoch <= {~epoch[2], epoch[0], ~epoch[1]};
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin s1 <= 3'd0; s2 <= 3'd0; end
        else          begin s1 <= epoch; s2 <= s1; end
    end
    assign g_out = b_en ? s2 : 3'd0;
endmodule
"#;
    let (p_bad, _) = run_inline_structural("non_gray_epoch_bad", bad_epoch_sv, sdc, RunProfile::Benchmark);
    assert!(
        p_bad.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "non-Gray multi-bit jump must still emit CDC-004: {:?}",
        p_bad.hard_violations
    );
}

#[test]
fn independent_toggle_ack_echo_bank_passes_while_reconverging_ack_fails() {
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 13.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {ring*}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {pulse_out*}]\n";

    // Positive (C3): 4-channel independent toggle handshake with return ack echo bank.
    let good_echo_sv = r#"
module toggle_ack_echo_ok (
    input  logic       clk_a,
    input  logic       rst_a_n,
    input  logic [3:0] ring,
    input  logic       clk_b,
    input  logic       rst_b_n,
    output logic [3:0] pulse_out
);
    logic [3:0] req, pending, req_s1, req_s2, ack, ack_s1, ack_s2, set_p;
    wire  [3:0] busy = req ^ ack_s2;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            req <= 4'd0; pending <= 4'd0; ack_s1 <= 4'd0; ack_s2 <= 4'd0;
        end else begin
            ack_s1  <= ack;
            ack_s2  <= ack_s1;
            req     <= req ^ ((ring | pending) & ~busy);
            pending <= (ring | pending) & busy;
        end
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            req_s1 <= 4'd0; req_s2 <= 4'd0; ack <= 4'd0; set_p <= 4'd0;
        end else begin
            req_s1 <= req;
            req_s2 <= req_s1;
            ack    <= req_s2;
            set_p  <= req_s2 ^ ack;
        end
    end
    assign pulse_out = set_p;
endmodule
"#;
    let (p_good, _) = run_inline_structural("toggle_ack_echo_ok", good_echo_sv, sdc, RunProfile::Benchmark);
    assert!(
        p_good.hard_violations.is_empty(),
        "independent toggle-ack echo bank must pass without CDC-004: {:?}",
        p_good.hard_violations
    );

    // Negative: 2-channel toggle bank whose return ack bits reconverge in `launch[1]`.
    let bad_reconv_ack_sv = r#"
module toggle_ack_reconv_bad (
    input  logic       clk_a,
    input  logic       rst_a_n,
    input  logic [3:0] ring,
    input  logic       clk_b,
    input  logic       rst_b_n,
    output logic [3:0] pulse_out
);
    logic [1:0] sent, sent_s1, sent_s2, taken, taken_s1, taken_s2;
    wire  [1:0] idle   = ~(sent ^ taken_s2);
    wire  [1:0] launch = {ring[0] && !idle[0] && idle[1], ring[0] && idle[0]};
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            sent <= 2'd0; taken_s1 <= 2'd0; taken_s2 <= 2'd0;
        end else begin
            taken_s1 <= taken;
            taken_s2 <= taken_s1;
            sent     <= sent ^ launch;
        end
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            sent_s1 <= 2'd0; sent_s2 <= 2'd0; taken <= 2'd0;
        end else begin
            sent_s1 <= sent;
            sent_s2 <= sent_s1;
            taken   <= sent_s2;
        end
    end
    assign pulse_out = {2'b00, sent_s2 ^ taken};
endmodule
"#;
    let (p_bad, _) = run_inline_structural("toggle_ack_reconv_bad", bad_reconv_ack_sv, sdc, RunProfile::Benchmark);
    assert!(
        p_bad.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "reconverging return ack bank must still emit CDC-004: {:?}",
        p_bad.hard_violations
    );
}

#[test]
fn registered_onehot_mask_vector_qualifies_fifo_readout_while_unqualified_fails() {
    let sdc = "create_clock -name wclk -period 10.0 [get_ports wclk]\n\
               create_clock -name rclk -period 13.0 [get_ports rclk]\n\
               set_clock_groups -asynchronous -group {wclk} -group {rclk}\n\
               set_input_delay -clock wclk 1.0 [get_ports {wpush wdata*}]\n\
               set_input_delay -clock rclk 1.0 [get_ports {rpop}]\n\
               set_output_delay -clock rclk 1.0 [get_ports {rdata*}]\n";

    let mk_sv = |mask_en_expr: &str| {
        format!(
            r#"
module onehot_mask_fifo_case (
    input  logic       wclk,
    input  logic       wrst_n,
    input  logic       wpush,
    input  logic [7:0] wdata,
    input  logic       rclk,
    input  logic       rrst_n,
    input  logic       rpop,
    output logic [7:0] rdata
);
    logic [2:0] wbin, wgray, rbin, rgray, wgray_s1, wgray_s2, rgray_s1, rgray_s2;
    logic [31:0] storage;
    logic [3:0] active;
    logic [7:0] out_q;
    wire wfull = (wgray == {{~rgray_s2[2:1], rgray_s2[0]}});
    wire avail = (wgray_s2 != rgray);
    wire do_pop = avail && rpop;
    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) begin
            wbin <= 3'd0; wgray <= 3'd0; rgray_s1 <= 3'd0; rgray_s2 <= 3'd0; storage <= 32'd0;
        end else begin
            rgray_s1 <= rgray; rgray_s2 <= rgray_s1;
            if (wpush && !wfull) begin
                storage[wbin[1:0]*8 +: 8] <= wdata;
                wbin  <= wbin + 3'd1;
                wgray <= (wbin + 3'd1) ^ ((wbin + 3'd1) >> 1);
            end
        end
    end
    wire [3:0] next_active = ({mask_en_expr}) ? (4'd1 << rbin[1:0]) : 4'd0;
    wire [7:0] muxed = (storage[7:0]   & {{8{{active[0]}}}}) |
                       (storage[15:8]  & {{8{{active[1]}}}}) |
                       (storage[23:16] & {{8{{active[2]}}}}) |
                       (storage[31:24] & {{8{{active[3]}}}});
    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) begin
            rbin <= 3'd0; rgray <= 3'd0; wgray_s1 <= 3'd0; wgray_s2 <= 3'd0;
            active <= 4'd0; out_q <= 8'd0;
        end else begin
            wgray_s1 <= wgray; wgray_s2 <= wgray_s1;
            active   <= next_active;
            out_q    <= muxed;
            if (do_pop) begin
                rbin  <= rbin + 3'd1;
                rgray <= (rbin + 3'd1) ^ ((rbin + 3'd1) >> 1);
            end
        end
    end
    assign rdata = out_q;
endmodule
"#
        )
    };

    let (p_good, _) = run_inline_structural("onehot_mask_fifo_case", &mk_sv("do_pop"), sdc, RunProfile::Benchmark);
    assert!(
        !p_good.hard_violations.iter().any(|f| f.code == "CDC-001"),
        "qualified registered one-hot mask readout must not emit CDC-001: {:?}",
        p_good.hard_violations
    );

    let (p_bad, _) = run_inline_structural("onehot_mask_fifo_case", &mk_sv("rpop"), sdc, RunProfile::Benchmark);
    assert!(
        p_bad.hard_violations.iter().any(|f| f.code == "CDC-001" && f.sink == "out_q"),
        "unqualified registered one-hot mask readout must still emit CDC-001: {:?}",
        p_bad.hard_violations
    );
}

#[test]
fn gated_mcp_capture_followed_by_pipeline_stage_defers_from_2ff_sync() {
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 13.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {send_en din*}]\n\
               set_input_delay -clock clk_b 1.0 [get_ports {local_en}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {dout*}]\n";

    let mk_sv = |gate_expr: &str| {
        format!(
            r#"
module mcp_pipe_stage_case (
    input  logic        clk_a,
    input  logic        rst_a_n,
    input  logic        send_en,
    input  logic [15:0] din,
    input  logic        clk_b,
    input  logic        rst_b_n,
    input  logic        local_en,
    output logic [15:0] dout
);
    logic req, ack, req_s1, req_s2, ack_s1, ack_s2, local_q;
    logic [15:0] batch, batch_meta, batch_sync;
    wire send_batch = (req == ack_s2) && send_en;
    wire take_batch = (req_s2 != ack);
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            req <= 1'b0; ack_s1 <= 1'b0; ack_s2 <= 1'b0; batch <= 16'd0;
        end else begin
            ack_s1 <= ack; ack_s2 <= ack_s1;
            if (send_batch) begin
                req   <= ~req;
                batch <= din;
            end
        end
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            req_s1 <= 1'b0; req_s2 <= 1'b0; ack <= 1'b0; local_q <= 1'b0;
            batch_meta <= 16'd0; batch_sync <= 16'd0;
        end else begin
            req_s1  <= req; req_s2 <= req_s1;
            ack     <= req_s2;
            local_q <= local_en;
            batch_meta <= ({gate_expr}) ? batch : 16'd0;
            batch_sync <= batch_meta;
        end
    end
    assign dout = batch_sync;
endmodule
"#
        )
    };

    let (p_good, _) = run_inline_structural("mcp_pipe_stage_case", &mk_sv("take_batch"), sdc, RunProfile::Benchmark);
    assert!(
        p_good.hard_violations.is_empty(),
        "MCP-gated capture + same-domain pipeline stage must not emit CDC-004/CDC-001: {:?}",
        p_good.hard_violations
    );
    assert!(
        p_good.payload_crossings.iter().any(|p| p.dst_name == "batch_meta"),
        "expected qualified MCP payload crossing on batch_meta: {:?}",
        p_good.payload_crossings
    );

    let (p_bad, _) = run_inline_structural("mcp_pipe_stage_case", &mk_sv("local_q"), sdc, RunProfile::Benchmark);
    assert!(
        p_bad.hard_violations.iter().any(|f| f.code == "CDC-001" && f.sink == "batch_meta"),
        "unqualified capture + pipeline stage must emit CDC-001 on batch_meta: {:?}",
        p_bad.hard_violations
    );
}

#[test]
fn proc_rom_non_pow2_gray_ring_passes_while_reachable_multibit_jump_fails() {
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 13.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_a_n inc}]\n\
               set_input_delay -clock clk_b 1.0 [get_ports {rst_b_n}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {g_out*}]\n";

    // Positive (C7a/C7b): 12-state symmetric 4-bit Gray ring (`case` LUT -> Yosys `proc_rom`
    // `$mem_v2` ROM) whose 4 unreachable states hit `default: 4'b0000`.
    let good_sv = r#"
module gray12_rom_ok (
    input  logic       clk_a,
    input  logic       rst_a_n,
    input  logic       inc,
    input  logic       clk_b,
    input  logic       rst_b_n,
    output logic [3:0] g_out
);
    logic [3:0] g_q, g_next, s1, s2;
    always_comb begin
        case (g_q)
            4'b0000: g_next = 4'b0001;
            4'b0001: g_next = 4'b0011;
            4'b0011: g_next = 4'b0010;
            4'b0010: g_next = 4'b0110;
            4'b0110: g_next = 4'b0100;
            4'b0100: g_next = 4'b1100;
            4'b1100: g_next = 4'b1101;
            4'b1101: g_next = 4'b1111;
            4'b1111: g_next = 4'b1110;
            4'b1110: g_next = 4'b1010;
            4'b1010: g_next = 4'b1000;
            4'b1000: g_next = 4'b0000;
            default: g_next = 4'b0000;
        endcase
    end
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) g_q <= 4'b0000;
        else if (inc) g_q <= g_next;
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin s1 <= 4'b0000; s2 <= 4'b0000; end
        else          begin s1 <= g_q; s2 <= s1; end
    end
    assign g_out = s2;
endmodule
"#;
    let (p_good, _) = run_inline_structural("gray12_rom_ok", good_sv, sdc, RunProfile::Benchmark);
    assert!(
        !p_good.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "12-state symmetric Gray ring LUT must not emit CDC-004: {:?}",
        p_good.hard_violations
    );

    // Negative: reachable 2-bit jump (`4'b0000 -> 4'b0011`) in the ROM LUT must still emit CDC-004.
    let bad_sv = good_sv.replace("4'b0000: g_next = 4'b0001;", "4'b0000: g_next = 4'b0011;");
    let (p_bad, _) = run_inline_structural("gray12_rom_ok", &bad_sv, sdc, RunProfile::Benchmark);
    assert!(
        p_bad.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "reachable 2-bit jump in ROM LUT must emit CDC-004: {:?}",
        p_bad.hard_violations
    );
}

#[test]
fn fsm_entry_guarded_fifo_readout_and_paired_4phase_bank_preserve_soundness() {
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 13.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_a_n push din*}]\n\
               set_input_delay -clock clk_b 1.0 [get_ports {rst_b_n local_go}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {out_bit}]\n";

    let mk_fsm_sv = |start_cond: &str| {
        format!(
            r#"
module fsm_fifo_guard_case (
    input  logic       clk_a,
    input  logic       rst_a_n,
    input  logic       push,
    input  logic [7:0] din,
    input  logic       clk_b,
    input  logic       rst_b_n,
    input  logic       local_go,
    output logic       out_bit
);
    logic [7:0] mem [0:1];
    logic [1:0] wbin, wgray, rbin, rgray, wgray_s1, wgray_s2, rgray_s1, rgray_s2;
    wire wfull  = (wgray == ~rgray_s2);
    wire avail  = (rgray != wgray_s2);
    wire [7:0] head = mem[rbin[0]];
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            wbin <= 2'd0; wgray <= 2'd0; rgray_s1 <= 2'd0; rgray_s2 <= 2'd0;
        end else begin
            rgray_s1 <= rgray; rgray_s2 <= rgray_s1;
            if (push && !wfull) begin
                mem[wbin[0]] <= din;
                wbin  <= wbin + 2'd1;
                wgray <= (wbin + 2'd1) ^ ((wbin + 2'd1) >> 1);
            end
        end
    end
    logic [1:0] st_q;
    logic [2:0] pos_q;
    logic       out_q;
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            rbin <= 2'd0; rgray <= 2'd0; wgray_s1 <= 2'd0; wgray_s2 <= 2'd0;
            st_q <= 2'd0; pos_q <= 3'd0; out_q <= 1'b0;
        end else begin
            wgray_s1 <= wgray; wgray_s2 <= wgray_s1;
            case (st_q)
                2'd0: if ({start_cond}) begin st_q <= 2'd1; pos_q <= 3'd0; end
                2'd1: begin
                    out_q <= head[pos_q];
                    if (pos_q == head[2:0]) begin
                        st_q  <= 2'd0;
                        rbin  <= rbin + 2'd1;
                        rgray <= (rbin + 2'd1) ^ ((rbin + 2'd1) >> 1);
                    end else begin
                        pos_q <= pos_q + 3'd1;
                    end
                end
                default: st_q <= 2'd0;
            endcase
        end
    end
    assign out_bit = out_q;
endmodule
"#
        )
    };
    let (p_fsm_ok, _) = run_inline_structural("fsm_fifo_guard_case", &mk_fsm_sv("avail"), sdc, RunProfile::Benchmark);
    assert!(
        !p_fsm_ok.hard_violations.iter().any(|f| f.code == "CDC-001"),
        "FSM whose IDLE->RUN transition is guarded by avail must not emit CDC-001: {:?}",
        p_fsm_ok.hard_violations
    );
    let (p_fsm_bad, _) = run_inline_structural("fsm_fifo_guard_case", &mk_fsm_sv("avail || local_go"), sdc, RunProfile::Benchmark);
    assert!(
        p_fsm_bad.hard_violations.iter().any(|f| f.code == "CDC-001"),
        "FSM with unguarded local_go entry must still emit CDC-001: {:?}",
        p_fsm_bad.hard_violations
    );

    // Positive (C9): paired 2-slot ping-pong 4-phase req/ack bank passes without CDC-004.
    let pp_ok_sv = r#"
module pingpong_4phase_ok (
    input  logic       clk_a,
    input  logic       rst_a_n,
    input  logic       push,
    input  logic [7:0] din,
    input  logic       clk_b,
    input  logic       rst_b_n,
    input  logic       local_go,
    output logic       out_bit
);
    logic [1:0] req_a, req_s1, req_s2, ack_b, ack_s1, ack_s2;
    logic       active_slot, waiting_q;
    wire slot0_free = !req_a[0] && !ack_s2[0];
    wire slot1_free = !req_a[1] && !ack_s2[1];
    wire pick = slot0_free ? 1'b0 : 1'b1;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            req_a <= 2'b00; ack_s1 <= 2'b00; ack_s2 <= 2'b00;
            active_slot <= 1'b0; waiting_q <= 1'b0;
        end else begin
            ack_s1 <= ack_b; ack_s2 <= ack_s1;
            if (!waiting_q && push && (slot0_free || slot1_free)) begin
                req_a[pick] <= 1'b1;
                active_slot <= pick;
                waiting_q   <= 1'b1;
            end else if (waiting_q && ack_s2[active_slot]) begin
                req_a[active_slot] <= 1'b0;
                waiting_q          <= 1'b0;
            end
        end
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            req_s1 <= 2'b00; req_s2 <= 2'b00; ack_b <= 2'b00; out_bit <= 1'b0;
        end else begin
            req_s1 <= req_a; req_s2 <= req_s1;
            if (req_s2[0] && !ack_b[0] && local_go) ack_b[0] <= 1'b1;
            else if (!req_s2[0])                    ack_b[0] <= 1'b0;
            if (req_s2[1] && !ack_b[1] && local_go) ack_b[1] <= 1'b1;
            else if (!req_s2[1])                    ack_b[1] <= 1'b0;
            out_bit <= ack_b[0] ^ ack_b[1] ^ din[0];
        end
    end
endmodule
"#;
    let (p_pp_ok, _) = run_inline_structural("pingpong_4phase_ok", pp_ok_sv, sdc, RunProfile::Benchmark);
    assert!(
        !p_pp_ok.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "paired 2-slot ping-pong 4-phase req/ack bank must not emit CDC-004: {:?}",
        p_pp_ok.hard_violations
    );

    // Negative (C9): unpaired 2-bit binary counter must still emit CDC-004.
    let pp_bad_sv = r#"
module bin_cnt_cdc004_bad (
    input  logic       clk_a,
    input  logic       rst_a_n,
    input  logic       push,
    input  logic [7:0] din,
    input  logic       clk_b,
    input  logic       rst_b_n,
    input  logic       local_go,
    output logic       out_bit
);
    logic [1:0] cnt_a, s1, s2;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) cnt_a <= 2'd0;
        else if (push) cnt_a <= cnt_a + 2'd1;
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin s1 <= 2'd0; s2 <= 2'd0; out_bit <= 1'b0; end
        else begin s1 <= cnt_a; s2 <= s1; out_bit <= (s2 == 2'd3) && local_go && din[0]; end
    end
endmodule
"#;
    let (p_pp_bad, _) = run_inline_structural("bin_cnt_cdc004_bad", pp_bad_sv, sdc, RunProfile::Benchmark);
    assert!(
        p_pp_bad.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "2-bit binary counter must still emit CDC-004: {:?}",
        p_pp_bad.hard_violations
    );

    // Regression: mutually-referencing FSM flops through mux/logic_and must respect flop_budget
    // and never trigger infinite recursion / stack overflow in eval_fsm_leave_reset_mask.
    let mutual_fsm_sv = r#"
module mutual_fsm_no_stack_overflow (
    input  logic       clk_a,
    input  logic       rst_a_n,
    input  logic       push,
    input  logic [7:0] din,
    input  logic       clk_b,
    input  logic       rst_b_n,
    input  logic       local_go,
    output logic       out_bit
);
    logic [7:0] data_a;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) data_a <= 8'd0;
        else if (push) data_a <= din;
    end
    logic st_a, st_b, out_q;
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            st_a  <= 1'b0;
            st_b  <= 1'b0;
            out_q <= 1'b0;
        end else begin
            st_a <= st_b ? local_go : (!st_a && local_go);
            st_b <= st_a ? 1'b1 : (local_go && st_b);
            if (st_a && st_b) out_q <= data_a[0];
        end
    end
    assign out_bit = out_q;
endmodule
"#;
    let (p_mut, _) = run_inline_structural(
        "mutual_fsm_no_stack_overflow",
        mutual_fsm_sv,
        sdc,
        RunProfile::Benchmark,
    );
    assert!(
        p_mut.hard_violations.iter().any(|f| f.code == "CDC-001"),
        "mutually-referencing unguarded local FSM flops must terminate without stack overflow and emit CDC-001: {:?}",
        p_mut.hard_violations
    );
}

#[test]
fn indexed_toggle_ring_binary_indexed_gray_lut_and_3rd_domain_4phase_observer_preserve_soundness() {
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 13.0 [get_ports clk_b]\n\
               create_clock -name clk_c -period 17.0 [get_ports clk_c]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b} -group {clk_c}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_a_n fire}]\n\
               set_input_delay -clock clk_b 1.0 [get_ports {rst_b_n ack_go}]\n\
               set_input_delay -clock clk_c 1.0 [get_ports {rst_c_n}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {out_b*}]\n\
               set_output_delay -clock clk_c 1.0 [get_ports {out_c}]\n";

    // 1. 16-bit indexed single-bit toggle ring (`req_tog[ptr] <= ~req_tog[ptr]`) passes without CDC-004
    let tog16_sv = r#"
module tog16_ring_ok (
    input  logic        clk_a,
    input  logic        rst_a_n,
    input  logic        fire,
    input  logic        clk_b,
    input  logic        rst_b_n,
    input  logic        ack_go,
    input  logic        clk_c,
    input  logic        rst_c_n,
    output logic [15:0] out_b,
    output logic        out_c
);
    logic [3:0]  ptr_a;
    logic [15:0] req_tog, req_s1, req_s2;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin ptr_a <= 4'd0; req_tog <= 16'd0; end
        else if (fire) begin
            req_tog[ptr_a] <= ~req_tog[ptr_a];
            ptr_a          <= ptr_a + 4'd1;
        end
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin req_s1 <= 16'd0; req_s2 <= 16'd0; out_b <= 16'd0; end
        else begin req_s1 <= req_tog; req_s2 <= req_s1; out_b <= req_s2 & {16{ack_go}}; end
    end
    always_ff @(posedge clk_c or negedge rst_c_n) begin
        if (!rst_c_n) out_c <= 1'b0;
        else          out_c <= 1'b1;
    end
endmodule
"#;
    let (p_t16, _) = run_inline_structural("tog16_ring_ok", tog16_sv, sdc, RunProfile::Benchmark);
    assert!(
        !p_t16.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "16-bit indexed single-bit toggle ring must not emit CDC-004: {:?}",
        p_t16.hard_violations
    );

    // 2. Binary-indexed 12-state Gray LUT (`ridx_next -> lut(ridx_next)`) passes, while a 2-bit jump fails.
    let lut_good_sv = r#"
module idx_gray12_lut_case (
    input  logic        clk_a,
    input  logic        rst_a_n,
    input  logic        fire,
    input  logic        clk_b,
    input  logic        rst_b_n,
    input  logic        ack_go,
    input  logic        clk_c,
    input  logic        rst_c_n,
    output logic [15:0] out_b,
    output logic        out_c
);
    logic [3:0] ridx_q, rgray_q, s1, s2;
    wire  [3:0] ridx_next = !fire ? ridx_q : (ridx_q == 4'd11) ? 4'd0 : (ridx_q + 4'd1);
    wire  [3:0] rgray_next =
        (ridx_next == 4'd0)  ? 4'b0000 :
        (ridx_next == 4'd1)  ? 4'b0001 :
        (ridx_next == 4'd2)  ? 4'b0101 :
        (ridx_next == 4'd3)  ? 4'b0100 :
        (ridx_next == 4'd4)  ? 4'b0110 :
        (ridx_next == 4'd5)  ? 4'b0111 :
        (ridx_next == 4'd6)  ? 4'b1111 :
        (ridx_next == 4'd7)  ? 4'b1110 :
        (ridx_next == 4'd8)  ? 4'b1100 :
        (ridx_next == 4'd9)  ? 4'b1101 :
        (ridx_next == 4'd10) ? 4'b1001 :
        (ridx_next == 4'd11) ? 4'b1000 : 4'b0000;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin ridx_q <= 4'd0; rgray_q <= 4'b0000; end
        else          begin ridx_q <= ridx_next; rgray_q <= rgray_next; end
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin s1 <= 4'd0; s2 <= 4'd0; out_b <= 16'd0; end
        else          begin s1 <= rgray_q; s2 <= s1; out_b <= {12'd0, s2 & {4{ack_go}}}; end
    end
    always_ff @(posedge clk_c or negedge rst_c_n) begin
        if (!rst_c_n) out_c <= 1'b0;
        else          out_c <= 1'b1;
    end
endmodule
"#;
    let (p_lg, _) = run_inline_structural("idx_gray12_lut_case", lut_good_sv, sdc, RunProfile::Benchmark);
    assert!(
        !p_lg.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "binary-indexed 12-state symmetric Gray LUT must not emit CDC-004: {:?}",
        p_lg.hard_violations
    );
    let lut_bad_sv = lut_good_sv.replace("4'd1)  ? 4'b0001", "4'd1)  ? 4'b0011");
    let (p_lb, _) = run_inline_structural("idx_gray12_lut_case", &lut_bad_sv, sdc, RunProfile::Benchmark);
    assert!(
        p_lb.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "binary-indexed LUT with reachable 2-bit jump must emit CDC-004: {:?}",
        p_lb.hard_violations
    );

    // 3. 3rd-domain observer of a certified paired 4-phase bank splits cleanly without CDC-004.
    let obs3_sv = r#"
module obs3_4phase_ok (
    input  logic        clk_a,
    input  logic        rst_a_n,
    input  logic        fire,
    input  logic        clk_b,
    input  logic        rst_b_n,
    input  logic        ack_go,
    input  logic        clk_c,
    input  logic        rst_c_n,
    output logic [15:0] out_b,
    output logic        out_c
);
    logic [1:0] req_a, req_s1, req_s2, ack_b, ack_s1, ack_s2, ack_c1, ack_c2;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin req_a <= 2'b00; ack_s1 <= 2'b00; ack_s2 <= 2'b00; end
        else begin
            ack_s1 <= ack_b; ack_s2 <= ack_s1;
            if (!req_a[0] && !ack_s2[0] && fire) req_a[0] <= 1'b1;
            else if (req_a[0] && ack_s2[0])      req_a[0] <= 1'b0;
            if (!req_a[1] && !ack_s2[1] && !fire) req_a[1] <= 1'b1;
            else if (req_a[1] && ack_s2[1])       req_a[1] <= 1'b0;
        end
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin req_s1 <= 2'b00; req_s2 <= 2'b00; ack_b <= 2'b00; out_b <= 16'd0; end
        else begin
            req_s1 <= req_a; req_s2 <= req_s1;
            if (req_s2[0] && !ack_b[0] && ack_go) ack_b[0] <= 1'b1;
            else if (!req_s2[0])                  ack_b[0] <= 1'b0;
            if (req_s2[1] && !ack_b[1] && ack_go) ack_b[1] <= 1'b1;
            else if (!req_s2[1])                  ack_b[1] <= 1'b0;
            out_b <= {14'd0, ack_b};
        end
    end
    always_ff @(posedge clk_c or negedge rst_c_n) begin
        if (!rst_c_n) begin ack_c1 <= 2'b00; ack_c2 <= 2'b00; out_c <= 1'b0; end
        else begin ack_c1 <= ack_b; ack_c2 <= ack_c1; out_c <= ack_c2[0] ^ ack_c2[1]; end
    end
endmodule
"#;
    let (p_o3, _) = run_inline_structural("obs3_4phase_ok", obs3_sv, sdc, RunProfile::Benchmark);
    assert!(
        !p_o3.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "3rd-domain observer of certified paired 4-phase bank must not emit CDC-004: {:?}",
        p_o3.hard_violations
    );

    // 4. Split (slot[2:0], phase) 12-state symmetric Gray LUT passes, while a 2-bit jump fails.
    let split_lut_good_sv = r#"
module split_gray12_lut_case (
    input  logic        clk_a,
    input  logic        rst_a_n,
    input  logic        fire,
    input  logic        clk_b,
    input  logic        rst_b_n,
    input  logic        ack_go,
    input  logic        clk_c,
    input  logic        rst_c_n,
    output logic [15:0] out_b,
    output logic        out_c
);
    logic [2:0] slot_q, slot_next, base;
    logic       phase_q, phase_next;
    logic [3:0] gray_q, gray_next, s1, s2;
    always_comb begin
        if (slot_q == 3'd5) begin slot_next = 3'd0; phase_next = ~phase_q; end
        else                begin slot_next = slot_q + 3'd1; phase_next = phase_q; end
        case (slot_next)
            3'd0: base = 3'b000;
            3'd1: base = 3'b001;
            3'd2: base = 3'b011;
            3'd3: base = 3'b010;
            3'd4: base = 3'b110;
            3'd5: base = 3'b100;
            default: base = 3'b000;
        endcase
        gray_next = phase_next ? {1'b1, ~base[2], base[1:0]} : {1'b0, base};
    end
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin slot_q <= 3'd0; phase_q <= 1'b0; gray_q <= 4'b0000; end
        else if (fire) begin slot_q <= slot_next; phase_q <= phase_next; gray_q <= gray_next; end
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin s1 <= 4'd0; s2 <= 4'd0; out_b <= 16'd0; end
        else          begin s1 <= gray_q; s2 <= s1; out_b <= {12'd0, s2 & {4{ack_go}}}; end
    end
    always_ff @(posedge clk_c or negedge rst_c_n) begin
        if (!rst_c_n) out_c <= 1'b0;
        else          out_c <= 1'b1;
    end
endmodule
"#;
    let (p_sg, _) = run_inline_structural("split_gray12_lut_case", split_lut_good_sv, sdc, RunProfile::Benchmark);
    assert!(
        !p_sg.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "split (slot, phase) 12-state symmetric Gray LUT must not emit CDC-004: {:?}",
        p_sg.hard_violations
    );
    let split_lut_bad_sv = split_lut_good_sv.replace("3'd1: base = 3'b001;", "3'd1: base = 3'b011;");
    let (p_sb, _) = run_inline_structural("split_gray12_lut_case", &split_lut_bad_sv, sdc, RunProfile::Benchmark);
    assert!(
        p_sb.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "split (slot, phase) LUT with reachable 2-bit jump must emit CDC-004: {:?}",
        p_sb.hard_violations
    );
}
