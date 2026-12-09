//! CLI behavior, formal equivalence-class soundness, and corpus tooling integration tests.

use assert_cmd::Command;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

fn cdc_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn lint_benchmark_stage_report(
    cfg_rel: &str,
    fl_rel: &str,
    nl_out: &Path,
    sr_out: &Path,
    expect_code: i32,
) -> Value {
    let root = cdc_root();
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    Command::new(&bin_path)
        .args([
            "lint",
            "--profile",
            "benchmark",
            "--defer-reconvergence",
            "--config",
            root.join(cfg_rel).to_str().unwrap(),
            "-F",
            root.join(fl_rel).to_str().unwrap(),
            "--keep-json",
            nl_out.to_str().unwrap(),
            "--emit-stage-report",
            sr_out.to_str().unwrap(),
        ])
        .assert()
        .code(expect_code);
    serde_json::from_str(&fs::read_to_string(sr_out).unwrap()).unwrap()
}

#[test]
fn emit_stage_report_passing_router() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let pass_sr = tmp.path().join("pass_cdc.json");
    let router_nl = tmp.path().join("router_nl.json");
    let pass_doc = lint_benchmark_stage_report(
        "corpus/projects/p_router_golden/gals_async_vc_router_5p.cdc.json",
        "corpus/projects/p_router_golden/rtl/filelist.f",
        &router_nl,
        &pass_sr,
        0,
    );
    assert_eq!(pass_doc["stage"], "cdc");
    assert_eq!(pass_doc["status"], "pass");
    assert_eq!(pass_doc["points"][0]["id"], "CDC-XRAY");
    assert_eq!(pass_doc["points"][0]["feature"], "SYN-002");
    assert_eq!(pass_doc["points"][0]["result"], "pass");
    assert_eq!(pass_doc["metrics"]["assigned_flops"], 585);
}

#[test]
fn emit_stage_report_failing_crossbar_mutant() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let fail_sr = tmp.path().join("fail_cdc.json");
    let xbar_mut_nl = tmp.path().join("xbar_mut_nl.json");
    let fail_doc = lint_benchmark_stage_report(
        "corpus/projects/p_xbar_golden/axi4l_async_xbar_4x4.cdc.json",
        "corpus/projects/p_xbar_cdc_single_stage_sync/rtl/filelist.f",
        &xbar_mut_nl,
        &fail_sr,
        1,
    );
    assert_eq!(fail_doc["status"], "fail");
    let detail = fail_doc["points"][0]["detail"].as_str().unwrap();
    assert!(
        detail.contains("CDC-002"),
        "expected CDC-002 in detail: {detail}"
    );
    assert!(
        detail.contains('@'),
        "expected @ src_loc in detail: {detail}"
    );
}

#[test]
fn emit_stage_report_missing_netlist_error() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let err_sr = tmp.path().join("err_cdc.json");
    Command::new(&bin_path)
        .args([
            "analyze",
            "--netlist",
            tmp.path().join("missing.json").to_str().unwrap(),
            "--emit-stage-report",
            err_sr.to_str().unwrap(),
        ])
        .assert()
        .code(2);
    let err_doc: Value = serde_json::from_str(&fs::read_to_string(&err_sr).unwrap()).unwrap();
    assert_eq!(err_doc["status"], "error");
    assert_eq!(err_doc["points"].as_array().unwrap().len(), 0);
}

const ASYM_GRAY_SDC: &str = "create_clock -name clk_a -period 10 [get_ports clk_a]\n\
                             create_clock -name clk_b -period 14 [get_ports clk_b]\n\
                             set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
                             set_input_delay 1 -clock clk_a [get_ports {en rst_n}]\n";

const ASYM_GRAY_BUGGY_SV: &str = r#"
module asym_gray (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       en,
    output logic [5:0] out_q
);
    genvar g;
    generate
        for (g = 0; g < 2; g = g + 1) begin : gen_ch
            logic [2:0] bin_q;
            (* cdc_gray = "true" *) logic [2:0] ptr_q;
            (* keep = "true" *) logic [2:0] s1_q, s2_q;
            wire ch_en = (g == 0) ? 1'b0 : en;
            wire [2:0] bin_nxt = bin_q + {2'b00, ch_en};
            wire [2:0] ptr_nxt = (g == 0) ? ((bin_nxt >> 1) ^ bin_nxt) : bin_nxt;
            always_ff @(posedge clk_a or negedge rst_n) begin
                if (!rst_n) begin bin_q <= 3'd0; ptr_q <= 3'd0; end
                else        begin bin_q <= bin_nxt; ptr_q <= ptr_nxt; end
            end
            always_ff @(posedge clk_b or negedge rst_n) begin
                if (!rst_n) begin s1_q <= 3'd0; s2_q <= 3'd0; end
                else        begin s1_q <= ptr_q; s2_q <= s1_q; end
            end
            assign out_q[g*3 +: 3] = s2_q;
        end
    endgenerate
endmodule
"#;

const ASYM_GRAY_DELAYED_BUG_SV: &str = r#"
module asym_gray (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       en,
    output logic [5:0] out_q
);
    genvar g;
    generate
        for (g = 0; g < 2; g = g + 1) begin : gen_ch
            logic [4:0] wait_q;
            logic [2:0] bin_q;
            (* cdc_gray = "true" *) logic [2:0] ptr_q;
            (* keep = "true" *) logic [2:0] s1_q, s2_q;
            wire [2:0] bin_nxt = bin_q + {2'b00, en};
            always_ff @(posedge clk_a or negedge rst_n) begin
                if (!rst_n) begin
                    wait_q <= 5'd0; bin_q <= 3'd0; ptr_q <= 3'd0;
                end else if (g == 0) begin
                    if (en) wait_q <= wait_q + 5'd1;
                    if (wait_q == 5'd20) ptr_q <= 3'b111;
                end else begin
                    bin_q <= bin_nxt;
                    ptr_q <= (bin_nxt >> 1) ^ bin_nxt;
                end
            end
            always_ff @(posedge clk_b or negedge rst_n) begin
                if (!rst_n) begin s1_q <= 3'd0; s2_q <= 3'd0; end
                else        begin s1_q <= ptr_q; s2_q <= s1_q; end
            end
            assign out_q[g*3 +: 3] = s2_q;
        end
    endgenerate
endmodule
"#;

fn run_asym_gray_prove(
    work_dir: &Path,
    tag: &str,
    sv_src: &str,
    keep_work: Option<&Path>,
    expect_code: i32,
) -> Value {
    let sdc_path = work_dir.join("design.sdc");
    if !sdc_path.exists() {
        fs::write(&sdc_path, ASYM_GRAY_SDC).unwrap();
    }
    let sv_path = work_dir.join(format!("{tag}.sv"));
    let json_path = work_dir.join(format!("{tag}.json"));
    fs::write(&sv_path, sv_src).unwrap();
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin("cdc-verify"));
    cmd.args([
        "prove",
        "--profile",
        "benchmark",
        "--top",
        "asym_gray",
        "--sdc",
        sdc_path.to_str().unwrap(),
        "--jobs",
        "2",
        "--json",
        json_path.to_str().unwrap(),
    ]);
    if let Some(kw) = keep_work {
        cmd.args(["--keep-work", kw.to_str().unwrap()]);
    }
    cmd.arg(sv_path.to_str().unwrap())
        .assert()
        .code(expect_code);
    serde_json::from_str(&fs::read_to_string(&json_path).unwrap()).unwrap()
}

#[test]
fn quiescent_gray_pdr_catches_binary_peer_defect() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bdoc = run_asym_gray_prove(tmp.path(), "asym_buggy", ASYM_GRAY_BUGGY_SV, None, 1);
    assert_eq!(bdoc["formal"]["counterexamples"], 1);
    let bres = bdoc["formal"]["results"].as_array().unwrap();
    assert_eq!(bres.len(), 2);
    assert!(bres.iter().all(|r| r["kind"] == "gray"));
    assert_eq!(
        bres.iter()
            .filter(|r| r["outcome"] == "counterexample")
            .count(),
        1
    );
}

#[test]
fn quiescent_gray_pdr_proves_clean_on_quiescent_and_active_peers() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let clean_sv = ASYM_GRAY_BUGGY_SV.replace(
        "(g == 0) ? ((bin_nxt >> 1) ^ bin_nxt) : bin_nxt",
        "(bin_nxt >> 1) ^ bin_nxt",
    );
    let cdoc = run_asym_gray_prove(tmp.path(), "asym_clean", &clean_sv, None, 0);
    assert_eq!(cdoc["formal"]["unknown"], 0);
    assert_eq!(cdoc["formal"]["counterexamples"], 0);
    let cres = cdoc["formal"]["results"].as_array().unwrap();
    assert_eq!(cres.len(), 2);
    assert_eq!(cres[0]["kind"], "gray");
    assert_eq!(cres[0]["outcome"], "proven");
    assert_eq!(cres[0]["cover_hits"], 0);
    assert!(cres[0]["engine"]
        .as_str()
        .unwrap()
        .contains("abc/pdr(quiescent-gray)"));
    assert_eq!(cres[1]["kind"], "gray");
    assert!(matches!(
        cres[1]["outcome"].as_str(),
        Some("bounded_pass" | "proven")
    ));
    assert!(cres[1]["cover_hits"].as_u64().unwrap() >= 1);
}

#[test]
fn quiescent_gray_pdr_refreshes_reused_keep_work_directory() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let kw_reuse = tmp.path().join("kw_pdr_reuse");
    let clean_sv = ASYM_GRAY_BUGGY_SV.replace(
        "(g == 0) ? ((bin_nxt >> 1) ^ bin_nxt) : bin_nxt",
        "(bin_nxt >> 1) ^ bin_nxt",
    );
    let _ = run_asym_gray_prove(tmp.path(), "asym_clean", &clean_sv, Some(&kw_reuse), 0);
    let dbdoc = run_asym_gray_prove(
        tmp.path(),
        "asym_delayed_bug",
        ASYM_GRAY_DELAYED_BUG_SV,
        Some(&kw_reuse),
        1,
    );
    assert!(
        dbdoc["formal"]["counterexamples"].as_u64().unwrap() >= 1
            || dbdoc["formal"]["unknown"].as_u64().unwrap() >= 1,
        "reused --keep-work must not pass delayed multi-bit jump via stale PDR artifacts: {dbdoc}"
    );
}

#[test]
fn mixed_gray_and_reconvergence_obligations_detect_reconv_skew() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let sdc_path = tmp.path().join("design.sdc");
    fs::write(&sdc_path, ASYM_GRAY_SDC).unwrap();

    let mixed_sv = r#"
module mixed_gray_reconv #(parameter bit GRAY_ACTIVE = 1'b1) (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       en,
    output logic [2:0] gray_out,
    output logic       reconv_bad
);
    logic [2:0] bin_q;
    (* cdc_gray = "true" *) logic [2:0] ptr_q;
    (* keep = "true" *) logic [2:0] gs1_q, gs2_q;
    wire g_en = GRAY_ACTIVE ? en : 1'b0;
    wire [2:0] bin_nxt = bin_q + {2'b00, g_en};
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin bin_q <= 3'd0; ptr_q <= 3'd0; end
        else        begin bin_q <= bin_nxt; ptr_q <= (bin_nxt >> 1) ^ bin_nxt; end
    end
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin gs1_q <= 3'd0; gs2_q <= 3'd0; end
        else        begin gs1_q <= ptr_q; gs2_q <= gs1_q; end
    end
    assign gray_out = gs2_q;

    logic tog_q;
    (* keep = "true" *) logic rs1_a, rs2_a, rs1_b, rs2_b;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) tog_q <= 1'b0;
        else if (en) tog_q <= ~tog_q;
    end
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            rs1_a <= 1'b0; rs2_a <= 1'b0; rs1_b <= 1'b0; rs2_b <= 1'b0; reconv_bad <= 1'b0;
        end else begin
            rs1_a <= tog_q; rs2_a <= rs1_a;
            rs1_b <= tog_q; rs2_b <= rs1_b;
            reconv_bad <= rs2_a ^ rs2_b;
        end
    end
endmodule
"#;
    let mixed_p = tmp.path().join("mixed.sv");
    fs::write(&mixed_p, mixed_sv).unwrap();
    for param in ["GRAY_ACTIVE=1", "GRAY_ACTIVE=0"] {
        let out_j = tmp.path().join(format!("mixed_{param}.json"));
        Command::new(&bin_path)
            .args([
                "prove",
                "--profile",
                "benchmark",
                "--top",
                "mixed_gray_reconv",
                "--param",
                param,
                "--sdc",
                sdc_path.to_str().unwrap(),
                "--jobs",
                "2",
                "--json",
                out_j.to_str().unwrap(),
                mixed_p.to_str().unwrap(),
            ])
            .assert()
            .code(1);
        let mdoc: Value = serde_json::from_str(&fs::read_to_string(&out_j).unwrap()).unwrap();
        let results = mdoc["formal"]["results"]
            .as_array()
            .expect("formal.results");
        assert!(
            results
                .iter()
                .any(|r| r["kind"] == "reconvergence" && r["outcome"] == "counterexample"),
            "expected OBL-RECONV counterexample for {param}: {mdoc}"
        );
        assert!(
            results
                .iter()
                .all(|r| r["kind"] != "gray" || r["outcome"] != "counterexample"),
            "clean Gray bus must not fail with counterexample for {param}: {mdoc}"
        );
    }
}

const SPOOFED_GRAY_CFG_JSON: &str = r#"{
  "schema_version": "0.1",
  "top_module": "asym_gray",
  "mode": "multi_clock_cdc",
  "clocks": [
    {"port": "clk_a", "width": 1, "domain_prefix": "A", "edge": "posedge"},
    {"port": "clk_b", "width": 1, "domain_prefix": "B", "edge": "posedge"}
  ],
  "resets": [
    {"port": "rst_n", "width": 1, "domain_prefix": "A", "active_low": true, "sync_release": true}
  ],
  "port_domain_rules": [
    {"port_prefix": "en", "domain_prefix": "A", "lanes": 1},
    {"port_prefix": "out_", "domain_prefix": "B", "lanes": 1}
  ]
}"#;

#[test]
fn spoofed_cdc_gray_attribute_defers_under_benchmark_structural_lint() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let buggy_sv_p = tmp.path().join("asym_buggy.sv");
    fs::write(&buggy_sv_p, ASYM_GRAY_BUGGY_SV).unwrap();
    let spoof_cfg = tmp.path().join("spoof.cdc.json");
    fs::write(&spoof_cfg, SPOOFED_GRAY_CFG_JSON).unwrap();
    let rep_out = tmp.path().join("rep.json");
    let stage_out = tmp.path().join("stage.json");

    Command::new(&bin_path)
        .args([
            "lint",
            "--profile",
            "benchmark",
            "--defer-reconvergence",
            "--config",
            spoof_cfg.to_str().unwrap(),
            "--format",
            "json",
            "-o",
            rep_out.to_str().unwrap(),
            "--emit-stage-report",
            stage_out.to_str().unwrap(),
            buggy_sv_p.to_str().unwrap(),
        ])
        .assert()
        .success();
    let rep_doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&rep_out).unwrap()).unwrap();
    assert_eq!(rep_doc["metrics"]["gray_buses_deferred"], 1, "{rep_doc}");
    assert!(
        rep_doc["reason"]
            .as_str()
            .is_some_and(|r| r.contains("attr-only gray buses=1")),
        "{rep_doc}"
    );
    let stage_doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&stage_out).unwrap()).unwrap();
    assert!(
        stage_doc["points"][0]["detail"]
            .as_str()
            .is_some_and(|m| m.contains("1 attr-only Gray bus(es) deferred to formal")),
        "{stage_doc}"
    );
}

#[test]
fn spoofed_cdc_gray_attribute_caught_by_benchmark_formal_prove() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let buggy_sv_p = tmp.path().join("asym_buggy.sv");
    fs::write(&buggy_sv_p, ASYM_GRAY_BUGGY_SV).unwrap();
    let spoof_nl = tmp.path().join("spoof_nl.json");
    let spoof_cfg = tmp.path().join("spoof.cdc.json");
    fs::write(&spoof_cfg, SPOOFED_GRAY_CFG_JSON).unwrap();
    let prove_out = tmp.path().join("prove.json");

    Command::new(&bin_path)
        .args([
            "lint",
            "--profile",
            "benchmark",
            "--defer-reconvergence",
            "--config",
            spoof_cfg.to_str().unwrap(),
            "--keep-json",
            spoof_nl.to_str().unwrap(),
            buggy_sv_p.to_str().unwrap(),
        ])
        .assert()
        .success();

    Command::new(&bin_path)
        .args([
            "prove",
            "--profile",
            "benchmark",
            "--config",
            spoof_cfg.to_str().unwrap(),
            "--netlist",
            spoof_nl.to_str().unwrap(),
            "--obligation",
            "OBL-GRAY",
            "--jobs",
            "2",
            "--json",
            prove_out.to_str().unwrap(),
        ])
        .assert()
        .code(1);

    let pdoc: Value = serde_json::from_str(&fs::read_to_string(&prove_out).unwrap()).unwrap();
    assert!(
        pdoc["formal"]["counterexamples"].as_u64().unwrap_or(0) >= 1,
        "expected formal OBL-GRAY counterexample on spoofed cdc_gray attribute: {pdoc}"
    );
}

#[test]
fn cutpoint_refinement_isolates_hop4_reconvergence_peer_defect() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let sdc_path = tmp.path().join("design.sdc");
    fs::write(&sdc_path, ASYM_GRAY_SDC).unwrap();

    let hop4_sv = r#"
