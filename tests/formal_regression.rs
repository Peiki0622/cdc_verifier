//! Multi-clock formal proof engine regression suite:
//! - Bidirectional `proven` and `cex` verification across all 6 obligation kinds
//!   (`OBL-GRAY` / `OBL-RECONV` / `OBL-STABILITY` / `OBL-PULSE` / `OBL-HANDSHAKE` / `OBL-FIFO`)
//! - Counterexample VCD witness existence and non-empty timestamp frames
//! - Equivalence-class reduction and `Verdict::Pass` on both golden reference designs
//!   (`gals_async_vc_router_5p` and `axi4l_async_xbar_4x4`) across `engineer` and `benchmark`

use cdc_verifier::config::CdcConfig;
use cdc_verifier::corpus::discover_cases;
use cdc_verifier::corpus::runner::{
    format_report, run_corpus, summarize, CaseOutcome, QualificationSummary, RunnerOptions,
};
use cdc_verifier::corpus::Case;
use cdc_verifier::formal::{FormalOutcome, FormalRunOptions, ObligationKind};
use cdc_verifier::model::{EngineStatus, RunProfile, Verdict};
use cdc_verifier::pipeline::run::{load_or_elaborate, run_lint, run_lint_on_netlist, LintRequest};
use cdc_verifier::setup::sdc::SdcConstraints;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// Guard multi-worker SBY tests so total solver concurrency never exceeds 3 cores under `--test-threads=3`.
static FORMAL_POOL_LOCK: Mutex<()> = Mutex::new(());

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn formal_cex_emits_valid_vcd_witness_and_report_fields() {
    let _guard = FORMAL_POOL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let case_dir = repo_root().join("corpus/buggy/manual/b_sem_reconv_skew");
    let sdc = SdcConstraints::load(&case_dir.join("design.sdc")).expect("load SDC");
    let tmp = tempfile::tempdir().expect("tempdir");

    let req = LintRequest {
        top: Some("b_sem_reconv_skew".into()),
        rtl_files: vec![case_dir.join("dut.sv")],
        sdc: Some(sdc),
        profile: RunProfile::Engineer,
        formal: Some(FormalRunOptions {
            keep_work_dir: Some(tmp.path().to_path_buf()),
            max_workers: 1,
            ..FormalRunOptions::default()
        }),
        ..LintRequest::default()
    };

    let out = run_lint(&req, None, None).expect("run_lint with formal");
    assert_eq!(out.report.verdict, Verdict::Fail);
    assert_eq!(out.report.engines.get("formal"), Some(&EngineStatus::Fail));
    let fs = out.report.formal.as_ref().expect("formal summary present");
    assert_eq!(fs.counterexamples, 1);

    let formal_finding = out
        .report
        .findings
        .iter()
        .find(|f| f.engine == "formal" && f.code == "CDC-006")
        .expect("formal CDC-006 finding");
    let vcd_path = PathBuf::from(formal_finding.witness.as_ref().expect("VCD witness path"));
    assert!(
        vcd_path.is_file(),
        "VCD file must exist: {}",
        vcd_path.display()
    );
    let vcd_text = fs::read_to_string(&vcd_path).expect("read VCD");
    assert!(
        vcd_text.lines().any(|l| l.starts_with('#')),
        "VCD must contain timestamp frames"
    );
}

const FORMAL_SAMPLE_IDS: [&str; 12] = [
    "v_bus_gray_counter4",
    "b_sem_fake_gray_attr",
    "v_reconv_mutex_fsm",
    "b_sem_reconv_skew",
    "v_mcp_gated_bus_hold",
    "rbcdc.bad_functional_datahold_enable",
    "v_single_pulse_stretch",
    "b_sem_fast_to_slow_pulse",
    "v_hs_4phase_req_ack",
    "b_sem_handshake_data_change",
    "v_fifo_almost_full",
    "b_sem_fifo_full_off_by_one",
];

struct CachedFormalCorpusRun {
    outcomes: Vec<CaseOutcome>,
    summary: QualificationSummary,
    report: String,
    wall_ms: u64,
    run_full: bool,
}

static FORMAL_CORPUS_RUN: OnceLock<CachedFormalCorpusRun> = OnceLock::new();

fn is_full_formal_run() -> bool {
    !cfg!(debug_assertions) || std::env::var("CDC_FORMAL_FULL").ok().as_deref() == Some("1")
}

