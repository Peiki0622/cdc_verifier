//! Dynamic metastability (`0/1` jitter) and 4-state transition-window `X` regression suite:
//! - Deep-state complementary closure (`BoundedPass` + dynamic `Fail` with VCD on 64-deep FIFO bug,
//!   and dynamic stress pass on 64-deep valid FIFO via `dynamic_corpus_subset_gates`)
//! - Standalone `run_inject` and external `--tb-cmd` integration (`CDC_INSTRUMENTED_SV` & `CDC_META_SEED`)
//! - Dynamic corpus subset qualification (`qualify --dynamic`) and golden router Verilator stress run

use cdc_verifier::config::{CdcConfig, DynamicSimulator};
use cdc_verifier::corpus::discover_cases;
use cdc_verifier::corpus::runner::{format_report, run_corpus, summarize, RunnerOptions};
use cdc_verifier::dynamic::{run_inject, DynamicOutcome, DynamicRunOptions, InjectOptions};
use cdc_verifier::formal::{FormalOutcome, FormalRunOptions, ObligationKind};
use cdc_verifier::model::{EngineStatus, RunProfile, Verdict};
use cdc_verifier::pipeline::run::{load_or_elaborate, run_lint, structural_options, LintRequest};
use cdc_verifier::setup::census::{run_setup, SetupOptions};
use cdc_verifier::setup::sdc::SdcConstraints;
use cdc_verifier::structural::classifier::run_structural_analysis;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static DYNAMIC_LOCK: Mutex<()> = Mutex::new(());

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn deep_fifo64_exceeds_bmc_and_is_caught_dynamically_with_vcd() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = repo_root();
    let bug_dir = root.join("corpus/buggy/manual/b_dyn_fifo_depth64_full_wrap");
    let sdc = SdcConstraints::load(&bug_dir.join("design.sdc")).expect("load SDC");
    let tmp = tempfile::tempdir().expect("tempdir");

    let req = LintRequest {
        top: Some("b_dyn_fifo_depth64_full_wrap".into()),
        rtl_files: vec![bug_dir.join("dut.sv")],
        sdc: Some(sdc),
        profile: RunProfile::Engineer,
        formal: Some(FormalRunOptions {
            bmc_depth: 18,
            max_workers: 1,
            filter_kind: Some(ObligationKind::Fifo),
            ..FormalRunOptions::default()
        }),
        dynamic: Some(DynamicRunOptions {
            cycles: 1200,
            seeds: 2,
            keep_work_dir: Some(tmp.path().to_path_buf()),
            ..DynamicRunOptions::default()
        }),
        ..LintRequest::default()
    };
    let out = run_lint(&req, None, None).expect("combined formal+dynamic verify");
    let fs = out.report.formal.as_ref().expect("formal summary");
    assert_eq!(
        fs.counterexamples, 0,
        "depth-64 wrap bug is beyond 18-step BMC"
    );
    assert!(
        fs.results
            .iter()
            .any(|r| r.outcome == FormalOutcome::BoundedPass),
        "expected BoundedPass from 18-step formal BMC"
    );
    assert_eq!(out.report.verdict, Verdict::Fail);
    assert_eq!(out.report.engines.get("dynamic"), Some(&EngineStatus::Fail));
    let ds = out.report.dynamic.as_ref().expect("dynamic summary");
    assert_eq!(ds.outcome, DynamicOutcome::Fail);
    let dyn_f = out
        .report
        .findings
        .iter()
        .find(|f| f.engine == "dynamic" && f.code == "CDC-015")
        .expect("dynamic CDC-015 finding");
    let vcd = PathBuf::from(dyn_f.witness.as_ref().expect("VCD witness path"));
    assert!(vcd.is_file(), "dynamic VCD must exist: {}", vcd.display());
    assert!(
        fs::read_to_string(&vcd)
            .unwrap()
            .lines()
            .any(|l| l.starts_with('#')),
        "dynamic VCD must contain timestamp frames"
    );
}

#[test]
fn run_inject_emits_instrumented_sv_and_standalone_monitors() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = repo_root();
    let tmp = tempfile::tempdir().expect("tempdir");

    let good_dir = root.join("corpus/valid/v_mcp_gated_bus_hold");
    let good_sdc = SdcConstraints::load(&good_dir.join("design.sdc")).unwrap();
    let req = LintRequest {
        top: Some("v_mcp_gated_bus_hold".into()),
        rtl_files: vec![good_dir.join("dut.sv")],
        sdc: Some(good_sdc.clone()),
        ..LintRequest::default()
    };
    let (nl, _, _, _) = load_or_elaborate(&req).unwrap();
    let setup = run_setup(
        &nl,
        None,
        Some(&good_sdc),
        SetupOptions {
            profile: RunProfile::Engineer,
            clock_trace_depth: 16,
        },
    );
    let plan = run_structural_analysis(&nl, &setup, &structural_options(&req).unwrap());
    let inst_sv = tmp.path().join("good_inst.sv");
    let mon_sv = tmp.path().join("good_mon.sv");
    let irep = run_inject(
        &nl,
        &setup,
        &plan,
        &InjectOptions {
            enable_jitter: true,
            enable_x_injection: true,
            embed_monitors: true,
            enable_pulse: false,
            out_verilog: inst_sv.clone(),
            emit_monitors: Some(mon_sv.clone()),
            timeout_sec: 30,
        },
    )
    .expect("run_inject");
    assert!(irep.jitter_chains >= 1 && irep.x_windows >= 8 && irep.monitors >= 1);
    assert!(inst_sv.is_file() && mon_sv.is_file());
}

#[test]
fn external_tb_cmd_passes_clean_mcp_and_catches_short_hold_violation() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = repo_root();
    let tmp = tempfile::tempdir().expect("tempdir");

    let ext_tb = tmp.path().join("ext_tb.sv");
    fs::write(
        &ext_tb,
        r#"
`timescale 1ps/1ps
module ext_tb;
  logic clk_a = 0, clk_b = 0, rst_n = 0, send_a = 0;
  logic [7:0] data_in = 8'h10, data_out;
  logic valid_out;
  always #40 clk_a = ~clk_a;
  always #43 clk_b = ~clk_b;
  `DUT_MOD u_dut(.clk_a(clk_a), .clk_b(clk_b), .rst_n(rst_n), .send_a(send_a), .data_in(data_in), .data_out(data_out), .valid_out(valid_out));
  initial begin
    $dumpfile("tb.vcd"); $dumpvars(0, ext_tb);
    #200 rst_n = 1;
    repeat (120) @(posedge clk_a) begin send_a <= 1'b1; data_in <= data_in + 8'h37; end
    $finish;
  end
endmodule
"#,
    )
    .unwrap();

    let iverilog_bin = cdc_verifier::eda::toolchain::resolve_binary("iverilog")
        .expect("iverilog must be installed");
    let vvp_bin =
        cdc_verifier::eda::toolchain::resolve_binary("vvp").expect("vvp must be installed");

    for (top, dir, expect_verdict) in [
        (
            "v_mcp_gated_bus_hold",
            root.join("corpus/valid/v_mcp_gated_bus_hold"),
            Verdict::Pass,
        ),
        (
            "b_dyn_mcp_short_hold",
            root.join("corpus/buggy/manual/b_dyn_mcp_short_hold"),
            Verdict::Fail,
        ),
    ] {
        let sdc = SdcConstraints::load(&dir.join("design.sdc")).unwrap();
        let cmd = format!(
            "cd \"{w}\" && \"{iv}\" -g2012 -DDUT_MOD={top} -s ext_tb -o \"{w}/ext.vvp\" \"$CDC_INSTRUMENTED_SV\" \"{tb}\" && \"{vvp}\" \"{w}/ext.vvp\" +cdc_meta_seed=$CDC_META_SEED && if [ -f \"{w}/tb.vcd\" ]; then cp \"{w}/tb.vcd\" \"$CDC_VCD_OUT\"; fi",
            iv = iverilog_bin.display(),
            vvp = vvp_bin.display(),
            tb = ext_tb.display(),
            w = tmp.path().display()
        );
        let run_req = LintRequest {
            top: Some(top.into()),
            rtl_files: vec![dir.join("dut.sv")],
            sdc: Some(sdc),
            dynamic: Some(DynamicRunOptions {
                seeds: 1,
                tb_cmd: Some(cmd),
                keep_work_dir: Some(tmp.path().join(top)),
                ..DynamicRunOptions::default()
            }),
            ..LintRequest::default()
        };
        let res = run_lint(&run_req, None, None).unwrap();
        assert_eq!(
            res.report.verdict, expect_verdict,
            "mismatch on {top}: {:?}",
            res.report.findings
        );
    }
}

#[test]
fn abnormal_auto_tb_exit_without_done_banner_is_tool_error() {
    use assert_cmd::Command;
    use std::os::unix::fs::PermissionsExt;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = repo_root();
    let tmp = tempfile::tempdir().expect("tempdir");

    let fake_bin = tmp.path().join("fake_bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let prepended_path = match std::env::var_os("PATH") {
        Some(orig) => {
            let mut paths = vec![fake_bin.clone()];
            paths.extend(std::env::split_paths(&orig));
            std::env::join_paths(paths).unwrap()
        }
        None => fake_bin.clone().into_os_string(),
    };

    let good_dir = root.join("corpus/valid/v_mcp_gated_bus_hold");
    let fake_vvp = fake_bin.join("vvp");
    for (label, body) in [
        (
            "no_banner_rc0",
            "#!/usr/bin/env bash\necho 'truncated early $finish'\nexit 0\n",
        ),
        (
            "wrong_seed_banner",
            "#!/usr/bin/env bash\necho '@@CDC_SIM_DONE|999999'\nexit 0\n",
        ),
        (
            "crash_rc139",
            "#!/usr/bin/env bash\necho 'segfault'\nexit 139\n",
        ),
    ] {
        fs::write(&fake_vvp, body).unwrap();
        fs::set_permissions(&fake_vvp, fs::Permissions::from_mode(0o755)).unwrap();
        let out_j = tmp.path().join(format!("{label}.json"));
        Command::cargo_bin("cdc-verify")
            .unwrap()
            .env("PATH", &prepended_path)
            .env_remove("OSS_CAD_SUITE")
            .args([
                "lint",
                "--dynamic",
                "--top",
                "v_mcp_gated_bus_hold",
                "--sdc",
                good_dir.join("design.sdc").to_str().unwrap(),
                "--sim",
                "iverilog",
                "--cycles",
                "64",
                "--seeds",
                "1",
                "--format",
                "json",
                "-o",
                out_j.to_str().unwrap(),
                good_dir.join("dut.sv").to_str().unwrap(),
            ])
            .assert()
            .failure();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&out_j).unwrap()).unwrap();
        assert_eq!(
            doc["dynamic"]["outcome"], "tool_error",
            "expected tool_error for {label}: {doc}"
        );
        assert_ne!(doc["verdict"], "pass", "must not report pass on {label}");
    }
}

#[test]
fn dynamic_corpus_subset_gates() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = repo_root();
    let all_cases = discover_cases(&root.join("corpus")).expect("discover corpus");
    let (outcomes, wall_ms) = run_corpus(
        &all_cases,
        &RunnerOptions {
            jobs: 3,
            filter: None,
            timeout_sec: 60,
            formal_only: false,
            dynamic_only: true,
        },
    )
    .expect("run_corpus");
    let summary = summarize(&outcomes, wall_ms);
    let report = format_report(&summary, &outcomes, true);
    let gates = summary.gate_failures(0.95);
    assert!(
        gates.is_empty(),
        "dynamic corpus gates failed: {gates:?}\n\n{report}"
    );
    assert!(
        outcomes.len() >= 3,
        "expected >= 3 dynamic corpus cases, got {}",
        outcomes.len()
    );
}

#[test]
fn golden_router_verilator_dynamic_run() {
    let run_full =
        !cfg!(debug_assertions) || std::env::var("CDC_DYNAMIC_FULL").ok().as_deref() == Some("1");
    if !run_full {
        return;
    }
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = repo_root();
    let cfg = CdcConfig::load(
        &root.join("corpus/projects/p_router_golden/gals_async_vc_router_5p.cdc.json"),
    )
    .unwrap();
    let req = LintRequest {
        top: Some(cfg.top_module.clone()),
        filelist: Some(root.join("corpus/projects/p_router_golden/rtl/filelist.f")),
        config: Some(cfg),
        profile: RunProfile::Benchmark,
        dynamic: Some(DynamicRunOptions {
            simulator: DynamicSimulator::Verilator,
            cycles: 800,
            seeds: 2,
            ..DynamicRunOptions::default()
        }),
        ..LintRequest::default()
    };
    let out = run_lint(&req, None, None).expect("router dynamic run");
    assert_eq!(
        out.report.verdict,
        Verdict::Pass,
        "router dynamic run had unexpected findings: {:?}",
        out.report.findings
    );
    let ds = out.report.dynamic.as_ref().expect("dynamic summary");
    assert!(ds.jitter_chains >= 200 && ds.activity_hits > 0);
}

fn validate_json_schema_node(
    root: &serde_json::Value,
    schema: &serde_json::Value,
    val: &serde_json::Value,
    path: &str,
) {
    if let Some(r) = schema.get("$ref").and_then(|v| v.as_str()) {
        let def_key = r
            .strip_prefix("#/$defs/")
            .expect("supported local $defs ref");
        let target = &root["$defs"][def_key];
        validate_json_schema_node(root, target, val, path);
        return;
    }
    if let Some(t) = schema.get("type") {
        let allowed: Vec<&str> = match t {
            serde_json::Value::String(s) => vec![s.as_str()],
            serde_json::Value::Array(arr) => arr.iter().filter_map(|x| x.as_str()).collect(),
            _ => Vec::new(),
        };
        let actual = match val {
            serde_json::Value::Null => "null",
            serde_json::Value::Bool(_) => "boolean",
            serde_json::Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
            serde_json::Value::Number(_) => "number",
            serde_json::Value::String(_) => "string",
            serde_json::Value::Array(_) => "array",
            serde_json::Value::Object(_) => "object",
        };
        assert!(
            allowed.contains(&actual),
            "schema type mismatch at `{path}`: expected {allowed:?}, got `{actual}` ({val})"
        );
    }
    if let Some(en) = schema.get("enum").and_then(|v| v.as_array()) {
        assert!(
            en.contains(val),
            "schema enum mismatch at `{path}`: {val} not in {en:?}"
        );
    }
    if let Some(c) = schema.get("const") {
        assert_eq!(val, c, "schema const mismatch at `{path}`");
    }
    if let Some(min) = schema.get("minimum").and_then(|v| v.as_i64()) {
        if let Some(n) = val.as_i64() {
            assert!(n >= min, "schema minimum violated at `{path}`: {n} < {min}");
        }
    }
    if let Some(obj) = val.as_object() {
        if let (Some(if_s), Some(then_s)) = (schema.get("if"), schema.get("then")) {
            let req_ok = if_s
                .get("required")
                .and_then(|v| v.as_array())
                .is_none_or(|reqs| {
                    reqs.iter()
                        .filter_map(|x| x.as_str())
                        .all(|rk| obj.contains_key(rk))
                });
            let props_ok = if_s
                .get("properties")
                .and_then(|v| v.as_object())
                .is_none_or(|ps| {
                    ps.iter().all(|(k, sub)| {
                        obj.get(k)
                            .is_some_and(|v| sub.get("const").is_none_or(|c| c == v))
                    })
                });
            if req_ok && props_ok {
                if let Some(treqs) = then_s.get("required").and_then(|v| v.as_array()) {
                    for rk in treqs.iter().filter_map(|x| x.as_str()) {
                        assert!(
                            obj.contains_key(rk),
                            "conditional schema missing required property `{rk}` at `{path}`"
                        );
                    }
                }
            }
        }
        if let Some(reqs) = schema.get("required").and_then(|v| v.as_array()) {
            for rk in reqs.iter().filter_map(|x| x.as_str()) {
                assert!(
                    obj.contains_key(rk),
                    "schema missing required property `{rk}` at `{path}`"
                );
            }
        }
        let props = schema.get("properties").and_then(|v| v.as_object());
        let allow_extra = schema
            .get("additionalProperties")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        for (k, v) in obj {
            let sub_path = format!("{path}.{k}");
            if let Some(ps) = props.and_then(|p| p.get(k)) {
                validate_json_schema_node(root, ps, v, &sub_path);
            } else {
                assert!(
                    allow_extra,
                    "schema forbids additional property `{k}` at `{path}`"
                );
            }
        }
    }
    if let Some(arr) = val.as_array() {
        if schema
            .get("uniqueItems")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            for i in 0..arr.len() {
                for j in (i + 1)..arr.len() {
                    assert_ne!(
                        arr[i], arr[j],
                        "schema uniqueItems violated at `{path}[{j}]`"
                    );
                }
            }
        }
        if let Some(item_schema) = schema.get("items") {
            for (idx, elem) in arr.iter().enumerate() {
                validate_json_schema_node(root, item_schema, elem, &format!("{path}[{idx}]"));
            }
        }
    }
}

fn elaborate_mcp_fixture() -> (
    cdc_verifier::setup::census::SetupResult,
    cdc_verifier::model::CdcPlan,
) {
    let dir = repo_root().join("corpus/valid/v_mcp_gated_bus_hold");
    let sdc = SdcConstraints::load(&dir.join("design.sdc")).unwrap();
    let req = LintRequest {
        top: Some("v_mcp_gated_bus_hold".into()),
        rtl_files: vec![dir.join("dut.sv")],
        sdc: Some(sdc.clone()),
        ..LintRequest::default()
    };
    let (nl, _, _, _) = load_or_elaborate(&req).unwrap();
    let setup = run_setup(
        &nl,
        None,
        Some(&sdc),
        SetupOptions {
            profile: RunProfile::Engineer,
            clock_trace_depth: 16,
        },
    );
    let plan = run_structural_analysis(&nl, &setup, &structural_options(&req).unwrap());
    (setup, plan)
}