module same_cut_hop4_bug (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       en,
    output logic [1:0] bad_out
);
    genvar g;
    generate
        for (g = 0; g < 2; g = g + 1) begin : gen_ch
            logic [1:0] bin_q, src4_q, src3_q, p2_q, p1_q, lane_q;
            (* keep = "true" *) logic s1_a, s2_a, s1_b, s2_b;
            logic reconv_q;
            wire [1:0] bin_nxt = bin_q + {1'b0, en};
            wire [1:0] next_src4 = (g == 0)
                ? ((bin_nxt >> 1) ^ bin_nxt)
                : (en ? ~src4_q : src4_q);
            always_ff @(posedge clk_a or negedge rst_n) begin
                if (!rst_n) begin
                    bin_q <= 2'd0; src4_q <= 2'd0; src3_q <= 2'd0; p2_q <= 2'd0; p1_q <= 2'd0; lane_q <= 2'd0;
                end else begin
                    bin_q  <= bin_nxt;
                    src4_q <= next_src4;
                    src3_q <= src4_q;
                    p2_q   <= src3_q;
                    p1_q   <= p2_q;
                    lane_q <= p1_q;
                end
            end
            always_ff @(posedge clk_b or negedge rst_n) begin
                if (!rst_n) begin
                    s1_a <= 1'b0; s2_a <= 1'b0; s1_b <= 1'b0; s2_b <= 1'b0; reconv_q <= 1'b0;
                end else begin
                    s1_a <= lane_q[0]; s2_a <= s1_a;
                    s1_b <= lane_q[1]; s2_b <= s1_b;
                    reconv_q <= s2_a ^ s2_b;
                end
            end
            assign bad_out[g] = reconv_q;
        end
    endgenerate
endmodule
"#;
    let hop4_p = tmp.path().join("same_cut_hop4_bug.sv");
    let hop4_j = tmp.path().join("same_cut_hop4_bug.json");
    fs::write(&hop4_p, hop4_sv).unwrap();
    Command::new(&bin_path)
        .args([
            "prove",
            "--profile",
            "benchmark",
            "--top",
            "same_cut_hop4_bug",
            "--sdc",
            sdc_path.to_str().unwrap(),
            "--jobs",
            "2",
            "--json",
            hop4_j.to_str().unwrap(),
            hop4_p.to_str().unwrap(),
        ])
        .assert()
        .code(1);
    let hdoc: Value = serde_json::from_str(&fs::read_to_string(&hop4_j).unwrap()).unwrap();
    assert_eq!(hdoc["formal"]["equiv_classes"], 1);
    assert_eq!(hdoc["formal"]["obligations"], 2);
    assert_eq!(hdoc["formal"]["counterexamples"], 1);
    let hres = hdoc["formal"]["results"].as_array().unwrap();
    assert_eq!(hres[0]["kind"], "reconvergence");
    assert_eq!(hres[0]["outcome"], "bounded_pass");
    assert!(hres[0]["cover_hits"].as_u64().unwrap() >= 1);
    assert_eq!(hres[1]["kind"], "reconvergence");
    assert_eq!(hres[1]["outcome"], "counterexample");
}

#[test]
fn wire_init_distinguishes_isomorphism_and_persists_default_witness_vcd() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let sdc_path = tmp.path().join("design.sdc");
    fs::write(&sdc_path, ASYM_GRAY_SDC).unwrap();

    let init_sv = r#"
module init_collision_gray (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       en,
    output logic [5:0] out_q
);
    genvar g;
    generate
        for (g = 0; g < 2; g = g + 1) begin : gen_ch
            reg bad_mode = (g == 1);
            logic [2:0] bin_q;
            (* cdc_gray = "true" *) logic [2:0] ptr_q;
            (* keep = "true" *) logic [2:0] s1_q, s2_q;
            wire [2:0] bin_nxt = bin_q + {2'b00, en};
            always_ff @(posedge clk_a) begin
                bad_mode <= bad_mode;
            end
            always_ff @(posedge clk_a or negedge rst_n) begin
                if (!rst_n) begin bin_q <= 3'd0; ptr_q <= 3'd0; end
                else begin
                    bin_q <= bin_nxt;
                    ptr_q <= bad_mode ? bin_nxt : ((bin_nxt >> 1) ^ bin_nxt);
                end
            end
            always_ff @(posedge clk_b or negedge rst_n) begin
                if (!rst_n) begin s1_q <= 3'd0; s2_q <= 3'd0; end
                else        begin s1_q <= ptr_q; s2_q <= s1_q; end
            end
            assign out_q[g*3 +: 3] = s2_q;
        end
    endgenerate
endmodule
"#;
    let init_p = tmp.path().join("init_collision_gray.sv");
    let init_j = tmp.path().join("init_collision_gray.json");
    fs::write(&init_p, init_sv).unwrap();
    Command::new(&bin_path)
        .args([
            "prove",
            "--profile",
            "benchmark",
            "--top",
            "init_collision_gray",
            "--sdc",
            sdc_path.to_str().unwrap(),
            "--jobs",
            "2",
            "--json",
            init_j.to_str().unwrap(),
            init_p.to_str().unwrap(),
        ])
        .assert()
        .code(1);
    let idoc: Value = serde_json::from_str(&fs::read_to_string(&init_j).unwrap()).unwrap();
    assert_eq!(idoc["formal"]["counterexamples"], 1);
    let ires = idoc["formal"]["results"].as_array().unwrap();
    let icex = ires
        .iter()
        .find(|r| r["outcome"] == "counterexample")
        .expect("init-state cex");
    let persisted_vcd = PathBuf::from(icex["vcd"].as_str().expect("vcd path present"));
    assert!(
        persisted_vcd.is_file(),
        "default witness VCD must survive after `prove` returns: {}",
        persisted_vcd.display()
    );
}

#[test]
fn dormant_fifo_peer_with_unreached_full_cone_cover_is_reported_unknown() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let sdc_path = tmp.path().join("design.sdc");
    fs::write(&sdc_path, ASYM_GRAY_SDC).unwrap();

    let dormant_fifo_sv = r#"
module dormant_sibling_fifo (
    input  logic        clk_a,
    input  logic        clk_b,
    input  logic        rst_n,
    input  logic        en,
    output logic [15:0] rd_out
);
    genvar g;
    generate
        for (g = 0; g < 2; g = g + 1) begin : gen_ch
            logic ext_push_q;
            always_ff @(posedge clk_a or negedge rst_n) begin
                if (!rst_n) ext_push_q <= 1'b0;
                else        ext_push_q <= (g == 0) ? en : 1'b0;
            end
            logic [2:0] wbin_q, wgray_q, rbin_q, rgray_q;
            (* keep = "true" *) logic [2:0] rsync1_q, rsync2_q, wsync1_q, wsync2_q;
            logic [7:0] mem_q [0:3];
            logic [7:0] rdata_q;
            wire full  = (wgray_q == {~rsync2_q[2:1], rsync2_q[0]});
            wire empty = (rgray_q == wsync2_q);
            wire push  = ext_push_q && !full;
            wire pop   = en && !empty;
            wire [2:0] wbin_n = wbin_q + {2'b00, push};
            wire [2:0] rbin_n = rbin_q + {2'b00, pop};
            always_ff @(posedge clk_a or negedge rst_n) begin
                if (!rst_n) begin
                    wbin_q <= 3'd0; wgray_q <= 3'd0; rsync1_q <= 3'd0; rsync2_q <= 3'd0;
                end else begin
                    wbin_q <= wbin_n; wgray_q <= (wbin_n >> 1) ^ wbin_n;
                    rsync1_q <= rgray_q; rsync2_q <= rsync1_q;
                end
            end
            always_ff @(posedge clk_a) begin
                if (push) mem_q[wbin_q[1:0]] <= {5'd0, wbin_q};
            end
            always_ff @(posedge clk_b or negedge rst_n) begin
                if (!rst_n) begin
                    rbin_q <= 3'd0; rgray_q <= 3'd0; wsync1_q <= 3'd0; wsync2_q <= 3'd0; rdata_q <= 8'd0;
                end else begin
                    rbin_q <= rbin_n; rgray_q <= (rbin_n >> 1) ^ rbin_n;
                    wsync1_q <= wgray_q; wsync2_q <= wsync1_q;
                    if (pop) rdata_q <= mem_q[rbin_q[1:0]];
                end
            end
            assign rd_out[g*8 +: 8] = rdata_q;
        end
    endgenerate
endmodule
"#;
    let df_p = tmp.path().join("dormant_sibling_fifo.sv");
    let df_j = tmp.path().join("dormant_sibling_fifo.json");
    fs::write(&df_p, dormant_fifo_sv).unwrap();
    Command::new(&bin_path)
        .args([
            "prove",
            "--profile",
            "benchmark",
            "--top",
            "dormant_sibling_fifo",
            "--obligation",
            "OBL-FIFO",
            "--sdc",
            sdc_path.to_str().unwrap(),
            "--jobs",
            "2",
            "--json",
            df_j.to_str().unwrap(),
            df_p.to_str().unwrap(),
        ])
        .assert()
        .code(1);
    let dfdoc: Value = serde_json::from_str(&fs::read_to_string(&df_j).unwrap()).unwrap();
    assert_eq!(dfdoc["formal"]["equiv_classes"], 1);
    assert_eq!(dfdoc["formal"]["bounded_pass"], 1);
    assert_eq!(dfdoc["formal"]["unknown"], 1);
}

fn elaborate_icells_fixture(fixture_rel: &str, top: &str) -> cdc_verifier::ir::netlist::Netlist {
    use cdc_verifier::eda::runner::run_command;
    use cdc_verifier::eda::toolchain::resolve_binary;
    use cdc_verifier::ir::netlist::Netlist;
    use std::time::Duration;

    let tmp = tempfile::tempdir().expect("tempdir");
    let sv_path = cdc_root().join(fixture_rel).join("dut.sv");
    let json_path = tmp.path().join("netlist.json");
    let yosys = resolve_binary("yosys").expect("yosys installed");
    let script = format!(
        "read_verilog -sv -icells \"{}\"; hierarchy -check -top {top}; proc; opt_clean; write_json \"{}\"",
        sv_path.display(),
        json_path.display()
    );
    let args = vec!["-q".to_string(), "-p".to_string(), script];
    let res = run_command(
        &yosys.display().to_string(),
        &args,
        Some(tmp.path()),
        Duration::from_secs(30),
    )
    .expect("invoke yosys -icells");
    assert!(
        !res.timed_out && res.exit_code == 0,
        "yosys -icells failed (timed_out={}, rc={}): {}",
        res.timed_out,
        res.exit_code,
        res.stderr
    );
    Netlist::from_yosys_json_file(&json_path, Some(top)).expect("parse icells netlist")
}

#[test]
fn gate_level_dffe_cutpoint_distinguishes_hop3_enable_cones() {
    use cdc_verifier::formal::{run_formal, FormalRunOptions};
    use cdc_verifier::model::RunProfile;
    use cdc_verifier::setup::census::{run_setup, SetupOptions};
    use cdc_verifier::setup::sdc::SdcConstraints;
    use cdc_verifier::structural::classifier::run_structural_analysis;
    use cdc_verifier::structural::sync_detect::StructuralOptions;

    let fix_rel = "tests/fixtures/gate_dffe_hop3";
    let nl = elaborate_icells_fixture(fix_rel, "gate_dffe_hop3");
    let sdc = SdcConstraints::load(&cdc_root().join(fix_rel).join("design.sdc")).unwrap();
    let setup = run_setup(
        &nl,
        None,
        Some(&sdc),
        SetupOptions {
            profile: RunProfile::Benchmark,
            ..SetupOptions::default()
        },
    );
    let plan = run_structural_analysis(&nl, &setup, &StructuralOptions::default());
    let formal = run_formal(
        &nl,
        &setup,
        &plan,
        &FormalRunOptions {
            max_workers: 2,
            ..FormalRunOptions::default()
        },
    );
    assert_eq!(formal.equiv_classes, 2, "{:?}", formal.results);
    assert_eq!(formal.bounded_pass, 1, "{:?}", formal.results);
    assert_eq!(formal.counterexamples, 1, "{:?}", formal.results);
}

#[test]
fn max_depth_member_selected_as_equiv_class_representative() {
    use cdc_verifier::formal::{
        equiv_groups::build_equiv_plan, FormalObligation, ObligationKind, ObligationSpec,
    };

    let mk_obl = |idx: usize, depth: usize| FormalObligation {
        id: format!("OBL-GRAY:{idx}"),
        kind: ObligationKind::Gray,
        src_domain: "A".into(),
        dst_domain: "B".into(),
        sink: format!("s{idx}"),
        spec: ObligationSpec::Gray {
            bus_bits: vec![4, 5],
        },
        equiv_key: "K_CUT".into(),
        full_equiv_key: "K_FULL".into(),
        depth_hint: depth,
        src_loc: None,
    };
    let plan = build_equiv_plan(&[mk_obl(1, 12), mk_obl(2, 18), mk_obl(3, 28), mk_obl(4, 28)]);
    assert_eq!(plan.representative_indices.len(), 1);
    let rep = plan.representative_indices[0];
    assert!(rep == 2 || rep == 3);
    assert!(plan.member_rep.iter().all(|&r| r == rep));
    assert!(plan.full_member_rep.iter().all(|&r| r == rep));
}

fn copy_rbcdc_fixture(root: &Path, dst_root: &Path, name: &str) -> (PathBuf, Value) {
    let dst = dst_root.join("rbcdc").join(name);
    fs::create_dir_all(&dst).unwrap();
    let src = root.join("corpus/external/rbcdc").join(name);
    for ext in ["sv", "sdc"] {
        let fname = format!("{name}.{ext}");
        fs::copy(src.join(&fname), dst.join(&fname)).unwrap();
    }
    let doc: Value =
        serde_json::from_str(&fs::read_to_string(src.join("case.json")).unwrap()).unwrap();
    (dst, doc)
}

fn run_cross_oracle(args: &[&str]) -> std::process::Output {
    let script = cdc_root().join("corpus/tools/cross_oracle.py");
    StdCommand::new("python3")
        .arg("-B")
        .arg(&script)
        .args(args)
        .output()
        .expect("invoke cross_oracle.py")
}

fn write_exec_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn cross_oracle_upstream_rule_map_match() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let ok_md = tmp.path().join("ok.md");
    let ok_out = run_cross_oracle(&[
        "--mode",
        "upstream",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--filter",
        "rbcdc.bad_port_no_sync",
        "--out",
        ok_md.to_str().unwrap(),
    ]);
    assert_eq!(
        ok_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let ok_text = fs::read_to_string(&ok_md).unwrap();
    assert!(
        ok_text.contains("| `rbcdc` | 0 | 1 | 1 | 0 | 0 | 0 |"),
        "{ok_text}"
    );
}

#[test]
fn cross_oracle_upstream_rule_map_mismatch_writes_report_and_exits_one() {
    let root = cdc_root();
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let mut bad_map: Value =
        serde_json::from_str(&fs::read_to_string(root.join("corpus/rule_map.json")).unwrap())
            .unwrap();
    bad_map["rtl-buddy-cdc"]["CDC-001"]["ours"] = Value::String("CDC-009".into());
    let bad_map_p = tmp.path().join("bad_rule_map.json");
    fs::write(&bad_map_p, serde_json::to_vec(&bad_map).unwrap()).unwrap();
    let bad_md = tmp.path().join("bad_map.md");
    let bad_out = run_cross_oracle(&[
        "--mode",
        "upstream",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--rule-map",
        bad_map_p.to_str().unwrap(),
        "--filter",
        "rbcdc.bad_port_no_sync",
        "--out",
        bad_md.to_str().unwrap(),
    ]);
    assert_eq!(bad_out.status.code(), Some(1));
    assert!(bad_md.is_file(), "report must still be written on mismatch");
    assert!(String::from_utf8_lossy(&bad_out.stderr).contains("maps to `['CDC-009']`"));
}

#[test]
fn cross_oracle_upstream_none_mapped_rule_counts_as_verdict_only() {
    let root = cdc_root();
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let none_ext = tmp.path().join("none_ext");
    let (mini_dir, mut mini_case) =
        copy_rbcdc_fixture(&root, &none_ext, "bad_partial_bus_port_typing");
    mini_case["origin"]["upstream_expected_rules"] = serde_json::json!(["CDC-018"]);
    mini_case["origin"]["upstream_silent_rules"] = serde_json::json!([]);
    fs::write(
        mini_dir.join("case.json"),
        serde_json::to_vec(&mini_case).unwrap(),
    )
    .unwrap();
    let none_md = tmp.path().join("none_rule.md");
    let none_out = run_cross_oracle(&[
        "--mode",
        "upstream",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--corpus-external",
        none_ext.to_str().unwrap(),
        "--out",
        none_md.to_str().unwrap(),
    ]);
    assert_eq!(none_out.status.code(), Some(0));
    assert!(
        fs::read_to_string(&none_md)
            .unwrap()
            .contains("| `rbcdc` | 0 | 1 | 0 | 0 | 1 | 0 |"),
        "`none`-mapped expected rule must be counted under Verdict-Only"
    );
}

#[test]
fn cross_oracle_upstream_silent_rule_satisfied() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let sil_ok_md = tmp.path().join("sil_ok.md");
    let sil_ok = run_cross_oracle(&[
        "--mode",
        "upstream",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--filter",
        "rbcdc.bad_sync_chain_foreign_reset",
        "--out",
        sil_ok_md.to_str().unwrap(),
    ]);
    assert_eq!(sil_ok.status.code(), Some(0));
}

fn assert_cross_oracle_rejects_violated_silent_rule(
    fixture: &str,
    expected_rules: &[&str],
    silent_rule: &str,
) {
    let root = cdc_root();
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let ext_dir = tmp.path().join("ext");
    let (case_dir, mut case_doc) = copy_rbcdc_fixture(&root, &ext_dir, fixture);
    case_doc["origin"]["upstream_expected_rules"] = serde_json::json!(expected_rules);
    case_doc["origin"]["upstream_silent_rules"] = serde_json::json!([silent_rule]);
    fs::write(
        case_dir.join("case.json"),
        serde_json::to_vec(&case_doc).unwrap(),
    )
    .unwrap();
    let out = run_cross_oracle(&[
        "--mode",
        "upstream",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--corpus-external",
        ext_dir.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let needle = format!("upstream silent rule `{silent_rule}`");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(&needle),
        "expected `{needle}` in stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cross_oracle_upstream_silent_rule_rejects_emitted_error() {
    assert_cross_oracle_rejects_violated_silent_rule(
        "bad_partial_bus_port_typing",
        &["CDC-011"],
        "CDC-001",
    );
}

#[test]
fn cross_oracle_upstream_silent_rule_rejects_emitted_warning() {
    assert_cross_oracle_rejects_violated_silent_rule("icg_port_enable", &[], "CDC-011");
}

#[test]
fn cross_oracle_upstream_rejects_live_only_binary_flag() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let fake_usage =
        write_exec_script(tmp.path(), "fake_usage.sh", "#!/usr/bin/env bash\nexit 2\n");
    let preflight_md = tmp.path().join("preflight_err.md");
    let preflight_out = run_cross_oracle(&[
        "--mode",
        "upstream",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--rtl-buddy-bin",
        fake_usage.to_str().unwrap(),
        "--out",
        preflight_md.to_str().unwrap(),
    ]);
    assert_eq!(preflight_out.status.code(), Some(2));
    assert!(fs::read_to_string(&preflight_md)
        .unwrap()
        .contains("TOOL_ERROR"));
}

#[test]
fn cross_oracle_empty_filter_selection_exits_two() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");

    for (idx, pat) in ["nonexistent.case_id_xyz", ""].into_iter().enumerate() {
        let zero_md = tmp.path().join(format!("zero_upstream_{idx}.md"));
        let zero_out = run_cross_oracle(&[
            "--mode",
            "upstream",
            "--cdc-verify-bin",
            bin_path.to_str().unwrap(),
            "--filter",
            pat,
            "--out",
            zero_md.to_str().unwrap(),
        ]);
        assert_eq!(zero_out.status.code(), Some(2), "filter={pat:?}");
        assert!(zero_md.is_file(), "filter={pat:?}");
    }
}

#[test]
fn cross_oracle_skip_only_selection_exits_two() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");

    let skip_md = tmp.path().join("skip_only.md");
    let skip_out = run_cross_oracle(&[
        "--mode",
        "upstream",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--filter",
        "rbcdc.bad_hints_reset_polarity",
        "--out",
        skip_md.to_str().unwrap(),
    ]);
    assert_eq!(skip_out.status.code(), Some(2));
    assert!(fs::read_to_string(&skip_md)
        .unwrap()
        .contains("matched 0 active external cases"));
}