fn select_formal_debug_sample(all_cases: Vec<Case>) -> Vec<Case> {
    all_cases
        .into_iter()
        .filter(|c| FORMAL_SAMPLE_IDS.contains(&c.spec.id.as_str()))
        .collect()
}

fn shared_formal_corpus_run() -> &'static CachedFormalCorpusRun {
    FORMAL_CORPUS_RUN.get_or_init(|| {
        let _guard = FORMAL_POOL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let all_cases = discover_cases(&repo_root().join("corpus")).expect("discover corpus");
        let run_full = is_full_formal_run();
        let selected = if run_full {
            all_cases
        } else {
            select_formal_debug_sample(all_cases)
        };
        let (outcomes, wall_ms) = run_corpus(
            &selected,
            &RunnerOptions {
                jobs: 3,
                filter: None,
                timeout_sec: 60,
                formal_only: true,
                ..RunnerOptions::default()
            },
        )
        .expect("run_corpus");
        let summary = summarize(&outcomes, wall_ms);
        let report = format_report(&summary, &outcomes, false);
        CachedFormalCorpusRun {
            outcomes,
            summary,
            report,
            wall_ms,
            run_full,
        }
    })
}

#[test]
fn formal_debug_sample_selection_covers_all_ids() {
    let subset =
        select_formal_debug_sample(discover_cases(&repo_root().join("corpus")).expect("discover"));
    let got: BTreeSet<&str> = subset.iter().map(|c| c.spec.id.as_str()).collect();
    let want: BTreeSet<&str> = FORMAL_SAMPLE_IDS.into_iter().collect();
    assert_eq!(got, want);
    assert!(subset.iter().all(|c| c.spec.expect.formal.is_some()));
}

#[test]
fn formal_corpus_execution_matches_expected_scope() {
    let run = shared_formal_corpus_run();
    if run.run_full {
        assert!(
            run.outcomes.len() >= 39,
            "expected >= 39 formal-qualified cases, got {}",
            run.outcomes.len()
        );
    } else {
        let want: BTreeSet<&str> = FORMAL_SAMPLE_IDS.into_iter().collect();
        let got: BTreeSet<&str> = run.outcomes.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(
            got, want,
            "debug formal sample executed unexpected case set"
        );
    }
}

#[test]
fn formal_corpus_gates_and_rule_coverage_pass() {
    let run = shared_formal_corpus_run();
    let gates = run.summary.gate_failures(0.95);
    assert!(
        gates.is_empty(),
        "formal qualification gates failed: {gates:?}\n\n{}",
        run.report
    );
    if run.run_full {
        for code in [
            "CDC-004", "CDC-006", "CDC-012", "CDC-013", "CDC-014", "CDC-015",
        ] {
            assert!(
                run.summary.rule_coverage.contains_key(code),
                "formal subset missing rule family `{code}`: {:?}",
                run.summary.rule_coverage
            );
        }
        assert!(
            run.wall_ms <= 180_000,
            "formal qualification subset exceeded 180s budget ({} ms)\n\n{}",
            run.wall_ms,
            run.report
        );
    }
}