#[test]
fn engineer_formal_timeout_requires_per_obligation_dynamic_coverage() {
    use cdc_verifier::dynamic::DynamicSummary;
    use cdc_verifier::formal::{FormalResult, FormalSummary};
    use cdc_verifier::pipeline::verdict::{synthesize_full_report, VerdictOptions};
    use std::collections::BTreeSet;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (setup, plan) = elaborate_mcp_fixture();

    let mk_fres = |id: &str, outcome: FormalOutcome| FormalResult {
        obligation_id: id.into(),
        kind: ObligationKind::Fifo,
        src_domain: "clk_a".into(),
        dst_domain: "clk_b".into(),
        sink: "s0".into(),
        outcome,
        engine: "sby".into(),
        elapsed_ms: 10,
        vcd: None,
        cover_hits: usize::from(outcome == FormalOutcome::BoundedPass),
        log_tail: String::new(),
        src_loc: None,
    };
    let dyn_cov_0 = DynamicSummary {
        outcome: DynamicOutcome::Pass,
        simulator: "verilator".into(),
        cycles: 400,
        seeds_run: 1,
        jitter_chains: 1,
        x_windows: 8,
        monitors: 1,
        activity_hits: 12,
        covered_obligations: BTreeSet::from(["OBL-FIFO:0".to_string()]),
        violations: Vec::new(),
        log_tail: String::new(),
        elapsed_ms: 20,
    };
    let eng_opts = VerdictOptions {
        profile: RunProfile::Engineer,
        strict: false,
        report_reconvergence: false,
    };

    for (label, formal_summary, expected_verdict) in [
        (
            "unknown_outcome",
            FormalSummary::from_results(
                vec![mk_fres("OBL-FIFO:0", FormalOutcome::Unknown)],
                1,
                0,
                10,
            ),
            Verdict::Inconclusive,
        ),
        (
            "uncovered_timeout",
            FormalSummary::from_results(
                vec![
                    mk_fres("OBL-FIFO:0", FormalOutcome::BoundedPass),
                    mk_fres("OBL-FIFO:1", FormalOutcome::Timeout),
                ],
                2,
                0,
                10,
            ),
            Verdict::Inconclusive,
        ),
        (
            "covered_timeout",
            FormalSummary::from_results(
                vec![mk_fres("OBL-FIFO:0", FormalOutcome::Timeout)],
                1,
                0,
                10,
            ),
            Verdict::Pass,
        ),
    ] {
        let rep = synthesize_full_report(
            &setup.summary,
            &plan,
            Some(&formal_summary),
            Some(&dyn_cov_0),
            None,
            None,
            eng_opts,
        );
        assert_eq!(rep.verdict, expected_verdict, "{label}");
    }
}

#[test]
fn emitted_report_with_dynamic_coverage_conforms_to_json_schema() {
    use cdc_verifier::dynamic::DynamicSummary;
    use cdc_verifier::formal::{FormalResult, FormalSummary};
    use cdc_verifier::pipeline::verdict::{synthesize_full_report, VerdictOptions};
    use std::collections::BTreeSet;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (setup, plan) = elaborate_mcp_fixture();
    let formal = FormalSummary::from_results(
        vec![FormalResult {
            obligation_id: "OBL-FIFO:0".into(),
            kind: ObligationKind::Fifo,
            src_domain: "clk_a".into(),
            dst_domain: "clk_b".into(),
            sink: "s0".into(),
            outcome: FormalOutcome::Timeout,
            engine: "sby".into(),
            elapsed_ms: 10,
            vcd: None,
            cover_hits: 0,
            log_tail: String::new(),
            src_loc: None,
        }],
        1,
        0,
        10,
    );
    let dynamic = DynamicSummary {
        outcome: DynamicOutcome::Pass,
        simulator: "verilator".into(),
        cycles: 400,
        seeds_run: 1,
        jitter_chains: 1,
        x_windows: 8,
        monitors: 1,
        activity_hits: 12,
        covered_obligations: BTreeSet::from(["OBL-FIFO:0".to_string()]),
        violations: Vec::new(),
        log_tail: String::new(),
        elapsed_ms: 20,
    };
    let rep = synthesize_full_report(
        &setup.summary,
        &plan,
        Some(&formal),
        Some(&dynamic),
        None,
        None,
        VerdictOptions {
            profile: RunProfile::Engineer,
            strict: false,
            report_reconvergence: false,
        },
    );
    let report_schema: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(repo_root().join("schemas/cdc_report.schema.json")).unwrap(),
    )
    .unwrap();
    let rep_json = serde_json::to_value(&rep).unwrap();
    assert_eq!(
        rep_json["dynamic"]["covered_obligations"],
        serde_json::json!(["OBL-FIFO:0"])
    );
    validate_json_schema_node(&report_schema, &report_schema, &rep_json, "$");
}

#[test]
fn minimal_v0_1_and_v0_2_reports_conform_to_json_schema() {
    let report_schema: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(repo_root().join("schemas/cdc_report.schema.json")).unwrap(),
    )
    .unwrap();
    for min_doc in [
        serde_json::json!({
            "schema_version": "0.1",
            "top_module": "top",
            "verdict": "pass",
            "engines": { "structural": "pass", "formal": "skip", "dynamic": "skip" },
            "findings": [],
            "metrics": {}
        }),
        serde_json::json!({
            "schema_version": "0.2",
            "top_module": "top",
            "profile": "engineer",
            "verdict": "pass",
            "reason": "clean",
            "engines": { "structural": "pass", "formal": "skip", "dynamic": "skip" },
            "findings": [],
            "metrics": {}
        }),
    ] {
        validate_json_schema_node(&report_schema, &report_schema, &min_doc, "$");
    }
}

#[test]
fn benchmark_timeout_is_inconclusive_while_counterexample_fails() {
    use cdc_verifier::dynamic::DynamicSummary;
    use cdc_verifier::formal::{FormalResult, FormalSummary};
    use cdc_verifier::pipeline::verdict::{synthesize_full_report, VerdictOptions};
    use std::collections::BTreeSet;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (setup, plan) = elaborate_mcp_fixture();
    let bm_opts = VerdictOptions {
        profile: RunProfile::Benchmark,
        strict: false,
        report_reconvergence: false,
    };
    let mk_fres = |id: &str, outcome: FormalOutcome, vcd: Option<String>| FormalResult {
        obligation_id: id.into(),
        kind: ObligationKind::Fifo,
        src_domain: "clk_a".into(),
        dst_domain: "clk_b".into(),
        sink: "s0".into(),
        outcome,
        engine: "sby".into(),
        elapsed_ms: 10,
        vcd,
        cover_hits: 0,
        log_tail: String::new(),
        src_loc: None,
    };
    let dyn_cov_0 = DynamicSummary {
        outcome: DynamicOutcome::Pass,
        simulator: "verilator".into(),
        cycles: 400,
        seeds_run: 1,
        jitter_chains: 1,
        x_windows: 8,
        monitors: 1,
        activity_hits: 12,
        covered_obligations: BTreeSet::from(["OBL-FIFO:0".to_string()]),
        violations: Vec::new(),
        log_tail: String::new(),
        elapsed_ms: 20,
    };

    for (results, total, want_verdict, want_status) in [
        (
            vec![mk_fres("OBL-FIFO:0", FormalOutcome::Timeout, None)],
            1,
            Verdict::Inconclusive,
            EngineStatus::Timeout,
        ),
        (
            vec![
                mk_fres("OBL-FIFO:0", FormalOutcome::Timeout, None),
                mk_fres(
                    "OBL-FIFO:1",
                    FormalOutcome::Counterexample,
                    Some("/tmp/cex.vcd".into()),
                ),
            ],
            2,
            Verdict::Fail,
            EngineStatus::Fail,
        ),
    ] {
        let fs_sum = FormalSummary::from_results(results, total, 0, 10);
        let rep = synthesize_full_report(
            &setup.summary,
            &plan,
            Some(&fs_sum),
            Some(&dyn_cov_0),
            None,
            None,
            bm_opts,
        );
        assert_eq!(rep.verdict, want_verdict);
        assert_eq!(rep.engines.get("formal"), Some(&want_status));
    }
}

#[test]
fn dynamic_middle_stream_protocol_lines_preserved_across_truncation() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let good_dir = repo_root().join("corpus/valid/v_mcp_gated_bus_hold");
    let tmp = tempfile::tempdir().expect("tempdir");

    let mid_tb_py = tmp.path().join("mid_tb.py");
    fs::write(
        &mid_tb_py,
        r#"import os, pathlib, sys
vcd = pathlib.Path(os.environ["CDC_VCD_OUT"])
vcd.write_text("$var wire 1 ! clk $end\n$enddefinitions $end\n#0\n0!\n#10\n1!\n")
chunk = ("A" * 4095 + "\n") * 64
for _ in range(34):
    sys.stdout.write(chunk)
sys.stdout.write("@@CDC_VIOLATION|OBL-STABILITY:1|seed=1|time=42\n")
for _ in range(18):
    sys.stdout.write(chunk)
sys.stdout.flush()
"#,
    )
    .unwrap();
    let mid_out = tmp.path().join("mid_out.json");
    assert_cmd::Command::new(assert_cmd::cargo::cargo_bin("cdc-verify"))
        .args([
            "lint",
            "--dynamic",
            "--tb-cmd",
            &format!("python3 -B \"{}\"", mid_tb_py.display()),
            "--seeds",
            "1",
            "--top",
            "v_mcp_gated_bus_hold",
            "--sdc",
            good_dir.join("design.sdc").to_str().unwrap(),
            "--format",
            "json",
            "-o",
            mid_out.to_str().unwrap(),
            good_dir.join("dut.sv").to_str().unwrap(),
        ])
        .assert()
        .code(1);
    let mid_doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&mid_out).unwrap()).unwrap();
    assert_eq!(mid_doc["dynamic"]["outcome"], "fail", "{mid_doc}");
    assert_eq!(
        mid_doc["dynamic"]["violations"][0]["monitor_id"],
        "OBL-STABILITY:1"
    );
}

#[test]
fn unremovable_stale_vcd_fails_closed_as_tool_error() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let good_dir = repo_root().join("corpus/valid/v_mcp_gated_bus_hold");
    let tmp = tempfile::tempdir().expect("tempdir");

    let locked_kw = tmp.path().join("locked_kw");
    let stale_vcd_dir = locked_kw.join("tb_seed_1.vcd");
    fs::create_dir_all(&stale_vcd_dir).unwrap();
    let lock_out = tmp.path().join("lock_out.json");
    let cmd_res = assert_cmd::Command::new(assert_cmd::cargo::cargo_bin("cdc-verify"))
        .args([
            "lint",
            "--dynamic",
            "--tb-cmd",
            "true",
            "--seeds",
            "1",
            "--seed-base",
            "1",
            "--keep-work",
            locked_kw.to_str().unwrap(),
            "--top",
            "v_mcp_gated_bus_hold",
            "--sdc",
            good_dir.join("design.sdc").to_str().unwrap(),
            "--format",
            "json",
            "-o",
            lock_out.to_str().unwrap(),
            good_dir.join("dut.sv").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!cmd_res.status.success());
    let lock_doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&lock_out).unwrap()).unwrap();
    assert_eq!(lock_doc["dynamic"]["outcome"], "tool_error", "{lock_doc}");
    assert!(
        lock_doc["dynamic"]["log_tail"]
            .as_str()
            .unwrap_or("")
            .contains("failed to remove stale file"),
        "expected stale-file removal diagnostic, got {lock_doc}"
    );
    assert_eq!(lock_doc["verdict"], "inconclusive", "{lock_doc}");
}

fn run_iverilog_tb(
    work_dir: &Path,
    inst_sv: &Path,
    tb_top: &str,
    tb_body: &str,
    plusargs: &[&str],
) -> String {
    use cdc_verifier::eda::toolchain::resolve_binary;
    use std::process::Command as StdCommand;

    let tb_sv = work_dir.join(format!("{tb_top}.sv"));
    let vvp_out = work_dir.join(format!("{tb_top}.vvp"));
    fs::write(&tb_sv, tb_body).unwrap();
    let iv = resolve_binary("iverilog").expect("iverilog");
    let vvp = resolve_binary("vvp").expect("vvp");
    let comp = StdCommand::new(iv)
        .args([
            "-g2012",
            "-s",
            tb_top,
            "-o",
            vvp_out.to_str().unwrap(),
            inst_sv.to_str().unwrap(),
            tb_sv.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        comp.status.success(),
        "iverilog compile failed:\n{}\n{}",
        String::from_utf8_lossy(&comp.stdout),
        String::from_utf8_lossy(&comp.stderr)
    );
    let sim = StdCommand::new(vvp)
        .arg(&vvp_out)
        .args(plusargs)
        .output()
        .unwrap();
    assert!(
        sim.status.success(),
        "vvp simulation failed:\n{}\n{}",
        String::from_utf8_lossy(&sim.stdout),
        String::from_utf8_lossy(&sim.stderr)
    );
    String::from_utf8_lossy(&sim.stdout).into_owned()
}

#[test]
fn resetless_design_opens_x_window_until_destination_clock_edge() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (tmp, nl, setup, plan) = elaborate_inline_cdc_fixture(
        "resetless_x",
        r#"module resetless_x (
    input  logic clk_a,
    input  logic clk_b,
    input  logic en_a,
    input  logic d_in,
    output logic q_out
);
    logic src_q = 1'b0;
    (* keep = "true" *) logic en_s1 = 1'b0, en_s2 = 1'b0;
    logic dst_q = 1'b0;

    always_ff @(posedge clk_a) src_q <= d_in;
    always_ff @(posedge clk_b) begin
        en_s1 <= en_a;
        en_s2 <= en_s1;
        if (en_s2) dst_q <= src_q;
    end
    assign q_out = dst_q;
endmodule
"#,
        "create_clock -name clk_a -period 10 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay 1 -clock clk_a [get_ports {en_a d_in}]\n",
    );
    let inst_sv = tmp.path().join("resetless_inst.sv");
    let rep = run_inject(
        &nl,
        &setup,
        &plan,
        &InjectOptions {
            enable_jitter: false,
            enable_x_injection: true,
            embed_monitors: false,
            enable_pulse: false,
            out_verilog: inst_sv.clone(),
            emit_monitors: None,
            timeout_sec: 30,
        },
    )
    .expect("inject resetless design");
    assert!(rep.x_windows >= 1, "expected >= 1 injected X window");

    let stdout = run_iverilog_tb(
        tmp.path(),
        &inst_sv,
        "tb",
        r#"`timescale 1ps/1ps
module tb;
    logic clk_a = 1'b0, clk_b = 1'b0, en_a = 1'b1, d_in = 1'b0;
    wire q_out;
    resetless_x dut (.clk_a(clk_a), .clk_b(clk_b), .en_a(en_a), .d_in(d_in), .q_out(q_out));
    initial begin
        #5 clk_a = 1'b1; #5 clk_a = 1'b0;
        repeat (3) begin #5 clk_b = 1'b1; #5 clk_b = 1'b0; end
        if (q_out !== 1'b0) begin $display("FAIL_INIT:%b", q_out); $finish; end
        d_in = 1'b1;
        #5 clk_a = 1'b1; #2 clk_a = 1'b0;
        #3 clk_b = 1'b1; #5 clk_b = 1'b0;
        if (q_out !== 1'bx) begin $display("FAIL_NO_X:%b", q_out); $finish; end
        #5 clk_b = 1'b1; #5 clk_b = 1'b0;
        if (q_out !== 1'b1) begin $display("FAIL_NOT_CLOSED:%b", q_out); $finish; end
        $display("RESETLESS_X_OK");
        $finish;
    end
endmodule
"#,
        &[],
    );
    assert!(
        stdout.contains("RESETLESS_X_OK"),
        "resetless X-window test failed:\n{stdout}"
    );
}

#[test]
fn relative_keep_work_dir_runs_auto_simulation() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let good_dir = repo_root().join("corpus/valid/v_mcp_gated_bus_hold");
    let tmp = tempfile::tempdir().expect("tempdir");

    assert_cmd::Command::new(assert_cmd::cargo::cargo_bin("cdc-verify"))
        .current_dir(tmp.path())
        .args([
            "lint",
            "--dynamic",
            "--sim",
            "iverilog",
            "--cycles",
            "64",
            "--seeds",
            "1",
            "--keep-work",
            "rel_dyn_work",
            "--top",
            "v_mcp_gated_bus_hold",
            "--sdc",
            good_dir.join("design.sdc").to_str().unwrap(),
            good_dir.join("dut.sv").to_str().unwrap(),
        ])
        .assert()
        .success();
    assert!(tmp.path().join("rel_dyn_work/dut_cdc_inst.sv").is_file());
    assert!(tmp.path().join("rel_dyn_work/cdc_dyn_tb.sv").is_file());
}

#[test]
fn formal_timeout_does_not_suppress_same_sink_dynamic_violation_or_vcd_witness() {
    use cdc_verifier::dynamic::{DynamicOutcome, DynamicSummary, DynamicViolation};
    use cdc_verifier::formal::{FormalOutcome, FormalResult, FormalSummary, ObligationKind};
    use cdc_verifier::model::{EngineStatus, Severity};
    use cdc_verifier::pipeline::verdict::{synthesize_full_report, VerdictOptions};
    use std::collections::BTreeSet;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (setup, plan) = elaborate_mcp_fixture();
    let formal = FormalSummary::from_results(
        vec![FormalResult {
            obligation_id: "OBL-STABILITY:1".into(),
            kind: ObligationKind::Stability,
            src_domain: "clk_a".into(),
            dst_domain: "clk_b".into(),
            sink: "data_out".into(),
            outcome: FormalOutcome::Timeout,
            engine: "smtbmc/bitwuzla".into(),
            elapsed_ms: 5000,
            vcd: None,
            cover_hits: 0,
            log_tail: "timed out".into(),
            src_loc: None,
        }],
        1,
        1,
        5000,
    );
    let dynamic = DynamicSummary {
        outcome: DynamicOutcome::Fail,
        simulator: "iverilog".into(),
        cycles: 128,
        seeds_run: 1,
        jitter_chains: 1,
        x_windows: 8,
        monitors: 1,
        activity_hits: 4,
        covered_obligations: BTreeSet::from(["OBL-STABILITY:1".to_string()]),
        violations: vec![DynamicViolation {
            rule_code: "CDC-012".into(),
            monitor_id: "stability-monitor".into(),
            src_domain: "clk_a".into(),
            dst_domain: "clk_b".into(),
            sink: "data_out".into(),
            seed: 1,
            sim_time: 140,
            vcd: Some("/tmp/witness_dyn.vcd".into()),
            src_loc: None,
        }],
        log_tail: String::new(),
        elapsed_ms: 40,
    };

    for profile in [RunProfile::Engineer, RunProfile::Benchmark] {
        let rep = synthesize_full_report(
            &setup.summary,
            &plan,
            Some(&formal),
            Some(&dynamic),
            None,
            None,
            VerdictOptions {
                profile,
                strict: false,
                report_reconvergence: false,
            },
        );
        assert_eq!(rep.verdict, Verdict::Fail, "profile={profile:?}");
        assert_eq!(
            rep.engines.get("formal"),
            Some(&EngineStatus::Timeout),
            "profile={profile:?}"
        );
        assert_eq!(
            rep.engines.get("dynamic"),
            Some(&EngineStatus::Fail),
            "profile={profile:?}"
        );
        let dyn_finding = rep
            .findings
            .iter()
            .find(|f| f.engine == "dynamic" && f.code == "CDC-012" && f.sink == "data_out")
            .expect("dynamic violation finding must survive formal timeout on same sink");
        assert_eq!(dyn_finding.severity, Severity::Error);
        assert_eq!(dyn_finding.witness.as_deref(), Some("/tmp/witness_dyn.vcd"));
    }
}

#[test]
fn passing_default_runs_do_not_leak_empty_witness_directories() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let good_dir = repo_root().join("corpus/valid/v_mcp_gated_bus_hold");
    let tmp = tempfile::tempdir().expect("tempdir");
    let isolated_tmp = tmp.path().join("scratch");
    fs::create_dir_all(&isolated_tmp).unwrap();

    assert_cmd::Command::new(assert_cmd::cargo::cargo_bin("cdc-verify"))
        .env("TMPDIR", &isolated_tmp)
        .args([
            "verify",
            "--sim",
            "iverilog",
            "--cycles",
            "64",
            "--seeds",
            "1",
            "--top",
            "v_mcp_gated_bus_hold",
            "--sdc",
            good_dir.join("design.sdc").to_str().unwrap(),
            good_dir.join("dut.sv").to_str().unwrap(),
        ])
        .assert()
        .success();

    let leaked: Vec<_> = fs::read_dir(&isolated_tmp)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        leaked.is_empty(),
        "passing verify run without --keep-work must not leave witness directories under {}: {leaked:?}",
        isolated_tmp.display()
    );
}