#[test]
fn cross_oracle_cli_unknown_flag_exits_two() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bad_cli_md = tmp.path().join("bad_cli.md");
    let bad_cli_out =
        run_cross_oracle(&["--bogus-flag-xyz", "--out", bad_cli_md.to_str().unwrap()]);
    assert_eq!(bad_cli_out.status.code(), Some(2));
    assert!(fs::read_to_string(&bad_cli_md)
        .unwrap()
        .contains("TOOL_ERROR"));
}

#[test]
fn cross_oracle_cli_directory_out_path_exits_two() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let out_dir = tmp.path().join("out_is_a_dir");
    fs::create_dir_all(&out_dir).unwrap();
    let ok_flag_out_dir = run_cross_oracle(&[
        "--mode",
        "upstream",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--out",
        out_dir.to_str().unwrap(),
    ]);
    assert_eq!(ok_flag_out_dir.status.code(), Some(2));
}

#[test]
fn cross_oracle_rejects_unknown_rule_in_rule_map() {
    let root = cdc_root();
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");

    let mut bad_unreferenced_map: Value =
        serde_json::from_str(&fs::read_to_string(root.join("corpus/rule_map.json")).unwrap())
            .unwrap();
    bad_unreferenced_map["crux"]["CLOCK_MUX_CDC"]["ours"] = Value::String("CDC-999".into());
    let bad_unref_p = tmp.path().join("bad_unreferenced_rule_map.json");
    fs::write(
        &bad_unref_p,
        serde_json::to_vec(&bad_unreferenced_map).unwrap(),
    )
    .unwrap();
    let bad_unref_md = tmp.path().join("bad_unref.md");
    let bad_unref_out = run_cross_oracle(&[
        "--mode",
        "upstream",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--rule-map",
        bad_unref_p.to_str().unwrap(),
        "--filter",
        "rbcdc.bad_port_no_sync",
        "--out",
        bad_unref_md.to_str().unwrap(),
    ]);
    assert_eq!(bad_unref_out.status.code(), Some(2));
    assert!(fs::read_to_string(&bad_unref_md)
        .unwrap()
        .contains("TOOL_ERROR"));
}

#[test]
fn cross_oracle_rejects_empty_rule_map() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let empty_rm = tmp.path().join("empty_rule_map.json");
    fs::write(&empty_rm, "{}").unwrap();
    let empty_rm_md = tmp.path().join("empty_rm.md");
    let empty_rm_out = run_cross_oracle(&[
        "--mode",
        "upstream",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--rule-map",
        empty_rm.to_str().unwrap(),
        "--out",
        empty_rm_md.to_str().unwrap(),
    ]);
    assert_eq!(empty_rm_out.status.code(), Some(2));
    assert!(fs::read_to_string(&empty_rm_md)
        .unwrap()
        .contains("TOOL_ERROR"));
}

#[test]
fn qualify_cli_rejects_malformed_glob_filter() {
    let root = cdc_root();
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");

    Command::new(&bin_path)
        .args([
            "qualify",
            "--corpus",
            root.join("corpus/external").to_str().unwrap(),
            "--filter",
            "[unclosed",
        ])
        .assert()
        .code(2);
}

#[test]
fn qualify_cli_fails_when_filter_matches_zero_cases() {
    let root = cdc_root();
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");

    Command::new(&bin_path)
        .args([
            "qualify",
            "--corpus",
            root.join("corpus/external").to_str().unwrap(),
            "--filter",
            "nonexistent.case_id_xyz",
        ])
        .assert()
        .code(1);
}

#[test]
fn cross_oracle_live_tool_error_exits_two() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let fake_usage =
        write_exec_script(tmp.path(), "fake_usage.sh", "#!/usr/bin/env bash\nexit 2\n");
    let tool_md = tmp.path().join("live_tool_err.md");
    let tool_err = run_cross_oracle(&[
        "--mode",
        "live",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--rtl-buddy-bin",
        fake_usage.to_str().unwrap(),
        "--filter",
        "rbcdc.bad_port_no_sync",
        "--out",
        tool_md.to_str().unwrap(),
    ]);
    assert_eq!(tool_err.status.code(), Some(2));
    assert!(fs::read_to_string(&tool_md)
        .unwrap()
        .contains("`TOOL_ERROR`"));
}

#[test]
fn cross_oracle_live_empty_selection_exits_two() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let fake_usage =
        write_exec_script(tmp.path(), "fake_usage.sh", "#!/usr/bin/env bash\nexit 2\n");
    let empty_live = run_cross_oracle(&[
        "--mode",
        "live",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--rtl-buddy-bin",
        fake_usage.to_str().unwrap(),
        "--filter",
        "crux.multi_bit_cdc",
    ]);
    assert_eq!(empty_live.status.code(), Some(2));
}

#[test]
fn cross_oracle_live_rule_mismatch_detection() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");

    let fake_mismatch = write_exec_script(
        tmp.path(),
        "fake_mismatch.sh",
        "#!/usr/bin/env bash\necho 'error [CDC-008] mismatch'\nexit 1\n",
    );
    let mis_md = tmp.path().join("live_mismatch.md");
    let mis_out = run_cross_oracle(&[
        "--mode",
        "live",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--rtl-buddy-bin",
        fake_mismatch.to_str().unwrap(),
        "--filter",
        "rbcdc.bad_port_no_sync",
        "--out",
        mis_md.to_str().unwrap(),
    ]);
    assert_eq!(mis_out.status.code(), Some(1));
    assert!(fs::read_to_string(&mis_md).unwrap().contains("`MISMATCH`"));
}

#[test]
fn cross_oracle_live_verdict_mismatch_detection() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");

    let fake_cdc011 = write_exec_script(
        tmp.path(),
        "fake_cdc011.sh",
        "#!/usr/bin/env bash\necho 'error [CDC-011]'\nexit 1\n",
    );
    let opp_md = tmp.path().join("opp_verdict.md");
    let opp_out = run_cross_oracle(&[
        "--mode",
        "live",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--rtl-buddy-bin",
        fake_cdc011.to_str().unwrap(),
        "--filter",
        "rbcdc.icg_port_enable",
        "--out",
        opp_md.to_str().unwrap(),
    ]);
    assert_eq!(opp_out.status.code(), Some(1));
    assert!(fs::read_to_string(&opp_md).unwrap().contains("`MISMATCH`"));
}

#[test]
fn cross_oracle_live_crux_rule_mapping_match() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let fake_crux = write_exec_script(
        tmp.path(),
        "fake_crux.sh",
        "#!/usr/bin/env bash\necho 'MULTI_BIT_CDC detected'\nexit 1\n",
    );
    let crux_md = tmp.path().join("crux_live.md");
    let crux_out = run_cross_oracle(&[
        "--mode",
        "live",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--crux-bin",
        fake_crux.to_str().unwrap(),
        "--filter",
        "crux.multi_bit_cdc",
        "--out",
        crux_md.to_str().unwrap(),
    ]);
    assert_eq!(crux_out.status.code(), Some(0));
    assert!(fs::read_to_string(&crux_md).unwrap().contains("`MATCH`"));
}

#[test]
fn cross_oracle_live_spawn_os_error_writes_tool_error_report() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let bad_interp = write_exec_script(
        tmp.path(),
        "bad_interp.sh",
        "#!/nonexistent/interpreter_xyz\nexit 0\n",
    );
    let spawn_md = tmp.path().join("spawn_err.md");
    let spawn_out = run_cross_oracle(&[
        "--mode",
        "live",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--rtl-buddy-bin",
        bad_interp.to_str().unwrap(),
        "--filter",
        "rbcdc.bad_port_no_sync",
        "--out",
        spawn_md.to_str().unwrap(),
    ]);
    assert_eq!(spawn_out.status.code(), Some(2));
    assert!(fs::read_to_string(&spawn_md)
        .unwrap()
        .contains("`TOOL_ERROR`"));
}

#[test]
fn cross_oracle_live_forwards_per_case_flags() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let flag_checker = write_exec_script(
        tmp.path(),
        "check_flags_rbcdc.sh",
        "#!/usr/bin/env bash\n\
         args=\"$*\"\n\
         if [[ \"$args\" == *\"bad_xpm_shallow_sync_depth\"* ]]; then\n\
           [[ \"$args\" == *\"--sync-depth 3\"* ]] || exit 2\n\
           echo 'error [CDC-022] shallow xpm'\n\
           exit 1\n\
         fi\n\
         if [[ \"$args\" == *\"sync_primitive_optin\"* ]]; then\n\
           [[ \"$args\" == *\"--sync-primitive acme_cdc_sync\"* ]] || exit 2\n\
           exit 0\n\
         fi\n\
         exit 2\n",
    );
    for filt in [
        "rbcdc.bad_xpm_shallow_sync_depth",
        "rbcdc.sync_primitive_optin",
    ] {
        let f_out = run_cross_oracle(&[
            "--mode",
            "live",
            "--cdc-verify-bin",
            bin_path.to_str().unwrap(),
            "--rtl-buddy-bin",
            flag_checker.to_str().unwrap(),
            "--filter",
            filt,
        ]);
        assert_eq!(f_out.status.code(), Some(0), "failed on {filt}");
    }
}

fn assert_cross_oracle_live_crux_script_succeeds(script_name: &str, script_body: &str) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let fake_crux = write_exec_script(tmp.path(), script_name, script_body);
    let out = run_cross_oracle(&[
        "--mode",
        "live",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--crux-bin",
        fake_crux.to_str().unwrap(),
        "--filter",
        "crux.combo_before_sync",
    ]);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn cross_oracle_live_extracts_rules_from_middle_of_truncated_stream() {
    assert_cross_oracle_live_crux_script_succeeds(
        "fake_mid_rule.py",
        r#"#!/usr/bin/env python3
import sys
pad = ("X" * 4095 + "\n") * 30
for _ in range(40):
    sys.stdout.write(pad)
sys.stdout.write("GLITCH_CDC detected in middle\n")
for _ in range(40):
    sys.stdout.write(pad)
sys.stdout.flush()
sys.exit(1)
"#,
    );
}

#[test]
fn cross_oracle_live_extracts_rules_from_compact_single_line_json() {
    assert_cross_oracle_live_crux_script_succeeds(
        "fake_compact_json.py",
        r#"#!/usr/bin/env python3
import sys
sys.stdout.write('{"findings":[{"rule":"GLITCH_CDC","pad":"' + ("X" * 350000) + '"}]}')
sys.stdout.flush()
sys.exit(1)
"#,
    );
}

#[allow(clippy::too_many_arguments)]
fn elaborate_and_lint_memory_mode(
    work_dir: &Path,
    sv_path: &Path,
    sdc_path: &Path,
    top: &str,
    tag: &str,
    mem_pass: &str,
    defer_reconv: bool,
    expect_rc: i32,
) -> (Value, Value) {
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let yosys_bin = cdc_verifier::eda::toolchain::resolve_binary("yosys").expect("yosys installed");
    let nl_p = work_dir.join(format!("{top}_{tag}.json"));
    let out_j = work_dir.join(format!("{top}_{tag}_rep.json"));
    let st = StdCommand::new(&yosys_bin)
        .args([
            "-q",
            "-p",
            &format!(
                "read_verilog -sv \"{}\"; hierarchy -check -top {top}; proc; opt_expr; {mem_pass}; opt_clean; write_json \"{}\"",
                sv_path.display(),
                nl_p.display()
            ),
        ])
        .status()
        .expect("yosys split/collected");
    assert!(st.success());

    let mut cmd = Command::new(&bin_path);
    cmd.args(["lint", "--profile", "benchmark"]);
    if defer_reconv {
        cmd.arg("--defer-reconvergence");
    }
    cmd.args([
        "--netlist",
        nl_p.to_str().unwrap(),
        "--top",
        top,
        "--sdc",
        sdc_path.to_str().unwrap(),
        "--format",
        "json",
        "-o",
        out_j.to_str().unwrap(),
    ])
    .assert()
    .code(expect_rc);

    let raw_nl: Value = serde_json::from_str(&fs::read_to_string(&nl_p).unwrap()).unwrap();
    let rep_doc: Value = serde_json::from_str(&fs::read_to_string(&out_j).unwrap()).unwrap();
    (raw_nl, rep_doc)
}

#[test]
fn split_and_collected_memory_port_cdc_parity() {
    let tmp = tempfile::tempdir().expect("tempdir");

    // Dual-clock FIFO and unprotected RAM parity across split (`memory_dff`) and collected (`$mem_v2`) memories.
    let mem_sdc = tmp.path().join("mem.sdc");
    fs::write(
        &mem_sdc,
        "create_clock -name wclk -period 10 [get_ports wclk]\n\
         create_clock -name rclk -period 14 [get_ports rclk]\n\
         set_clock_groups -asynchronous -group {wclk} -group {rclk}\n\
         set_input_delay 1 -clock wclk [get_ports {wrst_n wen wdata}]\n\
         set_input_delay 1 -clock rclk [get_ports {rrst_n ren}]\n",
    )
    .unwrap();

    let safe_fifo_sv = r#"
module dual_clk_mem_safe (
    input  logic       wclk, wrst_n, wen,
    input  logic [7:0] wdata,
    input  logic       rclk, rrst_n, ren,
    output logic [7:0] rdata
);
    logic [7:0] mem [0:3];
    logic [2:0] wbin_q, wgray_q, rbin_q, rgray_q;
    (* keep = "true" *) logic [2:0] wsync1_q, wsync2_q, rsync1_q, rsync2_q;
    wire full  = (wgray_q == {~rsync2_q[2:1], rsync2_q[0]});
    wire empty = (rgray_q == wsync2_q);
    wire push  = wen && !full;
    wire pop   = ren && !empty;
    wire [2:0] wbin_n = wbin_q + {2'b00, push};
    wire [2:0] rbin_n = rbin_q + {2'b00, pop};
    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) begin wbin_q <= 3'd0; wgray_q <= 3'd0; rsync1_q <= 3'd0; rsync2_q <= 3'd0; end
        else begin
            wbin_q <= wbin_n; wgray_q <= (wbin_n >> 1) ^ wbin_n;
            rsync1_q <= rgray_q; rsync2_q <= rsync1_q;
        end
    end
    always_ff @(posedge wclk) if (push) mem[wbin_q[1:0]] <= wdata;
    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) begin rbin_q <= 3'd0; rgray_q <= 3'd0; wsync1_q <= 3'd0; wsync2_q <= 3'd0; rdata <= 8'd0; end
        else begin
            rbin_q <= rbin_n; rgray_q <= (rbin_n >> 1) ^ rbin_n;
            wsync1_q <= wgray_q; wsync2_q <= wsync1_q;
            if (pop) rdata <= mem[rbin_q[1:0]];
        end
    end
endmodule
"#;
    let bad_mem_sv = r#"
module dual_clk_mem_bad (
    input  logic       wclk, wrst_n, wen,
    input  logic [7:0] wdata,
    input  logic       rclk, rrst_n, ren,
    output logic [7:0] rdata
);
    logic [7:0] mem [0:3];
    logic [1:0] waddr_q, raddr_q;
    always_ff @(posedge wclk or negedge wrst_n)
        if (!wrst_n) waddr_q <= 2'd0; else if (wen) waddr_q <= waddr_q + 2'd1;
    always_ff @(posedge rclk or negedge rrst_n)
        if (!rrst_n) raddr_q <= 2'd0; else if (ren) raddr_q <= raddr_q + 2'd1;
    // Unprotected dual-clock RAM without Gray pointer sync and with foreign `ren` write enable.
    always_ff @(posedge wclk) if (wen && ren) mem[waddr_q] <= wdata;
    always_ff @(posedge rclk) rdata <= mem[raddr_q];
endmodule
"#;

    for (top, sv_src, expect_rc, expect_code) in [
        ("dual_clk_mem_safe", safe_fifo_sv, 0, None),
        ("dual_clk_mem_bad", bad_mem_sv, 1, Some("CDC-001")),
    ] {
        let sv_p = tmp.path().join(format!("{top}.sv"));
        fs::write(&sv_p, sv_src).unwrap();
        let mut codes_by_tag: Vec<Vec<String>> = Vec::new();
        for (tag, mem_pass) in [
            ("split", "memory_dff"),
            ("collected", "memory_dff; memory_collect"),
        ] {
            let (raw_nl, doc) = elaborate_and_lint_memory_mode(
                tmp.path(),
                &sv_p,
                &mem_sdc,
                top,
                tag,
                mem_pass,
                true,
                expect_rc,
            );
            let cells_obj = raw_nl["modules"][top]["cells"].as_object().unwrap();
            let has_split = cells_obj
                .values()
                .any(|c| c["type"].as_str().is_some_and(|t| t.starts_with("$memwr")))
                && cells_obj
                    .values()
                    .any(|c| c["type"].as_str().is_some_and(|t| t.starts_with("$memrd")));
            let has_mem_v2 = cells_obj
                .values()
                .any(|c| c["type"].as_str() == Some("$mem_v2"));
            if tag == "split" {
                assert!(
                    has_split && !has_mem_v2,
                    "expected genuine uncollected $memwr*/$memrd* cells in split netlist"
                );
            } else {
                assert!(has_mem_v2, "expected collected $mem_v2 cell");
            }
            let mut codes: Vec<String> = doc["findings"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|f| f["code"].as_str().map(str::to_string))
                .collect();
            codes.sort();
            codes.dedup();
            if let Some(code) = expect_code {
                assert!(
                    codes.iter().any(|c| c == code),
                    "expected {code} on {top} ({tag}), got {codes:?}"
                );
            }
            codes_by_tag.push(codes);
        }
        assert_eq!(
            codes_by_tag[0], codes_by_tag[1],
            "split vs collected memory rule parity mismatch on {top}"
        );
    }
}