#[test]
fn corpus_runner_profile_order_independence() {
    use cdc_verifier::corpus::runner::{run_case, OutcomeKind};

    let tmp = tempfile::tempdir().expect("tempdir");
    fs::write(
        tmp.path().join("dut.sv"),
        "module waiver_prof_order (\n\
         input logic clk_a, clk_b, rst_n, d_in, output logic q_out\n\
         );\n\
         logic a_q;\n\
         always_ff @(posedge clk_a or negedge rst_n) if (!rst_n) a_q <= 1'b0; else a_q <= d_in;\n\
         always_ff @(posedge clk_b or negedge rst_n) if (!rst_n) q_out <= 1'b0; else q_out <= a_q;\n\
         endmodule\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("design.sdc"),
        "create_clock -name clk_a -period 10 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay 1 -clock clk_a [get_ports {rst_n d_in}]\n\
         set_output_delay 1 -clock clk_b [get_ports q_out]\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("waivers.yaml"),
        "waivers:\n  - rule_id: CDC-001\n    reason: reviewed static strap in engineer profile\n",
    )
    .unwrap();

    let run_order = |profiles_json: &str| {
        let case_path = tmp.path().join("case.json");
        fs::write(
            &case_path,
            format!(
                r#"{{
  "schema": "cdc-corpus/1",
  "id": "b_prof_order_waiver",
  "kind": "buggy",
  "family": "single_bit",
  "origin": {{ "type": "self" }},
  "design": {{ "top": "waiver_prof_order", "files": ["dut.sv"] }},
  "constraints": {{ "sdc": "design.sdc", "waivers": "waivers.yaml" }},
  "run": {{ "profiles": {profiles_json} }},
  "expect": {{
    "verdict": {{ "engineer": "pass", "benchmark": "fail" }},
    "require": [{{ "rule": "CDC-001", "profile": "benchmark" }}]
  }},
  "status": "active"
}}"#
            ),
        )
        .unwrap();
        let case = Case::load(&case_path).expect("load case");
        run_case(&case, 30)
    };

    let eng_first = run_order(r#"["engineer", "benchmark"]"#);
    let bm_first = run_order(r#"["benchmark", "engineer"]"#);
    assert_eq!(eng_first.outcome, OutcomeKind::Pass, "{eng_first:?}");
    assert_eq!(bm_first.outcome, OutcomeKind::Pass, "{bm_first:?}");
    assert_eq!(eng_first.runs[0].verdict.as_deref(), Some("pass"));
    assert_eq!(eng_first.runs[1].verdict.as_deref(), Some("fail"));
    assert_eq!(bm_first.runs[0].verdict.as_deref(), Some("fail"));
    assert_eq!(bm_first.runs[1].verdict.as_deref(), Some("pass"));
}

#[test]
fn formal_benchmark_gray_escalation_is_independent_of_profile_order() {
    let _guard = FORMAL_POOL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().expect("tempdir");
    let sv_path = tmp.path().join("dut.sv");
    let cfg_path = tmp.path().join("cfg.cdc.json");
    fs::write(
        &sv_path,
        "module attr_gray_prof_order (\n\
         input logic clk_a, clk_b, rst_n, en, output logic [2:0] q_out\n\
         );\n\
         (* cdc_gray = \"true\" *) logic [2:0] bus_q;\n\
         (* keep = \"true\" *) logic [2:0] s1_q, s2_q;\n\
         always_ff @(posedge clk_a or negedge rst_n)\n\
             if (!rst_n) bus_q <= 3'd0; else if (en) bus_q <= bus_q + 3'd3;\n\
         always_ff @(posedge clk_b or negedge rst_n)\n\
             if (!rst_n) begin s1_q <= 3'd0; s2_q <= 3'd0; end\n\
             else        begin s1_q <= bus_q; s2_q <= s1_q; end\n\
         assign q_out = s2_q;\n\
         endmodule\n",
    )
    .unwrap();
    fs::write(
        &cfg_path,
        r#"{
  "schema_version": "0.1",
  "top_module": "attr_gray_prof_order",
  "mode": "multi_clock_cdc",
  "clocks": [
    { "port": "clk_a", "width": 1, "domain_prefix": "A", "edge": "posedge" },
    { "port": "clk_b", "width": 1, "domain_prefix": "B", "edge": "posedge" }
  ],
  "resets": [
    { "port": "rst_n", "width": 1, "domain_prefix": "A", "active_low": true, "sync_release": true }
  ],
  "port_domain_rules": [
    { "port_prefix": "en", "domain_prefix": "A", "lanes": 1 },
    { "port_prefix": "q_out", "domain_prefix": "B", "lanes": 1 }
  ],
  "policy": {
    "enable_formal_gray": false
  }
}"#,
    )
    .unwrap();

    let cfg = CdcConfig::load(&cfg_path).unwrap();
    let mut fopts = FormalRunOptions::from_policy(&cfg.policy);
    fopts.max_workers = 1;
    let base_req = LintRequest {
        top: Some("attr_gray_prof_order".into()),
        rtl_files: vec![sv_path],
        config: Some(cfg),
        formal: Some(fopts),
        ..LintRequest::default()
    };
    let (nl, _, _, _) = load_or_elaborate(&base_req).unwrap();

    for order in [
        [RunProfile::Engineer, RunProfile::Benchmark],
        [RunProfile::Benchmark, RunProfile::Engineer],
    ] {
        for profile in order {
            let mut req = base_req.clone();
            req.profile = profile;
            let (_, _, rep) = run_lint_on_netlist(&nl, &req, None, None).unwrap();
            match profile {
                RunProfile::Engineer => assert_eq!(rep.verdict, Verdict::Pass),
                RunProfile::Benchmark => {
                    assert_eq!(rep.verdict, Verdict::Fail);
                    assert!(rep.findings.iter().any(|f| f.code == "CDC-004"));
                }
            }
        }
    }
}