#[test]
fn allocate_witness_dir_avoids_unwritable_shared_parent_collision() {
    use std::os::unix::fs::PermissionsExt;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bad_dir = repo_root().join("corpus/buggy/manual/b_sem_fifo_full_off_by_one");
    let tmp = tempfile::tempdir().expect("tempdir");
    let isolated_tmp = tmp.path().join("shared_tmp");
    let stale_shared = isolated_tmp.join("cdc-verify-witnesses");
    fs::create_dir_all(&stale_shared).unwrap();
    fs::set_permissions(&stale_shared, fs::Permissions::from_mode(0o555)).unwrap();

    let out_json = tmp.path().join("report.json");
    let assert_res = assert_cmd::Command::new(assert_cmd::cargo::cargo_bin("cdc-verify"))
        .env("TMPDIR", &isolated_tmp)
        .args([
            "lint",
            "--formal",
            "--format",
            "json",
            "--top",
            "b_sem_fifo_full_off_by_one",
            "--sdc",
            bad_dir.join("design.sdc").to_str().unwrap(),
            "-o",
            out_json.to_str().unwrap(),
            bad_dir.join("dut.sv").to_str().unwrap(),
        ])
        .assert()
        .failure();
    let _ = fs::set_permissions(&stale_shared, fs::Permissions::from_mode(0o755));

    let rep: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&out_json).unwrap()).expect("valid report json");
    assert_eq!(
        rep["verdict"],
        "fail",
        "stderr={}",
        String::from_utf8_lossy(&assert_res.get_output().stderr)
    );
    let witness = rep["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["witness"].as_str())
        .next()
        .expect("persisted formal counterexample witness");
    let witness_path = PathBuf::from(witness);
    assert!(witness_path.is_file(), "missing witness `{witness}`");
    assert_eq!(
        witness_path.parent().and_then(|p| p.parent()),
        Some(isolated_tmp.as_path())
    );
    let _ = fs::remove_dir_all(witness_path.parent().unwrap());
}

#[test]
fn baseline_timeout_escalates_to_new_finding_when_formal_counterexample_occurs() {
    use cdc_verifier::formal::{FormalOutcome, FormalResult, FormalSummary, ObligationKind};
    use cdc_verifier::model::{EngineStatus, Severity};
    use cdc_verifier::pipeline::baseline::BaselineFilter;
    use cdc_verifier::pipeline::verdict::{synthesize_full_report, VerdictOptions};

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (setup, plan) = elaborate_mcp_fixture();
    let tmp = tempfile::tempdir().expect("tempdir");

    let mk_formal = |outcome: FormalOutcome, vcd: Option<&str>| {
        FormalSummary::from_results(
            vec![FormalResult {
                obligation_id: "OBL-STABILITY:1".into(),
                kind: ObligationKind::Stability,
                src_domain: "clk_a".into(),
                dst_domain: "clk_b".into(),
                sink: "data_out".into(),
                outcome,
                engine: "smtbmc/bitwuzla".into(),
                elapsed_ms: 100,
                vcd: vcd.map(str::to_string),
                cover_hits: 0,
                log_tail: String::new(),
                src_loc: None,
            }],
            1,
            1,
            100,
        )
    };

    let baseline_rep = synthesize_full_report(
        &setup.summary,
        &plan,
        Some(&mk_formal(FormalOutcome::Timeout, None)),
        None,
        None,
        None,
        VerdictOptions {
            profile: RunProfile::Engineer,
            strict: true,
            report_reconvergence: false,
        },
    );
    let base_path = tmp.path().join("timeout_baseline.json");
    fs::write(
        &base_path,
        serde_json::to_string_pretty(&baseline_rep).unwrap(),
    )
    .unwrap();
    let baseline = BaselineFilter::load(&base_path).unwrap();

    let cex_rep = synthesize_full_report(
        &setup.summary,
        &plan,
        Some(&mk_formal(
            FormalOutcome::Counterexample,
            Some("/tmp/cex.vcd"),
        )),
        None,
        None,
        Some(&baseline),
        VerdictOptions {
            profile: RunProfile::Engineer,
            strict: false,
            report_reconvergence: false,
        },
    );
    assert_eq!(cex_rep.verdict, Verdict::Fail);
    assert_eq!(cex_rep.engines.get("formal"), Some(&EngineStatus::Fail));
    assert!(cex_rep.carried_over.is_empty());
    assert!(cex_rep
        .findings
        .iter()
        .any(|f| f.engine == "formal" && f.code == "CDC-012" && f.severity == Severity::Error));
}

fn spaced_tmpdir_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let spaced_tmp = tmp.path().join("tmp with spaces");
    fs::create_dir_all(&spaced_tmp).unwrap();
    let mcp_dir = repo_root().join("corpus/valid/v_mcp_gated_bus_hold");
    (tmp, spaced_tmp, mcp_dir)
}

#[test]
fn inject_cli_succeeds_when_tmpdir_has_spaces() {
    use assert_cmd::Command;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_tmp, spaced_tmp, mcp_dir) = spaced_tmpdir_fixture();
    let out_sv = spaced_tmp.join("inst out.sv");

    Command::cargo_bin("cdc-verify")
        .unwrap()
        .env("TMPDIR", &spaced_tmp)
        .args([
            "inject",
            "--top",
            "v_mcp_gated_bus_hold",
            "--sdc",
            mcp_dir.join("design.sdc").to_str().unwrap(),
            "-o",
            out_sv.to_str().unwrap(),
            mcp_dir.join("dut.sv").to_str().unwrap(),
        ])
        .assert()
        .success();
    assert!(out_sv.is_file());
}

#[test]
fn dynamic_lint_cli_succeeds_when_tmpdir_has_spaces() {
    use assert_cmd::Command;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (tmp, spaced_tmp, mcp_dir) = spaced_tmpdir_fixture();
    let spaced_work = tmp.path().join("keep work with spaces");

    Command::cargo_bin("cdc-verify")
        .unwrap()
        .env("TMPDIR", &spaced_tmp)
        .args([
            "lint",
            "--dynamic",
            "--sim",
            "iverilog",
            "--cycles",
            "64",
            "--seeds",
            "1",
            "--keep-work",
            spaced_work.to_str().unwrap(),
            "--top",
            "v_mcp_gated_bus_hold",
            "--sdc",
            mcp_dir.join("design.sdc").to_str().unwrap(),
            mcp_dir.join("dut.sv").to_str().unwrap(),
        ])
        .assert()
        .success();
    assert!(spaced_work.join("dut_cdc_inst.sv").is_file());
}

fn write_inline_cdc_request(
    top: &str,
    sv: &str,
    sdc_text: &str,
) -> (tempfile::TempDir, LintRequest) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sv_path = tmp.path().join(format!("{top}.sv"));
    fs::write(&sv_path, sv).unwrap();
    let sdc = SdcConstraints::parse(sdc_text).unwrap();
    let req = LintRequest {
        top: Some(top.into()),
        rtl_files: vec![sv_path],
        sdc: Some(sdc),
        ..LintRequest::default()
    };
    (tmp, req)
}

fn elaborate_inline_cdc_fixture(
    top: &str,
    sv: &str,
    sdc_text: &str,
) -> (
    tempfile::TempDir,
    cdc_verifier::ir::netlist::Netlist,
    cdc_verifier::setup::census::SetupResult,
    cdc_verifier::model::CdcPlan,
) {
    let (tmp, req) = write_inline_cdc_request(top, sv, sdc_text);
    let (nl, _, _, _) = load_or_elaborate(&req).unwrap();
    let setup = run_setup(&nl, None, req.sdc.as_ref(), SetupOptions::default());
    let plan = run_structural_analysis(&nl, &setup, &structural_options(&req).unwrap());
    (tmp, nl, setup, plan)
}

#[test]
fn instrument_netlist_assigns_deterministic_x_monitor_ids() {
    use cdc_verifier::dynamic::instrument::instrument_netlist;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (tmp, nl, setup, plan) = elaborate_inline_cdc_fixture(
        "multi_sink",
        r#"
module multi_sink (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic en_a,
    input  logic [2:0] en_b,
    input  logic [2:0] din,
    output logic q0,
    output logic q1,
    output logic q2
);
    logic a0, a1, a2, en_q;
    (* keep = "true" *) logic en_s1, en_s2;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) begin a0 <= 1'b0; a1 <= 1'b0; a2 <= 1'b0; en_q <= 1'b0; end
        else        begin a0 <= din[0]; a1 <= din[1]; a2 <= din[2]; en_q <= en_a; end
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) begin en_s1 <= 1'b0; en_s2 <= 1'b0; end
        else        begin en_s1 <= en_q; en_s2 <= en_s1; end
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) q0 <= 1'b0; else if (en_s2 && en_b[0]) q0 <= a0;
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) q1 <= 1'b0; else if (en_s2 && en_b[1]) q1 <= a1;
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) q2 <= 1'b0; else if (en_s2 && en_b[2]) q2 <= a2;
endmodule
"#,
        "create_clock -name clk_a -period 10 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay 1 -clock clk_a [get_ports {rst_n en_a din*}]\n\
         set_input_delay 1 -clock clk_b [get_ports {en_b*}]\n",
    );

    let out_a = tmp.path().join("inst_a.sv");
    let out_b = tmp.path().join("inst_b.sv");
    instrument_netlist(&nl, &setup, &plan, &[], false, true, &out_a, None, 30).unwrap();
    instrument_netlist(&nl, &setup, &plan, &[], false, true, &out_b, None, 30).unwrap();
    let sv_a = fs::read_to_string(&out_a).unwrap();
    let sv_b = fs::read_to_string(&out_b).unwrap();
    assert_eq!(sv_a, sv_b);
    assert!(sv_a.contains("X-CAP:0") && sv_a.contains("X-CAP:1") && sv_a.contains("X-CAP:2"));
}

#[test]
fn dynamic_watchdog_expiry_fails_closed_as_tool_error() {
    use cdc_verifier::eda::toolchain::resolve_binary;
    use std::os::unix::fs::PermissionsExt;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let good_dir = repo_root().join("corpus/valid/v_mcp_gated_bus_hold");
    let tmp = tempfile::tempdir().expect("tempdir");
    let keep_work = tmp.path().join("watchdog_work");
    let stall_sv = tmp.path().join("stall_clk.sv");
    fs::write(
        &stall_sv,
        "`timescale 1ps/1ps\nmodule stall_clk;\n  initial force cdc_dyn_tb.rst_released = 1'b0;\nendmodule\n",
    )
    .unwrap();

    let real_iv = resolve_binary("iverilog").expect("iverilog");
    let real_vvp = resolve_binary("vvp").expect("vvp");
    let fake_bin = tmp.path().join("fake_bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let iv_shim = fake_bin.join("iverilog");
    fs::write(
        &iv_shim,
        format!(
            "#!/usr/bin/env bash\nargs=()\nwhile [[ $# -gt 0 ]]; do\n  if [[ \"$1\" == \"-s\" ]]; then shift 2; else args+=(\"$1\"); shift; fi\ndone\nexec \"{}\" \"${{args[@]}}\" \"{}\"\n",
            real_iv.display(),
            stall_sv.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&iv_shim, fs::Permissions::from_mode(0o755)).unwrap();
    let vvp_shim = fake_bin.join("vvp");
    fs::write(
        &vvp_shim,
        format!(
            "#!/usr/bin/env bash\nexec \"{}\" \"$@\"\n",
            real_vvp.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&vvp_shim, fs::Permissions::from_mode(0o755)).unwrap();

    let prepended_path = match std::env::var_os("PATH") {
        Some(orig) => {
            let mut paths = vec![fake_bin.clone()];
            paths.extend(std::env::split_paths(&orig));
            std::env::join_paths(paths).unwrap()
        }
        None => fake_bin.into_os_string(),
    };

    let out_json = tmp.path().join("watchdog_out.json");
    assert_cmd::Command::new(assert_cmd::cargo::cargo_bin("cdc-verify"))
        .env("PATH", &prepended_path)
        .env_remove("OSS_CAD_SUITE")
        .args([
            "lint",
            "--dynamic",
            "--sim",
            "iverilog",
            "--cycles",
            "8",
            "--seeds",
            "1",
            "--seed-base",
            "1",
            "--keep-work",
            keep_work.to_str().unwrap(),
            "--top",
            "v_mcp_gated_bus_hold",
            "--sdc",
            good_dir.join("design.sdc").to_str().unwrap(),
            "--format",
            "json",
            "-o",
            out_json.to_str().unwrap(),
            good_dir.join("dut.sv").to_str().unwrap(),
        ])
        .assert()
        .failure();

    let tb_src = fs::read_to_string(keep_work.join("cdc_dyn_tb.sv")).unwrap();
    assert_eq!(tb_src.matches("@@CDC_SIM_DONE").count(), 1);
    assert!(tb_src.contains("@@CDC_SIM_WATCHDOG") && tb_src.contains("$fatal"));

    let doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&out_json).unwrap()).unwrap();
    assert_eq!(doc["dynamic"]["outcome"], "tool_error", "{doc}");
    assert_eq!(doc["verdict"], "inconclusive", "{doc}");
    assert!(
        doc["dynamic"]["log_tail"]
            .as_str()
            .unwrap_or("")
            .contains("@@CDC_SIM_WATCHDOG|seed=1"),
        "expected watchdog banner in dynamic log_tail: {doc}"
    );
}

#[test]
fn stimulus_lfsr_stays_active_when_seed_equals_lane_zero_salt() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let good_dir = repo_root().join("corpus/valid/v_mcp_gated_bus_hold");
    let tmp = tempfile::tempdir().expect("tempdir");
    let out_json = tmp.path().join("eq_seed_out.json");

    // `0x9e37_79b9` (`2654435769`) equals `init_salt` for lane 0 in `cdc_dyn_tb`.
    assert_cmd::Command::new(assert_cmd::cargo::cargo_bin("cdc-verify"))
        .args([
            "lint",
            "--dynamic",
            "--sim",
            "iverilog",
            "--cycles",
            "160",
            "--seeds",
            "1",
            "--seed-base",
            "2654435769",
            "--top",
            "v_mcp_gated_bus_hold",
            "--sdc",
            good_dir.join("design.sdc").to_str().unwrap(),
            "--format",
            "json",
            "-o",
            out_json.to_str().unwrap(),
            good_dir.join("dut.sv").to_str().unwrap(),
        ])
        .assert()
        .success();

    let doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&out_json).unwrap()).unwrap();
    assert!(
        doc["dynamic"]["activity_hits"].as_u64().unwrap_or(0) > 0,
        "stimulus LFSR must not lock to zero when seed equals lane-0 salt: {doc}"
    );
}

#[test]
fn sync_jitter_lfsr_stays_active_when_seed_equals_salt() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let good_dir = repo_root().join("corpus/valid/v_mcp_gated_bus_hold");
    let tmp = tempfile::tempdir().expect("tempdir");
    let inst_sv = tmp.path().join("dut_cdc_inst.sv");

    assert_cmd::Command::new(assert_cmd::cargo::cargo_bin("cdc-verify"))
        .args([
            "inject",
            "--top",
            "v_mcp_gated_bus_hold",
            "--sdc",
            good_dir.join("design.sdc").to_str().unwrap(),
            "-o",
            inst_sv.to_str().unwrap(),
            good_dir.join("dut.sv").to_str().unwrap(),
        ])
        .assert()
        .success();

    let stdout = run_iverilog_tb(
        tmp.path(),
        &inst_sv,
        "tb_jit_eq_seed",
        r#"`timescale 1ps/1ps
module tb_jit_eq_seed;
  logic clk = 1'b0, d_in = 1'b0;
  wire d_out;
  int delayed = 0;
  __cdc_sync_jitter #(.SALT(32'h9e3779b9), .CLK_POL(1)) u_jit (
    .dst_clk(clk), .rst_ok(1'b1), .d_in(d_in), .d_out(d_out)
  );
  initial begin
    for (int i = 0; i < 16; i++) begin
      #5 d_in = ~d_in;
      #1 if (d_out != d_in) delayed++;
      #4 clk = 1'b1; #5 clk = 1'b0;
    end
    if (delayed > 0) $display("JITTER_ACTIVE:%0d", delayed);
    $finish;
  end
endmodule
"#,
        &["+cdc_meta_seed=2654435769"],
    );
    assert!(
        stdout.contains("JITTER_ACTIVE:"),
        "expected non-zero jitter when seed == SALT, got:\n{stdout}"
    );
}