#[test]
fn byte_enabled_ram_mixed_enable_catches_unqualified_byte_lane_for_split_and_collected() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sv_p = tmp.path().join("byte_en_mixed.sv");
    let sdc_p = tmp.path().join("byte_en_mixed.sdc");
    fs::write(
        &sv_p,
        r#"
module byte_en_mixed (
    input  logic        clk_a,
    input  logic        clk_b,
    input  logic        rst_a_n,
    input  logic        rst_b_n,
    input  logic        we0_a,
    input  logic [15:0] din_a,
    input  logic        we1_b,
    input  logic [1:0]  waddr_b,
    input  logic [1:0]  raddr_b,
    output logic [15:0] rdata_b
);
    logic        we0_q;
    logic [15:0] src_q;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            we0_q <= 1'b0;
            src_q <= 16'd0;
        end else begin
            we0_q <= we0_a;
            src_q <= din_a;
        end
    end

    (* keep = "true" *) logic we0_s1, we0_s2;
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin
            we0_s1 <= 1'b0;
            we0_s2 <= 1'b0;
        end else begin
            we0_s1 <= we0_q;
            we0_s2 <= we0_s1;
        end
    end

    logic [15:0] mem [0:3];
    always_ff @(posedge clk_b) begin
        if (we0_s2) mem[waddr_b][7:0]  <= src_q[7:0];
        if (we1_b)  mem[waddr_b][15:8] <= src_q[15:8];
    end
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) rdata_b <= 16'd0;
        else          rdata_b <= mem[raddr_b];
    end
endmodule
"#,
    )
    .unwrap();
    fs::write(
        &sdc_p,
        "create_clock -name clk_a -period 10 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay 1 -clock clk_a [get_ports {rst_a_n we0_a din_a*}]\n\
         set_input_delay 1 -clock clk_b [get_ports {rst_b_n we1_b waddr_b* raddr_b*}]\n\
         set_output_delay 1 -clock clk_b [get_ports {rdata_b*}]\n",
    )
    .unwrap();

    for (tag, mem_pass) in [
        ("split", "memory_dff"),
        ("collected", "memory_dff; memory_collect"),
    ] {
        let (_, doc) = elaborate_and_lint_memory_mode(
            tmp.path(),
            &sv_p,
            &sdc_p,
            "byte_en_mixed",
            tag,
            mem_pass,
            false,
            1,
        );
        let findings = doc["findings"].as_array().unwrap();
        assert!(
            findings.iter().any(|f| f["code"] == "CDC-001"),
            "expected CDC-001 on unqualified upper byte lane ({tag}), got {findings:?}"
        );
    }
}

#[test]
fn synchronous_ram_read_clock_crossings_detected_for_split_and_collected_memories() {
    let tmp = tempfile::tempdir().expect("tempdir");

    let sync_rd_sv = r#"
module sync_rd_mem_cdc_bug (
    input  logic       clk_a, clk_b, rst_n, wen, len_b,
    input  logic [1:0] waddr, raddr,
    input  logic [7:0] wdata,
    output logic [7:0] dst_q,
    output logic [7:0] lat_q
);
    logic [7:0] ram [0:3];
    logic [7:0] rd_a;
    logic       en_b_q;
    // Writer is in `clk_b`, so only the synchronous read port in `clk_a` introduces `clk_a`
    // as an asynchronous source domain into `dst_q` and `lat_q`.
    always_ff @(posedge clk_b) begin
        if (wen) ram[waddr] <= wdata;
        en_b_q <= len_b;
    end
    always_ff @(posedge clk_a) begin
        rd_a <= ram[raddr];
    end
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) dst_q <= 8'd0; else dst_q <= rd_a;
    always_latch
        if (en_b_q) lat_q = rd_a;
endmodule
"#;
    let sync_rd_sdc = tmp.path().join("sync_rd.sdc");
    fs::write(
        &sync_rd_sdc,
        "create_clock -name clk_a -period 10 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay 1 -clock clk_a [get_ports {raddr}]\n\
         set_input_delay 1 -clock clk_b [get_ports {rst_n wen len_b waddr wdata}]\n",
    )
    .unwrap();
    let sync_rd_p = tmp.path().join("sync_rd.sv");
    fs::write(&sync_rd_p, sync_rd_sv).unwrap();
    for (tag, mem_pass) in [
        ("split", "memory_dff"),
        ("collected", "memory_dff; memory_collect"),
    ] {
        let (raw_nl, doc) = elaborate_and_lint_memory_mode(
            tmp.path(),
            &sync_rd_p,
            &sync_rd_sdc,
            "sync_rd_mem_cdc_bug",
            tag,
            mem_pass,
            false,
            1,
        );
        let cells_obj = raw_nl["modules"]["sync_rd_mem_cdc_bug"]["cells"]
            .as_object()
            .unwrap();
        if tag == "split" {
            assert!(
                cells_obj.values().any(|c| {
                    c["type"].as_str().is_some_and(|t| t.starts_with("$memrd"))
                        && c["parameters"]["CLK_ENABLE"]
                            .as_str()
                            .is_some_and(|s| s.contains('1'))
                }),
                "expected clocked $memrd* cell in split netlist"
            );
        } else {
            assert!(
                cells_obj.values().any(|c| {
                    c["type"].as_str() == Some("$mem_v2")
                        && c["parameters"]["RD_CLK_ENABLE"]
                            .as_str()
                            .is_some_and(|s| s.contains('1'))
                }),
                "expected clocked $mem_v2 read port in collected netlist"
            );
        }
        let findings = doc["findings"].as_array().unwrap();
        let has_cdc001 = findings.iter().any(|f| {
            f["code"].as_str() == Some("CDC-001")
                && f["src_domain"].as_str() == Some("clk_a")
                && f["dst_domain"].as_str() == Some("clk_b")
                && f["sink"].as_str().is_some_and(|s| s.contains("dst_q"))
        });
        assert!(
            has_cdc001,
            "expected CDC-001 (clk_a -> clk_b on dst_q) from synchronous RAM read clock ({tag}): {doc}"
        );
        let has_cdc009 = findings
            .iter()
            .any(|f| f["code"].as_str() == Some("CDC-009"));
        assert!(
            has_cdc009,
            "expected CDC-009 on clk_b latch fed by clk_a synchronous RAM read port ({tag}): {doc}"
        );
    }
}

const SPOOF_ATTR_SDC: &str = "create_clock -name clk_a -period 10 [get_ports clk_a]\n\
                              create_clock -name clk_b -period 14 [get_ports clk_b]\n\
                              set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
                              set_input_delay 1 -clock clk_a [get_ports {rst_n sel d_in}]\n";

#[test]
fn benchmark_profile_ignores_untrusted_rtl_attributes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");

    let spoof_attr_sdc = tmp.path().join("spoof_attr.sdc");
    fs::write(&spoof_attr_sdc, SPOOF_ATTR_SDC).unwrap();
    let spoof_attr_sv = r#"
module spoof_benchmark_attrs (
    input  logic clk_a, clk_b, rst_n, sel, d_in,
    output logic raw_out, mux_out
);
    (* cdc_static = "true" *) logic cfg_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) cfg_q <= 1'b0; else cfg_q <= d_in;
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) raw_out <= 1'b0; else raw_out <= cfg_q;

    (* glitchless_clock_mux = "true" *) wire mux_clk = sel ? clk_a : clk_b;
    always_ff @(posedge mux_clk or negedge rst_n)
        if (!rst_n) mux_out <= 1'b0; else mux_out <= d_in;
endmodule
"#;
    let spoof_attr_p = tmp.path().join("spoof_attr.sv");
    let spoof_attr_j = tmp.path().join("spoof_attr.json");
    fs::write(&spoof_attr_p, spoof_attr_sv).unwrap();
    Command::new(&bin_path)
        .args([
            "lint",
            "--profile",
            "benchmark",
            "--top",
            "spoof_benchmark_attrs",
            "--sdc",
            spoof_attr_sdc.to_str().unwrap(),
            "--format",
            "json",
            "-o",
            spoof_attr_j.to_str().unwrap(),
            spoof_attr_p.to_str().unwrap(),
        ])
        .assert()
        .code(1);
    let sadoc: Value = serde_json::from_str(&fs::read_to_string(&spoof_attr_j).unwrap()).unwrap();
    let sacodes: Vec<&str> = sadoc["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["code"].as_str())
        .collect();
    assert!(
        sacodes.contains(&"CDC-001"),
        "cdc_static must be ignored in benchmark: {sacodes:?}"
    );
    assert!(
        sacodes.contains(&"CDC-008"),
        "glitchless_clock_mux must be ignored in benchmark: {sacodes:?}"
    );
}

fn write_gray_attr_sdc(dir: &Path) -> PathBuf {
    let sdc = dir.join("gray_attr.sdc");
    fs::write(
        &sdc,
        "create_clock -name clk_a -period 10 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay 1 -clock clk_a [get_ports {rst_n d_in}]\n",
    )
    .unwrap();
    sdc
}

#[test]
fn benchmark_profile_marks_unproven_attribute_only_gray_inconclusive() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let gray_sdc = write_gray_attr_sdc(tmp.path());

    let attr_gray_sv = r#"
module attr_only_gray (
    input  logic       clk_a, clk_b, rst_n, d_in,
    output logic [2:0] q_out
);
    (* cdc_gray = "true" *) logic [2:0] bus_q;
    (* keep = "true" *) logic [2:0] s1_q, s2_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) bus_q <= 3'd0; else if (d_in) bus_q <= bus_q + 3'd3;
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) begin s1_q <= 3'd0; s2_q <= 3'd0; end
        else        begin s1_q <= bus_q; s2_q <= s1_q; end
    assign q_out = s2_q;
endmodule
"#;
    let attr_gray_p = tmp.path().join("attr_only_gray.sv");
    let attr_gray_j = tmp.path().join("attr_only_gray.json");
    fs::write(&attr_gray_p, attr_gray_sv).unwrap();
    Command::new(&bin_path)
        .args([
            "lint",
            "--profile",
            "benchmark",
            "--top",
            "attr_only_gray",
            "--sdc",
            gray_sdc.to_str().unwrap(),
            "--format",
            "json",
            "-o",
            attr_gray_j.to_str().unwrap(),
            attr_gray_p.to_str().unwrap(),
        ])
        .assert()
        .code(1);
    let agdoc: Value = serde_json::from_str(&fs::read_to_string(&attr_gray_j).unwrap()).unwrap();
    assert_eq!(agdoc["verdict"], "inconclusive");
}

#[test]
fn benchmark_profile_keeps_attribute_only_gray_inconclusive_under_dynamic_pass() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let gray_sdc = write_gray_attr_sdc(tmp.path());

    let attr_dyn_pass_sv = r#"
module attr_only_gray_delayed (
    input  logic       clk_a, clk_b, rst_n, d_in,
    output logic [2:0] q_out
);
    logic [9:0] wait_q;
    (* cdc_gray = "true" *) logic [2:0] bus_q;
    (* keep = "true" *) logic [2:0] s1_q, s2_q;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin wait_q <= 10'd0; bus_q <= 3'd0; end
        else if (d_in) begin
            wait_q <= wait_q + 10'd1;
            if (wait_q == 10'd500) bus_q <= 3'b111;
        end
    end
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) begin s1_q <= 3'd0; s2_q <= 3'd0; end
        else        begin s1_q <= bus_q; s2_q <= s1_q; end
    assign q_out = s2_q;
endmodule
"#;
    let attr_dyn_p = tmp.path().join("attr_only_gray_delayed.sv");
    let attr_dyn_j = tmp.path().join("attr_only_gray_dyn.json");
    fs::write(&attr_dyn_p, attr_dyn_pass_sv).unwrap();
    Command::new(&bin_path)
        .args([
            "lint",
            "--profile",
            "benchmark",
            "--dynamic",
            "--cycles",
            "64",
            "--seeds",
            "1",
            "--top",
            "attr_only_gray_delayed",
            "--sdc",
            gray_sdc.to_str().unwrap(),
            "--format",
            "json",
            "-o",
            attr_dyn_j.to_str().unwrap(),
            attr_dyn_p.to_str().unwrap(),
        ])
        .assert()
        .code(1);
    let addoc: Value = serde_json::from_str(&fs::read_to_string(&attr_dyn_j).unwrap()).unwrap();
    assert_eq!(addoc["dynamic"]["outcome"], "pass");
    assert_eq!(addoc["verdict"], "inconclusive");
}

#[test]
fn staggered_reset_release_catches_gray_defect() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");

    let stag_sdc = tmp.path().join("stag.sdc");
    fs::write(
        &stag_sdc,
        "create_clock -name clk_a -period 10 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay 1 -clock clk_a [get_ports {rst_a_n en}]\n\
         set_input_delay 1 -clock clk_b [get_ports {rst_b_n}]\n",
    )
    .unwrap();
    let stag_sv = r#"
module staggered_rst_gray_bug (
    input  logic       clk_a, rst_a_n, en,
    input  logic       clk_b, rst_b_n,
    output logic [2:0] out_b,
    output logic       obs_b_in_a
);
    (* keep = "true" *) logic obs1_a, obs2_a;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin obs1_a <= 1'b0; obs2_a <= 1'b0; end
        else          begin obs1_a <= rst_b_n; obs2_a <= obs1_a; end
    end
    assign obs_b_in_a = obs2_a;

    logic alive_b_q;
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) alive_b_q <= 1'b0;
        else          alive_b_q <= 1'b1;
    end

    (* keep = "true" *) logic sync1_a, sync2_a;
    logic [2:0] wait_a_q;
    (* cdc_gray = "true" *) logic [2:0] ptr_q;
    always_ff @(posedge clk_a or negedge rst_a_n) begin
        if (!rst_a_n) begin
            sync1_a  <= 1'b0;
            sync2_a  <= 1'b0;
            wait_a_q <= 3'd0;
            ptr_q    <= 3'b000;
        end else begin
            sync1_a <= alive_b_q;
            sync2_a <= sync1_a;
            if (!sync2_a && en) begin
                wait_a_q <= wait_a_q + 3'd1;
                if (wait_a_q == 3'd3)
                    ptr_q <= 3'b111;
            end
        end
    end

    (* keep = "true" *) logic [2:0] s1_q, s2_q;
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin s1_q <= 3'd0; s2_q <= 3'd0; end
        else          begin s1_q <= ptr_q; s2_q <= s1_q; end
    end
    assign out_b = s2_q;
endmodule
"#;
    let stag_p = tmp.path().join("stag.sv");
    let stag_j = tmp.path().join("stag.json");
    fs::write(&stag_p, stag_sv).unwrap();
    Command::new(&bin_path)
        .args([
            "prove",
            "--profile",
            "benchmark",
            "--top",
            "staggered_rst_gray_bug",
            "--sdc",
            stag_sdc.to_str().unwrap(),
            "--json",
            stag_j.to_str().unwrap(),
            stag_p.to_str().unwrap(),
        ])
        .assert()
        .code(1);
    let sdoc: Value = serde_json::from_str(&fs::read_to_string(&stag_j).unwrap()).unwrap();
    assert_eq!(
        sdoc["formal"]["counterexamples"], 1,
        "staggered reset release must catch multi-bit jump while peer reset is asserted: {sdoc}"
    );
}

#[test]
fn staggered_reset_release_catches_read_first_fifo_underflow() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");

    let fifo_sdc = tmp.path().join("fifo.sdc");
    fs::write(
        &fifo_sdc,
        "create_clock -name wclk -period 10 [get_ports wclk]\n\
         create_clock -name rclk -period 14 [get_ports rclk]\n\
         set_clock_groups -asynchronous -group {wclk} -group {rclk}\n\
         set_input_delay 1 -clock wclk [get_ports {wrst_n wen wdata}]\n\
         set_input_delay 1 -clock rclk [get_ports {rrst_n ren}]\n",
    )
    .unwrap();
    let rev_fifo_sv = r#"