#[test]
fn golden_projects_formal_pass_both_profiles() {
    let run_projects =
        !cfg!(debug_assertions) || std::env::var("CDC_FORMAL_FULL").ok().as_deref() == Some("1");
    if !run_projects {
        return;
    }
    let _guard = FORMAL_POOL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let root = repo_root();
    let targets = [
        (
            root.join("corpus/projects/p_router_golden/gals_async_vc_router_5p.cdc.json"),
            root.join("corpus/projects/p_router_golden/rtl/filelist.f"),
            4usize,
        ),
        (
            root.join("corpus/projects/p_xbar_golden/axi4l_async_xbar_4x4.cdc.json"),
            root.join("corpus/projects/p_xbar_golden/rtl/filelist.f"),
            12usize,
        ),
    ];

    for (cfg_path, fl_path, max_classes) in targets {
        let cfg = CdcConfig::load(&cfg_path).expect("load project cdc config");
        let base_req = LintRequest {
            top: Some(cfg.top_module.clone()),
            filelist: Some(fl_path.clone()),
            config: Some(cfg.clone()),
            profile: RunProfile::Engineer,
            ..LintRequest::default()
        };
        let (nl, _, _, _) = load_or_elaborate(&base_req).expect("elaborate golden design");

        for profile in [RunProfile::Engineer, RunProfile::Benchmark] {
            let mut req = base_req.clone();
            req.profile = profile;
            req.formal = Some(FormalRunOptions::from_policy(&cfg.policy));
            let (_, _, report) = run_lint_on_netlist(&nl, &req, None, None).unwrap();
            let formal = report.formal.as_ref().expect("formal summary");
            assert_eq!(formal.counterexamples, 0);
            assert!(!formal.has_inconclusive());
            assert!(
                formal.equiv_classes <= max_classes && formal.equiv_reduced > 0,
                "expected equivalence reduction on {} ({:?}), got classes={} reduced={}",
                cfg.top_module,
                profile,
                formal.equiv_classes,
                formal.equiv_reduced
            );
            assert_eq!(
                report.verdict,
                Verdict::Pass,
                "{} failed in {:?}: {:?}",
                cfg.top_module,
                profile,
                report.findings
            );
        }
    }
}