#[test]
fn external_tb_nonzero_exit_without_monitor_finding_is_tool_error() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let good_dir = repo_root().join("corpus/valid/v_mcp_gated_bus_hold");
    let sdc = SdcConstraints::load(&good_dir.join("design.sdc")).unwrap();
    let tmp = tempfile::tempdir().expect("tempdir");

    let cmd = "printf '$var wire 1 ! clk $end\\n$enddefinitions $end\\n#0\\n0!\\n#10\\n1!\\n' > \"$CDC_VCD_OUT\" && exit 1".to_string();
    let res = run_lint(
        &LintRequest {
            top: Some("v_mcp_gated_bus_hold".into()),
            rtl_files: vec![good_dir.join("dut.sv")],
            sdc: Some(sdc),
            dynamic: Some(DynamicRunOptions {
                seeds: 1,
                tb_cmd: Some(cmd),
                keep_work_dir: Some(tmp.path().join("ext_fail")),
                ..DynamicRunOptions::default()
            }),
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    let ds = res.report.dynamic.as_ref().expect("dynamic summary");
    assert_eq!(ds.outcome, DynamicOutcome::ToolError);
    assert_eq!(res.report.verdict, Verdict::Inconclusive);
    assert!(
        !res.report.findings.iter().any(|f| f.code == "CDC-012"),
        "nonzero external TB exit without monitor evidence must not fabricate CDC-012: {:?}",
        res.report.findings
    );
}

#[test]
fn cli_rejects_dynamic_cycles_above_u32_max() {
    let good_dir = repo_root().join("corpus/valid/v_mcp_gated_bus_hold");
    let too_many = (u32::MAX as usize) + 1;

    assert_cmd::Command::new(assert_cmd::cargo::cargo_bin("cdc-verify"))
        .args([
            "lint",
            "--dynamic",
            "--cycles",
            &too_many.to_string(),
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
fn library_rejects_dynamic_cycles_above_u32_max() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let good_dir = repo_root().join("corpus/valid/v_mcp_gated_bus_hold");
    let sdc = SdcConstraints::load(&good_dir.join("design.sdc")).unwrap();
    let too_many = (u32::MAX as usize) + 1;

    let res = run_lint(
        &LintRequest {
            top: Some("v_mcp_gated_bus_hold".into()),
            rtl_files: vec![good_dir.join("dut.sv")],
            sdc: Some(sdc),
            dynamic: Some(DynamicRunOptions {
                cycles: too_many,
                seeds: 1,
                ..DynamicRunOptions::default()
            }),
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    let ds = res.report.dynamic.as_ref().expect("dynamic summary");
    assert_eq!(ds.outcome, DynamicOutcome::ToolError);
    assert!(ds.log_tail.contains("32-bit testbench counter maximum"));
}

#[test]
fn x_window_injector_uses_local_flop_clock_pin_polarity_under_inverted_clock() {
    use cdc_verifier::dynamic::{run_inject, InjectOptions};

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (tmp, nl, setup, plan) = elaborate_inline_cdc_fixture(
        "inv_dst_clk_xwin",
        r#"
module inv_dst_clk_xwin (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic en_in,
    input  logic d_in,
    output logic dst_q
);
    logic en_q, src_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) begin en_q <= 1'b0; src_q <= 1'b0; end
        else        begin en_q <= en_in; src_q <= d_in; end

    (* keep = "true" *) wire inv_clk_b = ~clk_b;
    logic en_s1, en_s2;
    always_ff @(posedge inv_clk_b or negedge rst_n) begin
        if (!rst_n) begin
            en_s1 <= 1'b0;
            en_s2 <= 1'b0;
            dst_q <= 1'b0;
        end else begin
            en_s1 <= en_q;
            en_s2 <= en_s1;
            if (en_s2) dst_q <= src_q;
        end
    end
endmodule
"#,
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports {rst_n en_in d_in}]\n",
    );
    let out_sv = tmp.path().join("inst.sv");
    let stats = run_inject(
        &nl,
        &setup,
        &plan,
        &InjectOptions {
            enable_jitter: false,
            enable_x_injection: true,
            enable_pulse: false,
            embed_monitors: true,
            out_verilog: out_sv.clone(),
            emit_monitors: None,
            timeout_sec: 30,
        },
    )
    .unwrap();
    assert_eq!(stats.x_windows, 1);
    let rendered = fs::read_to_string(&out_sv).unwrap();
    assert!(
        rendered.contains(".CLK_POL(32'sd1)") || rendered.contains(".CLK_POL(32'd1)"),
        "posedge flop driven by inverted wire `inv_clk_b` must keep CLK_POL == 1 on `__cdc_x_window`:\n{rendered}"
    );
}

fn run_wide_reconvergence_fixture(extra_plusargs: &str) -> cdc_verifier::dynamic::DynamicSummary {
    use cdc_verifier::formal::obligations::{generate_obligations, ObligationOptions};
    use cdc_verifier::formal::ObligationSpec;
    use cdc_verifier::setup::census::{run_setup, SetupOptions};
    use cdc_verifier::structural::classifier::run_structural_analysis;
    use cdc_verifier::structural::sync_detect::StructuralOptions;
    use std::fmt::Write as _;

    let mut sv = String::from(
        "module wide_reconv_34 (\n\
           input  logic        clk_a,\n\
           input  logic        clk_b,\n\
           input  logic        rst_n,\n\
           input  logic [33:0] d_in,\n\
           output logic        dst_q\n\
         );\n",
    );
    for i in 0..34 {
        let _ = writeln!(sv, "  logic ch_{i:02}_a;");
        let _ = writeln!(
            sv,
            "  (* cdc_sync = \"true\" *) logic ch_{i:02}_s1, ch_{i:02}_s2;"
        );
    }
    sv.push_str("  always_ff @(posedge clk_a or negedge rst_n) begin\n    if (!rst_n) begin\n");
    for i in 0..34 {
        let _ = writeln!(sv, "      ch_{i:02}_a <= 1'b0;");
    }
    sv.push_str("    end else begin\n");
    for i in 0..34 {
        let _ = writeln!(sv, "      ch_{i:02}_a <= d_in[{i}];");
    }
    sv.push_str("    end\n  end\n  always_ff @(posedge clk_b or negedge rst_n) begin\n    if (!rst_n) begin\n");
    for i in 0..34 {
        let _ = writeln!(sv, "      ch_{i:02}_s1 <= 1'b0; ch_{i:02}_s2 <= 1'b0;");
    }
    sv.push_str("      dst_q <= 1'b0;\n    end else begin\n");
    let mut xor_terms = Vec::with_capacity(34);
    for i in 0..34 {
        let _ = writeln!(
            sv,
            "      ch_{i:02}_s1 <= ch_{i:02}_a; ch_{i:02}_s2 <= ch_{i:02}_s1;"
        );
        xor_terms.push(format!("ch_{i:02}_s2"));
    }
    let _ = writeln!(sv, "      dst_q <= {};", xor_terms.join(" ^ "));
    sv.push_str("    end\n  end\nendmodule\n");

    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_in*}]\n\
         set_output_delay -clock clk_b 1.0 [get_ports dst_q]\n",
    )
    .unwrap();

    let tmp = tempfile::tempdir().expect("tempdir");
    let sv_path = tmp.path().join("wide_reconv_34.sv");
    let tb_path = tmp.path().join("tb_wide_reconv.sv");
    fs::write(&sv_path, &sv).unwrap();

    let req_base = LintRequest {
        top: Some("wide_reconv_34".into()),
        rtl_files: vec![sv_path.clone()],
        sdc: Some(sdc.clone()),
        ..LintRequest::default()
    };
    let (nl, _, _, _) = load_or_elaborate(&req_base).unwrap();
    let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
    let plan = run_structural_analysis(&nl, &setup, &StructuralOptions::default());
    let obls = generate_obligations(&nl, &setup, &plan, ObligationOptions::default());
    let reconv_lanes = obls
        .iter()
        .find_map(|o| match &o.spec {
            ObligationSpec::Reconvergence { lane_src_bits, .. } => Some(lane_src_bits.as_slice()),
            _ => None,
        })
        .expect("OBL-RECONV obligation");
    assert_eq!(reconv_lanes.len(), 34, "expected 34 reconverging lanes");

    let parse_ch_idx = |bid: u32| -> usize {
        let lbl = nl.bit_label(cdc_verifier::ir::netlist::BitId(bid));
        let after = lbl.split("ch_").nth(1).expect("ch_XX_a label");
        after[..2]
            .parse::<usize>()
            .expect("two-digit channel index")
    };
    let k32 = parse_ch_idx(reconv_lanes[32]);
    let k33 = parse_ch_idx(reconv_lanes[33]);
    assert_ne!(k32, k33);

    let tb = format!(
        "`timescale 1ps/1ps\n\
         module tb_wide_reconv;\n\
           logic clk_a = 1'b0, clk_b = 1'b0, rst_n = 1'b0;\n\
           logic [33:0] d_in = 34'd0;\n\
           wire dst_q;\n\
           wide_reconv_34 u_dut (.clk_a(clk_a), .clk_b(clk_b), .rst_n(rst_n), .d_in(d_in), .dst_q(dst_q));\n\
           always #11 clk_a = ~clk_a;\n\
           always #17 clk_b = ~clk_b;\n\
           initial begin\n\
             $dumpfile(\"{}/tb.vcd\");\n\
             $dumpvars(0, tb_wide_reconv);\n\
             #80 rst_n = 1'b1;\n\
             repeat (96) begin\n\
               @(posedge clk_a);\n\
               d_in[{k32}] <= ~d_in[{k32}];\n\
               d_in[{k33}] <= ~d_in[{k33}];\n\
             end\n\
             #200 $finish;\n\
           end\n\
         endmodule\n",
        tmp.path().display()
    );
    fs::write(&tb_path, tb).unwrap();

    let iv = cdc_verifier::eda::toolchain::resolve_binary("iverilog").expect("iverilog");
    let vvp = cdc_verifier::eda::toolchain::resolve_binary("vvp").expect("vvp");
    let vvp_out = tmp.path().join("wide.vvp");
    let vcd_tmp = tmp.path().join("tb.vcd");
    let tb_cmd = format!(
        "\"{}\" -g2012 -s tb_wide_reconv -o \"{}\" \"$CDC_INSTRUMENTED_SV\" \"{}\" && \"{}\" \"{}\" +cdc_meta_seed=$CDC_META_SEED {} && if [ -f \"{}\" ]; then cp \"{}\" \"$CDC_VCD_OUT\"; fi",
        iv.display(),
        vvp_out.display(),
        tb_path.display(),
        vvp.display(),
        vvp_out.display(),
        extra_plusargs,
        vcd_tmp.display(),
        vcd_tmp.display()
    );
    let out = run_lint(
        &LintRequest {
            top: Some("wide_reconv_34".into()),
            rtl_files: vec![sv_path],
            sdc: Some(sdc),
            dynamic: Some(DynamicRunOptions {
                simulator: DynamicSimulator::Iverilog,
                seeds: 1,
                seed_base: 7,
                tb_cmd: Some(tb_cmd),
                ..DynamicRunOptions::default()
            }),
            ..LintRequest::default()
        },
        None,
        None,
    )
    .unwrap();
    out.report.dynamic.expect("dynamic summary")
}

#[test]
fn reconvergence_monitor_detects_skew_confined_to_lanes_above_32() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ds = run_wide_reconvergence_fixture("");
    assert_eq!(ds.outcome, DynamicOutcome::Fail, "summary={ds:?}");
    assert!(
        ds.violations.iter().any(|v| v.rule_code == "CDC-006"),
        "expected CDC-006 reconvergence violation on lanes 32..33: {:?}",
        ds.violations
    );
    assert!(ds.covered_obligations.contains("OBL-RECONV:1"));
}

#[test]
fn reconvergence_monitor_suppresses_activity_hits_under_cdc_meta_disable() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ds = run_wide_reconvergence_fixture("+cdc_meta_disable");
    assert_eq!(ds.outcome, DynamicOutcome::Pass, "summary={ds:?}");
    assert!(ds.violations.is_empty());
    assert_eq!(
        ds.activity_hits, 0,
        "disabled reconvergence monitor must not record activity hits: {ds:?}"
    );
    assert!(
        !ds.covered_obligations.contains("OBL-RECONV:1"),
        "disabled reconvergence monitor must not claim obligation coverage: {ds:?}"
    );
}

const SYNC_GENCLK_MIXED_FANIN_SV: &str = r#"
module sync_genclk_mixed_fanin (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic send_a,
    input  logic async_in,
    input  logic sync_in,
    output logic dst_q
);
    logic       tog_a, async_pay_a;
    logic [3:0] hold_cnt;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            tog_a       <= 1'b0;
            async_pay_a <= 1'b0;
            hold_cnt    <= 4'd0;
        end else if (hold_cnt != 4'd0) begin
            hold_cnt <= hold_cnt - 4'd1;
        end else if (send_a) begin
            async_pay_a <= async_in;
            tog_a       <= ~tog_a;
            hold_cnt    <= 4'd10;
        end
    end

    (* keep = "true" *) logic clk_b_div2;
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) clk_b_div2 <= 1'b0; else clk_b_div2 <= ~clk_b_div2;

    logic sync_div_q;
    always_ff @(posedge clk_b_div2 or negedge rst_n)
        if (!rst_n) sync_div_q <= 1'b0; else sync_div_q <= sync_in;

    (* cdc_sync = "true" *) logic tog_s1, tog_s2;
    logic tog_dly;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            tog_s1  <= 1'b0;
            tog_s2  <= 1'b0;
            tog_dly <= 1'b0;
            dst_q   <= 1'b0;
        end else begin
            tog_s1  <= tog_a;
            tog_s2  <= tog_s1;
            tog_dly <= tog_s2;
            dst_q   <= (tog_s2 ^ tog_dly) ? async_pay_a : sync_div_q;
        end
    end
endmodule
"#;

const SYNC_GENCLK_MIXED_FANIN_SDC: &str =
    "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
     create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
     create_generated_clock -name clk_b_div2 -source [get_ports clk_b] -divide_by 2 [get_nets clk_b_div2]\n\
     set_clock_groups -asynchronous -group {clk_a} -group {clk_b clk_b_div2}\n\
     set_input_delay -clock clk_a 1.0 [get_ports {rst_n send_a async_in}]\n\
     set_input_delay -clock clk_b_div2 1.0 [get_ports sync_in]\n\
     set_output_delay -clock clk_b 1.0 [get_ports dst_q]\n";

#[test]
fn x_window_injector_skips_synchronous_generated_clock_fanin_leg() {
    use cdc_verifier::dynamic::{run_inject, InjectOptions};

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (tmp, nl, setup, plan) = elaborate_inline_cdc_fixture(
        "sync_genclk_mixed_fanin",
        SYNC_GENCLK_MIXED_FANIN_SV,
        SYNC_GENCLK_MIXED_FANIN_SDC,
    );
    let rep = run_inject(
        &nl,
        &setup,
        &plan,
        &InjectOptions {
            enable_jitter: false,
            enable_x_injection: true,
            embed_monitors: true,
            enable_pulse: false,
            out_verilog: tmp.path().join("inst.sv"),
            emit_monitors: None,
            timeout_sec: 30,
        },
    )
    .unwrap();
    assert_eq!(
        rep.x_windows, 1,
        "only the asynchronous `clk_a` leg must receive `__cdc_x_window`, not synchronous `clk_b_div2`"
    );
}

#[test]
fn dynamic_sim_passes_mixed_async_and_synchronous_generated_clock_fanin() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_tmp, mut req) = write_inline_cdc_request(
        "sync_genclk_mixed_fanin",
        SYNC_GENCLK_MIXED_FANIN_SV,
        SYNC_GENCLK_MIXED_FANIN_SDC,
    );
    req.dynamic = Some(DynamicRunOptions {
        simulator: DynamicSimulator::Iverilog,
        cycles: 160,
        seeds: 1,
        ..DynamicRunOptions::default()
    });
    let lint_out = run_lint(&req, None, None).unwrap();
    let ds = lint_out.report.dynamic.expect("dynamic summary");
    assert_eq!(ds.outcome, DynamicOutcome::Pass, "summary={ds:?}");
    assert!(ds.violations.is_empty());
}

#[test]
fn auto_tb_completes_full_cycles_in_slow_second_clock_domain() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Fast clock `clk_fast` (1.0 ns) is declared first; slow destination clock `clk_slow` (20.0 ns)
    // is declared second, and `pay_fast` changes every `clk_fast` cycle while `en_s2` is asserted.
    let (_tmp, mut req) = write_inline_cdc_request(
        "fast_first_slow_second",
        r#"
module fast_first_slow_second (
    input  logic       clk_fast,
    input  logic       clk_slow,
    input  logic       rst_n,
    input  logic       en_in,
    input  logic [7:0] pay_in,
    output logic [7:0] dst_q
);
    logic       en_fast;
    logic [7:0] pay_fast;
    always_ff @(posedge clk_fast or negedge rst_n) begin
        if (!rst_n) begin
            en_fast  <= 1'b0;
            pay_fast <= 8'd0;
        end else begin
            en_fast  <= en_in;
            pay_fast <= pay_in;
        end
    end

    (* cdc_sync = "true" *) logic en_s1, en_s2;
    always_ff @(posedge clk_slow or negedge rst_n) begin
        if (!rst_n) begin
            en_s1 <= 1'b0;
            en_s2 <= 1'b0;
            dst_q <= 8'd0;
        end else begin
            en_s1 <= en_fast;
            en_s2 <= en_s1;
            if (en_s2) dst_q <= pay_fast;
        end
    end
endmodule
"#,
        "create_clock -name clk_fast -period 1.0 [get_ports clk_fast]\n\
         create_clock -name clk_slow -period 20.0 [get_ports clk_slow]\n\
         set_clock_groups -asynchronous -group {clk_fast} -group {clk_slow}\n\
         set_input_delay -clock clk_fast 0.2 [get_ports {rst_n en_in pay_in*}]\n\
         set_output_delay -clock clk_slow 1.0 [get_ports {dst_q*}]\n",
    );
    req.dynamic = Some(DynamicRunOptions {
        simulator: DynamicSimulator::Iverilog,
        cycles: 64,
        seeds: 1,
        ..DynamicRunOptions::default()
    });
    let out = run_lint(&req, None, None).unwrap();
    let ds = out.report.dynamic.expect("dynamic summary");
    assert_eq!(ds.outcome, DynamicOutcome::Fail, "summary={ds:?}");
    assert!(
        ds.violations.iter().any(|v| v.rule_code == "CDC-012"),
        "64 cycles of slow second clock must warm up destination monitors and detect CDC-012: {:?}",
        ds.violations
    );
}

fn elaborate_deep_pulse_obligation(
    stages: usize,
    want_lat: u32,
) -> (
    tempfile::TempDir,
    cdc_verifier::ir::netlist::Netlist,
    cdc_verifier::setup::census::SetupResult,
    cdc_verifier::formal::FormalObligation,
) {
    use cdc_verifier::formal::obligations::{generate_obligations, ObligationOptions};
    use cdc_verifier::formal::{ObligationKind, ObligationSpec};

    let sv = format!(
        "module deep_pulse_{stages} (\n\
           input  logic clk_a,\n\
           input  logic clk_b,\n\
           input  logic rst_n,\n\
           input  logic pulse_in,\n\
           output logic pulse_out\n\
         );\n\
           logic tog_a;\n\
           always_ff @(posedge clk_a or negedge rst_n)\n\
             if (!rst_n) tog_a <= 1'b0;\n\
             else if (pulse_in) tog_a <= ~tog_a;\n\
           (* cdc_sync = \"true\" *) logic [{hi}:0] sync_b;\n\
           logic prev_b;\n\
           always_ff @(posedge clk_b or negedge rst_n) begin\n\
             if (!rst_n) begin\n\
               sync_b <= {stages}'d0;\n\
               prev_b <= 1'b0;\n\
             end else begin\n\
               sync_b <= {{sync_b[{hi_m1}:0], tog_a}};\n\
               prev_b <= sync_b[{hi}];\n\
             end\n\
           end\n\
           assign pulse_out = sync_b[{hi}] ^ prev_b;\n\
         endmodule\n",
        hi = stages - 1,
        hi_m1 = stages - 2,
    );
    let (tmp, nl, setup, plan) = elaborate_inline_cdc_fixture(
        &format!("deep_pulse_{stages}"),
        &sv,
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports {rst_n pulse_in}]\n\
         set_output_delay -clock clk_b 1.0 [get_ports pulse_out]\n",
    );
    let pulse_obl = generate_obligations(
        &nl,
        &setup,
        &plan,
        ObligationOptions {
            pulse: true,
            ..ObligationOptions::default()
        },
    )
    .into_iter()
    .find(|o| o.kind == ObligationKind::Pulse)
    .expect("OBL-PULSE obligation");
    match pulse_obl.spec {
        ObligationSpec::Pulse {
            max_dst_latency, ..
        } => assert_eq!(max_dst_latency, want_lat),
        _ => unreachable!(),
    }
    (tmp, nl, setup, pulse_obl)
}