module fifo_read_release_first_bug (
    input  logic       wclk, wrst_n, wen,
    input  logic [7:0] wdata,
    input  logic       rclk, rrst_n, ren,
    output logic [7:0] rdata
);
    logic w_alive_q;
    always_ff @(posedge wclk or negedge wrst_n)
        if (!wrst_n) w_alive_q <= 1'b0; else w_alive_q <= 1'b1;

    (* keep = "true" *) logic ws1_r, ws2_r;
    logic [2:0] r_wait_q;
    logic [7:0] mem [0:3];
    logic [2:0] wbin_q, wgray_q, rbin_q, rgray_q;
    (* keep = "true" *) logic [2:0] wsync1_q, wsync2_q, rsync1_q, rsync2_q;
    wire full  = (wgray_q == {~rsync2_q[2:1], rsync2_q[0]});
    wire empty = (rgray_q == wsync2_q);
    wire push  = wen && !full;
    wire bug_pop = (!ws2_r && r_wait_q == 3'd3);
    wire pop   = (ren && !empty) || bug_pop;
    wire [2:0] wbin_n = wbin_q + {2'b00, push};
    wire [2:0] rbin_n = rbin_q + {2'b00, pop};
    always_ff @(posedge wclk or negedge wrst_n) begin
        if (!wrst_n) begin wbin_q <= 3'd0; wgray_q <= 3'd0; rsync1_q <= 3'd0; rsync2_q <= 3'd0; end
        else begin
            wbin_q <= wbin_n; wgray_q <= (wbin_n >> 1) ^ wbin_n;
            rsync1_q <= rgray_q; rsync2_q <= rsync1_q;
        end
    end
    always_ff @(posedge wclk) if (push) mem[wbin_q[1:0]] <= wdata;
    always_ff @(posedge rclk or negedge rrst_n) begin
        if (!rrst_n) begin
            ws1_r <= 1'b0; ws2_r <= 1'b0; r_wait_q <= 3'd0;
            rbin_q <= 3'd0; rgray_q <= 3'd0; wsync1_q <= 3'd0; wsync2_q <= 3'd0; rdata <= 8'd0;
        end else begin
            ws1_r <= w_alive_q; ws2_r <= ws1_r;
            if (!ws2_r && ren && r_wait_q != 3'd7) r_wait_q <= r_wait_q + 3'd1;
            rbin_q <= rbin_n; rgray_q <= (rbin_n >> 1) ^ rbin_n;
            wsync1_q <= wgray_q; wsync2_q <= wsync1_q;
            if (pop) rdata <= mem[rbin_q[1:0]];
        end
    end
endmodule
"#;
    let rev_fifo_p = tmp.path().join("rev_fifo.sv");
    let rev_fifo_j = tmp.path().join("rev_fifo.json");
    fs::write(&rev_fifo_p, rev_fifo_sv).unwrap();
    Command::new(&bin_path)
        .args([
            "prove",
            "--profile",
            "benchmark",
            "--top",
            "fifo_read_release_first_bug",
            "--obligation",
            "OBL-FIFO",
            "--sdc",
            fifo_sdc.to_str().unwrap(),
            "--json",
            rev_fifo_j.to_str().unwrap(),
            rev_fifo_p.to_str().unwrap(),
        ])
        .assert()
        .code(1);
    let rfdoc: Value = serde_json::from_str(&fs::read_to_string(&rev_fifo_j).unwrap()).unwrap();
    assert_eq!(
        rfdoc["formal"]["counterexamples"], 1,
        "FifoEither must catch read-first staggered reset underflow: {rfdoc}"
    );
}

#[test]
fn quiescent_gray_pdr_proves_clean_with_elevated_formal_min_reset_edges() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");

    let clean_sv = ASYM_GRAY_BUGGY_SV.replace(
        "(g == 0) ? ((bin_nxt >> 1) ^ bin_nxt) : bin_nxt",
        "(bin_nxt >> 1) ^ bin_nxt",
    );
    let sv_p = tmp.path().join("asym_rst12.sv");
    let cfg_p = tmp.path().join("asym_rst12.cdc.json");
    let out_j = tmp.path().join("asym_rst12.json");
    fs::write(&sv_p, clean_sv).unwrap();
    fs::write(
        &cfg_p,
        r#"{
  "schema_version": "0.1",
  "top_module": "asym_gray",
  "mode": "multi_clock_cdc",
  "clocks": [
    {"port": "clk_a", "width": 1, "domain_prefix": "A", "edge": "posedge"},
    {"port": "clk_b", "width": 1, "domain_prefix": "B", "edge": "posedge"}
  ],
  "resets": [
    {"port": "rst_n", "width": 1, "domain_prefix": "A", "active_low": true, "sync_release": false}
  ],
  "port_domain_rules": [
    {"port_prefix": "en", "domain_prefix": "A", "lanes": 1},
    {"port_prefix": "out_", "domain_prefix": "B", "lanes": 1}
  ],
  "policy": {
    "formal_min_reset_edges": 12
  }
}"#,
    )
    .unwrap();
    Command::new(&bin_path)
        .args([
            "prove",
            "--profile",
            "benchmark",
            "--config",
            cfg_p.to_str().unwrap(),
            "--jobs",
            "2",
            "--json",
            out_j.to_str().unwrap(),
            sv_p.to_str().unwrap(),
        ])
        .assert()
        .success();
    let doc: Value = serde_json::from_str(&fs::read_to_string(&out_j).unwrap()).unwrap();
    assert_eq!(doc["formal"]["unknown"], 0, "{doc}");
    assert_eq!(doc["formal"]["counterexamples"], 0, "{doc}");
    assert!(doc["formal"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["outcome"] == "proven"
            && r["engine"]
                .as_str()
                .unwrap_or("")
                .contains("abc/pdr(quiescent-gray)")));
}

#[test]
fn three_stage_sync_reset_pipeline_passes_with_min_reset_edges() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");

    let rst4_sv = r#"
module sync_rst3_gray_valid (
    input  logic       clk_a, clk_b, rst_a_n, rst_b_n, en,
    output logic [2:0] out_q
);
    logic [2:0] rpipe_q = 3'b000;
    logic [2:0] bin_q;
    (* cdc_gray = "true" *) logic [2:0] ptr_q;
    always_ff @(posedge clk_a) begin
        if (!rst_a_n) rpipe_q <= 3'b000;
        else          rpipe_q <= {rpipe_q[1:0], 1'b1};
    end
    wire [2:0] bin_n = bin_q + {2'b00, en};
    always_ff @(posedge clk_a) begin
        if (!rpipe_q[2]) begin bin_q <= 3'd0; ptr_q <= 3'd0; end
        else             begin bin_q <= bin_n; ptr_q <= (bin_n >> 1) ^ bin_n; end
    end
    (* keep = "true" *) logic [2:0] s1_q, s2_q;
    always_ff @(posedge clk_b or negedge rst_b_n) begin
        if (!rst_b_n) begin s1_q <= 3'd0; s2_q <= 3'd0; end
        else          begin s1_q <= ptr_q; s2_q <= s1_q; end
    end
    assign out_q = s2_q;
endmodule
"#;
    let rst4_cfg = tmp.path().join("rst4.cdc.json");
    fs::write(
        &rst4_cfg,
        r#"{
  "schema_version": "0.1",
  "top_module": "sync_rst3_gray_valid",
  "mode": "multi_clock_cdc",
  "clocks": [
    {"port": "clk_a", "width": 1, "domain_prefix": "A", "edge": "posedge"},
    {"port": "clk_b", "width": 1, "domain_prefix": "B", "edge": "posedge"}
  ],
  "resets": [
    {"port": "rst_a_n", "width": 1, "domain_prefix": "A", "active_low": true, "sync_release": true},
    {"port": "rst_b_n", "width": 1, "domain_prefix": "B", "active_low": true, "sync_release": true}
  ],
  "port_domain_rules": [
    {"port_prefix": "en", "domain_prefix": "A", "lanes": 1},
    {"port_prefix": "out_", "domain_prefix": "B", "lanes": 1}
  ],
  "policy": {
    "formal_min_reset_edges": 4
  }
}"#,
    )
    .unwrap();
    let rst4_p = tmp.path().join("rst4.sv");
    let rst4_j = tmp.path().join("rst4.json");
    fs::write(&rst4_p, rst4_sv).unwrap();
    Command::new(&bin_path)
        .args([
            "prove",
            "--profile",
            "benchmark",
            "--config",
            rst4_cfg.to_str().unwrap(),
            "--json",
            rst4_j.to_str().unwrap(),
            rst4_p.to_str().unwrap(),
        ])
        .assert()
        .success();
    let r4doc: Value = serde_json::from_str(&fs::read_to_string(&rst4_j).unwrap()).unwrap();
    assert_eq!(r4doc["formal"]["obligations"], 1);
    assert_eq!(
        r4doc["formal"]["proven"].as_u64().unwrap()
            + r4doc["formal"]["bounded_pass"].as_u64().unwrap(),
        1
    );
    assert_eq!(r4doc["formal"]["counterexamples"], 0);
    assert_eq!(r4doc["formal"]["unknown"], 0);
    assert_eq!(r4doc["formal"]["timeouts"], 0);
    assert_eq!(r4doc["formal"]["tool_errors"], 0);
}

#[test]
fn mixed_async_and_sync_reset_port_is_inferred_as_shared_reset() {
    use cdc_verifier::formal::harness::build_obligation_harness;
    use cdc_verifier::formal::ObligationKind;
    use cdc_verifier::ir::netlist::Netlist;
    use cdc_verifier::model::RunProfile;
    use cdc_verifier::setup::census::{run_setup, SetupOptions};
    use cdc_verifier::setup::sdc::SdcConstraints;

    let tmp = tempfile::tempdir().expect("tempdir");
    let yosys_bin = cdc_verifier::eda::toolchain::resolve_binary("yosys").expect("yosys installed");

    let mixed_rst_sv = r#"
module mixed_rst_top (
    input  logic       clk_a, clk_b, rst_n,
    input  logic [1:0] d_in,
    output logic [1:0] q_out
);
    (* cdc_gray = "true" *) logic [1:0] a_q;
    (* keep = "true" *) logic [1:0] s1_q, s2_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) a_q <= 2'd0; else a_q <= d_in;
    // Pure synchronous reset (`if (!rst_n)` without `or negedge rst_n`) in `clk_b`.
    always_ff @(posedge clk_b) begin
        if (!rst_n) begin s1_q <= 2'd0; s2_q <= 2'd0; end
        else        begin s1_q <= a_q;  s2_q <= s1_q; end
    end
    assign q_out = s2_q;
endmodule
"#;
    let mixed_p = tmp.path().join("mixed_rst.sv");
    let mixed_nl_p = tmp.path().join("mixed_rst.json");
    fs::write(&mixed_p, mixed_rst_sv).unwrap();
    assert!(StdCommand::new(&yosys_bin)
        .args([
            "-q",
            "-p",
            &format!(
                "read_verilog -sv \"{}\"; hierarchy -check -top mixed_rst_top; proc; opt_clean; write_json \"{}\"",
                mixed_p.display(),
                mixed_nl_p.display()
            ),
        ])
        .status()
        .unwrap()
        .success());
    let mixed_nl = Netlist::from_yosys_json_file(&mixed_nl_p, Some("mixed_rst_top")).unwrap();
    let mixed_sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay 1 -clock clk_a [get_ports {d_in}]\n",
    )
    .unwrap();
    let mixed_setup = run_setup(
        &mixed_nl,
        None,
        Some(&mixed_sdc),
        SetupOptions {
            profile: RunProfile::Benchmark,
            clock_trace_depth: 8,
        },
    );
    let dummy_obl = cdc_verifier::formal::FormalObligation {
        id: "OBL-GRAY:1".into(),
        kind: ObligationKind::Gray,
        src_domain: "clk_a".into(),
        dst_domain: "clk_b".into(),
        sink: "s2_q".into(),
        spec: cdc_verifier::formal::ObligationSpec::Gray {
            bus_bits: vec![2, 3],
        },
        equiv_key: "k".into(),
        full_equiv_key: "k".into(),
        depth_hint: 12,
        src_loc: None,
    };
    let (_, mixed_hsv) = build_obligation_harness(&mixed_nl, &mixed_setup, &dummy_obl);
    assert!(
        mixed_hsv.contains("assume (rose_any && all_clks_reset && __rcnt_"),
        "mixed ARST + sync-reset mux port must be classified as shared reset:\n{mixed_hsv}"
    );
}

const KH_SDC: &str = "create_clock -name clk_a -period 10 [get_ports clk_a]\n\
                      create_clock -name clk_b -period 14 [get_ports clk_b]\n\
                      set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
                      set_input_delay 1 -clock clk_a [get_ports {rst_n d_in}]\n";

const KH_SV: &str = r#"
(* keep_hierarchy = "yes" *)
module hidden_unsync_sub (
    input  logic clk_a, clk_b, rst_n, d_in,
    output logic q_out
);
    logic a_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) a_q <= 1'b0; else a_q <= d_in;
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) q_out <= 1'b0; else q_out <= a_q;
endmodule

module kh_top (
    input  logic clk_a, clk_b, rst_n, d_in,
    output logic q_out
);
    (* keep_hierarchy = "yes" *)
    hidden_unsync_sub u_sub (.clk_a(clk_a), .clk_b(clk_b), .rst_n(rst_n), .d_in(d_in), .q_out(q_out));
endmodule
"#;

#[test]
fn keep_hierarchy_is_flattened_to_expose_child_cdc_violation() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");

    let kh_sdc = tmp.path().join("kh.sdc");
    fs::write(&kh_sdc, KH_SDC).unwrap();
    let kh_p = tmp.path().join("kh_top.sv");
    let kh_j = tmp.path().join("kh_top.json");
    fs::write(&kh_p, KH_SV).unwrap();
    Command::new(&bin_path)
        .args([
            "lint",
            "--profile",
            "benchmark",
            "--top",
            "kh_top",
            "--sdc",
            kh_sdc.to_str().unwrap(),
            "--format",
            "json",
            "-o",
            kh_j.to_str().unwrap(),
            kh_p.to_str().unwrap(),
        ])
        .assert()
        .code(1);
    let khdoc: Value = serde_json::from_str(&fs::read_to_string(&kh_j).unwrap()).unwrap();
    assert!(khdoc["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["code"].as_str() == Some("CDC-001")));
}

#[test]
fn unflattened_pre_elaborated_netlist_emits_cdc_bbx() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let yosys_bin = cdc_verifier::eda::toolchain::resolve_binary("yosys").expect("yosys installed");

    let kh_sdc = tmp.path().join("kh.sdc");
    fs::write(&kh_sdc, KH_SDC).unwrap();
    let kh_p = tmp.path().join("kh_top.sv");
    fs::write(&kh_p, KH_SV).unwrap();

    let unflat_nl = tmp.path().join("kh_unflat.json");
    let unflat_rep = tmp.path().join("kh_unflat_rep.json");
    assert!(StdCommand::new(&yosys_bin)
        .current_dir(tmp.path())
        .args([
            "-q",
            "-p",
            "read_verilog -sv kh_top.sv; hierarchy -check -top kh_top; proc; opt_clean; write_json kh_unflat.json",
        ])
        .status()
        .unwrap()
        .success());
    Command::new(&bin_path)
        .args([
            "lint",
            "--profile",
            "benchmark",
            "--netlist",
            unflat_nl.to_str().unwrap(),
            "--top",
            "kh_top",
            "--sdc",
            kh_sdc.to_str().unwrap(),
            "--format",
            "json",
            "-o",
            unflat_rep.to_str().unwrap(),
        ])
        .assert()
        .code(1);
    let ufdoc: Value = serde_json::from_str(&fs::read_to_string(&unflat_rep).unwrap()).unwrap();
    assert!(ufdoc["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["code"].as_str() == Some("CDC-BBX")));
}

#[test]
fn paramod_retained_hierarchy_emits_cdc_bbx() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let yosys_bin = cdc_verifier::eda::toolchain::resolve_binary("yosys").expect("yosys installed");
    let kh_sdc = tmp.path().join("kh.sdc");
    fs::write(&kh_sdc, KH_SDC).unwrap();

    let param_sv = r#"
module param_child #(parameter int W = 2) (
    input  logic         clk_a, clk_b, rst_n,
    input  logic [W-1:0] d_in,
    output logic [W-1:0] q_out
);
    logic [W-1:0] a_q;
    always_ff @(posedge clk_a or negedge rst_n)
        if (!rst_n) a_q <= '0; else a_q <= d_in;
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) q_out <= '0; else q_out <= a_q;
endmodule

module param_top (
    input  logic       clk_a, clk_b, rst_n,
    input  logic [3:0] d_in,
    output logic [3:0] q_out
);
    param_child #(.W(4)) u_p (.clk_a(clk_a), .clk_b(clk_b), .rst_n(rst_n), .d_in(d_in), .q_out(q_out));