#[test]
fn wide_100_to_1_clock_ratio_stability_proof_catches_20_cycle_hold_bug() {
    let _guard = FORMAL_POOL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let sv = r#"
module wide_ratio_short_hold (
    input  logic       clk_fast,
    input  logic       clk_slow,
    input  logic       rst_n,
    input  logic       start_in,
    input  logic [7:0] pay_in,
    output logic [7:0] cap_out
);
    logic [4:0] hold_cnt;
    logic       req_q;
    logic [7:0] pay_q;
    always_ff @(posedge clk_fast or negedge rst_n) begin
        if (!rst_n) begin
            hold_cnt <= 5'd0;
            req_q    <= 1'b0;
            pay_q    <= 8'd0;
        end else if (hold_cnt == 5'd0) begin
            if (start_in) begin
                hold_cnt <= 5'd20;
                req_q    <= 1'b1;
                pay_q    <= pay_in;
            end else begin
                req_q <= 1'b0;
            end
        end else begin
            hold_cnt <= hold_cnt - 5'd1;
            if (hold_cnt == 5'd1) begin
                pay_q <= ~pay_q;
            end
        end
    end

    logic req_s1, req_s2;
    always_ff @(posedge clk_slow or negedge rst_n) begin
        if (!rst_n) begin
            req_s1  <= 1'b0;
            req_s2  <= 1'b0;
            cap_out <= 8'd0;
        end else begin
            req_s1 <= req_q;
            req_s2 <= req_s1;
            if (req_s2) cap_out <= pay_q;
        end
    end
endmodule
"#;
    let sdc = SdcConstraints::parse(
        "create_clock -name clk_fast -period 1.0 [get_ports clk_fast]\n\
         create_clock -name clk_slow -period 100.0 [get_ports clk_slow]\n\
         set_clock_groups -asynchronous -group {clk_fast} -group {clk_slow}\n\
         set_input_delay -clock clk_fast 0.2 [get_ports {rst_n start_in pay_in*}]\n\
         set_output_delay -clock clk_slow 1.0 [get_ports {cap_out*}]\n",
    )
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("wide_ratio_short_hold.sv");
    fs::write(&sv_path, sv).unwrap();
    let out = run_lint(
        &LintRequest {
            top: Some("wide_ratio_short_hold".into()),
            rtl_files: vec![sv_path],
            sdc: Some(sdc),
            profile: RunProfile::Engineer,
            formal: Some(FormalRunOptions {
                bmc_depth: 52,
                max_workers: 1,
                stability: true,
                filter_kind: Some(ObligationKind::Stability),
                ..FormalRunOptions::default()
            }),
            ..LintRequest::default()
        },
        None,
        None,
    )
    .expect("run wide-ratio stability check");
    let fs = out.report.formal.as_ref().expect("formal summary");
    assert!(
        fs.results
            .iter()
            .any(|r| r.kind == ObligationKind::Stability && r.outcome == FormalOutcome::Counterexample),
        "100:1 clock ratio must not clamp source-to-destination ratio to 16 and hide a 20-cycle hold bug: {:?}",
        fs.results
    );
}

#[test]
fn third_domain_sync_into_source_does_not_misclassify_open_loop_payload_as_handshake() {
    use cdc_verifier::formal::obligations::{generate_obligations, ObligationOptions};
    use cdc_verifier::setup::census::{run_setup, SetupOptions};
    use cdc_verifier::structural::classifier::run_structural_analysis;
    use cdc_verifier::structural::sync_detect::StructuralOptions;

    let sv = r#"
module three_dom_open_loop (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       clk_c,
    input  logic       rst_n,
    input  logic       trig_c,
    input  logic [3:0] pay_in,
    output logic [3:0] dst_b
);
    logic c_q;
    always_ff @(posedge clk_c or negedge rst_n)
        if (!rst_n) c_q <= 1'b0; else c_q <= trig_c;

    logic c_a1, c_a2, req_a;
    logic [3:0] pay_a;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            c_a1  <= 1'b0;
            c_a2  <= 1'b0;
            req_a <= 1'b0;
            pay_a <= 4'd0;
        end else begin
            c_a1  <= c_q;
            c_a2  <= c_a1;
            req_a <= c_a2;
            pay_a <= pay_in;
        end
    end

    logic req_b1, req_b2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            req_b1 <= 1'b0;
            req_b2 <= 1'b0;
            dst_b  <= 4'd0;
        end else begin
            req_b1 <= req_a;
            req_b2 <= req_b1;
            if (req_b2) dst_b <= pay_a;
        end
    end
endmodule
"#;
    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         create_clock -name clk_c -period 18.0 [get_ports clk_c]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b} -group {clk_c}\n\
         set_input_delay -clock clk_a 1.0 [get_ports {rst_n pay_in*}]\n\
         set_input_delay -clock clk_c 1.0 [get_ports trig_c]\n\
         set_output_delay -clock clk_b 1.0 [get_ports {dst_b*}]\n",
    )
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("three_dom_open_loop.sv");
    fs::write(&sv_path, sv).unwrap();
    let (nl, _, _, _) = load_or_elaborate(&LintRequest {
        top: Some("three_dom_open_loop".into()),
        rtl_files: vec![sv_path],
        sdc: Some(sdc.clone()),
        ..LintRequest::default()
    })
    .unwrap();
    let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
    let plan = run_structural_analysis(&nl, &setup, &StructuralOptions::default());
    let obls = generate_obligations(&nl, &setup, &plan, ObligationOptions::default());
    assert!(
        obls.iter().any(|o| o.kind == ObligationKind::Stability),
        "expected OBL-STABILITY for clk_a -> clk_b payload gated via clk_c -> clk_a: {obls:?}"
    );
    assert!(
        !obls.iter().any(|o| o.kind == ObligationKind::Handshake),
        "clk_c -> clk_a synchronizer must not classify clk_a -> clk_b payload as OBL-HANDSHAKE: {obls:?}"
    );
}