#[test]
fn deep_pulse_synchronizer_latency_31_and_32_are_represented_in_formal_harness() {
    use cdc_verifier::formal::harness::build_obligation_harness;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for (stages, want_lat) in [(28usize, 31u32), (29usize, 32u32)] {
        let (_tmp, nl, setup, pulse_obl) = elaborate_deep_pulse_obligation(stages, want_lat);
        let (_, harness_sv) = build_obligation_harness(&nl, &setup, &pulse_obl);
        assert!(
            harness_sv.contains(&format!("assert (wait_dst < 6'd{want_lat});")),
            "expected 6-bit formal latency bound `6'd{want_lat}`:\n{harness_sv}"
        );
    }
}

#[test]
fn deep_pulse_synchronizer_latency_31_and_32_are_represented_in_dynamic_monitor() {
    use cdc_verifier::dynamic::monitor::build_obligation_monitors;
    use serde_json::json;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for (stages, want_lat) in [(28usize, 31u32), (29usize, 32u32)] {
        let (_tmp, nl, setup, pulse_obl) = elaborate_deep_pulse_obligation(stages, want_lat);
        let mons =
            build_obligation_monitors(&nl, &setup, std::slice::from_ref(&pulse_obl), &json!("1"));
        assert_eq!(mons.len(), 1);
        assert!(
            mons[0]
                .sv_module_def
                .contains(&format!(">= 6'd{want_lat})")),
            "expected unclamped 6-bit dynamic latency bound `6'd{want_lat}`:\n{}",
            mons[0].sv_module_def
        );
    }
}

const SHARED_X_CONE_SV: &str = r#"
module shared_x_cone (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    input  logic en0_a,
    input  logic en1_a,
    input  logic mask_b,
    output logic dst0_q,
    output logic dst1_q
);
    logic src_q, en0_q, en1_q;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            src_q <= 1'b0;
            en0_q <= 1'b0;
            en1_q <= 1'b0;
        end else begin
            src_q <= d_in;
            en0_q <= en0_a;
            en1_q <= en1_a;
        end
    end

    (* cdc_sync = "true" *) logic en0_s1, en0_s2, en1_s1, en1_s2;
    (* keep = "true" *) wire shared_comb = src_q & mask_b;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            en0_s1 <= 1'b0; en0_s2 <= 1'b0;
            en1_s1 <= 1'b0; en1_s2 <= 1'b0;
            dst0_q <= 1'b0; dst1_q <= 1'b0;
        end else begin
            en0_s1 <= en0_q; en0_s2 <= en0_s1;
            en1_s1 <= en1_q; en1_s2 <= en1_s1;
            if (en0_s2) dst0_q <= shared_comb;
            if (en1_s2) dst1_q <= shared_comb;
        end
    end
endmodule
"#;

const SHARED_X_CONE_SDC: &str = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
                                 create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
                                 set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
                                 set_case_analysis 0 [get_ports en0_a]\n\
                                 set_case_analysis 1 [get_ports mask_b]\n\
                                 set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_in en0_a en1_a}]\n\
                                 set_input_delay -clock clk_b 1.0 [get_ports mask_b]\n\
                                 set_output_delay -clock clk_b 1.0 [get_ports {dst0_q dst1_q}]\n";

#[test]
fn shared_cone_x_injection_registers_x_monitors_for_all_destination_flops() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (tmp, nl, setup, plan) =
        elaborate_inline_cdc_fixture("shared_x_cone", SHARED_X_CONE_SV, SHARED_X_CONE_SDC);
    let rep = run_inject(
        &nl,
        &setup,
        &plan,
        &InjectOptions {
            enable_jitter: false,
            enable_x_injection: true,
            embed_monitors: false,
            enable_pulse: false,
            out_verilog: tmp.path().join("shared_inst.sv"),
            emit_monitors: None,
            timeout_sec: 30,
        },
    )
    .unwrap();
    assert_eq!(rep.x_windows, 1, "shared cone pin should be rewired once");
    assert_eq!(
        rep.x_check_flops, 2,
        "both destination flops sharing the X-injected cone must receive __cdc_x_check monitors"
    );
}

#[test]
fn shared_cone_x_injection_catches_violation_on_second_destination_flop() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_rtmp, mut req) =
        write_inline_cdc_request("shared_x_cone", SHARED_X_CONE_SV, SHARED_X_CONE_SDC);
    req.dynamic = Some(DynamicRunOptions {
        simulator: DynamicSimulator::Iverilog,
        cycles: 96,
        seeds: 1,
        enable_jitter: false,
        enable_x_injection: true,
        ..DynamicRunOptions::default()
    });
    let out = run_lint(&req, None, None).unwrap();
    let ds = out.report.dynamic.expect("dynamic summary");
    assert_eq!(ds.outcome, DynamicOutcome::Fail, "{ds:?}");
    assert!(
        ds.violations.iter().any(|v| v.sink.contains("dst1_q")),
        "expected __cdc_x_check violation on second sink `dst1_q` while `dst0_q` enable is pinned off: {:?}",
        ds.violations
    );
}

#[test]
fn mixed_fanout_source_feeding_synchronizer_and_raw_capture_injects_x_on_raw_branch() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let sv = r#"
module mixed_sync_and_raw (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    output logic sync_out,
    output logic raw_dst_q
);
    logic src_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) src_q <= 1'b0;
        else        src_q <= d_in;

    (* cdc_sync = "true" *) logic s1_q, s2_q;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            s1_q      <= 1'b0;
            s2_q      <= 1'b0;
            raw_dst_q <= 1'b0;
        end else begin
            s1_q      <= src_q;
            s2_q      <= s1_q;
            raw_dst_q <= src_q;
        end
    end
    assign sync_out = s2_q;
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_in}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {sync_out raw_dst_q}]\n";
    let (_rtmp, mut req) = write_inline_cdc_request("mixed_sync_and_raw", sv, sdc);
    req.dynamic = Some(DynamicRunOptions {
        simulator: DynamicSimulator::Iverilog,
        cycles: 96,
        seeds: 1,
        enable_jitter: false,
        enable_x_injection: true,
        ..DynamicRunOptions::default()
    });
    let out = run_lint(&req, None, None).unwrap();
    let ds = out.report.dynamic.expect("dynamic summary");
    assert_eq!(ds.x_windows, 1, "{ds:?}");
    assert_eq!(ds.outcome, DynamicOutcome::Fail, "{ds:?}");
    assert!(
        ds.violations
            .iter()
            .any(|v| v.rule_code == "CDC-001" && v.sink.contains("raw_dst_q")),
        "expected X-injection violation on raw branch `raw_dst_q`: {:?}",
        ds.violations
    );
    assert!(
        ds.violations
            .iter()
            .all(|v| !v.sink.contains("s1_q") && !v.sink.contains("s2_q")),
        "synchronizer stages must remain protected from X injection: {:?}",
        ds.violations
    );
}

const WIDE_UNDERSIZED_FIFO65_SV: &str = r#"
module wide_fifo65 (
    input  logic        wclk,
    input  logic        rclk,
    input  logic        wrst_n,
    input  logic        rrst_n,
    input  logic        wen,
    input  logic        ren,
    input  logic [7:0]  wdata,
    output logic [7:0]  rdata
);
    logic [7:0]  mem [0:1];
    logic [64:0] wbin_q, wgray_q, rbin_q, rgray_q;
    (* cdc_sync = "true" *) logic [64:0] wgray_s1, wgray_s2, rgray_s1, rgray_s2;

    wire full_w  = (wgray_q == {~rgray_s2[64:63], rgray_s2[62:0]});
    wire [64:0] wbin_next  = wbin_q + {64'd0, (wen && !full_w)};
    wire [64:0] wgray_next = (wbin_next >> 1) ^ wbin_next;
    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) begin
            wbin_q   <= 65'd0;
            wgray_q  <= 65'd0;
            rgray_s1 <= 65'd0;
            rgray_s2 <= 65'd0;
        end else begin
            wbin_q   <= wbin_next;
            wgray_q  <= wgray_next;
            rgray_s1 <= rgray_q;
            rgray_s2 <= rgray_s1;
            if (wen && !full_w)
                mem[wbin_q[0]] <= wdata;
        end
    end

    wire empty_r = (rgray_q == wgray_s2);
    wire [64:0] rbin_next  = rbin_q + {64'd0, (ren && !empty_r)};
    wire [64:0] rgray_next = (rbin_next >> 1) ^ rbin_next;
    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) begin
            rbin_q   <= 65'd0;
            rgray_q  <= 65'd0;
            wgray_s1 <= 65'd0;
            wgray_s2 <= 65'd0;
            rdata    <= 8'd0;
        end else begin
            rbin_q   <= rbin_next;
            rgray_q  <= rgray_next;
            wgray_s1 <= wgray_q;
            wgray_s2 <= wgray_s1;
            if (ren && !empty_r)
                rdata <= mem[rbin_q[0]];
        end
    end
endmodule
"#;

const WIDE_UNDERSIZED_FIFO65_SDC: &str = "create_clock -name wclk -period 10.0 [get_ports wclk]\n\
     create_clock -name rclk -period 14.0 [get_ports rclk]\n\
     set_clock_groups -asynchronous -group {wclk} -group {rclk}\n\
     set_input_delay -clock wclk 1.0 [get_ports {wrst_n wen wdata*}]\n\
     set_input_delay -clock rclk 1.0 [get_ports {rrst_n ren}]\n\
     set_output_delay -clock rclk 1.0 [get_ports {rdata*}]\n";

fn elaborate_undersized_fifo65_obligation() -> (
    tempfile::TempDir,
    cdc_verifier::ir::netlist::Netlist,
    cdc_verifier::setup::census::SetupResult,
    cdc_verifier::formal::FormalObligation,
) {
    use cdc_verifier::formal::obligations::{generate_obligations, ObligationOptions};
    use cdc_verifier::formal::ObligationSpec;

    let (tmp, nl, setup, plan) = elaborate_inline_cdc_fixture(
        "wide_fifo65",
        WIDE_UNDERSIZED_FIFO65_SV,
        WIDE_UNDERSIZED_FIFO65_SDC,
    );
    let fifo_obl = generate_obligations(&nl, &setup, &plan, ObligationOptions::default())
        .into_iter()
        .find(|o| matches!(o.spec, ObligationSpec::Fifo { .. }))
        .expect("65-bit OBL-FIFO obligation");
    assert_eq!(fifo_obl.depth_hint, 24);
    assert!(
        matches!(
            fifo_obl.spec,
            ObligationSpec::Fifo {
                max_occupancy: Some(2),
                ..
            }
        ),
        "expected verified 2-word storage capacity, got {:?}",
        fifo_obl.spec
    );
    (tmp, nl, setup, fifo_obl)
}

#[test]
fn undersized_fifo_storage_with_wide_65_bit_pointers_bounds_formal_harness() {
    use cdc_verifier::formal::harness::build_obligation_harness;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_tmp, nl, setup, fifo_obl) = elaborate_undersized_fifo65_obligation();
    let (_, harness_sv) = build_obligation_harness(&nl, &setup, &fifo_obl);
    assert!(
        harness_sv.contains("assert (occ <= 65'd2);"),
        "expected verified 2-word occupancy bound in formal harness:\n{harness_sv}"
    );
}

#[test]
fn undersized_fifo_storage_with_wide_65_bit_pointers_bounds_dynamic_monitor() {
    use cdc_verifier::dynamic::monitor::build_obligation_monitors;
    use serde_json::json;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_tmp, nl, setup, fifo_obl) = elaborate_undersized_fifo65_obligation();
    let mons = build_obligation_monitors(&nl, &setup, std::slice::from_ref(&fifo_obl), &json!("1"));
    assert_eq!(mons.len(), 1);
    assert!(
        mons[0]
            .sv_module_def
            .contains("if (!fired && (occ > 65'd2)) begin"),
        "expected verified 2-word occupancy bound in dynamic monitor:\n{}",
        mons[0].sv_module_def
    );
}

fn elaborate_unverified_single_reg_fifo_fixture() -> (
    tempfile::TempDir,
    cdc_verifier::ir::netlist::Netlist,
    cdc_verifier::setup::census::SetupResult,
    cdc_verifier::model::CdcPlan,
) {
    let sv = r#"
module unverified_single_reg_fifo (
    input  logic       wclk,
    input  logic       rclk,
    input  logic       wrst_n,
    input  logic       rrst_n,
    input  logic       wen,
    input  logic       ren,
    input  logic [7:0] wdata,
    output logic [7:0] rdata
);
    logic [7:0] single_slot;
    logic [2:0] wbin_q, wgray_q, rbin_q, rgray_q;
    (* cdc_sync = "true" *) logic [2:0] wgray_s1, wgray_s2, rgray_s1, rgray_s2;

    wire full_w = (wgray_q == {~rgray_s2[2:1], rgray_s2[0]});
    wire [2:0] wbin_n  = wbin_q + {2'd0, (wen && !full_w)};
    wire [2:0] wgray_n = (wbin_n >> 1) ^ wbin_n;
    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) begin
            wbin_q      <= 3'd0;
            wgray_q     <= 3'd0;
            rgray_s1    <= 3'd0;
            rgray_s2    <= 3'd0;
            single_slot <= 8'd0;
        end else begin
            wbin_q   <= wbin_n;
            wgray_q  <= wgray_n;
            rgray_s1 <= rgray_q;
            rgray_s2 <= rgray_s1;
            if (wen && !full_w) single_slot <= wdata;
        end
    end

    wire empty_r = (rgray_q == wgray_s2);
    wire [2:0] rbin_n  = rbin_q + {2'd0, (ren && !empty_r)};
    wire [2:0] rgray_n = (rbin_n >> 1) ^ rbin_n;
    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) begin
            rbin_q   <= 3'd0;
            rgray_q  <= 3'd0;
            wgray_s1 <= 3'd0;
            wgray_s2 <= 3'd0;
            rdata    <= 8'd0;
        end else begin
            rbin_q   <= rbin_n;
            rgray_q  <= rgray_n;
            wgray_s1 <= wgray_q;
            wgray_s2 <= wgray_s1;
            if (ren && !empty_r) rdata <= single_slot;
        end
    end
endmodule
"#;
    let sdc = "create_clock -name wclk -period 10.0 [get_ports wclk]\n\
               create_clock -name rclk -period 14.0 [get_ports rclk]\n\
               set_clock_groups -asynchronous -group {wclk} -group {rclk}\n\
               set_input_delay -clock wclk 1.0 [get_ports {wrst_n wen wdata*}]\n\
               set_input_delay -clock rclk 1.0 [get_ports {rrst_n ren}]\n\
               set_output_delay -clock rclk 1.0 [get_ports {rdata*}]\n";
    elaborate_inline_cdc_fixture("unverified_single_reg_fifo", sv, sdc)
}

#[test]
fn unverified_fifo_storage_omits_dynamic_fifo_monitor() {
    use cdc_verifier::dynamic::monitor::build_obligation_monitors;
    use cdc_verifier::formal::obligations::{generate_obligations, ObligationOptions};
    use cdc_verifier::formal::ObligationSpec;
    use serde_json::json;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_tmp, nl, setup, plan) = elaborate_unverified_single_reg_fifo_fixture();
    let obls = generate_obligations(&nl, &setup, &plan, ObligationOptions::default());
    let fifo_obl = obls
        .iter()
        .find(|o| o.kind == ObligationKind::Fifo)
        .expect("OBL-FIFO obligation");
    assert!(
        matches!(
            fifo_obl.spec,
            ObligationSpec::Fifo {
                max_occupancy: None,
                ..
            }
        ),
        "single-register backing storage must not certify a 4-word Gray FIFO bound: {:?}",
        fifo_obl.spec
    );
    let mons = build_obligation_monitors(&nl, &setup, std::slice::from_ref(fifo_obl), &json!("1"));
    assert!(
        mons.is_empty(),
        "unverified FIFO storage geometry must not emit a false dynamic coverage monitor"
    );
}

#[test]
fn unverified_fifo_storage_standalone_inject_counts_only_emitted_monitor_modules() {
    use cdc_verifier::formal::obligations::{generate_obligations, ObligationOptions};

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (tmp, nl, setup, plan) = elaborate_unverified_single_reg_fifo_fixture();
    let total_obls = generate_obligations(&nl, &setup, &plan, ObligationOptions::default()).len();
    let mon_sv = tmp.path().join("standalone_monitors.sv");
    let rep = run_inject(
        &nl,
        &setup,
        &plan,
        &InjectOptions {
            enable_jitter: true,
            enable_x_injection: true,
            embed_monitors: false,
            enable_pulse: false,
            out_verilog: tmp.path().join("instrumented.sv"),
            emit_monitors: Some(mon_sv.clone()),
            timeout_sec: 30,
        },
    )
    .expect("standalone inject");
    let mon_text = std::fs::read_to_string(&mon_sv).expect("read standalone monitors");
    let emitted_modules = mon_text
        .lines()
        .filter(|l| l.trim_start().starts_with("module __cdc_mon_"))
        .count();
    assert!(
        !mon_text.contains("__cdc_mon_fifo_"),
        "standalone monitors must omit unverified FIFO monitor:\n{mon_text}"
    );
    assert_eq!(rep.monitors, emitted_modules);
    assert!(rep.monitors > 0 && rep.monitors < total_obls);
}

#[test]
fn malformed_cdc_violation_record_fails_closed_as_tool_error() {
    use cdc_verifier::dynamic::run_dynamic;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let sv = r#"
module simple_2ff (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out
);
    logic src_q, s1_q, s2_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) src_q <= 1'b0; else src_q <= d_in;
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) begin s1_q <= 1'b0; s2_q <= 1'b0; end
        else        begin s1_q <= src_q; s2_q <= s1_q; end
    assign q_out = s2_q;
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_in}]";
    let (_tmp, nl, setup, plan) = elaborate_inline_cdc_fixture("simple_2ff", sv, sdc);
    let summary = run_dynamic(
        &nl,
        &setup,
        &plan,
        None,
        &DynamicRunOptions {
            tb_cmd: Some("printf '@@CDC_VIOLATION|CDC-001|truncated\\n'".into()),
            seeds: 1,
            cycles: 64,
            timeout_sec: 10,
            ..DynamicRunOptions::default()
        },
    );
    assert_eq!(summary.outcome, DynamicOutcome::ToolError);
    assert!(
        summary.log_tail.contains("malformed CDC violation record"),
        "unexpected log_tail: {}",
        summary.log_tail
    );
}