endmodule
"#;
    let param_p = tmp.path().join("param_top.sv");
    let param_nl = tmp.path().join("param_unflat.json");
    let param_rep = tmp.path().join("param_unflat_rep.json");
    fs::write(&param_p, param_sv).unwrap();
    assert!(StdCommand::new(&yosys_bin)
        .args([
            "-q",
            "-p",
            &format!(
                "read_verilog -sv \"{}\"; hierarchy -check -top param_top; proc; opt_clean; write_json \"{}\"",
                param_p.display(),
                param_nl.display()
            ),
        ])
        .status()
        .unwrap()
        .success());
    assert!(fs::read_to_string(&param_nl).unwrap().contains("$paramod"));
    Command::new(&bin_path)
        .args([
            "lint",
            "--profile",
            "benchmark",
            "--netlist",
            param_nl.to_str().unwrap(),
            "--top",
            "param_top",
            "--sdc",
            kh_sdc.to_str().unwrap(),
            "--format",
            "json",
            "-o",
            param_rep.to_str().unwrap(),
        ])
        .assert()
        .code(1);
    let pmdoc: Value = serde_json::from_str(&fs::read_to_string(&param_rep).unwrap()).unwrap();
    assert!(pmdoc["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["code"].as_str() == Some("CDC-BBX")));
}

#[test]
fn disallowed_vendor_primitive_emits_cdc_bbx() {
    let root = cdc_root();
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");

    let xpm_spoof_cfg = tmp.path().join("no_vendor.cdc.json");
    fs::write(
        &xpm_spoof_cfg,
        r#"{
  "schema_version": "0.1",
  "top_module": "v_prim_xpm_cdc_single",
  "mode": "multi_clock_cdc",
  "clocks": [
    {"port": "clk_a", "width": 1, "domain_prefix": "A", "edge": "posedge"},
    {"port": "clk_b", "width": 1, "domain_prefix": "B", "edge": "posedge"}
  ],
  "resets": [
    {"port": "rst_n", "width": 1, "domain_prefix": "A", "active_low": true, "sync_release": true}
  ],
  "port_domain_rules": [
    {"port_prefix": "d_in", "domain_prefix": "A", "lanes": 1},
    {"port_prefix": "q_out", "domain_prefix": "B", "lanes": 1}
  ],
  "policy": {
    "allow_vendor_cdc_primitives": false
  }
}"#,
    )
    .unwrap();
    let xpm_rep = tmp.path().join("xpm_spoof_rep.json");
    Command::new(&bin_path)
        .args([
            "lint",
            "--profile",
            "benchmark",
            "--config",
            xpm_spoof_cfg.to_str().unwrap(),
            "--format",
            "json",
            "-o",
            xpm_rep.to_str().unwrap(),
            root.join("corpus/valid/v_prim_xpm_cdc_single/dut.sv")
                .to_str()
                .unwrap(),
        ])
        .assert()
        .code(1);
    let xpmdoc: Value = serde_json::from_str(&fs::read_to_string(&xpm_rep).unwrap()).unwrap();
    assert!(xpmdoc["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["code"].as_str() == Some("CDC-BBX")));
}

fn min_benchmark_reconv_fixture(
    with_unmapped_reconv: bool,
) -> (
    cdc_verifier::ir::netlist::Netlist,
    cdc_verifier::setup::census::SetupResult,
    cdc_verifier::model::CdcPlan,
) {
    use cdc_verifier::ir::netlist::Netlist;
    use cdc_verifier::model::{ReconvergencePoint, RunProfile};
    use cdc_verifier::setup::census::{run_setup, SetupOptions};
    use cdc_verifier::structural::classifier::run_structural_analysis;
    use cdc_verifier::structural::sync_detect::StructuralOptions;

    let raw_json = r#"{"modules":{"min_top":{"ports":{"a":{"direction":"input","bits":[2,3]}},"cells":{},"netnames":{}}}}"#;
    let nl = Netlist::from_yosys_json_str(raw_json, "inline", Some("min_top")).unwrap();
    let setup = run_setup(
        &nl,
        None,
        None,
        SetupOptions {
            profile: RunProfile::Benchmark,
            clock_trace_depth: 8,
        },
    );
    let mut plan = run_structural_analysis(&nl, &setup, &StructuralOptions::default());
    if with_unmapped_reconv {
        plan.reconvergences.push(ReconvergencePoint {
            reconv_id: "reconv_unmapped_1".into(),
            src_domain: "clk_a".into(),
            dst_domain: "clk_b".into(),
            sink: "phantom_sink".into(),
            sync_groups: vec!["nonexistent_group".into()],
            via_mux_only: false,
            src_loc: None,
        });
    }
    (nl, setup, plan)
}

#[test]
fn formal_cone_isomorphism_key_respects_expired_deadline() {
    use cdc_verifier::formal::harness::{cone_isomorphism_key_until, CutMode};
    use std::time::{Duration, Instant};

    let (nl, setup, _) = min_benchmark_reconv_fixture(false);
    let expired = Instant::now() - Duration::from_millis(1);
    assert_eq!(
        cone_isomorphism_key_until(
            &nl,
            &setup,
            &cdc_verifier::formal::ObligationSpec::Gray {
                bus_bits: vec![4, 5],
            },
            CutMode::Full,
            Some(expired),
        ),
        None
    );
}

#[test]
fn formal_obligation_generator_respects_expired_deadline() {
    use cdc_verifier::formal::obligations::{generate_obligations_until, ObligationOptions};
    use std::time::{Duration, Instant};

    let (nl, setup, plan) = min_benchmark_reconv_fixture(true);
    let expired = Instant::now() - Duration::from_millis(1);
    let (gen_obls, gen_exhausted) = generate_obligations_until(
        &nl,
        &setup,
        &plan,
        ObligationOptions::default(),
        Some(expired),
    );
    assert!(gen_obls.is_empty() && gen_exhausted);
}

#[test]
fn unmapped_benchmark_reconvergence_reports_unknown_formal_result() {
    use cdc_verifier::formal::{run_formal, FormalOutcome, FormalRunOptions};

    let (nl, setup, plan) = min_benchmark_reconv_fixture(true);
    let bm_fopts = FormalRunOptions {
        require_benchmark_proofs: true,
        ..FormalRunOptions::default()
    };
    let bm_sum = run_formal(&nl, &setup, &plan, &bm_fopts);
    assert_eq!(bm_sum.unknown, 1);
    assert!(bm_sum.has_inconclusive());
    assert_eq!(bm_sum.results[0].outcome, FormalOutcome::Unknown);
}

#[test]
fn import_external_projects_preserves_unregistered_project_dir() {
    let root = cdc_root();
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = StdCommand::new("python3")
        .arg("-B")
        .arg("-c")
        .arg(
            r#"import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location("imp", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
fake_corpus = pathlib.Path(sys.argv[2])
unreg = fake_corpus / "projects/p_new_wip/rtl"
unreg.mkdir(parents=True)
rtl_f = unreg / "dut.sv"
rtl_f.write_text("module dut; endmodule\n")
mod.CORPUS = fake_corpus
try:
    mod.import_projects(fake_corpus / "projects")
except SystemExit as e:
    assert "p_new_wip" in str(e), e
else:
    raise AssertionError("expected SystemExit on unregistered project")
assert rtl_f.is_file(), "unregistered project RTL must not be deleted"
"#,
        )
        .arg(root.join("corpus/tools/import_external.py"))
        .arg(tmp.path())
        .output()
        .expect("import_external unregistered project guard");
    assert!(
        out.status.success(),
        "unregistered project guard failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn packed_vector_clock_port_on_blackbox_emits_cdc_bbx_in_engineer_mode() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let sv_p = tmp.path().join("packed_bbx.sv");
    let sdc_p = tmp.path().join("packed_bbx.sdc");
    let out_j = tmp.path().join("packed_bbx.json");
    fs::write(
        &sv_p,
        r#"
(* blackbox *)
module dual_clk_vec_macro (
    input  logic [1:0] clks,
    input  logic       d_in,
    output logic       q_out
);
endmodule

module packed_bbx_top (
    input  logic clk_a,
    input  logic clk_b,
    input  logic d_in,
    output logic q_out
);
    dual_clk_vec_macro u_mac (
        .clks  ({clk_b, clk_a}),
        .d_in  (d_in),
        .q_out (q_out)
    );
endmodule
"#,
    )
    .unwrap();
    fs::write(
        &sdc_p,
        "create_clock -name clk_a -period 10 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay 1 -clock clk_a [get_ports d_in]\n\
         set_output_delay 1 -clock clk_b [get_ports q_out]\n",
    )
    .unwrap();
    Command::new(&bin_path)
        .args([
            "lint",
            "--profile",
            "engineer",
            "--top",
            "packed_bbx_top",
            "--sdc",
            sdc_p.to_str().unwrap(),
            "--format",
            "json",
            "-o",
            out_j.to_str().unwrap(),
            sv_p.to_str().unwrap(),
        ])
        .assert()
        .code(1);
    let doc: Value = serde_json::from_str(&fs::read_to_string(&out_j).unwrap()).unwrap();
    assert!(
        doc["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["code"] == "CDC-BBX"
                && f["detail"].as_str().unwrap_or("").contains("clk_a")
                && f["detail"].as_str().unwrap_or("").contains("clk_b")),
        "expected CDC-BBX listing both packed clock lanes in Engineer mode: {doc}"
    );
}

#[test]
fn benchmark_cli_ignores_malformed_waiver_and_baseline_files() {
    let root = cdc_root();
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");

    let bad_waivers = tmp.path().join("broken_waivers.yaml");
    let bad_baseline = tmp.path().join("broken_baseline.json");
    fs::write(&bad_waivers, "not: [valid: waivers: yaml\n").unwrap();
    fs::write(&bad_baseline, "{broken json").unwrap();

    let good_dir = root.join("corpus/valid/v_mcp_gated_bus_hold");
    Command::new(&bin_path)
        .args([
            "lint",
            "--profile",
            "benchmark",
            "--waivers",
            bad_waivers.to_str().unwrap(),
            "--baseline",
            bad_baseline.to_str().unwrap(),
            "--top",
            "v_mcp_gated_bus_hold",
            "--sdc",
            good_dir.join("design.sdc").to_str().unwrap(),
            good_dir.join("dut.sv").to_str().unwrap(),
        ])
        .assert()
        .success();
}

#[test]
fn engineer_cli_rejects_malformed_waiver_file() {
    let root = cdc_root();
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let bad_waivers = tmp.path().join("broken_waivers.yaml");
    fs::write(&bad_waivers, "not: [valid: waivers: yaml\n").unwrap();

    let good_dir = root.join("corpus/valid/v_mcp_gated_bus_hold");
    Command::new(&bin_path)
        .args([
            "lint",
            "--profile",
            "engineer",
            "--waivers",
            bad_waivers.to_str().unwrap(),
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
fn benchmark_reconvergence_without_meta_injection_reports_unverified() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let sv_p = tmp.path().join("reconv_no_meta.sv");
    let cfg_p = tmp.path().join("reconv_no_meta.cdc.json");
    let out_j = tmp.path().join("reconv_no_meta.json");

    fs::write(
        &sv_p,
        r#"
module reconv_no_meta (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    output logic y_out
);
    logic a_q, b_q;
    (* keep = "true" *) logic a_s1, a_s2, b_s1, b_s2;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin a_q <= 1'b0; b_q <= 1'b0; end
        else        begin a_q <= d_in; b_q <= ~d_in; end
    end
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            a_s1 <= 1'b0; a_s2 <= 1'b0;
            b_s1 <= 1'b0; b_s2 <= 1'b0;
            y_out <= 1'b0;
        end else begin
            a_s1 <= a_q; a_s2 <= a_s1;
            b_s1 <= b_q; b_s2 <= b_s1;
            y_out <= a_s2 ^ b_s2;
        end
    end
endmodule
"#,
    )
    .unwrap();
    fs::write(
        &cfg_p,
        r#"{
  "schema_version": "0.1",
  "top_module": "reconv_no_meta",
  "mode": "multi_clock_cdc",
  "clocks": [
    { "port": "clk_a", "domain_prefix": "A" },
    { "port": "clk_b", "domain_prefix": "B" }
  ],
  "resets": [
    { "port": "rst_n", "active_low": true, "domain_prefix": "A" }
  ],
  "port_domain_rules": [
    { "port_prefix": "d_in", "domain_prefix": "A" },
    { "port_prefix": "y_out", "domain_prefix": "B" }
  ],
  "policy": { "enable_meta_injection": false }
}"#,
    )
    .unwrap();

    Command::new(&bin_path)
        .args([
            "lint",
            "--profile",
            "benchmark",
            "--formal",
            "--config",
            cfg_p.to_str().unwrap(),
            "--format",
            "json",
            "-o",
            out_j.to_str().unwrap(),
            sv_p.to_str().unwrap(),
        ])
        .assert()
        .code(1);

    let doc: Value = serde_json::from_str(&fs::read_to_string(&out_j).unwrap()).unwrap();
    assert_eq!(doc["verdict"], "inconclusive", "{doc}");
    assert!(
        doc["formal"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "reconvergence" && r["outcome"] == "unknown"),
        "expected reconvergence obligation to be reported unverified when skew model is disabled: {doc}"
    );
}

#[test]
fn cross_oracle_run_pgroup_reports_error_when_pipe_drain_stalls() {
    let root = cdc_root();
    let out = StdCommand::new("python3")
        .arg("-B")
        .arg("-c")
        .arg(
            r#"import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location("xo", sys.argv[1])
xo = importlib.util.module_from_spec(spec)
spec.loader.exec_module(xo)

class StuckThread:
    def join(self, timeout=None):
        pass
    def is_alive(self):
        return True

orig_drain = xo._start_pipe_drain
def fake_drain(pipe, *args, **kwargs):
    pipe.close()
    return StuckThread(), ["partial"], {"CDC-001"}

xo._start_pipe_drain = fake_drain
try:
    rc, out_txt, timed_out, spawn_err, rules = xo.run_pgroup(["true"], pathlib.Path("."), 5.0)
finally:
    xo._start_pipe_drain = orig_drain

assert rc is None and out_txt == "" and rules == [], (rc, out_txt, rules)
assert spawn_err is not None and "drain" in spawn_err, spawn_err
"#,
        )
        .arg(root.join("corpus/tools/cross_oracle.py"))
        .output()
        .expect("cross_oracle pipe drain stall check");
    assert!(
        out.status.success(),
        "pipe drain stall check failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cross_oracle_run_pgroup_reports_error_on_pipe_read_oserror() {
    let root = cdc_root();
    let out = StdCommand::new("python3")
        .arg("-B")
        .arg("-c")
        .arg(
            r#"import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location("xo", sys.argv[1])
xo = importlib.util.module_from_spec(spec)
spec.loader.exec_module(xo)

class DoneThread:
    def join(self, timeout=None):
        pass
    def is_alive(self):
        return False

orig_drain = xo._start_pipe_drain
def fake_err_drain(pipe, *args, **kwargs):
    pipe.close()
    return DoneThread(), ["partial", "pipe read failed: simulated EIO"], {"CDC-001"}

xo._start_pipe_drain = fake_err_drain
try:
    rc, out_txt, timed_out, spawn_err, rules = xo.run_pgroup(["true"], pathlib.Path("."), 5.0)
finally:
    xo._start_pipe_drain = orig_drain

assert rc is None and out_txt == "" and rules == [], (rc, out_txt, rules)
assert spawn_err is not None and "pipe read failed" in spawn_err, spawn_err
"#,
        )
        .arg(root.join("corpus/tools/cross_oracle.py"))
        .output()
        .expect("cross_oracle pipe read error check");
    assert!(
        out.status.success(),
        "pipe read error check failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn import_external_rejects_dirty_or_untracked_upstream_checkout() {
    let root = cdc_root();
    let out = StdCommand::new("python3")
        .arg("-B")
        .arg("-c")
        .arg(
            r#"import importlib.util, pathlib, subprocess, sys, tempfile
spec = importlib.util.spec_from_file_location("imp", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

def init_repo(repo, files):
    for rel, body in files.items():
        p = repo / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(body)
    for argv in (
        ["init", str(repo)],
        ["-C", str(repo), "config", "user.email", "t@example.com"],
        ["-C", str(repo), "config", "user.name", "t"],
        ["-C", str(repo), "add", "."],
        ["-C", str(repo), "commit", "-m", "init"],
    ):
        subprocess.run(["git", *argv], check=True, capture_output=True)
    return subprocess.run(
        ["git", "-C", str(repo), "rev-parse", "HEAD"], check=True, capture_output=True, text=True
    ).stdout.strip()

first_crux = next(iter(mod.CRUX))
crux_init = {
    f"tests/designs/{first_crux}.v": f"module {first_crux}; endmodule\n",
    "tests/constraints/c.sdc": "create_clock -name clk -period 10 [get_ports clk]\n",
}
rb_init = {
    ".gitignore": "tests/fixtures/ignored_local/\n",
    "tests/fixtures/f1/f1.sv": "module f1; endmodule\n",
}
cases = [
    (None, "modified", "`tests`"),
    ("untracked", None, "`tests/fixtures`"),
    ("ignored", None, "`tests/fixtures`"),
    ("modified", None, "`tests/fixtures`"),
    ("clean", "modified", "`tests`"),
]

for rb_mode, cx_mode, expect_sub in cases:
    with tempfile.TemporaryDirectory() as td_raw:
        td = pathlib.Path(td_raw)
        rb_repo = cx_repo = None
        sentinels = []
        if rb_mode is not None:
            rb_repo = td / "fake_rbcdc"
            mod.RBCDC_COMMIT = init_repo(rb_repo, rb_init)
            if rb_mode == "untracked":
                (rb_repo / "tests/fixtures/untracked.sv").write_text("module u; endmodule\n")
            elif rb_mode == "ignored":
                ig = rb_repo / "tests/fixtures/ignored_local"
                ig.mkdir(parents=True)
                (ig / "ignored.sv").write_text("module ig; endmodule\n")
            elif rb_mode == "modified":
                (rb_repo / "tests/fixtures/f1/f1.sv").write_text("module f1; wire dirty; endmodule\n")
            s = td / "out_corpus/external/rbcdc/keep.txt"
            s.parent.mkdir(parents=True, exist_ok=True)
            s.write_text("preserve")
            sentinels.append(s)
        if cx_mode is not None:
            cx_repo = td / "fake_crux"
            mod.CRUX_COMMIT = init_repo(cx_repo, crux_init)
            if cx_mode == "modified":
                (cx_repo / f"tests/designs/{first_crux}.v").write_text(
                    f"module {first_crux}; wire modified; endmodule\n"
                )
            s = td / "out_corpus/external/crux/keep.txt"
            s.parent.mkdir(parents=True, exist_ok=True)
            s.write_text("preserve")
            sentinels.append(s)
        try:
            mod.generate(td / "out_corpus", rb_repo, cx_repo, False)
        except SystemExit as e:
            assert "dirty or untracked" in str(e) and expect_sub in str(e), (rb_mode, cx_mode, e)
        else:
            raise AssertionError(f"expected SystemExit on ({rb_mode}, {cx_mode})")
        assert all(s.is_file() for s in sentinels), (rb_mode, cx_mode, "existing output must not be wiped")
"#,
        )
        .arg(root.join("corpus/tools/import_external.py"))
        .output()
        .expect("import_external dirty checkout check");
    assert!(
        out.status.success(),
        "dirty checkout guard failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn import_external_refresh_crux_meta_rejects_missing_registered_dir() {
    let root = cdc_root();
    let out = StdCommand::new("python3")
        .arg("-B")
        .arg("-c")
        .arg(
            r#"import importlib.util, pathlib, shutil, sys, tempfile
spec = importlib.util.spec_from_file_location("imp", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

with tempfile.TemporaryDirectory() as td_raw:
    td = pathlib.Path(td_raw) / "crux_copy"
    shutil.copytree(mod.CORPUS / "external" / "crux", td)
    victim = next(iter(mod.CRUX))
    shutil.rmtree(td / victim)
    try:
        mod.refresh_crux_meta(td)
    except SystemExit as e:
        assert victim in str(e), e
    else:
        raise AssertionError("expected SystemExit when a registered CRUX fixture directory is missing")
"#,
        )
        .arg(root.join("corpus/tools/import_external.py"))
        .output()
        .expect("import_external missing crux dir check");
    assert!(
        out.status.success(),
        "missing crux dir guard failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn emit_stage_report_replaces_stale_pass_when_output_write_fails() {
    let root = cdc_root();
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let good_dir = root.join("corpus/valid/v_mcp_gated_bus_hold");
    let sr_path = tmp.path().join("stage_reports/cdc.json");

    for (flag, unwritable) in [
        ("-o", tmp.path().join("missing_out_dir/report.json")),
        ("--emit-plan", tmp.path().join("missing_plan_dir/plan.json")),
    ] {
        fs::create_dir_all(sr_path.parent().unwrap()).unwrap();
        fs::write(&sr_path, r#"{"stage":"cdc","status":"pass"}"#).unwrap();

        Command::new(&bin_path)
            .args([
                "lint",
                "--profile",
                "benchmark",
                "--top",
                "v_mcp_gated_bus_hold",
                "--sdc",
                good_dir.join("design.sdc").to_str().unwrap(),
                "--emit-stage-report",
                sr_path.to_str().unwrap(),
                flag,
                unwritable.to_str().unwrap(),
                good_dir.join("dut.sv").to_str().unwrap(),
            ])
            .assert()
            .code(2);

        let sr_doc: Value = serde_json::from_str(&fs::read_to_string(&sr_path).unwrap()).unwrap();
        assert_eq!(
            sr_doc["status"], "error",
            "unwritable `{flag}` must overwrite any reused passing stage report: {sr_doc}"
        );
        assert!(
            sr_doc["reason"]
                .as_str()
                .unwrap_or("")
                .contains("failed to write"),
            "expected write failure reason in stage report: {sr_doc}"
        );
    }
}

#[test]
fn cross_oracle_cli_rejects_non_finite_or_non_positive_timeout() {
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    for bad_timeout in ["nan", "inf", "-inf", "0", "-5", "1e308"] {
        let out = run_cross_oracle(&[
            "--mode",
            "upstream",
            "--cdc-verify-bin",
            bin_path.to_str().unwrap(),
            "--timeout",
            bad_timeout,
        ]);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit code 2 for `--timeout {bad_timeout}`, got {:?}",
            out
        );
    }
}

#[test]
fn cross_oracle_live_mapping_override_still_enforces_verdict_match() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let fake_pass = write_exec_script(tmp.path(), "fake_pass.sh", "#!/usr/bin/env bash\nexit 0\n");
    let out_md = tmp.path().join("override_verdict_mismatch.md");
    let out = run_cross_oracle(&[
        "--mode",
        "live",
        "--cdc-verify-bin",
        bin_path.to_str().unwrap(),
        "--rtl-buddy-bin",
        fake_pass.to_str().unwrap(),
        "--filter",
        "rbcdc.bad_exported_sync_stage",
        "--out",
        out_md.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        fs::read_to_string(&out_md).unwrap().contains("`MISMATCH`"),
        "a rule-only mapping_override must not mask a live pass/fail verdict mismatch"
    );
}

#[test]
fn cross_oracle_upstream_distinguishes_omitted_from_explicit_empty_rule_expectations() {
    let root = cdc_root();
    let py = r#"
import json, pathlib, sys
root = pathlib.Path(sys.argv[1])
sys.path.insert(0, str(root / "corpus/tools"))
import cross_oracle

rule_map = json.loads((root / "corpus/rule_map.json").read_text(encoding="utf-8"))
qual_doc = {
    "summary": {
        "total_cases": 1,
        "valid_active": 1,
        "buggy_active": 0,
        "false_positives": [],
        "false_negatives": [],
        "harness_errors": [],
        "skipped": 0,
        "external_precision": 1.0,
        "wall_ms": 1,
    },
    "cases": [
        {
            "id": "rbcdc.icg_port_enable",
            "kind": "valid",
            "status": "active",
            "outcome": "pass",
            "runs": [
                {
                    "verdict": "pass",
                    "error_codes": [],
                    "warning_codes": ["CDC-010"],
                    "satisfied": [],
                }
            ],
        }
    ],
}

rb_src = rule_map["sources"]["rtl-buddy-cdc"]
base_origin = {
    "repo": rb_src["repo"],
    "commit": rb_src["commit"],
    "license": rb_src["license"],
}
for extra_origin, want_err_sub, want_md_row in (
    (
        {
            "upstream_rules": ["CDC-011"],
            "upstream_expected_rules": [],
            "upstream_silent_rules": [],
        },
        None,
        "| `rbcdc` | 1 | 0 | 0 | 0 | 1 | 0 |",
    ),
    ({"upstream_rules": ["CDC-011"]}, "upstream silent rule `CDC-011`", None),
    (
        {
            "upstream_rules": ["CDC-011"],
            "upstream_expected_rules": None,
            "upstream_silent_rules": None,
        },
        "upstream silent rule `CDC-011`",
        None,
    ),
):
    origin_obj = {**base_origin, **extra_origin}
    specs = {"rbcdc.icg_port_enable": (root, {"status": "active", "kind": "valid", "origin": origin_obj})}
    md, errs, tool_errs = cross_oracle.build_markdown(qual_doc, specs, rule_map, {})
    assert not tool_errs, (origin_obj, tool_errs)
    if want_err_sub is None:
        assert not errs, (origin_obj, errs)
        assert want_md_row in md, md
    else:
        assert any(want_err_sub in e for e in errs), (origin_obj, errs)
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py, root.to_str().unwrap()])
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn import_external_trees_equal_checks_symlink_type_and_readlink_target() {
    let root = cdc_root();
    let py = r#"
import importlib.util, os, pathlib, sys, tempfile

spec = importlib.util.spec_from_file_location("imp", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

with tempfile.TemporaryDirectory() as td_raw:
    td = pathlib.Path(td_raw)
    for name in ("t1.sv", "t2.sv"):
        (td / name).write_text("module m; endmodule\n", encoding="utf-8")

    for label, left_link, right_link, want_needle in [
        ("symlink_vs_regular", "../../t1.sv", None, "type mismatch"),
        ("different_targets", "../../t1.sv", "../../t2.sv", "symlink target differs"),
        ("identical_targets", "../../t1.sv", "../../t1.sv", None),
    ]:
        a = td / label / "a"
        b = td / label / "b"
        a.mkdir(parents=True)
        b.mkdir(parents=True)
        os.symlink(left_link, a / "dut.sv")
        if right_link is None:
            (b / "dut.sv").write_text("module m; endmodule\n", encoding="utf-8")
        else:
            os.symlink(right_link, b / "dut.sv")
        diffs = mod._trees_equal(a, b)
        if want_needle is None:
            assert diffs == [], (label, diffs)
        else:
            assert any(want_needle in d for d in diffs), (label, diffs)
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/import_external.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn import_external_formal_mapping_preserves_min_severity_and_extra_require() {
    let root = cdc_root();
    let py = r#"
import importlib.util, sys

spec = importlib.util.spec_from_file_location("imp", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

exp = mod._expectation_from_mapping(
    "formal:OBL-STABILITY",
    {
        "min": 2,
        "require_glob": "*pay*",
        "severity": "warning",
        "extra_require": [{"rule": "CDC-001", "min": 1}],
        "allow": ["SETUP-003"],
    },
)
assert exp["formal"] == {"obligation": "OBL-STABILITY", "expect": "cex"}, exp
assert exp["require"] == [
    {"rule": "CDC-012", "min": 2, "sink_glob": "*pay*", "severity": "warning"},
    {"rule": "CDC-001", "min": 1},
], exp
assert exp["allow"] == ["SETUP-003"], exp
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/import_external.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn mutator_verify_finding_signatures_detects_equal_count_rule_changes() {
    let root = cdc_root();
    let py = r#"
import importlib.util, pathlib, sys

mut_dir = pathlib.Path(sys.argv[1]).resolve().parent
sys.path.insert(0, str(mut_dir))
spec = importlib.util.spec_from_file_location("gen_mut", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

base = {"findings": [{"code": "CDC-001", "severity": "error", "source": "a_q", "sink": "b_q"}]}
same = {"findings": [{"code": "CDC-001", "severity": "error", "source": "a_q", "sink": "b_q"}]}
diff_rule = {"findings": [{"code": "CDC-005", "severity": "error", "source": "a_q", "sink": "b_q"}]}
diff_sink = {"findings": [{"code": "CDC-001", "severity": "error", "source": "a_q", "sink": "c_q"}]}

assert mod._finding_signatures(base) == mod._finding_signatures(same)
assert mod._finding_signatures(base) != mod._finding_signatures(diff_rule)
assert mod._finding_signatures(base) != mod._finding_signatures(diff_sink)
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/mutator/generate_mutants.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cross_oracle_load_external_specs_skips_symlinks() {
    let root = cdc_root();
    let py = r#"
import importlib.util, json, os, pathlib, sys, tempfile

spec = importlib.util.spec_from_file_location("xo", sys.argv[1])
xo = importlib.util.module_from_spec(spec)
spec.loader.exec_module(xo)

with tempfile.TemporaryDirectory() as td_raw:
    td = pathlib.Path(td_raw)
    ext = td / "external"
    real_dir = ext / "rbcdc" / "c1"
    real_dir.mkdir(parents=True)
    (real_dir / "case.json").write_text(json.dumps({"id": "rbcdc.c1", "tag": "real"}), encoding="utf-8")
    outside = td / "outside_dup"
    outside.mkdir()
    (outside / "case.json").write_text(json.dumps({"id": "rbcdc.c1", "tag": "symlink"}), encoding="utf-8")
    os.symlink(outside, ext / "rbcdc" / "zz_linked")
    specs = xo.load_external_specs(ext)
    assert list(specs.keys()) == ["rbcdc.c1"], specs
    assert specs["rbcdc.c1"][1]["tag"] == "real", specs
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/cross_oracle.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cross_oracle_load_external_specs_rejects_duplicate_ids() {
    let root = cdc_root();
    let py = r#"
import importlib.util, json, pathlib, sys, tempfile

spec = importlib.util.spec_from_file_location("xo", sys.argv[1])
xo = importlib.util.module_from_spec(spec)
spec.loader.exec_module(xo)

with tempfile.TemporaryDirectory() as td_raw:
    ext = pathlib.Path(td_raw) / "external"
    for rel in ("rbcdc/c1", "crux/c1_dup"):
        d = ext / rel
        d.mkdir(parents=True)
        (d / "case.json").write_text(json.dumps({"id": "rbcdc.c1"}), encoding="utf-8")
    try:
        xo.load_external_specs(ext)
    except ValueError as exc:
        assert "duplicate case id" in str(exc), exc
    else:
        raise AssertionError("expected ValueError on duplicate case id")
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/cross_oracle.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn import_external_refresh_meta_rejects_symlinked_fixture_dir() {
    let root = cdc_root();
    let py = r#"
import importlib.util, os, pathlib, shutil, sys, tempfile

spec = importlib.util.spec_from_file_location("imp", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

with tempfile.TemporaryDirectory() as td_raw:
    td = pathlib.Path(td_raw)
    crux_link_dir = td / "crux_link_dir"
    shutil.copytree(mod.CORPUS / "external" / "crux", crux_link_dir)
    first_crux = next(iter(mod.CRUX))
    moved = td / "moved_crux_fixture"
    shutil.move(str(crux_link_dir / first_crux), str(moved))
    (moved / "case.json").write_text("UNTOUCHED", encoding="utf-8")
    os.symlink(moved, crux_link_dir / first_crux)
    try:
        mod.refresh_crux_meta(crux_link_dir)
    except SystemExit as exc:
        assert "symlink" in str(exc), exc
    else:
        raise AssertionError("expected SystemExit on symlinked crux fixture dir")
    assert (moved / "case.json").read_text(encoding="utf-8") == "UNTOUCHED"
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/import_external.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn import_external_refresh_meta_rejects_symlinked_case_json() {
    let root = cdc_root();
    let py = r#"
import importlib.util, os, pathlib, shutil, sys, tempfile

spec = importlib.util.spec_from_file_location("imp", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

with tempfile.TemporaryDirectory() as td_raw:
    td = pathlib.Path(td_raw)
    victim = td / "victim.json"
    victim.write_text("UNTOUCHED", encoding="utf-8")
    fake_root = td / "corpus_copy"
    shutil.copytree(mod.CORPUS / "external", fake_root / "external")
    rb_first = sorted(p for p in (fake_root / "external" / "rbcdc").iterdir() if p.is_dir())[0]
    (rb_first / "case.json").write_text("RB_SENTINEL", encoding="utf-8")
    crux_names = list(mod.CRUX)
    (fake_root / "external" / "crux" / crux_names[0] / "case.json").write_text("CRUX0_SENTINEL", encoding="utf-8")
    (fake_root / "external" / "crux" / crux_names[1] / "case.json").unlink()
    os.symlink(victim, fake_root / "external" / "crux" / crux_names[1] / "case.json")
    try:
        mod.generate(fake_root, None, None, False, refresh_rbcdc=True, refresh_crux=True)
    except SystemExit as exc:
        assert "symlink" in str(exc), exc
    else:
        raise AssertionError("expected SystemExit on symlinked case.json")
    assert victim.read_text(encoding="utf-8") == "UNTOUCHED"
    assert (rb_first / "case.json").read_text(encoding="utf-8") == "RB_SENTINEL"
    assert (fake_root / "external" / "crux" / crux_names[0] / "case.json").read_text(encoding="utf-8") == "CRUX0_SENTINEL"
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/import_external.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn import_external_full_import_rejects_symlinked_parent_directory() {
    let root = cdc_root();
    let py = r#"
import importlib.util, os, pathlib, subprocess, sys, tempfile

spec = importlib.util.spec_from_file_location("imp", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

with tempfile.TemporaryDirectory() as td_raw:
    td = pathlib.Path(td_raw)
    outside_ext = td / "outside_external"
    (outside_ext / "crux").mkdir(parents=True)
    sentinel = outside_ext / "crux" / "keep.txt"
    sentinel.write_text("UNTOUCHED", encoding="utf-8")
    fake_root = td / "fake_corpus"
    fake_root.mkdir()
    os.symlink(outside_ext, fake_root / "external")

    repo = td / "clean_crux"
    first_crux = next(iter(mod.CRUX))
    (repo / "tests/designs").mkdir(parents=True)
    (repo / f"tests/designs/{first_crux}.v").write_text(f"module {first_crux}; endmodule\n", encoding="utf-8")
    for argv in (
        ["init", str(repo)],
        ["-C", str(repo), "config", "user.email", "t@example.com"],
        ["-C", str(repo), "config", "user.name", "t"],
        ["-C", str(repo), "add", "."],
        ["-C", str(repo), "commit", "-m", "init"],
    ):
        subprocess.run(["git", *argv], check=True, capture_output=True)
    mod.CRUX_COMMIT = subprocess.run(
        ["git", "-C", str(repo), "rev-parse", "HEAD"], check=True, capture_output=True, text=True
    ).stdout.strip()

    try:
        mod.generate(fake_root, None, repo, False)
    except SystemExit as exc:
        assert "symlink" in str(exc), exc
    else:
        raise AssertionError("expected SystemExit on symlinked external parent directory")
    assert sentinel.read_text(encoding="utf-8") == "UNTOUCHED"
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/import_external.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn import_external_full_import_preserves_existing_tree_on_import_failure() {
    let root = cdc_root();
    let py = r#"
import importlib.util, pathlib, subprocess, sys, tempfile

spec = importlib.util.spec_from_file_location("imp", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

with tempfile.TemporaryDirectory() as td_raw:
    td = pathlib.Path(td_raw)
    fake_root = td / "fake_corpus"
    sentinel = fake_root / "external" / "crux" / "keep.txt"
    sentinel.parent.mkdir(parents=True)
    sentinel.write_text("PRESERVED", encoding="utf-8")

    repo = td / "incomplete_crux"
    first_crux = next(iter(mod.CRUX))
    (repo / "tests/designs").mkdir(parents=True)
    (repo / f"tests/designs/{first_crux}.v").write_text(f"module {first_crux}; endmodule\n", encoding="utf-8")
    for argv in (
        ["init", str(repo)],
        ["-C", str(repo), "config", "user.email", "t@example.com"],
        ["-C", str(repo), "config", "user.name", "t"],
        ["-C", str(repo), "add", "."],
        ["-C", str(repo), "commit", "-m", "init"],
    ):
        subprocess.run(["git", *argv], check=True, capture_output=True)
    mod.CRUX_COMMIT = subprocess.run(
        ["git", "-C", str(repo), "rev-parse", "HEAD"], check=True, capture_output=True, text=True
    ).stdout.strip()

    try:
        mod.generate(fake_root, None, repo, False)
    except FileNotFoundError:
        pass
    else:
        raise AssertionError("expected FileNotFoundError on incomplete Crux checkout")
    assert sentinel.read_text(encoding="utf-8") == "PRESERVED"
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/import_external.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cross_oracle_live_rejects_filelist_or_unreplicable_design_inputs() {
    let root = cdc_root();
    let py = r#"
import importlib.util, pathlib, sys

spec = importlib.util.spec_from_file_location("co", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

case_dir = pathlib.Path("/tmp")
ext_bin = pathlib.Path("/bin/false")
rule_map = {"rtl-buddy-cdc": {"CDC-001": {"ours": "CDC-001", "meaning": "m"}}}

for suite, spec_obj, want_status, want_verdict in (
    ("rbcdc", {"design": {"top": "t", "filelist": "rtl.f"}, "constraints": {"sdc": "d.sdc"}}, "tool_error", "tool_error(unsupported-input)"),
    ("rbcdc", {"design": {"top": "t", "files": []}, "constraints": {"sdc": "d.sdc"}}, "tool_error", "tool_error(unsupported-input)"),
    ("rbcdc", {"design": {"top": "t", "files": ["a.sv"], "defines": ["FOO=1"]}, "constraints": {"sdc": "d.sdc"}}, "tool_error", "tool_error(unsupported-input)"),
    ("rbcdc", {"design": {"top": "t", "files": ["a.sv"]}, "constraints": {"config": "c.cdc.json"}}, "tool_error", "tool_error(unsupported-input)"),
    ("crux", {"design": {"top": "t", "files": ["a.sv"]}, "constraints": {"sdc": "d.sdc", "waivers": "w.yaml"}}, "unsupported", "unsupported(waivers)"),
):
    res = mod.run_live_external(ext_bin, suite, case_dir, spec_obj, rule_map, 5.0)
    assert res["status"] == want_status and res["verdict"] == want_verdict, (suite, res)
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/cross_oracle.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn prove_cli_with_unmatched_obligation_filter_exits_nonzero() {
    let root = cdc_root();
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    Command::new(&bin_path)
        .args([
            "prove",
            "--top",
            "v_single_2ff_level",
            "--sdc",
            root.join("corpus/valid/v_single_2ff_level/design.sdc")
                .to_str()
                .unwrap(),
            "--obligation",
            "OBL-FIFO",
            root.join("corpus/valid/v_single_2ff_level/dut.sv")
                .to_str()
                .unwrap(),
        ])
        .assert()
        .code(1)
        .stderr(predicates::str::contains("no `OBL-FIFO` obligations"));
}

#[test]
fn import_external_projects_rejects_missing_registered_project_or_filelist() {
    let root = cdc_root();
    let py = r#"
import importlib.util, pathlib, shutil, sys, tempfile

spec = importlib.util.spec_from_file_location("imp", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
orig_projects = mod.CORPUS / "projects"

for mode in ("missing_filelist", "missing_dir"):
    with tempfile.TemporaryDirectory() as td_raw:
        td = pathlib.Path(td_raw)
        fake_corpus = td / "fake_corpus"
        shutil.copytree(orig_projects, fake_corpus / "projects", symlinks=True)
        mod.CORPUS = fake_corpus
        if mode == "missing_filelist":
            (fake_corpus / "projects/p_router_golden/rtl/filelist.f").unlink()
            sentinel = fake_corpus / "projects/p_router_golden/case.json"
            sentinel.write_text("UNTOUCHED", encoding="utf-8")
        else:
            shutil.rmtree(fake_corpus / "projects/p_router_golden")
        try:
            mod.import_projects(fake_corpus / "projects")
        except SystemExit as exc:
            assert "p_router_golden" in str(exc), (mode, exc)
        else:
            raise AssertionError(f"expected SystemExit for {mode}")
        if mode == "missing_filelist":
            assert sentinel.read_text(encoding="utf-8") == "UNTOUCHED"
        else:
            assert not (fake_corpus / "projects/p_router_golden").exists()
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/import_external.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn doctor_cli_marks_failing_required_tool_unavailable_and_exits_nonzero() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().expect("tempdir");
    let fake_bin = tmp.path().join("bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let broken_yosys = fake_bin.join("yosys");
    fs::write(
        &broken_yosys,
        "#!/bin/sh\nprintf 'yosys: missing shared library\\n' >&2\nexit 127\n",
    )
    .unwrap();
    let mut perms = fs::metadata(&broken_yosys).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&broken_yosys, perms).unwrap();

    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let out = StdCommand::new(&bin_path)
        .arg("doctor")
        .env("OSS_CAD_SUITE", tmp.path())
        .output()
        .expect("run cdc-verify doctor");
    assert_eq!(out.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&out.stdout).expect("doctor JSON");
    assert_eq!(doc["yosys"]["available"], false);
}

#[test]
fn import_external_atomic_replace_dir_preserves_shared_directory_permissions() {
    let root = cdc_root();
    let py = r#"
import importlib.util, os, pathlib, stat, sys, tempfile

spec = importlib.util.spec_from_file_location("imp", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

with tempfile.TemporaryDirectory() as td_raw:
    td = pathlib.Path(td_raw)
    for label, precreate, parent_mode, dst_mode, want_mode in (
        ("p_fresh", False, 0o2755, None, 0o2755),
        ("p_existing", True, 0o755, 0o2750, 0o2750),
    ):
        parent = td / label
        parent.mkdir()
        os.chmod(parent, parent_mode)
        dst = parent / "suite"
        if precreate:
            dst.mkdir()
            os.chmod(dst, dst_mode)
        mod._atomic_replace_dir(dst, parent, lambda s, v=label: (s / "a.txt").write_text(v, encoding="utf-8"))
        assert stat.S_IMODE(dst.stat().st_mode) == want_mode, (label, oct(dst.stat().st_mode))
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/import_external.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn import_external_atomic_replace_dir_rejects_existing_non_directory_target() {
    let root = cdc_root();
    let py = r#"
import importlib.util, pathlib, sys, tempfile

spec = importlib.util.spec_from_file_location("imp", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

with tempfile.TemporaryDirectory() as td_raw:
    td = pathlib.Path(td_raw)
    sentinel = td / "suite"
    sentinel.write_text("keep-me", encoding="utf-8")
    raised = False
    try:
        mod._atomic_replace_dir(sentinel, td, lambda s: (s / "a.txt").write_text("x", encoding="utf-8"))
    except SystemExit as exc:
        raised = "non-directory" in str(exc)
    assert raised, "expected SystemExit mentioning non-directory destination"
    assert sentinel.is_file() and sentinel.read_text(encoding="utf-8") == "keep-me"
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/import_external.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cross_oracle_live_crux_reports_waived_case_unsupported_without_blocking_unwaived_cases() {
    use std::os::unix::fs::PermissionsExt;

    let root = cdc_root();
    let tmp = tempfile::tempdir().expect("tempdir");
    let ext_root = tmp.path().join("ext");
    for name in ["realistic_soc", "simple_sync"] {
        let src = root.join("corpus/external/crux").join(name);
        let dst = ext_root.join("crux").join(name);
        fs::create_dir_all(&dst).unwrap();
        for entry in fs::read_dir(&src).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), dst.join(entry.file_name())).unwrap();
        }
    }
    let mock_crux = tmp.path().join("mock_crux.sh");
    fs::write(&mock_crux, "#!/bin/sh\nprintf 'PASS\\n'\nexit 0\n").unwrap();
    let mut perms = fs::metadata(&mock_crux).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock_crux, perms).unwrap();

    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    for (filter_args, out_name, want_rc, want_needle) in [
        (vec![], "live_crux_suite.md", 0, "| `crux.realistic_soc` |"),
        (
            vec!["--filter", "crux.realistic_soc"],
            "live_crux_waived_only.md",
            2,
            "matched 0 live-comparable external cases",
        ),
    ] {
        let out_md = tmp.path().join(out_name);
        let mut args = vec![
            "--mode",
            "live",
            "--cdc-verify-bin",
            bin_path.to_str().unwrap(),
            "--corpus-external",
            ext_root.to_str().unwrap(),
            "--crux-bin",
            mock_crux.to_str().unwrap(),
            "--out",
            out_md.to_str().unwrap(),
        ];
        args.extend(filter_args);
        let out = run_cross_oracle(&args);
        assert_eq!(
            out.status.code(),
            Some(want_rc),
            "{out_name}: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let md = fs::read_to_string(&out_md).unwrap();
        assert!(md.contains(want_needle), "{out_name}:\n{md}");
        if want_rc == 0 {
            assert!(
                md.contains("`unsupported(waivers)` (`-`) | `UNSUPPORTED` |")
                    && md.contains("| `crux.simple_sync` |")
                    && md.contains("| `MATCH` |"),
                "{md}"
            );
        }
    }
}

#[test]
fn cross_oracle_load_external_specs_rejects_unrecognized_suite_prefix() {
    let root = cdc_root();
    let py = r#"
import importlib.util, json, pathlib, sys, tempfile

spec = importlib.util.spec_from_file_location("xo", sys.argv[1])
xo = importlib.util.module_from_spec(spec)
spec.loader.exec_module(xo)

for bad_id in ("typo.c1", "bare_case", "rbcdc.", ".c1"):
    with tempfile.TemporaryDirectory() as td_raw:
        d = pathlib.Path(td_raw) / "external" / "typo" / "c1"
        d.mkdir(parents=True)
        (d / "case.json").write_text(json.dumps({"id": bad_id}), encoding="utf-8")
        try:
            xo.load_external_specs(pathlib.Path(td_raw) / "external")
        except ValueError as exc:
            assert "unrecognized external suite prefix" in str(exc), (bad_id, exc)
        else:
            raise AssertionError(f"expected ValueError for {bad_id}")
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/cross_oracle.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cross_oracle_run_live_external_rejects_unrecognized_suite_name() {
    let root = cdc_root();
    let py = r#"
import importlib.util, pathlib, sys

spec = importlib.util.spec_from_file_location("xo", sys.argv[1])
xo = importlib.util.module_from_spec(spec)
spec.loader.exec_module(xo)

try:
    xo.run_live_external(pathlib.Path("/bin/true"), "typo", pathlib.Path("."), {}, {}, 5.0)
except ValueError as exc:
    assert "unrecognized external suite" in str(exc), exc
else:
    raise AssertionError("expected ValueError for unrecognized live suite")
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/cross_oracle.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn mutator_trees_equal_checks_default_ignored_entries() {
    let root = cdc_root();
    let py = r#"
import importlib.util, pathlib, sys, tempfile

mut_dir = pathlib.Path(sys.argv[1])
sys.path.insert(0, str(mut_dir))
spec = importlib.util.spec_from_file_location("gm", mut_dir / "generate_mutants.py")
gm = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gm)

with tempfile.TemporaryDirectory() as td_raw:
    td = pathlib.Path(td_raw)
    for label, extra_name, want_needle in [
        ("equal_trees", None, None),
        ("extra_rcs_entry", "RCS", "only in committed"),
    ]:
        a = td / label / "a"
        b = td / label / "b"
        a.mkdir(parents=True)
        b.mkdir(parents=True)
        (a / "case.json").write_text("{}", encoding="utf-8")
        (b / "case.json").write_text("{}", encoding="utf-8")
        if extra_name is not None:
            (a / extra_name).write_text("ignored_by_dircmp", encoding="utf-8")
        diffs = gm._trees_equal(a, b)
        if want_needle is None:
            assert diffs == [], (label, diffs)
        else:
            assert any(want_needle in d for d in diffs), (label, diffs)
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/mutator"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn import_external_rejects_sparse_rbcdc_checkout_and_preserves_existing_corpus() {
    let root = cdc_root();
    let py = r#"
import importlib.util, pathlib, subprocess, sys, tempfile

spec = importlib.util.spec_from_file_location("imp", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

with tempfile.TemporaryDirectory() as td_raw:
    td = pathlib.Path(td_raw)
    repo = td / "sparse_rbcdc"
    for name in ("good_alpha", "good_beta"):
        d = repo / "tests" / "fixtures" / name
        d.mkdir(parents=True)
        (d / f"{name}.sv").write_text(f"module {name}(input logic clk); endmodule\n", encoding="utf-8")
        (d / f"{name}.sdc").write_text("create_clock -name clk -period 10 [get_ports clk]\n", encoding="utf-8")
        (d / "README.md").write_text("**Status:** PASS\n", encoding="utf-8")
    for argv in (
        ["init", str(repo)],
        ["-C", str(repo), "config", "user.email", "t@example.com"],
        ["-C", str(repo), "config", "user.name", "t"],
        ["-C", str(repo), "add", "."],
        ["-C", str(repo), "commit", "-m", "init"],
        ["-C", str(repo), "sparse-checkout", "set", "tests/fixtures/good_alpha"],
    ):
        subprocess.run(["git", *argv], check=True, capture_output=True)
    assert not (repo / "tests/fixtures/good_beta").exists()
    mod.RBCDC_COMMIT = subprocess.run(
        ["git", "-C", str(repo), "rev-parse", "HEAD"], check=True, capture_output=True, text=True
    ).stdout.strip()

    fake_corpus = td / "out_corpus"
    sentinel = fake_corpus / "external" / "rbcdc" / "keep.txt"
    sentinel.parent.mkdir(parents=True)
    sentinel.write_text("PRESERVED", encoding="utf-8")
    try:
        mod.generate(fake_corpus, repo, None, False)
    except SystemExit as exc:
        assert "good_beta" in str(exc), exc
    else:
        raise AssertionError("expected SystemExit on sparse rtl-buddy-cdc checkout")
    assert sentinel.read_text(encoding="utf-8") == "PRESERVED"
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/import_external.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cross_oracle_rejects_fixture_origin_provenance_mismatch_with_rule_map() {
    let root = cdc_root();
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");

    for (label, patch_field, patch_val) in [
        (
            "stale_commit",
            "commit",
            "0000000000000000000000000000000000000000",
        ),
        (
            "wrong_repo",
            "repo",
            "https://example.invalid/wrong-crux.git",
        ),
        ("wrong_license", "license", "GPL-3.0-only"),
    ] {
        let ext_root = tmp.path().join(label);
        let src = root.join("corpus/external/crux/simple_sync");
        let dst = ext_root.join("crux/simple_sync");
        fs::create_dir_all(&dst).unwrap();
        for entry in fs::read_dir(&src).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), dst.join(entry.file_name())).unwrap();
        }
        let case_path = dst.join("case.json");
        let mut case_doc: Value =
            serde_json::from_str(&fs::read_to_string(&case_path).unwrap()).unwrap();
        case_doc["origin"][patch_field] = Value::String(patch_val.into());
        fs::write(&case_path, serde_json::to_string_pretty(&case_doc).unwrap()).unwrap();

        let out_md = tmp.path().join(format!("{label}.md"));
        let out = run_cross_oracle(&[
            "--mode",
            "upstream",
            "--cdc-verify-bin",
            bin_path.to_str().unwrap(),
            "--corpus-external",
            ext_root.to_str().unwrap(),
            "--out",
            out_md.to_str().unwrap(),
        ]);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{label}: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let md = fs::read_to_string(&out_md).unwrap();
        assert!(
            md.contains(&format!("origin.{patch_field}")) && md.contains("TOOL_ERROR"),
            "{label}:\n{md}"
        );
    }
}

#[test]
fn import_external_refresh_rbcdc_meta_rejects_missing_readme_for_rule_citing_fixture() {
    let root = cdc_root();
    let py = r#"
import importlib.util, pathlib, shutil, sys, tempfile

spec = importlib.util.spec_from_file_location("imp", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
real_rbcdc = pathlib.Path(sys.argv[2])

with tempfile.TemporaryDirectory() as td_raw:
    rb_copy = pathlib.Path(td_raw) / "rbcdc"
    shutil.copytree(real_rbcdc, rb_copy)
    target = rb_copy / "good_2ff_sync"
    orig_case_bytes = (target / "case.json").read_bytes()
    (target / "README.md").unlink()

    raised = False
    try:
        mod.refresh_rbcdc_meta(rb_copy)
    except SystemExit as exc:
        raised = "good_2ff_sync" in str(exc) and "README.md" in str(exc)
    assert raised, "expected SystemExit on missing README.md for rule-citing fixture"
    assert (target / "case.json").read_bytes() == orig_case_bytes
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/import_external.py"))
        .arg(root.join("corpus/external/rbcdc"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn import_external_refresh_rbcdc_meta_accepts_readme_less_fixture_without_readme_metadata() {
    let root = cdc_root();
    let py = r#"
import importlib.util, json, pathlib, shutil, sys, tempfile

spec = importlib.util.spec_from_file_location("imp", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
real_rbcdc = pathlib.Path(sys.argv[2])

with tempfile.TemporaryDirectory() as td_raw:
    rb_copy = pathlib.Path(td_raw) / "rbcdc"
    shutil.copytree(real_rbcdc, rb_copy)
    target = rb_copy / "wide_bus_lane_crossing"
    (target / "README.md").unlink(missing_ok=True)
    seed_doc = mod._build_rbcdc_case("wide_bus_lane_crossing", target)
    assert seed_doc["origin"]["upstream_rules"] == []
    assert seed_doc["description"].endswith("(upstream status: n/a)")
    (target / "case.json").write_text(json.dumps(seed_doc, indent=2) + "\n", encoding="utf-8")

    mod.refresh_rbcdc_meta(rb_copy)
    refreshed = json.loads((target / "case.json").read_text(encoding="utf-8"))
    assert refreshed["origin"]["upstream_rules"] == []
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/import_external.py"))
        .arg(root.join("corpus/external/rbcdc"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cross_oracle_rejects_duplicate_or_incomplete_qualify_case_selection() {
    let root = cdc_root();
    let py = r#"
import importlib.util, pathlib, sys

spec = importlib.util.spec_from_file_location("co", sys.argv[1])
co = importlib.util.module_from_spec(spec)
spec.loader.exec_module(co)

specs = {
    "crux.simple_sync": (pathlib.Path("."), {}),
    "crux.simple_cdc": (pathlib.Path("."), {}),
    "rbcdc.good_2ff_sync": (pathlib.Path("."), {}),
    "rbcdc.group/case": (pathlib.Path("."), {}),
}

cases = [
    (
        ["crux.simple_sync", "crux.simple_cdc", "rbcdc.good_2ff_sync", "rbcdc.group/case"],
        None,
        set(specs),
        None,
    ),
    (["crux.simple_sync", "crux.simple_sync"], "crux.simple_sync", None, "duplicate"),
    (["crux.simple_sync", "crux.simple_cdc"], None, None, "omitted"),
    (["crux.simple_sync"], "crux.simple_sync", {"crux.simple_sync"}, None),
    (["crux.simple_sync"], "**/crux.simple_sync", {"crux.simple_sync"}, None),
    (
        ["rbcdc.good_2ff_sync", "rbcdc.group/case"],
        "rbcdc.*",
        {"rbcdc.good_2ff_sync", "rbcdc.group/case"},
        None,
    ),
    (
        ["crux.simple_sync", "crux.simple_cdc"],
        "crux.{simple_sync,simple_cdc}",
        {"crux.simple_sync", "crux.simple_cdc"},
        None,
    ),
    (["crux.simple_cdc"], "crux.simple_sync", None, "unexpected"),
    (["crux.simple_sync"], "crux.simple_*", None, "omitted"),
    (["crux.simple_sync"], "[unclosed", None, "invalid `--filter` glob"),
]
for raw_ids, filt, want_ids, want_err in cases:
    doc = {"cases": [{"id": cid} for cid in raw_ids]}
    got_ids, got_err = co.validate_qualify_selection(doc, specs, filt)
    if want_err is None:
        assert got_err is None and got_ids == want_ids, (raw_ids, filt, got_ids, got_err)
    else:
        assert got_ids is None and got_err is not None and want_err in got_err, (
            raw_ids,
            filt,
            got_ids,
            got_err,
        )

rule_map = {
    "sources": {
        "crux": {"repo": "https://example.invalid/crux", "commit": "0" * 40, "license": "Apache-2.0"}
    },
    "crux": {},
}
active_spec = {
    "status": "active",
    "kind": "buggy",
    "origin": {
        "repo": "https://example.invalid/crux",
        "commit": "0" * 40,
        "license": "Apache-2.0",
        "upstream_rules": [],
        "upstream_expected_rules": [],
        "upstream_silent_rules": [],
    },
}
_, _, _, errs, _ = co.audit_upstream_expectations(
    {
        "summary": {"external_precision": 1.0, "false_positives": [], "false_negatives": []},
        "cases": [{"id": "crux.simple_cdc", "status": "skip", "kind": "buggy", "outcome": "skipped", "runs": []}],
    },
    {"crux.simple_cdc": (pathlib.Path("."), active_spec)},
    rule_map,
)
assert any("disagrees with case.json" in e for e in errs), errs
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/tools/cross_oracle.py"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let all_ids = [
        "crux.simple_sync",
        "crux.simple_cdc",
        "rbcdc.good_2ff_sync",
        "rbcdc.group/case",
    ];
    for (pat, want) in [
        ("rbcdc.*", &["rbcdc.good_2ff_sync", "rbcdc.group/case"][..]),
        ("**/crux.simple_sync", &["crux.simple_sync"][..]),
        (
            "crux.{simple_sync,simple_cdc}",
            &["crux.simple_sync", "crux.simple_cdc"][..],
        ),
    ] {
        let matcher = globset::Glob::new(pat).unwrap().compile_matcher();
        let rust_matched: Vec<&str> = all_ids
            .iter()
            .copied()
            .filter(|id| matcher.is_match(id))
            .collect();
        assert_eq!(rust_matched, want, "rust glob mismatch on `{pat}`");
    }
}

#[test]
fn mutator_rejects_annotation_only_difference_from_seed() {
    let root = cdc_root();
    let py = r#"
import importlib.util, pathlib, sys

mut_dir = pathlib.Path(sys.argv[1])
sys.path.insert(0, str(mut_dir))
spec = importlib.util.spec_from_file_location("gm", mut_dir / "generate_mutants.py")
gm = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gm)

seed_sv = (
    "module m(input logic clk, d, output logic q);\n"
    "  //@mut-begin site=latch_cap id=x clk=clk q=q src=d\n"
    "  always_ff @(posedge clk) q <= d; //@mut site=sync_s1 id=x dst=q src=d\n"
    "  //@mut-end\n"
    "endmodule\n"
)
stripped_only = gm.strip_mut_annotations(seed_sv)
assert stripped_only != seed_sv

raised = False
try:
    gm.ensure_mutated_rtl("m_x__m01", "v_x", seed_sv, stripped_only)
except SystemExit as exc:
    raised = "identical RTL" in str(exc)
assert raised, "annotation-only removal must be rejected as identical RTL"
"#;
    let out = StdCommand::new("python3")
        .args(["-B", "-c", py])
        .arg(root.join("corpus/mutator"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cross_oracle_live_reports_local_only_rules_separately_from_match() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_path = assert_cmd::cargo::cargo_bin("cdc-verify");
    let mock_rbcdc = write_exec_script(
        tmp.path(),
        "mock_rbcdc_local_only.sh",
        "#!/usr/bin/env bash\n\
         if [[ \"$*\" == *\"icg_port_enable\"* ]]; then\n\
           exit 0\n\
         fi\n\
         echo 'error [CDC-001]'\n\
         exit 1\n",
    );

    for (case_id, want_audit) in [
        ("rbcdc.bad_virtual_clock_io", "`LOCAL_ONLY(CDC-011)`"),
        ("rbcdc.inferred_fwd_clock", "`MATCH`"),
        (
            "rbcdc.bad_case_analysis_mode_sel1",
            "`LOCAL_ONLY(SETUP-003)`",
        ),
        ("rbcdc.icg_port_enable", "`MATCH`"),
    ] {
        let out_md = tmp.path().join(format!("{case_id}.md"));
        let out = run_cross_oracle(&[
            "--mode",
            "live",
            "--cdc-verify-bin",
            bin_path.to_str().unwrap(),
            "--rtl-buddy-bin",
            mock_rbcdc.to_str().unwrap(),
            "--filter",
            case_id,
            "--out",
            out_md.to_str().unwrap(),
        ]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{case_id}: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let md = fs::read_to_string(&out_md).unwrap();
        assert!(
            md.contains(&format!("| `{case_id}` |")) && md.contains(want_audit),
            "{case_id} expected {want_audit}:\n{md}"
        );
    }
}
