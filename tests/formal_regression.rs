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

#[test]
fn independent_toggle_pulse_bank_skips_gray_while_correlated_toggle_keeps_gray() {
    use cdc_verifier::formal::obligations::{generate_obligations, ObligationOptions};

    let tmp = tempfile::tempdir().expect("tempdir");
    let indep_sv = tmp.path().join("indep_doorbell.sv");
    fs::write(
        &indep_sv,
        r#"
module indep_doorbell #(parameter int W = 4) (
    input  logic         src_clk,
    input  logic         src_rst_n,
    input  logic [W-1:0] ring,
    input  logic         dst_clk,
    input  logic         dst_rst_n,
    input  logic [W-1:0] clr,
    output logic [W-1:0] status,
    output logic         irq_out
);
    logic [W-1:0] toggle_q, pending_q, ack_s1_q, ack_s2_q;
    logic [W-1:0] sync_s1_q, sync_s2_q, seen_q, status_q;
    logic         irq_q;
    wire [W-1:0] source_busy = toggle_q ^ ack_s2_q;
    wire [W-1:0] source_fire = ~source_busy & (pending_q | ring);
    wire [W-1:0] event_seen  = sync_s2_q ^ seen_q;
    wire [W-1:0] status_next = (status_q & ~clr) | event_seen;

    always_ff @(posedge src_clk or negedge src_rst_n) begin
        if (!src_rst_n) begin
            toggle_q  <= '0;
            pending_q <= '0;
            ack_s1_q  <= '0;
            ack_s2_q  <= '0;
        end else begin
            ack_s1_q  <= seen_q;
            ack_s2_q  <= ack_s1_q;
            toggle_q  <= toggle_q ^ source_fire;
            pending_q <= (source_busy & (pending_q | ring)) | (~source_busy & (pending_q & ring));
        end
    end

    always_ff @(posedge dst_clk or negedge dst_rst_n) begin
        if (!dst_rst_n) begin
            sync_s1_q <= '0;
            sync_s2_q <= '0;
            seen_q    <= '0;
            status_q  <= '0;
            irq_q     <= 1'b0;
        end else begin
            sync_s1_q <= toggle_q;
            sync_s2_q <= sync_s1_q;
            seen_q    <= seen_q ^ event_seen;
            status_q  <= status_next;
            irq_q     <= |status_next;
        end
    end

    assign status  = status_q;
    assign irq_out = irq_q;
endmodule
"#,
    )
    .unwrap();

    let sdc = SdcConstraints::parse(
        "create_clock -name src_clk -period 10.0 [get_ports src_clk]\n\
         create_clock -name dst_clk -period 13.0 [get_ports dst_clk]\n\
         set_clock_groups -asynchronous -group {src_clk} -group {dst_clk}\n\
         set_input_delay -clock src_clk 1.0 [get_ports {src_rst_n ring*}]\n\
         set_input_delay -clock dst_clk 1.0 [get_ports {dst_rst_n clr*}]\n\
         set_output_delay -clock dst_clk 1.0 [get_ports {status* irq_out}]\n",
    )
    .unwrap();

    let out = run_lint(
        &LintRequest {
            top: Some("indep_doorbell".into()),
            rtl_files: vec![indep_sv],
            sdc: Some(sdc.clone()),
            profile: RunProfile::Benchmark,
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        out.report.verdict,
        Verdict::Pass,
        "independent toggle-pulse bank must pass lint without CDC-004/CDC-006: {:?}",
        out.report.findings
    );
    let obls = generate_obligations(
        &out.netlist,
        &out.setup,
        &out.plan,
        ObligationOptions::default(),
    );
    assert!(
        !obls.iter().any(|o| o.kind == ObligationKind::Gray),
        "independent toggle-pulse bank must not emit OBL-GRAY obligations: {obls:?}"
    );

    // Correlated self-toggle bus (bit 1 depends on bit 0) must still require OBL-GRAY.
    let corr_sv = tmp.path().join("corr_toggle.sv");
    fs::write(
        &corr_sv,
        r#"
module corr_toggle (
    input  logic       src_clk,
    input  logic       src_rst_n,
    input  logic       en,
    input  logic       dst_clk,
    input  logic       dst_rst_n,
    output logic [3:0] out_q
);
    logic [3:0] q, s1, s2;
    wire [3:0] mask = {en & q[2], en & q[1], en & q[0], en};
    always_ff @(posedge src_clk or negedge src_rst_n) begin
        if (!src_rst_n) q <= 4'd0;
        else            q <= q ^ mask;
    end
    always_ff @(posedge dst_clk or negedge dst_rst_n) begin
        if (!dst_rst_n) begin s1 <= 4'd0; s2 <= 4'd0; end
        else            begin s1 <= q; s2 <= s1; end
    end
    assign out_q = s2;
endmodule
"#,
    )
    .unwrap();
    let sdc2 = SdcConstraints::parse(
        "create_clock -name src_clk -period 10.0 [get_ports src_clk]\n\
         create_clock -name dst_clk -period 13.0 [get_ports dst_clk]\n\
         set_clock_groups -asynchronous -group {src_clk} -group {dst_clk}\n\
         set_input_delay -clock src_clk 1.0 [get_ports {src_rst_n en}]\n\
         set_input_delay -clock dst_clk 1.0 [get_ports {dst_rst_n}]\n\
         set_output_delay -clock dst_clk 1.0 [get_ports {out_q*}]\n",
    )
    .unwrap();
    let out2 = run_lint(
        &LintRequest {
            top: Some("corr_toggle".into()),
            rtl_files: vec![corr_sv],
            sdc: Some(sdc2),
            profile: RunProfile::Benchmark,
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    let obls2 = generate_obligations(
        &out2.netlist,
        &out2.setup,
        &out2.plan,
        ObligationOptions::default(),
    );
    assert!(
        obls2.iter().any(|o| o.kind == ObligationKind::Gray),
        "correlated self-toggle bus must retain OBL-GRAY obligation"
    );
}

#[test]
fn fifo_pairing_rejects_unrelated_unit_gray_pointers() {
    use cdc_verifier::formal::obligations::{generate_obligations, ObligationOptions};

    let tmp = tempfile::tempdir().expect("tempdir");
    let sv_path = tmp.path().join("batch_vs_record_fifo.sv");
    fs::write(
        &sv_path,
        r#"
module batch_vs_record_fifo (
    input  logic       ev_clk,
    input  logic       ev_rst_n,
    input  logic [1:0] ev_mask,
    input  logic [7:0] ev_data,
    input  logic       rd_clk,
    input  logic       rd_rst_n,
    input  logic       rd_ready,
    output logic       rd_valid,
    output logic [7:0] rd_data
);
    function automatic logic [3:0] b2g(input logic [3:0] b);
        return b ^ (b >> 1);
    endfunction
    function automatic logic [3:0] g2b(input logic [3:0] g);
        logic [3:0] b;
        b[3] = g[3];
        b[2] = b[3] ^ g[2];
        b[1] = b[2] ^ g[1];
        b[0] = b[1] ^ g[0];
        return b;
    endfunction

    logic [3:0] wr_record_ptr, wr_batch_ptr, wr_batch_gray;
    logic [3:0] rd_record_gray_s1, rd_record_gray_s2;
    logic [7:0] batch_data_mem [0:7];
    logic [1:0] batch_cnt_mem  [0:7];

    wire [3:0] rd_record_ptr_ev = g2b(rd_record_gray_s2);
    wire [3:0] used_records     = wr_record_ptr - rd_record_ptr_ev;
    wire [1:0] req_cnt          = {1'b0, ev_mask[0]} + {1'b0, ev_mask[1]};
    wire       can_accept       = (req_cnt != 2'd0) && ({1'b0, used_records} + {3'd0, req_cnt} <= 5'd8);

    logic [3:0] wr_batch_gray_s1, wr_batch_gray_s2;
    logic [3:0] rd_batch_ptr, rd_record_ptr, rd_record_gray;
    logic [1:0] rd_rem_q;
    logic [7:0] rd_data_q;
    logic       rd_valid_q;

    always_ff @(posedge ev_clk or negedge ev_rst_n) begin
        if (!ev_rst_n) begin
            rd_record_gray_s1 <= 4'd0;
            rd_record_gray_s2 <= 4'd0;
            wr_record_ptr     <= 4'd0;
            wr_batch_ptr      <= 4'd0;
            wr_batch_gray     <= 4'd0;
        end else begin
            rd_record_gray_s1 <= rd_record_gray;
            rd_record_gray_s2 <= rd_record_gray_s1;
            if (can_accept) begin
                batch_data_mem[wr_batch_ptr[2:0]] <= ev_data;
                batch_cnt_mem[wr_batch_ptr[2:0]]  <= req_cnt;
                wr_record_ptr <= wr_record_ptr + {2'd0, req_cnt};
                wr_batch_ptr  <= wr_batch_ptr + 4'd1;
                wr_batch_gray <= b2g(wr_batch_ptr + 4'd1);
            end
        end
    end

    wire [3:0] wr_batch_ptr_rd = g2b(wr_batch_gray_s2);
    wire       batch_avail     = (wr_batch_ptr_rd != rd_batch_ptr);

    always_ff @(posedge rd_clk or negedge rd_rst_n) begin
        if (!rd_rst_n) begin
            wr_batch_gray_s1 <= 4'd0;
            wr_batch_gray_s2 <= 4'd0;
            rd_batch_ptr     <= 4'd0;
            rd_record_ptr    <= 4'd0;
            rd_record_gray   <= 4'd0;
            rd_rem_q         <= 2'd0;
            rd_data_q        <= 8'd0;
            rd_valid_q       <= 1'b0;
        end else begin
            wr_batch_gray_s1 <= wr_batch_gray;
            wr_batch_gray_s2 <= wr_batch_gray_s1;
            if (rd_valid_q && rd_ready) begin
                rd_record_ptr  <= rd_record_ptr + 4'd1;
                rd_record_gray <= b2g(rd_record_ptr + 4'd1);
                if (rd_rem_q > 2'd1) begin
                    rd_rem_q <= rd_rem_q - 2'd1;
                end else begin
                    rd_batch_ptr <= rd_batch_ptr + 4'd1;
                    rd_valid_q   <= 1'b0;
                end
            end else if (!rd_valid_q && batch_avail) begin
                rd_data_q  <= batch_data_mem[rd_batch_ptr[2:0]];
                rd_rem_q   <= batch_cnt_mem[rd_batch_ptr[2:0]];
                rd_valid_q <= 1'b1;
            end
        end
    end

    assign rd_valid = rd_valid_q;
    assign rd_data  = rd_data_q;
endmodule
"#,
    )
    .unwrap();

    let sdc = SdcConstraints::parse(
        "create_clock -name ev_clk -period 10.0 [get_ports ev_clk]\n\
         create_clock -name rd_clk -period 13.0 [get_ports rd_clk]\n\
         set_clock_groups -asynchronous -group {ev_clk} -group {rd_clk}\n\
         set_input_delay -clock ev_clk 1.0 [get_ports {ev_rst_n ev_mask* ev_data*}]\n\
         set_input_delay -clock rd_clk 1.0 [get_ports {rd_rst_n rd_ready}]\n\
         set_output_delay -clock rd_clk 1.0 [get_ports {rd_valid rd_data*}]\n",
    )
    .unwrap();

    let out = run_lint(
        &LintRequest {
            top: Some("batch_vs_record_fifo".into()),
            rtl_files: vec![sv_path],
            sdc: Some(sdc),
            profile: RunProfile::Benchmark,
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    let obls = generate_obligations(
        &out.netlist,
        &out.setup,
        &out.plan,
        ObligationOptions::default(),
    );
    assert!(
        obls.iter().filter(|o| o.kind == ObligationKind::Gray).count() >= 2,
        "both Gray pointers must still receive OBL-GRAY: {obls:?}"
    );
    assert!(
        !obls.iter().any(|o| o.kind == ObligationKind::Fifo),
        "unrelated-unit wr_batch_gray vs rd_record_gray must not be paired as OBL-FIFO: {obls:?}"
    );
}

#[test]
fn johnson_code_non_pow2_fifo_proves_bounded_pass_and_catches_overflow_cex() {
    use cdc_verifier::formal::obligations::{generate_obligations, ObligationOptions};
    use cdc_verifier::formal::{run_formal, ObligationSpec};
    let _guard = FORMAL_POOL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let sdc = SdcConstraints::parse(
        "create_clock -name core_clk -period 10.0 [get_ports core_clk]\n\
         create_clock -name tx_clk -period 13.0 [get_ports tx_clk]\n\
         set_clock_groups -asynchronous -group {core_clk} -group {tx_clk}\n\
         set_input_delay -clock core_clk 1.0 [get_ports {core_rst_n wr_valid wr_data*}]\n\
         set_input_delay -clock tx_clk 1.0 [get_ports {tx_rst_n pop}]\n\
         set_output_delay -clock core_clk 1.0 [get_ports wr_ready]\n\
         set_output_delay -clock tx_clk 1.0 [get_ports {rd_valid rd_data*}]\n",
    )
    .unwrap();

    let mk_sv = |ready_rhs: &str| {
        format!(
            r#"
module johnson6_fifo (
    input  logic       core_clk,
    input  logic       core_rst_n,
    input  logic       wr_valid,
    input  logic [7:0] wr_data,
    output logic       wr_ready,
    input  logic       tx_clk,
    input  logic       tx_rst_n,
    input  logic       pop,
    output logic       rd_valid,
    output logic [7:0] rd_data
);
    localparam integer DEPTH = 6;
    (* nomem2reg *) logic [7:0] mem [0:DEPTH-1];
    logic [DEPTH-1:0] wr_gray, rd_gray, wr_s1, wr_s2, rd_s1, rd_s2;
    logic [DEPTH-1:0] wr_sel, rd_sel;
    wire push = wr_valid && wr_ready;
    wire [DEPTH-1:0] wr_next = push ? {{wr_gray[DEPTH-2:0], ~wr_gray[DEPTH-1]}} : wr_gray;
    always_ff @(posedge core_clk or negedge core_rst_n) begin
        if (!core_rst_n) begin
            wr_gray <= '0; wr_sel <= 6'd1; wr_ready <= 1'b0; rd_s1 <= '0; rd_s2 <= '0;
        end else begin
            rd_s1 <= rd_gray; rd_s2 <= rd_s1;
            wr_gray <= wr_next;
            wr_ready <= {ready_rhs};
            if (push) wr_sel <= {{wr_sel[DEPTH-2:0], wr_sel[DEPTH-1]}};
        end
    end
    wire do_pop = pop && (rd_gray != wr_s2);
    wire [DEPTH-1:0] rd_next = do_pop ? {{rd_gray[DEPTH-2:0], ~rd_gray[DEPTH-1]}} : rd_gray;
    wire [7:0] slot_or [0:DEPTH];
    assign slot_or[0] = 8'd0;
    genvar s;
    generate
        for (s = 0; s < DEPTH; s = s + 1) begin : g_slot
            always_ff @(posedge core_clk) begin
                if (push && wr_sel[s]) mem[s] <= wr_data;
            end
            assign slot_or[s+1] = slot_or[s] | (mem[s] & {{8{{rd_sel[s]}}}});
        end
    endgenerate
    always_ff @(posedge tx_clk or negedge tx_rst_n) begin
        if (!tx_rst_n) begin
            rd_gray <= '0; rd_sel <= 6'd1; rd_valid <= 1'b0; rd_data <= 8'd0;
            wr_s1 <= '0; wr_s2 <= '0;
        end else begin
            wr_s1 <= wr_gray; wr_s2 <= wr_s1;
            rd_gray <= rd_next;
            rd_valid <= do_pop;
            if (do_pop) begin
                rd_data <= slot_or[DEPTH];
                rd_sel  <= {{rd_sel[DEPTH-2:0], rd_sel[DEPTH-1]}};
            end
        end
    end
endmodule
"#
        )
    };

    for (label, ready_rhs, want_cex) in [
        ("clean_johnson6", "wr_next != ~rd_s2", false),
        ("overflow_bug_johnson6", "wr_gray != ~rd_s2", true),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let sv_path = tmp.path().join("johnson6_fifo.sv");
        fs::write(&sv_path, mk_sv(ready_rhs)).unwrap();
        let out = run_lint(
            &LintRequest {
                top: Some("johnson6_fifo".into()),
                rtl_files: vec![sv_path],
                sdc: Some(sdc.clone()),
                profile: RunProfile::Benchmark,
                ..LintRequest::default()
            },
            None,
            None,
        )
        .unwrap();
        let obls = generate_obligations(
            &out.netlist,
            &out.setup,
            &out.plan,
            ObligationOptions::default(),
        );
        let fifo_obl = obls
            .iter()
            .find(|o| o.kind == ObligationKind::Fifo)
            .expect("expected OBL-FIFO obligation");
        match &fifo_obl.spec {
            ObligationSpec::Fifo {
                max_occupancy,
                johnson,
                ..
            } => {
                assert!(*johnson, "{label}: expected johnson=true");
                assert_eq!(max_occupancy, &Some(6), "{label}: expected 6-slot capacity");
            }
            other => panic!("unexpected spec: {other:?}"),
        }
        let sum = run_formal(
            &out.netlist,
            &out.setup,
            &out.plan,
            &FormalRunOptions {
                filter_kind: Some(ObligationKind::Fifo),
                bmc_depth: 26,
                max_workers: 1,
                timeout_sec: 30,
                total_budget_sec: 60,
                ..FormalRunOptions::default()
            },
        );
        assert_eq!(sum.results.len(), 1, "{label}: {sum:?}");
        if want_cex {
            assert_eq!(
                sum.results[0].outcome,
                FormalOutcome::Counterexample,
                "{label}: buggy Johnson FIFO must produce CEX: {:?}",
                sum.results[0]
            );
        } else {
            assert!(
                matches!(
                    sum.results[0].outcome,
                    FormalOutcome::Proven | FormalOutcome::BoundedPass
                ),
                "{label}: clean 6-slot Johnson FIFO must pass formal: {:?}",
                sum.results[0]
            );
            assert!(
                sum.results[0].cover_hits > 0,
                "{label}: expected non-vacuous cover hit"
            );
        }
    }
}

#[test]
fn async_read_sync_fifo_feedback_avoids_smt2_false_logic_loop() {
    use cdc_verifier::formal::{run_formal, FormalOutcome, FormalRunOptions};
    let _guard = FORMAL_POOL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let sv = r#"
module async_read_ram_feedback_top (
    input  logic       clk_a,
    input  logic       rst_a_n,
    input  logic       en_a,
    input  logic       clk_b,
    input  logic       rst_b_n,
    input  logic [7:0] din_b,
    input  logic       push_req_b,
    output logic [7:0] dout_b
);
    // Async-read 4-deep sync FIFO whose combinational read port feeds back into its own
    // synchronous write enable (0 combinational loops, triggers Yosys write_smt2 false cycle
    // under clk2fflogic unless memory_map -formal lowers the small async-read $mem_v2).
    logic [7:0] mem [0:3];
    logic [2:0] wptr, rptr;
    wire empty = (wptr == rptr);
    wire full  = (wptr[2] != rptr[2]) && (wptr[1:0] == rptr[1:0]);
    wire [7:0] rdata = mem[rptr[1:0]];
    wire do_pop  = !empty && (rdata[0] == 1'b0);
    wire do_push = push_req_b && (!full || do_pop) && (empty || rdata[1] == 1'b0);
    always_ff @(posedge clk_b) begin
        if (do_push) mem[wptr[1:0]] <= din_b;
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin wptr <= 3'd0; rptr <= 3'd0; dout_b <= 8'd0; end
        else begin
            if (do_push) wptr <= wptr + 3'd1;
            if (do_pop)  rptr <= rptr + 3'd1;
            dout_b <= rdata;
        end
    end

    // Gray pointer crossing clk_a -> clk_b to produce an OBL-GRAY obligation whose exact-cover
    // run includes the async-read sync FIFO above.
    logic [2:0] a_bin, a_gray, b_s1, b_s2;
    wire  [2:0] a_bin_n = a_bin + 3'd1;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin a_bin <= 3'd0; a_gray <= 3'd0; end
        else if (en_a) begin
            a_bin  <= a_bin_n;
            a_gray <= a_bin_n ^ (a_bin_n >> 1);
        end
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin b_s1 <= 3'd0; b_s2 <= 3'd0; end
        else          begin b_s1 <= a_gray; b_s2 <= b_s1; end
    end
    always_ff @(posedge clk_b) begin
        if (b_s2 != 3'd0) dout_b[0] <= b_s2[0];
    end
endmodule
"#;
    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 13.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports {rst_a_n en_a}]\n\
         set_input_delay -clock clk_b 1.0 [get_ports {rst_b_n push_req_b din_b*}]\n\
         set_output_delay -clock clk_b 1.0 [get_ports {dout_b*}]\n",
    )
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let sv_path = tmp.path().join("async_read_ram_feedback_top.sv");
    fs::write(&sv_path, sv).unwrap();
    let out = run_lint(
        &LintRequest {
            top: Some("async_read_ram_feedback_top".into()),
            rtl_files: vec![sv_path],
            sdc: Some(sdc),
            profile: RunProfile::Benchmark,
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    let sum = run_formal(
        &out.netlist,
        &out.setup,
        &out.plan,
        &FormalRunOptions {
            filter_kind: Some(ObligationKind::Gray),
            bmc_depth: 18,
            max_workers: 1,
            timeout_sec: 30,
            total_budget_sec: 60,
            ..FormalRunOptions::default()
        },
    );
    assert_eq!(sum.tool_errors, 0, "unexpected formal tool_error: {sum:?}");
    assert_eq!(sum.results.len(), 1, "{sum:?}");
    assert!(
        matches!(
            sum.results[0].outcome,
            FormalOutcome::Proven | FormalOutcome::BoundedPass
        ),
        "expected Proven/BoundedPass without false write_smt2 logic loop: {:?}",
        sum.results[0]
    );
}