#[test]
fn vector_stage1_sampling_shared_source_inserts_distinct_jitter_cells_per_lane() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let sv = r#"
module dual_lane_shared_src (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       d_in,
    output logic [1:0] q_out
);
    logic src_q;
    (* cdc_sync = "true", keep = "true" *) logic [1:0] s1_q, s2_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) src_q <= 1'b0; else src_q <= d_in;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            s1_q <= 2'b00;
            s2_q <= 2'b00;
        end else begin
            s1_q <= {src_q, src_q};
            s2_q <= s1_q;
        end
    end
    assign q_out = s2_q;
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_in}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {q_out*}]\n";
    let (tmp, nl, setup, plan) = elaborate_inline_cdc_fixture("dual_lane_shared_src", sv, sdc);
    assert_eq!(plan.sync_chains.len(), 2);
    assert!(plan.sync_buses.is_empty());
    assert!(
        !plan.hard_violations.iter().any(|f| f.code == "CDC-004"),
        "{:?}",
        plan.hard_violations
    );
    let out_sv = tmp.path().join("dual_lane_inst.sv");
    let rep = run_inject(
        &nl,
        &setup,
        &plan,
        &InjectOptions {
            enable_jitter: true,
            enable_x_injection: true,
            embed_monitors: false,
            enable_pulse: false,
            out_verilog: out_sv.clone(),
            emit_monitors: None,
            timeout_sec: 30,
        },
    )
    .expect("inject dual-lane shared source");
    assert_eq!(rep.jitter_chains, 2);
    let text = std::fs::read_to_string(&out_sv).unwrap();
    assert!(text.contains("__u_cdc_jit_0") && text.contains("__u_cdc_jit_1"));
}

#[test]
fn unverified_fifo_storage_geometry_reports_unknown_formal_result() {
    use cdc_verifier::formal::run_formal;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_tmp, nl, setup, plan) = elaborate_unverified_single_reg_fifo_fixture();
    let summary = run_formal(
        &nl,
        &setup,
        &plan,
        &FormalRunOptions {
            filter_kind: Some(ObligationKind::Fifo),
            ..FormalRunOptions::default()
        },
    );
    assert_eq!(summary.results.len(), 1);
    assert_eq!(summary.results[0].outcome, FormalOutcome::Unknown);
}

#[test]
fn instrument_netlist_rejects_cell_name_collision_without_overwriting_dut_cell() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let raw_json = r#"{
      "modules": {
        "collide_top": {
          "ports": {
            "clk_a": { "direction": "input",  "bits": [2] },
            "clk_b": { "direction": "input",  "bits": [3] },
            "rst_n": { "direction": "input",  "bits": [4] },
            "d_in":  { "direction": "input",  "bits": [5] },
            "q_out": { "direction": "output", "bits": [8] }
          },
          "cells": {
            "ff_src": {
              "hide_name": 0,
              "type": "$adff",
              "parameters": { "WIDTH": "1", "CLK_POLARITY": "1", "ARST_POLARITY": "0", "ARST_VALUE": "0" },
              "attributes": {},
              "port_directions": { "CLK": "input", "ARST": "input", "D": "input", "Q": "output" },
              "connections": { "CLK": [2], "ARST": [4], "D": [5], "Q": [6] }
            },
            "ff_s1": {
              "hide_name": 0,
              "type": "$adff",
              "parameters": { "WIDTH": "1", "CLK_POLARITY": "1", "ARST_POLARITY": "0", "ARST_VALUE": "0" },
              "attributes": {},
              "port_directions": { "CLK": "input", "ARST": "input", "D": "input", "Q": "output" },
              "connections": { "CLK": [3], "ARST": [4], "D": [6], "Q": [7] }
            },
            "ff_s2": {
              "hide_name": 0,
              "type": "$adff",
              "parameters": { "WIDTH": "1", "CLK_POLARITY": "1", "ARST_POLARITY": "0", "ARST_VALUE": "0" },
              "attributes": {},
              "port_directions": { "CLK": "input", "ARST": "input", "D": "input", "Q": "output" },
              "connections": { "CLK": [3], "ARST": [4], "D": [7], "Q": [8] }
            },
            "__u_cdc_rst_ok": {
              "hide_name": 0,
              "type": "$_BUF_",
              "parameters": {},
              "attributes": {},
              "port_directions": { "A": "input", "Y": "output" },
              "connections": { "A": ["0"], "Y": [9] }
            }
          },
          "netnames": {}
        }
      }
    }"#;
    let tmp = tempfile::tempdir().unwrap();
    let nl = cdc_verifier::ir::netlist::Netlist::from_yosys_json_str(
        raw_json,
        "inline_collision",
        Some("collide_top"),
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
    let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
    let plan = run_structural_analysis(
        &nl,
        &setup,
        &cdc_verifier::structural::sync_detect::StructuralOptions::default(),
    );
    let err = run_inject(
        &nl,
        &setup,
        &plan,
        &InjectOptions {
            enable_jitter: true,
            enable_x_injection: true,
            embed_monitors: false,
            enable_pulse: false,
            out_verilog: tmp.path().join("collided.sv"),
            emit_monitors: None,
            timeout_sec: 30,
        },
    )
    .expect_err("expected cell collision error");
    assert!(
        err.contains("cell name collision") && err.contains("__u_cdc_rst_ok"),
        "unexpected error: {err}"
    );
}

fn elaborate_mixed_polarity_packed_reset_gray_fixture() -> (
    tempfile::TempDir,
    cdc_verifier::ir::netlist::Netlist,
    cdc_verifier::setup::census::SetupResult,
    cdc_verifier::model::CdcPlan,
) {
    let sv = r#"
module packed_mixed_rst_gray (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic [1:0] rst,
    input  logic       inc_a,
    output logic [2:0] gray_b
);
    logic [2:0] gray_a;
    wire  [2:0] bin_a = {gray_a[2], gray_a[2] ^ gray_a[1], gray_a[2] ^ gray_a[1] ^ gray_a[0]};
    wire  [2:0] bin_next = bin_a + {2'b00, inc_a};
    (* cdc_sync = "true" *) logic [2:0] sync1_b, sync2_b;

    always_ff @(posedge clk_a or negedge rst[0]) begin
        if (!rst[0]) begin
            gray_a <= 3'd0;
        end else begin
            gray_a <= bin_next ^ (bin_next >> 1);
        end
    end

    always_ff @(posedge clk_b or posedge rst[1]) begin
        if (rst[1]) begin
            sync1_b <= 3'd0;
            sync2_b <= 3'd0;
        end else begin
            sync1_b <= gray_a;
            sync2_b <= sync1_b;
        end
    end

    assign gray_b = sync2_b;
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports inc_a]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {gray_b*}]\n";
    elaborate_inline_cdc_fixture("packed_mixed_rst_gray", sv, sdc)
}

#[test]
fn packed_mixed_polarity_reset_port_proves_formal_with_per_lane_release() {
    use cdc_verifier::formal::harness::build_obligation_harness;
    use cdc_verifier::formal::obligations::{generate_obligations, ObligationOptions};
    use cdc_verifier::formal::run_formal;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_tmp, nl, setup, plan) = elaborate_mixed_polarity_packed_reset_gray_fixture();
    let obl = generate_obligations(&nl, &setup, &plan, ObligationOptions::default())
        .into_iter()
        .find(|o| o.kind == ObligationKind::Gray)
        .expect("OBL-GRAY obligation");
    let (_, harness_sv) = build_obligation_harness(&nl, &setup, &obl);
    assert!(
        harness_sv.contains("reg [1:0] __port_2_rst_q = 2'b10;")
            && harness_sv.contains("wire [1:0] __ra_2 = __port_2_rst ^ 2'b01;"),
        "expected per-bit polarity mask on packed reset port:\n{harness_sv}"
    );
    let summary = run_formal(
        &nl,
        &setup,
        &plan,
        &FormalRunOptions {
            filter_kind: Some(ObligationKind::Gray),
            ..FormalRunOptions::default()
        },
    );
    assert_eq!(summary.results.len(), 1);
    assert_eq!(summary.results[0].outcome, FormalOutcome::Proven);
    assert!(summary.results[0].cover_hits > 0);
}

#[test]
fn packed_mixed_polarity_reset_port_arms_dynamic_with_per_lane_release() {
    use cdc_verifier::dynamic::run_dynamic;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (tmp, nl, setup, plan) = elaborate_mixed_polarity_packed_reset_gray_fixture();
    let inst_sv = tmp.path().join("packed_mixed_rst_inst.sv");
    run_inject(
        &nl,
        &setup,
        &plan,
        &InjectOptions {
            enable_jitter: true,
            enable_x_injection: true,
            embed_monitors: true,
            enable_pulse: false,
            out_verilog: inst_sv.clone(),
            emit_monitors: None,
            timeout_sec: 30,
        },
    )
    .expect("inject packed mixed reset");
    let inst_text = std::fs::read_to_string(&inst_sv).unwrap();
    assert!(
        inst_text.contains("assign rst_ok = &(rst_in ^ 2'b10);"),
        "expected per-lane deassertion mask `2'b10` in `__cdc_rst_ok`:\n{inst_text}"
    );
    let summary = run_dynamic(
        &nl,
        &setup,
        &plan,
        None,
        &DynamicRunOptions {
            seeds: 1,
            cycles: 64,
            timeout_sec: 20,
            ..DynamicRunOptions::default()
        },
    );
    assert_eq!(
        summary.outcome,
        DynamicOutcome::Pass,
        "{}",
        summary.log_tail
    );
    assert!(summary.activity_hits > 0);
}

fn elaborate_pinned_lane_packed_reset_gray_fixture() -> (
    tempfile::TempDir,
    cdc_verifier::ir::netlist::Netlist,
    cdc_verifier::setup::census::SetupResult,
    cdc_verifier::model::CdcPlan,
) {
    let sv = r#"
module packed_pinned_rst_gray (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic [1:0] rst,
    input  logic       inc_a,
    output logic [2:0] gray_b
);
    logic [2:0] gray_a;
    wire  [2:0] bin_a = {gray_a[2], gray_a[2] ^ gray_a[1], gray_a[2] ^ gray_a[1] ^ gray_a[0]};
    wire  [2:0] bin_next = bin_a + {2'b00, inc_a};
    (* cdc_sync = "true" *) logic [2:0] sync1_b, sync2_b;

    always_ff @(posedge clk_a or negedge rst[0]) begin
        if (!rst[0]) gray_a <= 3'd0;
        else         gray_a <= bin_next ^ (bin_next >> 1);
    end

    always_ff @(posedge clk_b or posedge rst[1]) begin
        if (rst[1]) begin
            sync1_b <= 3'd0;
            sync2_b <= 3'd0;
        end else begin
            sync1_b <= gray_a;
            sync2_b <= sync1_b;
        end
    end

    assign gray_b = sync2_b;
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_case_analysis 0 [get_ports {rst[1]}]\n\
               set_input_delay -clock clk_a 1.0 [get_ports inc_a]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {gray_b*}]\n";
    elaborate_inline_cdc_fixture("packed_pinned_rst_gray", sv, sdc)
}

#[test]
fn packed_reset_with_pinned_lane_preserves_unpinned_reset_in_formal() {
    use cdc_verifier::formal::harness::build_obligation_harness;
    use cdc_verifier::formal::obligations::{generate_obligations, ObligationOptions};
    use cdc_verifier::formal::run_formal;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_tmp, nl, setup, plan) = elaborate_pinned_lane_packed_reset_gray_fixture();
    let obl = generate_obligations(&nl, &setup, &plan, ObligationOptions::default())
        .into_iter()
        .find(|o| o.kind == ObligationKind::Gray)
        .expect("OBL-GRAY obligation");
    let (_, harness_sv) = build_obligation_harness(&nl, &setup, &obl);
    assert!(
        harness_sv.contains("assume (__port_2_rst[1] == 1'b0);")
            && harness_sv.contains("if (step == 0) assume (__ra_2[0] == 1'b1);"),
        "expected pinned lane 1 constant and unpinned lane 0 reset sequence:\n{harness_sv}"
    );
    let summary = run_formal(
        &nl,
        &setup,
        &plan,
        &FormalRunOptions {
            filter_kind: Some(ObligationKind::Gray),
            ..FormalRunOptions::default()
        },
    );
    assert_eq!(summary.results.len(), 1);
    assert_eq!(summary.results[0].outcome, FormalOutcome::Proven);
    assert!(summary.results[0].cover_hits > 0);
}

#[test]
fn packed_reset_with_pinned_lane_preserves_unpinned_reset_in_dynamic() {
    use cdc_verifier::dynamic::run_dynamic;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (tmp, nl, setup, plan) = elaborate_pinned_lane_packed_reset_gray_fixture();
    let kw = tmp.path().join("kw");
    let summary = run_dynamic(
        &nl,
        &setup,
        &plan,
        None,
        &DynamicRunOptions {
            seeds: 1,
            cycles: 64,
            timeout_sec: 20,
            keep_work_dir: Some(kw.clone()),
            ..DynamicRunOptions::default()
        },
    );
    assert_eq!(
        summary.outcome,
        DynamicOutcome::Pass,
        "{}",
        summary.log_tail
    );
    assert!(summary.activity_hits > 0);
    let tb = fs::read_to_string(kw.join("cdc_dyn_tb.sv")).unwrap();
    assert!(
        tb.contains("logic [1:0] __tb_p2_rst = 2'b00;") && tb.contains("#7 __tb_p2_rst = 2'b01;"),
        "expected pinned lane 1 held at 0 and unpinned lane 0 released to 1:\n{tb}"
    );
}