#[test]
fn payload_obligation_classification_is_invariant_to_fifo_or_buf_signal_names() {
    use cdc_verifier::formal::obligations::{generate_obligations, ObligationOptions};
    use cdc_verifier::model::SyncScheme;

    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports {rst_n en_in pay_in*}]\n\
         set_output_delay -clock clk_b 1.0 [get_ports {dst_out*}]\n",
    )
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();

    for reg_name in ["pay_q", "data_buf", "fifo_word", "ram_stage", "mem_shadow"] {
        let sv = format!(
            r#"
module mcp_rename_invariance (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       en_in,
    input  logic [7:0] pay_in,
    output logic [7:0] dst_out
);
    logic       en_q;
    logic [7:0] {reg_name};
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            en_q       <= 1'b0;
            {reg_name} <= 8'd0;
        end else begin
            en_q       <= en_in;
            {reg_name} <= pay_in;
        end
    end

    (* cdc_sync = "true" *) logic en_s1, en_s2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            en_s1   <= 1'b0;
            en_s2   <= 1'b0;
            dst_out <= 8'd0;
        end else begin
            en_s1 <= en_q;
            en_s2 <= en_s1;
            if (en_s2) dst_out <= {reg_name};
        end
    end
endmodule
"#
        );
        let sv_path = tmp.path().join(format!("{reg_name}.sv"));
        fs::write(&sv_path, sv).unwrap();
        let out = run_lint(
            &LintRequest {
                top: Some("mcp_rename_invariance".into()),
                rtl_files: vec![sv_path],
                sdc: Some(sdc.clone()),
                ..LintRequest::default()
            },
            None,
            None,
        )
        .unwrap();
        assert_eq!(out.plan.payload_crossings.len(), 1, "{reg_name}");
        assert_eq!(
            out.plan.payload_crossings[0].scheme,
            SyncScheme::McpEnable,
            "register name `{reg_name}` must not misclassify MCP payload as AsyncFifoMem"
        );
        let obls = generate_obligations(
            &out.netlist,
            &out.setup,
            &out.plan,
            ObligationOptions {
                stability: true,
                ..ObligationOptions::default()
            },
        );
        assert!(
            obls.iter().any(|o| o.kind == ObligationKind::Stability),
            "register name `{reg_name}` must not suppress OBL-STABILITY: {obls:?}"
        );
    }
}

#[test]
fn generate_obligations_defers_cone_isomorphism_keys_until_formal_preparation() {
    use cdc_verifier::formal::obligations::{
        generate_obligations, populate_equiv_keys_until, ObligationOptions,
    };

    let dir = repo_root().join("corpus/valid/v_mcp_gated_bus_hold");
    let sdc = SdcConstraints::load(&dir.join("design.sdc")).unwrap();
    let out = run_lint(
        &LintRequest {
            top: Some("v_mcp_gated_bus_hold".into()),
            rtl_files: vec![dir.join("dut.sv")],
            sdc: Some(sdc),
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    let mut obls = generate_obligations(
        &out.netlist,
        &out.setup,
        &out.plan,
        ObligationOptions::default(),
    );
    assert!(!obls.is_empty());
    assert!(obls.iter().all(|o| o.equiv_key.starts_with("UNKEYED_ABS_")
        && o.full_equiv_key.starts_with("UNKEYED_FULL_")));
    assert!(!populate_equiv_keys_until(
        &out.netlist,
        &out.setup,
        &mut obls,
        None
    ));
    assert!(
        obls.iter()
            .all(|o| !o.equiv_key.starts_with("UNKEYED_")
                && !o.full_equiv_key.starts_with("UNKEYED_"))
    );
}

#[test]
fn period_free_pulse_obligation_emits_no_clock_ratio_assumptions() {
    use cdc_verifier::formal::harness::build_obligation_harness;
    use cdc_verifier::formal::obligations::{generate_obligations, ObligationOptions};
    use cdc_verifier::formal::ObligationSpec;

    let dir = repo_root().join("corpus/valid/v_single_toggle_pulse");
    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a [get_ports clk_a]\n\
         create_clock -name clk_b [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports {pulse_in alt_in}]\n\
         set_input_delay -clock clk_b 1.0 [get_ports local_en]\n",
    )
    .unwrap();
    let out = run_lint(
        &LintRequest {
            top: Some("v_single_toggle_pulse".into()),
            rtl_files: vec![dir.join("dut.sv")],
            sdc: Some(sdc),
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    let pulse_obl = generate_obligations(
        &out.netlist,
        &out.setup,
        &out.plan,
        ObligationOptions {
            pulse: true,
            ..ObligationOptions::default()
        },
    )
    .into_iter()
    .find(|o| o.kind == ObligationKind::Pulse)
    .expect("expected OBL-PULSE obligation");

    match pulse_obl.spec {
        ObligationSpec::Pulse {
            max_src_per_dst,
            max_dst_per_src,
            ..
        } => {
            assert_eq!(max_src_per_dst, None);
            assert_eq!(max_dst_per_src, None);
        }
        _ => unreachable!(),
    }

    let (_, harness_sv) = build_obligation_harness(&out.netlist, &out.setup, &pulse_obl);
    assert!(
        !harness_sv.contains("src_run >=") && !harness_sv.contains("dst_run >="),
        "period-free pulse harness must not constrain clock ratio:\n{harness_sv}"
    );
}