#[test]
fn fifo_monitor_catches_fast_read_underflow_wrapping_between_write_edges() {
    use cdc_verifier::config::DynamicSimulator;
    use cdc_verifier::dynamic::run_dynamic;
    use cdc_verifier::eda::runner::vcd_has_timestamps;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let sv = r#"
module fast_read_underflow_fifo4 (
    input  logic       wclk,
    input  logic       rclk,
    input  logic       wrst_n,
    input  logic       rrst_n,
    input  logic       wen,
    input  logic       ren,
    input  logic [7:0] wdata,
    output logic [7:0] rdata
);
    logic [7:0] mem [0:3];
    logic [2:0] wbin_q, wgray_q, rbin_q, rgray_q;
    (* cdc_sync = "true" *) logic [2:0] wgray_s1, wgray_s2, rgray_s1, rgray_s2;
    logic [7:0] w_cnt;
    logic       w_epoch;
    (* cdc_sync = "true" *) logic ep_s1, ep_s2;
    logic       ep_seen;
    logic [3:0] burst_rem;

    wire full_w = (wgray_q == {~rgray_s2[2:1], rgray_s2[0]});
    wire w_step = (w_cnt == 8'd200) && wen && !full_w;
    wire [2:0] wbin_next  = wbin_q + {2'd0, w_step};
    wire [2:0] wgray_next = (wbin_next >> 1) ^ wbin_next;
    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) begin
            wbin_q   <= 3'd0;
            wgray_q  <= 3'd0;
            rgray_s1 <= 3'd0;
            rgray_s2 <= 3'd0;
            w_cnt    <= 8'd0;
            w_epoch  <= 1'b0;
        end else begin
            wbin_q   <= wbin_next;
            wgray_q  <= wgray_next;
            rgray_s1 <= rgray_q;
            rgray_s2 <= rgray_s1;
            if (w_cnt != 8'd200) w_cnt <= w_cnt + 8'd1;
            if (w_cnt == 8'd6)   w_epoch <= 1'b1;
            if (w_step)          mem[wbin_q[1:0]] <= wdata;
        end
    end

    wire empty_r = (rgray_q == wgray_s2);
    wire start_burst = ep_s2 && !ep_seen;
    wire bogus_read = start_burst || (burst_rem != 4'd0);
    wire r_step = bogus_read || (ren && !empty_r);
    wire [2:0] rbin_next  = rbin_q + {2'd0, r_step};
    wire [2:0] rgray_next = (rbin_next >> 1) ^ rbin_next;
    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) begin
            rbin_q    <= 3'd0;
            rgray_q   <= 3'd0;
            wgray_s1  <= 3'd0;
            wgray_s2  <= 3'd0;
            ep_s1     <= 1'b0;
            ep_s2     <= 1'b0;
            ep_seen   <= 1'b0;
            burst_rem <= 4'd0;
            rdata     <= 8'd0;
        end else begin
            rbin_q   <= rbin_next;
            rgray_q  <= rgray_next;
            wgray_s1 <= wgray_q;
            wgray_s2 <= wgray_s1;
            ep_s1    <= w_epoch;
            ep_s2    <= ep_s1;
            if (start_burst) begin
                ep_seen   <= 1'b1;
                burst_rem <= 4'd7;
            end else if (burst_rem != 4'd0) begin
                burst_rem <= burst_rem - 4'd1;
            end
            if (r_step)
                rdata <= mem[rbin_q[1:0]];
        end
    end
endmodule
"#;
    let sdc = "create_clock -name wclk -period 300.0 [get_ports wclk]\n\
               create_clock -name rclk -period 10.0 [get_ports rclk]\n\
               set_clock_groups -asynchronous -group {wclk} -group {rclk}\n\
               set_input_delay -clock wclk 1.0 [get_ports {wrst_n wen wdata*}]\n\
               set_input_delay -clock rclk 1.0 [get_ports {rrst_n ren}]\n\
               set_output_delay -clock rclk 1.0 [get_ports {rdata*}]\n";
    let (tmp, nl, setup, plan) = elaborate_inline_cdc_fixture("fast_read_underflow_fifo4", sv, sdc);
    assert!(
        plan.hard_violations.is_empty(),
        "unexpected structural hard violations: {:?}",
        plan.hard_violations
    );

    let summary = run_dynamic(
        &nl,
        &setup,
        &plan,
        None,
        &DynamicRunOptions {
            simulator: DynamicSimulator::Iverilog,
            cycles: 64,
            seeds: 1,
            timeout_sec: 30,
            keep_work_dir: Some(tmp.path().join("sim_work")),
            ..DynamicRunOptions::default()
        },
    );
    assert_eq!(
        summary.outcome,
        DynamicOutcome::Fail,
        "expected read-side underflow wrapping between write edges to be caught: {}",
        summary.log_tail
    );
    let fifo_v = summary
        .violations
        .iter()
        .find(|v| v.rule_code == "CDC-015")
        .expect("CDC-015 FIFO violation");
    let vcd_path = PathBuf::from(fifo_v.vcd.as_deref().expect("witness VCD"));
    assert!(vcd_has_timestamps(&vcd_path));
}

fn elaborate_reserved_port_names_gray_fixture() -> (
    tempfile::TempDir,
    cdc_verifier::ir::netlist::Netlist,
    cdc_verifier::setup::census::SetupResult,
    cdc_verifier::model::CdcPlan,
) {
    let sv = r#"
module reserved_port_names_gray (
    input  logic       gclk,
    input  logic       clk_b,
    input  logic       rst_released,
    input  logic       step,
    input  logic       tb_seed,
    input  logic       \alias ,
    input  logic       \data.in ,
    output logic [1:0] done_0
);
    logic [1:0] gray_q;
    (* cdc_sync = "true" *) logic [1:0] sync1_q, sync2_q;
    wire  [1:0] bin_cur   = {gray_q[1], gray_q[1] ^ gray_q[0]};
    wire  [1:0] bin_next  = bin_cur + {1'b0, (step ^ tb_seed ^ \alias  ^ \data.in )};
    wire  [1:0] gray_next = (bin_next >> 1) ^ bin_next;

    always_ff @(posedge gclk or negedge rst_released) begin
        if (!rst_released) gray_q <= 2'd0;
        else               gray_q <= gray_next;
    end

    always_ff @(posedge clk_b or negedge rst_released) begin
        if (!rst_released) begin
            sync1_q <= 2'd0;
            sync2_q <= 2'd0;
        end else begin
            sync1_q <= gray_q;
            sync2_q <= sync1_q;
        end
    end

    assign done_0 = sync2_q;
endmodule
"#;
    let sdc = "create_clock -name gclk -period 10.0 [get_ports gclk]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {gclk} -group {clk_b}\n\
               set_input_delay -clock gclk 1.0 [get_ports {rst_released step tb_seed alias data.in}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports {done_0*}]\n";
    elaborate_inline_cdc_fixture("reserved_port_names_gray", sv, sdc)
}

#[test]
fn formal_harness_isolates_reserved_and_escaped_dut_port_names() {
    use cdc_verifier::formal::run_formal;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_tmp, nl, setup, plan) = elaborate_reserved_port_names_gray_fixture();
    let formal = run_formal(
        &nl,
        &setup,
        &plan,
        &FormalRunOptions {
            filter_kind: Some(ObligationKind::Gray),
            ..FormalRunOptions::default()
        },
    );
    assert_eq!(formal.results.len(), 1);
    assert_eq!(
        formal.results[0].outcome,
        FormalOutcome::Proven,
        "{}",
        formal.results[0].log_tail
    );
}

#[test]
fn dynamic_auto_tb_isolates_reserved_and_escaped_dut_port_names() {
    use cdc_verifier::dynamic::run_dynamic;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_tmp, nl, setup, plan) = elaborate_reserved_port_names_gray_fixture();
    let dynamic = run_dynamic(
        &nl,
        &setup,
        &plan,
        None,
        &DynamicRunOptions {
            seeds: 1,
            cycles: 64,
            timeout_sec: 20,
            ..DynamicRunOptions::default()
        },
    );
    assert_eq!(
        dynamic.outcome,
        DynamicOutcome::Pass,
        "{}",
        dynamic.log_tail
    );
}

fn load_mcp_gated_bus_hold_fixture() -> (
    cdc_verifier::ir::netlist::Netlist,
    cdc_verifier::setup::census::SetupResult,
    cdc_verifier::model::CdcPlan,
) {
    use cdc_verifier::structural::sync_detect::StructuralOptions;

    let good_dir = repo_root().join("corpus/valid/v_mcp_gated_bus_hold");
    let sdc = SdcConstraints::load(&good_dir.join("design.sdc")).unwrap();
    let (nl, _, _, _) = load_or_elaborate(&LintRequest {
        top: Some("v_mcp_gated_bus_hold".into()),
        rtl_files: vec![good_dir.join("dut.sv")],
        sdc: Some(sdc.clone()),
        ..LintRequest::default()
    })
    .unwrap();
    let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
    let plan = run_structural_analysis(&nl, &setup, &StructuralOptions::default());
    (nl, setup, plan)
}

#[test]
fn external_tb_without_instrumented_dut_completion_record_is_tool_error() {
    use cdc_verifier::dynamic::run_dynamic;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (nl, setup, plan) = load_mcp_gated_bus_hold_fixture();
    let no_sim = run_dynamic(
        &nl,
        &setup,
        &plan,
        None,
        &DynamicRunOptions {
            seeds: 1,
            tb_cmd: Some("printf '@@CDC_ACT|OBL-STABILITY:1|9\\n'".into()),
            ..DynamicRunOptions::default()
        },
    );
    assert_eq!(no_sim.outcome, DynamicOutcome::ToolError, "{no_sim:?}");
    assert!(
        no_sim.log_tail.contains("@@CDC_DUT_DONE|seed=1"),
        "{}",
        no_sim.log_tail
    );
}

#[test]
fn external_tb_ignoring_per_seed_meta_seed_fails_closed_on_second_seed() {
    use cdc_verifier::dynamic::run_dynamic;
    use cdc_verifier::eda::toolchain::resolve_binary;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (nl, setup, plan) = load_mcp_gated_bus_hold_fixture();
    let tmp = tempfile::tempdir().expect("tempdir");
    let tb_sv = tmp.path().join("tb_ignore_seed.sv");
    fs::write(
        &tb_sv,
        r#"module tb;
    logic clk_a = 1'b0, clk_b = 1'b0, rst_n = 1'b0, send_a = 1'b0;
    logic [7:0] data_in = 8'd0;
    wire  [7:0] data_out;
    wire        valid_out;
    v_mcp_gated_bus_hold u_dut (
        .clk_a(clk_a), .clk_b(clk_b), .rst_n(rst_n),
        .send_a(send_a), .data_in(data_in), .data_out(data_out), .valid_out(valid_out)
    );
    initial begin #10 rst_n = 1'b1; #10 $finish; end
endmodule
"#,
    )
    .unwrap();
    let iverilog = resolve_binary("iverilog").expect("iverilog");
    let vvp = resolve_binary("vvp").expect("vvp");
    let sim_bin = tmp.path().join("ignore_seed.vvp");
    let ignore_seed_cmd = format!(
        "\"{}\" -g2012 \"$CDC_INSTRUMENTED_SV\" \"{}\" -s tb -o \"{}\" && \"{}\" \"{}\"",
        iverilog.display(),
        tb_sv.display(),
        sim_bin.display(),
        vvp.display(),
        sim_bin.display()
    );
    let wrong_seed = run_dynamic(
        &nl,
        &setup,
        &plan,
        None,
        &DynamicRunOptions {
            seeds: 2,
            tb_cmd: Some(ignore_seed_cmd),
            ..DynamicRunOptions::default()
        },
    );
    assert_eq!(
        wrong_seed.outcome,
        DynamicOutcome::ToolError,
        "{wrong_seed:?}"
    );
    assert!(
        wrong_seed.log_tail.contains("@@CDC_DUT_DONE|seed=2"),
        "{}",
        wrong_seed.log_tail
    );
}

#[test]
fn unregistered_activity_record_does_not_clear_engineer_formal_timeout() {
    use cdc_verifier::dynamic::run_dynamic;
    use cdc_verifier::eda::toolchain::resolve_binary;
    use cdc_verifier::formal::{FormalResult, FormalSummary};
    use cdc_verifier::pipeline::verdict::{synthesize_full_report, VerdictOptions};

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (nl, setup, plan) = load_mcp_gated_bus_hold_fixture();

    let tmp = tempfile::tempdir().expect("tempdir");
    let tb_sv = tmp.path().join("tb_unreg_act.sv");
    fs::write(
        &tb_sv,
        r#"module tb;
    logic clk_a = 1'b0, clk_b = 1'b0, rst_n = 1'b0, send_a = 1'b0;
    logic [7:0] data_in = 8'd0;
    wire  [7:0] data_out;
    wire        valid_out;
    v_mcp_gated_bus_hold u_dut (
        .clk_a(clk_a), .clk_b(clk_b), .rst_n(rst_n),
        .send_a(send_a), .data_in(data_in), .data_out(data_out), .valid_out(valid_out)
    );
    initial begin
        #10 rst_n = 1'b1;
        #10 $display("@@CDC_ACT|OBL-FIFO:UNEMITTED|9");
        $finish;
    end
endmodule
"#,
    )
    .unwrap();
    let iverilog = resolve_binary("iverilog").expect("iverilog");
    let vvp = resolve_binary("vvp").expect("vvp");
    let sim_bin = tmp.path().join("unreg_act.vvp");
    let tb_cmd = format!(
        "\"{}\" -g2012 \"$CDC_INSTRUMENTED_SV\" \"{}\" -s tb -o \"{}\" && \"{}\" \"{}\" +cdc_meta_seed=$CDC_META_SEED",
        iverilog.display(),
        tb_sv.display(),
        sim_bin.display(),
        vvp.display(),
        sim_bin.display()
    );

    let dynamic = run_dynamic(
        &nl,
        &setup,
        &plan,
        None,
        &DynamicRunOptions {
            seeds: 1,
            tb_cmd: Some(tb_cmd),
            ..DynamicRunOptions::default()
        },
    );
    assert_eq!(
        dynamic.outcome,
        DynamicOutcome::Pass,
        "{}",
        dynamic.log_tail
    );
    assert!(
        !dynamic.covered_obligations.contains("OBL-FIFO:UNEMITTED"),
        "{:?}",
        dynamic.covered_obligations
    );

    let formal = FormalSummary::from_results(
        vec![FormalResult {
            obligation_id: "OBL-FIFO:UNEMITTED".into(),
            kind: ObligationKind::Fifo,
            src_domain: "clk_a".into(),
            dst_domain: "clk_b".into(),
            sink: "pay_q".into(),
            outcome: FormalOutcome::Timeout,
            engine: "sby".into(),
            elapsed_ms: 10,
            vcd: None,
            cover_hits: 0,
            log_tail: String::new(),
            src_loc: None,
        }],
        1,
        0,
        10,
    );
    let rep = synthesize_full_report(
        &setup.summary,
        &plan,
        Some(&formal),
        Some(&dynamic),
        None,
        None,
        VerdictOptions {
            profile: RunProfile::Engineer,
            strict: false,
            report_reconvergence: false,
        },
    );
    assert_eq!(rep.verdict, Verdict::Inconclusive, "{:?}", rep.findings);
}

#[test]
fn destination_only_pulse_activity_does_not_credit_pulse_coverage() {
    use cdc_verifier::dynamic::run_dynamic;
    use cdc_verifier::eda::toolchain::resolve_binary;
    use cdc_verifier::formal::obligations::{generate_obligations, ObligationOptions};

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let sv = r#"
module dst_only_pulse (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic pulse_in,
    input  logic local_dst_in,
    output logic pulse_out
);
    logic tog_a;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) tog_a <= 1'b0;
        else if (pulse_in) tog_a <= ~tog_a;

    (* cdc_sync = "true" *) logic [1:0] sync_b;
    logic prev_b, local_dst_q;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            sync_b      <= 2'd0;
            prev_b      <= 1'b0;
            local_dst_q <= 1'b0;
        end else begin
            sync_b      <= {sync_b[0], tog_a};
            prev_b      <= sync_b[1];
            local_dst_q <= local_dst_in;
        end
    end
    assign pulse_out = (sync_b[1] ^ prev_b) | local_dst_q;
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports {rst_n pulse_in}]\n\
               set_input_delay -clock clk_b 1.0 [get_ports local_dst_in]\n\
               set_output_delay -clock clk_b 1.0 [get_ports pulse_out]\n";
    let (tmp, nl, setup, plan) = elaborate_inline_cdc_fixture("dst_only_pulse", sv, sdc);
    let pulse_obl = generate_obligations(
        &nl,
        &setup,
        &plan,
        ObligationOptions {
            pulse: true,
            ..ObligationOptions::default()
        },
    )
    .into_iter()
    .find(|o| o.kind == ObligationKind::Pulse)
    .expect("OBL-PULSE obligation");

    let tb_sv = tmp.path().join("tb_dst_only.sv");
    fs::write(
        &tb_sv,
        r#"module tb;
    logic clk_a = 1'b0, clk_b = 1'b0, rst_n = 1'b0, pulse_in = 1'b0, local_dst_in = 1'b0;
    wire  pulse_out;
    dst_only_pulse dut (
        .clk_a(clk_a), .clk_b(clk_b), .rst_n(rst_n),
        .pulse_in(pulse_in), .local_dst_in(local_dst_in), .pulse_out(pulse_out)
    );
    always #5 clk_a = ~clk_a;
    always #7 clk_b = ~clk_b;
    initial begin
        #25 rst_n = 1'b1;
        repeat (40) begin
            @(posedge clk_b);
            local_dst_in <= ~local_dst_in;
        end
        $finish;
    end
endmodule
"#,
    )
    .unwrap();
    let iverilog = resolve_binary("iverilog").expect("iverilog");
    let vvp = resolve_binary("vvp").expect("vvp");
    let sim_bin = tmp.path().join("dst_only.vvp");
    let tb_cmd = format!(
        "\"{}\" -g2012 \"$CDC_INSTRUMENTED_SV\" \"{}\" -s tb -o \"{}\" && \"{}\" \"{}\" +cdc_meta_seed=$CDC_META_SEED",
        iverilog.display(),
        tb_sv.display(),
        sim_bin.display(),
        vvp.display(),
        sim_bin.display()
    );

    let dynamic = run_dynamic(
        &nl,
        &setup,
        &plan,
        None,
        &DynamicRunOptions {
            seeds: 1,
            enable_pulse: true,
            tb_cmd: Some(tb_cmd),
            timeout_sec: 20,
            ..DynamicRunOptions::default()
        },
    );
    assert_eq!(
        dynamic.outcome,
        DynamicOutcome::Pass,
        "{}",
        dynamic.log_tail
    );
    assert!(
        !dynamic.covered_obligations.contains(&pulse_obl.id),
        "destination-only edges without a source event must not credit pulse coverage: {:?}",
        dynamic.covered_obligations
    );
}

fn elaborate_multi_target_clk_gray() -> (
    tempfile::TempDir,
    cdc_verifier::ir::netlist::Netlist,
    cdc_verifier::setup::census::SetupResult,
    cdc_verifier::model::CdcPlan,
) {
    let sv = r#"
module multi_target_clk_gray (
    input  logic       clk_a0,
    input  logic       clk_a1,
    input  logic       clk_b,
    input  logic       rst_n,
    output logic [2:0] out_q
);
    (* cdc_gray = "true" *) logic [2:0] ptr_q;
    (* cdc_sync = "true" *) logic [2:0] sync1_q, sync2_q;

    always_ff @(negedge clk_a1 or negedge rst_n) begin
        if (!rst_n) ptr_q <= 3'd0;
        else        ptr_q <= ptr_q + 3'd1;
    end

    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            sync1_q <= 3'd0;
            sync2_q <= 3'd0;
        end else begin
            sync1_q <= ptr_q;
            sync2_q <= sync1_q;
        end
    end
    assign out_q = sync2_q;
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports {clk_a0 clk_a1}]\n\
               create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports rst_n]\n\
               set_output_delay -clock clk_b 1.0 [get_ports out_q*]\n";
    elaborate_inline_cdc_fixture("multi_target_clk_gray", sv, sdc)
}

#[test]
fn multi_target_sdc_clock_rejects_domain_fallback_and_selects_source_flop_clock() {
    use cdc_verifier::formal::obligations::{
        domain_clock_probe, domain_clock_probe_for_bits, generate_obligations, ObligationOptions,
    };
    use cdc_verifier::formal::ObligationSpec;
    use cdc_verifier::model::ClockEdge;

    let (_tmp, nl, setup, plan) = elaborate_multi_target_clk_gray();
    assert_eq!(
        domain_clock_probe(&nl, &setup, "clk_a", None),
        None,
        "domain-only clock fallback must reject ambiguous multi-target SDC clocks"
    );

    let obls = generate_obligations(&nl, &setup, &plan, ObligationOptions::default());
    let gray_obl = obls
        .iter()
        .find(|o| o.kind == ObligationKind::Gray)
        .expect("OBL-GRAY obligation");
    let ObligationSpec::Gray { ref bus_bits } = gray_obl.spec else {
        panic!("expected Gray spec");
    };
    let clk_a1_bit = nl.port_by_name("clk_a1").unwrap().bits[0].0;
    let probe = domain_clock_probe_for_bits(&nl, &setup, "clk_a", bus_bits)
        .expect("driving source flop clock probe");
    assert_eq!(probe.bit_id, clk_a1_bit);
    assert_eq!(probe.edge, ClockEdge::Negedge);
}

#[test]
fn dynamic_gray_monitor_samples_source_flop_clock_on_multi_target_sdc_domain() {
    use cdc_verifier::dynamic::run_dynamic;
    use cdc_verifier::eda::toolchain::resolve_binary;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (tmp, nl, setup, plan) = elaborate_multi_target_clk_gray();
    let tb_sv = tmp.path().join("tb_multi_clk.sv");
    fs::write(
        &tb_sv,
        r#"module tb;
    logic clk_a0 = 1'b0, clk_a1 = 1'b1, clk_b = 1'b0, rst_n = 1'b0;
    wire [2:0] out_q;
    multi_target_clk_gray dut (
        .clk_a0(clk_a0), .clk_a1(clk_a1), .clk_b(clk_b), .rst_n(rst_n), .out_q(out_q)
    );
    always #5 clk_a1 = ~clk_a1;
    always #7 clk_b  = ~clk_b;
    initial begin
        $dumpfile("tb_multi_clk.vcd");
        $dumpvars(0, tb);
        #25 rst_n = 1'b1;
        repeat (32) @(negedge clk_a1);
        $finish;
    end
endmodule
"#,
    )
    .unwrap();
    let iverilog = resolve_binary("iverilog").expect("iverilog");
    let vvp = resolve_binary("vvp").expect("vvp");
    let sim_bin = tmp.path().join("multi_clk.vvp");
    let tb_cmd = format!(
        "cd \"{}\" && \"{}\" -g2012 \"$CDC_INSTRUMENTED_SV\" \"{}\" -s tb -o \"{}\" && \"{}\" \"{}\" +cdc_meta_seed=$CDC_META_SEED && cp tb_multi_clk.vcd \"$CDC_VCD_OUT\"",
        tmp.path().display(),
        iverilog.display(),
        tb_sv.display(),
        sim_bin.display(),
        vvp.display(),
        sim_bin.display()
    );
    let dynamic = run_dynamic(
        &nl,
        &setup,
        &plan,
        None,
        &DynamicRunOptions {
            seeds: 1,
            tb_cmd: Some(tb_cmd),
            timeout_sec: 20,
            ..DynamicRunOptions::default()
        },
    );
    assert_eq!(
        dynamic.outcome,
        DynamicOutcome::Fail,
        "{}",
        dynamic.log_tail
    );
    assert!(
        dynamic.violations.iter().any(|v| v.rule_code == "CDC-004"),
        "Gray monitor must sample active clk_a1 negedge instead of idle clk_a0: {:?}",
        dynamic.violations
    );
}

#[test]
fn dynamic_violation_preserves_escaped_pipe_and_percent_sink_identifier() {
    use cdc_verifier::dynamic::run_dynamic;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let sv = r#"
module escaped_pipe_percent_mcp (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    output logic [3:0] data_out
);
    logic       en_a;
    logic [3:0] pay_a;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            en_a  <= 1'b0;
            pay_a <= 4'd0;
        end else begin
            en_a  <= 1'b1;
            pay_a <= pay_a + 4'd3;
        end
    end

    (* cdc_sync = "true" *) logic en_s1, en_s2;
    logic [3:0] \dst|pay%0d_q ;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            en_s1 <= 1'b0;
            en_s2 <= 1'b0;
            \dst|pay%0d_q <= 4'd0;
        end else begin
            en_s1 <= en_a;
            en_s2 <= en_s1;
            if (en_s2) \dst|pay%0d_q <= pay_a;
        end
    end
    assign data_out = ~\dst|pay%0d_q ;
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 13.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 1.0 [get_ports rst_n]\n\
               set_output_delay -clock clk_b 1.0 [get_ports data_out*]\n";
    let (tmp, nl, setup, plan) = elaborate_inline_cdc_fixture("escaped_pipe_percent_mcp", sv, sdc);
    let dynamic = run_dynamic(
        &nl,
        &setup,
        &plan,
        None,
        &DynamicRunOptions {
            seeds: 1,
            cycles: 64,
            timeout_sec: 30,
            keep_work_dir: Some(tmp.path().join("kw")),
            ..DynamicRunOptions::default()
        },
    );
    assert_eq!(
        dynamic.outcome,
        DynamicOutcome::Fail,
        "{}",
        dynamic.log_tail
    );
    assert!(
        dynamic
            .violations
            .iter()
            .any(|v| v.rule_code == "CDC-012" && v.sink.contains("dst|pay%0d_q")),
        "expected unmangled `dst|pay%0d_q` sink, got {:?}",
        dynamic.violations
    );
}

#[test]
fn instrument_netlist_rejects_exhausted_yosys_raw_bit_id_space() {
    use cdc_verifier::dynamic::instrument::instrument_netlist;
    use cdc_verifier::ir::netlist::Netlist;
    use cdc_verifier::structural::sync_detect::StructuralOptions;
    use serde_json::json;

    let doc = json!({
        "modules": {
            "max_bit_top": {
                "attributes": { "top": "1" },
                "ports": {
                    "clk":   { "direction": "input",  "bits": [2] },
                    "rst_n": { "direction": "input",  "bits": [u32::MAX] },
                    "d_in":  { "direction": "input",  "bits": [3] },
                    "q_out": { "direction": "output", "bits": [4] }
                },
                "cells": {
                    "u_ff": {
                        "type": "$adff",
                        "parameters": {
                            "ARST_POLARITY": "0",
                            "ARST_VALUE": "0",
                            "CLK_POLARITY": "1",
                            "WIDTH": "1"
                        },
                        "attributes": {},
                        "port_directions": { "ARST": "input", "CLK": "input", "D": "input", "Q": "output" },
                        "connections": { "ARST": [u32::MAX], "CLK": [2], "D": [3], "Q": [4] }
                    }
                },
                "netnames": {}
            }
        }
    });
    let nl = Netlist::from_yosys_json_str(&doc.to_string(), "inline", Some("max_bit_top")).unwrap();
    let sdc = SdcConstraints::parse(
        "create_clock -name clk -period 10.0 [get_ports clk]\n\
         set_input_delay -clock clk 1.0 [get_ports {rst_n d_in}]\n\
         set_output_delay -clock clk 1.0 [get_ports q_out]\n",
    )
    .unwrap();
    let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
    let plan = run_structural_analysis(&nl, &setup, &StructuralOptions::default());
    let tmp = tempfile::tempdir().unwrap();
    let err = instrument_netlist(
        &nl,
        &setup,
        &plan,
        &[],
        true,
        true,
        &tmp.path().join("inst.sv"),
        None,
        15,
    )
    .expect_err("expected clean exhaustion error at u32::MAX");
    assert!(err.contains("bit ID space exhausted"), "got {err}");
}

#[test]
fn pulse_monitor_catches_second_accepted_launch_when_only_one_pulse_delivered() {
    use cdc_verifier::dynamic::run_dynamic;
    use cdc_verifier::eda::toolchain::resolve_binary;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let sv = r#"
module one_shot_pulse_drop (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic pulse_in,
    output logic pulse_out
);
    logic latched_a;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) latched_a <= 1'b0;
        else if (pulse_in) latched_a <= 1'b1;

    (* cdc_sync = "true" *) logic [1:0] sync_b;
    logic prev_b;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            sync_b <= 2'd0;
            prev_b <= 1'b0;
        end else begin
            sync_b <= {sync_b[0], latched_a};
            prev_b <= sync_b[1];
        end
    end
    assign pulse_out = sync_b[1] ^ prev_b;
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 4.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 60.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 0.5 [get_ports {rst_n pulse_in}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports pulse_out]\n";
    let (tmp, nl, setup, plan) = elaborate_inline_cdc_fixture("one_shot_pulse_drop", sv, sdc);
    let tb_sv = tmp.path().join("tb_two_launches_one_delivery.sv");
    fs::write(
        &tb_sv,
        r#"module tb;
    logic clk_a = 1'b0, clk_b = 1'b0, rst_n = 1'b0, pulse_in = 1'b0;
    wire  pulse_out;
    one_shot_pulse_drop dut (
        .clk_a(clk_a), .clk_b(clk_b), .rst_n(rst_n),
        .pulse_in(pulse_in), .pulse_out(pulse_out)
    );
    always #2  clk_a = ~clk_a;
    always #30 clk_b = ~clk_b;
    initial begin
        $dumpfile("tb_two_launches.vcd");
        $dumpvars(0, tb);
        #25 rst_n = 1'b1;
        repeat (6) @(posedge clk_b);
        @(posedge clk_a);
        pulse_in <= 1'b1;
        @(posedge clk_a);
        pulse_in <= 1'b0;
        repeat (9) @(posedge clk_a);
        pulse_in <= 1'b1;
        @(posedge clk_a);
        pulse_in <= 1'b0;
        repeat (16) @(posedge clk_b);
        $finish;
    end
endmodule
"#,
    )
    .unwrap();
    let iverilog = resolve_binary("iverilog").expect("iverilog");
    let vvp = resolve_binary("vvp").expect("vvp");
    let sim_bin = tmp.path().join("two_launches.vvp");
    let tb_cmd = format!(
        "cd \"{}\" && \"{}\" -g2012 \"$CDC_INSTRUMENTED_SV\" \"{}\" -s tb -o \"{}\" && \"{}\" \"{}\" +cdc_meta_seed=$CDC_META_SEED && cp tb_two_launches.vcd \"$CDC_VCD_OUT\"",
        tmp.path().display(),
        iverilog.display(),
        tb_sv.display(),
        sim_bin.display(),
        vvp.display(),
        sim_bin.display()
    );
    let dynamic = run_dynamic(
        &nl,
        &setup,
        &plan,
        None,
        &DynamicRunOptions {
            seeds: 1,
            enable_pulse: true,
            tb_cmd: Some(tb_cmd),
            timeout_sec: 20,
            ..DynamicRunOptions::default()
        },
    );
    assert_eq!(
        dynamic.outcome,
        DynamicOutcome::Fail,
        "{}",
        dynamic.log_tail
    );
    assert_eq!(
        dynamic.activity_hits, 1,
        "first delivered pulse should consume only one launch"
    );
    assert!(
        dynamic.violations.iter().any(|v| v.rule_code == "CDC-013"),
        "undelivered second launch must trigger CDC-013: {:?}",
        dynamic.violations
    );
}

fn elaborate_negedge_input_gray() -> (
    cdc_verifier::ir::netlist::Netlist,
    cdc_verifier::setup::census::SetupResult,
    cdc_verifier::model::CdcPlan,
) {
    use cdc_verifier::structural::sync_detect::StructuralOptions;

    let tmp = tempfile::tempdir().expect("tempdir");
    let sv_path = tmp.path().join("negedge_input_gray.sv");
    fs::write(
        &sv_path,
        r#"
module negedge_input_gray (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       d_in,
    output logic [2:0] out_q
);
    logic d_pos_q, pos_warm_q;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            d_pos_q    <= 1'b0;
            pos_warm_q <= 1'b0;
        end else begin
            d_pos_q    <= d_in;
            pos_warm_q <= 1'b1;
        end
    end

    logic [2:0] bin_q;
    (* cdc_gray = "true" *) logic [2:0] gray_q;
    wire [2:0] bin_nxt   = bin_q + {2'b00, d_in};
    wire [2:0] gray_nxt  = (bin_nxt >> 1) ^ bin_nxt;
    wire       bad_phase = pos_warm_q && (d_in != d_pos_q);

    always_ff @(negedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            bin_q  <= 3'd0;
            gray_q <= 3'd0;
        end else begin
            bin_q  <= bin_nxt;
            gray_q <= bad_phase ? (gray_q ^ 3'b111) : gray_nxt;
        end
    end

    (* cdc_sync = "true" *) logic [2:0] sync1_q, sync2_q;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            sync1_q <= 3'd0;
            sync2_q <= 3'd0;
        end else begin
            sync1_q <= gray_q;
            sync2_q <= sync1_q;
        end
    end
    assign out_q = sync2_q;
endmodule
"#,
    )
    .unwrap();
    let cfg: CdcConfig = serde_json::from_str(
        r#"{
            "schema_version": "0.1",
            "top_module": "negedge_input_gray",
            "mode": "multi_clock_cdc",
            "clocks": [
                { "port": "clk_a", "width": 1, "domain_prefix": "A", "edge": "negedge" },
                { "port": "clk_b", "width": 1, "domain_prefix": "B", "edge": "posedge" }
            ],
            "resets": [
                { "port": "rst_n", "width": 1, "active_low": true, "sync_release": false }
            ],
            "port_domain_rules": [
                { "port_prefix": "d_in", "domain_prefix": "A", "lanes": 1 },
                { "port_prefix": "out_q", "domain_prefix": "B", "lanes": 1 }
            ]
        }"#,
    )
    .unwrap();

    let (nl, ..) = load_or_elaborate(&LintRequest {
        top: Some("negedge_input_gray".into()),
        rtl_files: vec![sv_path],
        config: Some(cfg.clone()),
        ..LintRequest::default()
    })
    .unwrap();
    let setup = run_setup(&nl, Some(&cfg), None, SetupOptions::default());
    assert_eq!(setup.summary.unassigned_flops, 0);
    let plan = run_structural_analysis(&nl, &setup, &StructuralOptions::default());
    (nl, setup, plan)
}

#[test]
fn negedge_configured_input_domain_proves_formal_with_falling_edge_stimulus() {
    use cdc_verifier::formal::{run_formal, FormalRunOptions};

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (nl, setup, plan) = elaborate_negedge_input_gray();
    let formal = run_formal(
        &nl,
        &setup,
        &plan,
        &FormalRunOptions {
            timeout_sec: 20,
            max_workers: 1,
            ..FormalRunOptions::default()
        },
    );
    assert_eq!(formal.counterexamples, 0, "{:?}", formal.results);
    assert!(
        formal.results.iter().any(|r| {
            r.kind == ObligationKind::Gray
                && matches!(
                    r.outcome,
                    FormalOutcome::Proven | FormalOutcome::BoundedPass
                )
                && r.cover_hits >= 1
        }),
        "expected non-vacuous OBL-GRAY proof on negedge input domain: {:?}",
        formal.results
    );
}

#[test]
fn negedge_configured_input_domain_passes_dynamic_auto_tb_with_falling_edge_stimulus() {
    use cdc_verifier::dynamic::run_dynamic;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (nl, setup, plan) = elaborate_negedge_input_gray();
    let dynamic = run_dynamic(
        &nl,
        &setup,
        &plan,
        None,
        &DynamicRunOptions {
            seeds: 2,
            cycles: 128,
            timeout_sec: 20,
            ..DynamicRunOptions::default()
        },
    );
    assert_eq!(
        dynamic.outcome,
        DynamicOutcome::Pass,
        "negedge auto-TB failed: {:?}\n{}",
        dynamic.violations,
        dynamic.log_tail
    );
    assert!(
        dynamic.covered_obligations.contains("OBL-GRAY:1"),
        "expected non-vacuous dynamic Gray coverage: {:?}",
        dynamic.covered_obligations
    );
}

#[test]
fn payload_stability_monitor_catches_256_change_wraparound_returning_to_initial_value() {
    use cdc_verifier::dynamic::run_dynamic;
    use cdc_verifier::eda::toolchain::resolve_binary;

    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let sv = r#"
module fast_src_slow_dst_mcp (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       en_in,
    input  logic [7:0] pay_in,
    output logic [7:0] pay_out
);
    logic       en_a;
    logic [7:0] pay_a;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            en_a  <= 1'b0;
            pay_a <= 8'h5A;
        end else begin
            en_a  <= en_in;
            pay_a <= pay_in;
        end
    end

    (* cdc_sync = "true" *) logic [1:0] en_sync;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            en_sync <= 2'b00;
            pay_out <= 8'h00;
        end else begin
            en_sync <= {en_sync[0], en_a};
            if (en_sync[1]) pay_out <= pay_a;
        end
    end
endmodule
"#;
    let sdc = "create_clock -name clk_a -period 2.0 [get_ports clk_a]\n\
               create_clock -name clk_b -period 1000.0 [get_ports clk_b]\n\
               set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
               set_input_delay -clock clk_a 0.2 [get_ports {rst_n en_in pay_in*}]\n\
               set_output_delay -clock clk_b 1.0 [get_ports pay_out*]\n";
    let (tmp, nl, setup, plan) = elaborate_inline_cdc_fixture("fast_src_slow_dst_mcp", sv, sdc);
    let tb_sv = tmp.path().join("tb_wrap256.sv");
    fs::write(
        &tb_sv,
        r#"module tb;
    logic       clk_a = 1'b0, clk_b = 1'b0, rst_n = 1'b0, en_in = 1'b1;
    logic [7:0] pay_in = 8'h5A;
    wire  [7:0] pay_out;
    fast_src_slow_dst_mcp dut (
        .clk_a(clk_a), .clk_b(clk_b), .rst_n(rst_n),
        .en_in(en_in), .pay_in(pay_in), .pay_out(pay_out)
    );
    always #1 clk_a = ~clk_a;
    initial begin
        $dumpfile("tb_wrap256.vcd");
        $dumpvars(0, tb);
        #5 rst_n = 1'b1;
        // Complete source and destination monitor warmup while pay_a stays steady at 8'h5A.
        repeat (8) @(posedge clk_a);
        repeat (6) begin
            #4 clk_b = 1'b1;
            #4 clk_b = 1'b0;
        end
        // Between two slow clk_b edges, toggle pay_a on clk_a so the monitor observes
        // exactly 256 payload changes and sees pay_a == 8'h5A again on the next clk_b edge.
        repeat (256) begin
            @(negedge clk_a);
            pay_in = pay_in + 8'd1;
            @(posedge clk_a);
        end
        @(posedge clk_a);
        #4 clk_b = 1'b1;
        #4 clk_b = 1'b0;
        $finish;
    end
endmodule
"#,
    )
    .unwrap();
    let iverilog = resolve_binary("iverilog").expect("iverilog");
    let vvp = resolve_binary("vvp").expect("vvp");
    let sim_bin = tmp.path().join("wrap256.vvp");
    let tb_cmd = format!(
        "cd \"{}\" && \"{}\" -g2012 \"$CDC_INSTRUMENTED_SV\" \"{}\" -s tb -o \"{}\" && \"{}\" \"{}\" +cdc_meta_seed=$CDC_META_SEED && cp tb_wrap256.vcd \"$CDC_VCD_OUT\"",
        tmp.path().display(),
        iverilog.display(),
        tb_sv.display(),
        sim_bin.display(),
        vvp.display(),
        sim_bin.display()
    );
    let dynamic = run_dynamic(
        &nl,
        &setup,
        &plan,
        None,
        &DynamicRunOptions {
            seeds: 1,
            tb_cmd: Some(tb_cmd),
            timeout_sec: 20,
            ..DynamicRunOptions::default()
        },
    );
    assert_eq!(
        dynamic.outcome,
        DynamicOutcome::Fail,
        "256-change payload wraparound returning to initial value must fail: {}",
        dynamic.log_tail
    );
    assert!(
        dynamic.violations.iter().any(|v| v.rule_code == "CDC-012"),
        "expected CDC-012 payload-stability violation: {:?}",
        dynamic.violations
    );
}

fn instrument_and_reelaborate_fixture(top: &str) -> cdc_verifier::ir::netlist::Netlist {
    use cdc_verifier::dynamic::instrument::instrument_netlist;
    use cdc_verifier::ir::netlist::Netlist;
    use cdc_verifier::structural::sync_detect::StructuralOptions;

    let fix_dir = repo_root().join("tests/fixtures").join(top);
    let nl = Netlist::from_yosys_json_file(&fix_dir.join("netlist.json"), Some(top)).unwrap();
    let sdc = SdcConstraints::parse(&fs::read_to_string(fix_dir.join("constraints.sdc")).unwrap())
        .unwrap();
    let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
    let plan = run_structural_analysis(&nl, &setup, &StructuralOptions::default());
    let tmp = tempfile::tempdir().unwrap();
    let inst_sv = tmp.path().join("inst.sv");
    let stats =
        instrument_netlist(&nl, &setup, &plan, &[], true, true, &inst_sv, None, 20).unwrap();
    assert_eq!(stats.jitter_chains, 1);

    let raw_sv = fs::read_to_string(&inst_sv).unwrap();
    let dut_start = raw_sv
        .find("module __cdc_rst_ok")
        .or_else(|| raw_sv.find(&format!("module {top}")))
        .expect("instrumented DUT section");
    let bb_sv = tmp.path().join("inst_bb.sv");
    fs::write(
        &bb_sv,
        format!(
            "{}\n\
             (* blackbox *) module __cdc_sync_jitter #(parameter [31:0] SALT = 0, parameter integer CLK_POL = 1) (\
               input dst_clk, rst_ok, d_in, output d_out\
             ); endmodule\n\
             (* blackbox *) module __cdc_inst_sentinel(input rst_ok); endmodule\n",
            &raw_sv[dut_start..]
        ),
    )
    .unwrap();
    let (inst_nl, _, _, _) = load_or_elaborate(&LintRequest {
        top: Some(top.into()),
        rtl_files: vec![bb_sv],
        ..LintRequest::default()
    })
    .unwrap();
    inst_nl
}

fn flop_d_by_q(
    nl: &cdc_verifier::ir::netlist::Netlist,
    q: cdc_verifier::ir::netlist::BitId,
) -> cdc_verifier::ir::netlist::BitId {
    nl.cells
        .iter()
        .find(|c| c.kind.is_flop() && c.output_bits("Q") == Some(&[q]))
        .expect("flop by Q")
        .input_bits("D")
        .unwrap()[0]
}

#[test]
fn instrument_netlist_rewires_stage1_d_after_two_buffers_without_touching_buffer_fanout() {
    let _guard = DYNAMIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let inst_nl = instrument_and_reelaborate_fixture("two_buf_sync");
    let jit = inst_nl
        .cells
        .iter()
        .find(|c| c.type_name == "__cdc_sync_jitter")
        .expect("__cdc_sync_jitter instance");
    let jit_in = jit.input_bits("d_in").unwrap()[0];
    let jit_out = jit.output_bits("d_out").unwrap()[0];
    let sib_d_bit = flop_d_by_q(&inst_nl, inst_nl.port_by_name("sib_o").unwrap().bits[0]);
    let s1_q_bit = flop_d_by_q(&inst_nl, inst_nl.port_by_name("q_out").unwrap().bits[0]);
    let s1_d_bit = flop_d_by_q(&inst_nl, s1_q_bit);
    assert_eq!(s1_d_bit, jit_out, "stage-1 D pin must receive jitter");
    assert_eq!(
        sib_d_bit, jit_in,
        "sibling buffer fanout must stay unjittered"
    );
}
