//! Clock/reset setup and Flop Census integration tests:
//! - Full flip-flop domain coverage on multi-clock router and crossbar designs
//! - Clock tree features: inverter, clock mux + `set_case_analysis`, divider FF, reset synchronizer
//! - Setup negative checks: `SETUP-001..005`
//! - CLI smoke checks (`doctor`, `validate-config`, `setup`)

use cdc_verifier::config::CdcConfig;
use cdc_verifier::eda::yosys::{elaborate_rtl, ElaborateOptions, FrontendKind};
use cdc_verifier::ir::netlist::Netlist;
use cdc_verifier::model::{ClockRelation, RunProfile, Severity};
use cdc_verifier::setup::census::{run_setup, SetupOptions};
use cdc_verifier::setup::sdc::SdcConstraints;
use indexmap::IndexMap;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn elaborate_inline_sv(top: &str, sv: &str) -> (tempfile::TempDir, Netlist) {
    let tmp = tempfile::Builder::new()
        .prefix("cdc-setup-")
        .tempdir()
        .unwrap();
    let sv_path = tmp.path().join(format!("{top}.sv"));
    fs::write(&sv_path, sv).unwrap();

    let opts = ElaborateOptions {
        top_module: top.to_string(),
        rtl_files: vec![sv_path],
        filelist: None,
        include_dirs: vec![],
        defines: vec![],
        parameters: IndexMap::new(),
        frontend: FrontendKind::Auto,
        slang_flags: vec![],
        yosys_bin: None,
        slang_plugin: None,
        emit_rtlil: false,
        timeout_sec: 30,
    };
    let art = elaborate_rtl(&opts, tmp.path()).expect("yosys elaboration must succeed");
    let nl = Netlist::from_yosys_json_file(&art.json_path, Some(top)).expect("load IR");
    (tmp, nl)
}

fn assert_golden_project_100_percent_flop_coverage(
    cfg_rel: &str,
    fl_rel: &str,
    min_flops: usize,
    expected_domains: &[&str],
) {
    let cfg_path = crate_root().join(cfg_rel);
    let fl_path = crate_root().join(fl_rel);

    let cfg = CdcConfig::load(&cfg_path).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let art = elaborate_rtl(
        &ElaborateOptions {
            top_module: cfg.top_module.clone(),
            rtl_files: vec![],
            filelist: Some(fl_path),
            include_dirs: vec![],
            defines: vec![],
            parameters: cfg.parameters.clone(),
            frontend: FrontendKind::Auto,
            slang_flags: vec![],
            yosys_bin: None,
            slang_plugin: None,
            emit_rtlil: false,
            timeout_sec: 60,
        },
        tmp.path(),
    )
    .unwrap_or_else(|e| panic!("elaborate {}: {e}", cfg.top_module));

    let t0 = Instant::now();
    let nl = Netlist::from_yosys_json_file(&art.json_path, Some(&cfg.top_module)).unwrap();
    let res = run_setup(
        &nl,
        Some(&cfg),
        None,
        SetupOptions {
            profile: RunProfile::Benchmark,
            clock_trace_depth: 16,
        },
    );
    let ir_and_setup_ms = t0.elapsed().as_millis();

    assert!(
        res.summary.total_flops >= min_flops,
        "expected >= {min_flops} FFs, got {}",
        res.summary.total_flops
    );
    assert_eq!(
        res.summary.unassigned_flops, 0,
        "unassigned FFs: {:?}",
        res.summary.unassigned_flop_names
    );
    assert_eq!(res.summary.assigned_flops, res.summary.total_flops);
    assert_eq!(res.summary.multi_clock_flops, 0);
    assert_eq!(res.summary.total_latches, 0);
    assert!(
        res.summary.unconstrained_input_ports.is_empty(),
        "unconstrained inputs: {:?}",
        res.summary.unconstrained_input_ports
    );
    assert!(
        !res.has_blocking_errors(),
        "findings: {:?}",
        res.summary.findings
    );
    for &d in expected_domains {
        assert!(
            *res.summary.flops_by_domain.get(d).unwrap_or(&0) > 0,
            "domain {d} should have FFs"
        );
    }
    let budget_ms = if cfg!(debug_assertions) { 2500 } else { 500 };
    assert!(
        ir_and_setup_ms < budget_ms,
        "IR load + setup should be < {budget_ms}ms, took {ir_and_setup_ms}ms"
    );
}

#[test]
fn real_design_gals_router_achieves_100_percent_flop_coverage() {
    assert_golden_project_100_percent_flop_coverage(
        "corpus/projects/p_router_golden/gals_async_vc_router_5p.cdc.json",
        "corpus/projects/p_router_golden/rtl/filelist.f",
        500,
        &["P0", "P1", "P2", "P3", "P4"],
    );
}

#[test]
fn real_design_axi4l_xbar_achieves_100_percent_flop_coverage() {
    assert_golden_project_100_percent_flop_coverage(
        "corpus/projects/p_xbar_golden/axi4l_async_xbar_4x4.cdc.json",
        "corpus/projects/p_xbar_golden/rtl/filelist.f",
        1000,
        &["S0", "S1", "S2", "S3", "M0", "M1", "M2", "M3"],
    );
}

#[test]
fn sdc_case_analysis_clock_mux_divider_and_reset_sync_chain() {
    let sv = r#"
module clk_rst_features(
    input  logic clk_a,
    input  logic clk_b,
    input  logic test_mode,
    input  logic rst_n,
    input  logic d_in,
    output logic q_mux,
    output logic q_div
);
    // Clock mux pinned by set_case_analysis 0 [get_ports test_mode] -> clk_a
    wire mux_clk = test_mode ? clk_b : clk_a;

    // 2-stage async-assert, sync-deassert reset synchronizer in clk_a
    logic r1, r2;
    always_ff @(posedge mux_clk or negedge rst_n) begin
        if (!rst_n) begin
            r1 <= 1'b0;
            r2 <= 1'b0;
        end else begin
            r1 <= 1'b1;
            r2 <= r1;
        end
    end

    // Clock divider FF in clk_a
    logic div_clk;
    always_ff @(posedge mux_clk or negedge r2) begin
        if (!r2) div_clk <= 1'b0;
        else div_clk <= ~div_clk;
    end

    always_ff @(posedge mux_clk or negedge r2) begin
        if (!r2) q_mux <= 1'b0;
        else q_mux <= d_in;
    end

    always_ff @(posedge div_clk or negedge r2) begin
        if (!r2) q_div <= 1'b0;
        else q_div <= q_mux;
    end
endmodule
"#;
    let (_tmp, nl) = elaborate_inline_sv("clk_rst_features", sv);

    for (
        label,
        sdc_src,
        want_multi,
        want_clk_a_flops,
        want_clk_b_flops,
        want_rst_chains,
        want_setup_004,
    ) in [
        (
            "pinned_case_analysis",
            "create_clock -name CLK_A -period 10.0 [get_ports clk_a]\n\
             create_clock -name CLK_B -period 7.0  [get_ports clk_b]\n\
             set_clock_groups -asynchronous -group {CLK_A} -group {CLK_B}\n\
             set_case_analysis 0 [get_ports test_mode]\n\
             set_input_delay -clock CLK_A 1.0 [get_ports {d_in rst_n test_mode}]\n",
            0usize,
            5usize,
            0usize,
            1usize,
            false,
        ),
        (
            "unpinned_mux",
            "create_clock -name CLK_A -period 10.0 [get_ports clk_a]\n\
             create_clock -name CLK_B -period 7.0  [get_ports clk_b]\n\
             set_clock_groups -asynchronous -group {CLK_A} -group {CLK_B}\n",
            5usize,
            5usize,
            5usize,
            0usize,
            true,
        ),
    ] {
        let sdc = SdcConstraints::parse(sdc_src).unwrap();
        let res = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
        assert_eq!(res.summary.unassigned_flops, 0, "{label}");
        assert_eq!(res.summary.multi_clock_flops, want_multi, "{label}");
        assert_eq!(
            res.summary.flops_by_domain.get("CLK_A").copied(),
            Some(want_clk_a_flops),
            "{label}"
        );
        assert_eq!(
            res.summary.flops_by_domain.get("CLK_B").copied(),
            Some(want_clk_b_flops),
            "{label}"
        );
        assert_eq!(res.summary.reset_sync_chains, want_rst_chains, "{label}");
        assert_eq!(
            res.summary.findings.iter().any(|f| f.code == "SETUP-004"),
            want_setup_004,
            "{label}: {:?}",
            res.summary.findings
        );
        let a = res.domain_map.domain_by_name["CLK_A"];
        let b = res.domain_map.domain_by_name["CLK_B"];
        assert_eq!(
            res.domain_map.relation(a, b),
            ClockRelation::Asynchronous,
            "{label}"
        );
    }
}

#[test]
fn setup_negative_cases_trigger_setup_001_002_003_005() {
    let sv = r#"
module bad_setup(
    input  logic clk_decl,
    input  logic clk_undecl,
    input  logic en,
    input  logic d_unconstrained,
    output logic q1,
    output logic q2,
    output logic qlatch
);
    always_ff @(posedge clk_decl) q1 <= d_unconstrained;
    always_ff @(posedge clk_undecl) q2 <= q1;
    always_latch begin
        if (en) qlatch = d_unconstrained;
    end
endmodule
"#;
    let (_tmp, nl) = elaborate_inline_sv("bad_setup", sv);
    let sdc =
        SdcConstraints::parse("create_clock -name C0 -period 10.0 [get_ports clk_decl]").unwrap();

    for (profile, expected) in [
        (
            RunProfile::Benchmark,
            &[
                ("SETUP-001", Severity::Error),
                ("SETUP-002", Severity::Error),
                ("SETUP-003", Severity::Error),
                ("SETUP-005", Severity::Error),
            ][..],
        ),
        (
            RunProfile::Engineer,
            &[
                ("SETUP-001", Severity::Error),
                ("SETUP-002", Severity::Warning),
                ("SETUP-003", Severity::Warning),
                ("SETUP-005", Severity::Warning),
            ][..],
        ),
    ] {
        let res = run_setup(
            &nl,
            None,
            Some(&sdc),
            SetupOptions {
                profile,
                clock_trace_depth: 16,
            },
        );
        if profile == RunProfile::Benchmark {
            assert_eq!(res.summary.assigned_flops, 1);
            assert_eq!(res.summary.unassigned_flops, 1);
            assert_eq!(res.summary.total_latches, 1);
        }
        for &(code, sev) in expected {
            assert!(
                res.summary
                    .findings
                    .iter()
                    .any(|f| f.code == code && f.severity == sev),
                "profile={profile:?} expected {sev:?} for {code}, findings: {:?}",
                res.summary.findings
            );
        }
    }
}

#[test]
fn cli_doctor_reports_toolchain_status() {
    use assert_cmd::Command;

    Command::cargo_bin("cdc-verify")
        .unwrap()
        .arg("doctor")
        .assert()
        .success()
        .stdout(predicates::str::contains("yosys-slang"));
}

#[test]
fn cli_validate_config_accepts_example_config() {
    use assert_cmd::Command;

    Command::cargo_bin("cdc-verify")
        .unwrap()
        .args([
            "validate-config",
            crate_root()
                .join("corpus/projects/p_xbar_golden/axi4l_async_xbar_4x4.cdc.json")
                .to_str()
                .unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("\"valid\": true"));
}

#[test]
fn generated_clock_resolves_master_from_source_without_master_clock_flag() {
    use cdc_verifier::structural::classifier::run_structural_analysis;
    use cdc_verifier::structural::sync_detect::StructuralOptions;

    let sv = r#"
module genclk_source_only (
    input  logic clk_a,
    input  logic clk_b,
    input  logic sel,
    input  logic rst_n,
    input  logic d_in,
    output logic same_root_q,
    output logic unsync_async_q
);
    wire clk_mux = sel ? clk_b : clk_a;
    logic div_q, div_src_q;
    always_ff @(posedge clk_mux or negedge rst_n)
        if (!rst_n) div_q <= 1'b0; else div_q <= ~div_q;
    always_ff @(posedge div_q or negedge rst_n) begin
        if (!rst_n) begin
            div_src_q   <= 1'b0;
            same_root_q <= 1'b0;
        end else begin
            div_src_q   <= d_in;
            same_root_q <= d_in;
        end
    end
    always_ff @(posedge clk_b or negedge rst_n)
        if (!rst_n) unsync_async_q <= 1'b0; else unsync_async_q <= div_src_q;
endmodule
"#;
    let (_tmp, nl) = elaborate_inline_sv("genclk_source_only", sv);
    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         create_generated_clock -name clk_div2 -source [get_nets clk_mux] -divide_by 2 [get_pins div_q_reg/Q]\n\
         set_case_analysis 0 [get_ports sel]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports {rst_n d_in}]\n",
    )
    .unwrap();
    let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
    let div_dom = setup
        .domain_map
        .domains
        .iter()
        .find(|d| d.name == "clk_div2")
        .expect("clk_div2 domain");
    assert_eq!(div_dom.period_ns, Some(20.0));
    assert!(div_dom.master.is_some());
    assert!(
        !setup.summary.findings.iter().any(|f| f.code == "SETUP-002"),
        "resolved -source must not emit SETUP-002: {:?}",
        setup.summary.findings
    );

    let plan = run_structural_analysis(&nl, &setup, &StructuralOptions::default());
    assert!(
        plan.hard_violations.iter().any(|f| f.code == "CDC-002"
            && f.src_domain.as_deref() == Some("clk_div2")
            && f.dst_domain.as_deref() == Some("clk_b")
            && f.sink == "unsync_async_q"),
        "clk_div2 derived from clk_a via -source must inherit asynchronous relation to clk_b: {:?}",
        plan.hard_violations
    );
    assert!(
        !plan.hard_violations.iter().any(|f| f.sink == "same_root_q"),
        "clk_a -> clk_div2 shares root master clk_a and must not be flagged: {:?}",
        plan.hard_violations
    );
}

#[test]
fn generated_clock_unresolved_or_ambiguous_source_emits_setup_002() {
    let sv = r#"
module genclk_ambig (
    input  logic clk_a,
    input  logic clk_b,
    input  logic sel,
    output logic div_q
);
    wire clk_mux = sel ? clk_b : clk_a;
    always_ff @(posedge clk_mux) div_q <= ~div_q;
endmodule
"#;
    let (_tmp, nl) = elaborate_inline_sv("genclk_ambig", sv);

    for (tag, sdc_src) in [
        (
            "ambiguous_mux_without_case_analysis",
            "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
             create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
             create_generated_clock -name clk_div2 -source [get_nets clk_mux] -divide_by 2 [get_pins div_q_reg/Q]\n",
        ),
        (
            "unresolved_source",
            "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
             create_generated_clock -name clk_div2 -source [get_ports missing_clk] -divide_by 2 [get_pins div_q_reg/Q]\n",
        ),
        (
            "unknown_master_clock",
            "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
             create_generated_clock -name clk_div2 -master_clock typo_clk -source [get_ports clk_a] -divide_by 2 [get_pins div_q_reg/Q]\n",
        ),
    ] {
        let sdc = SdcConstraints::parse(sdc_src).unwrap();
        for (profile, want_sev) in [
            (RunProfile::Engineer, Severity::Warning),
            (RunProfile::Benchmark, Severity::Error),
        ] {
            let res = run_setup(
                &nl,
                None,
                Some(&sdc),
                SetupOptions {
                    profile,
                    clock_trace_depth: 16,
                },
            );
            assert!(
                res.summary
                    .findings
                    .iter()
                    .any(|f| f.code == "SETUP-002" && f.severity == want_sev),
                "expected SETUP-002 {want_sev:?} in {profile:?} mode for `{tag}`, got: {:?}",
                res.summary.findings
            );
        }
    }
}

#[test]
fn sdc_port_selectors_respect_nonzero_offset_and_ascending_upto_ranges() {
    use cdc_verifier::structural::classifier::run_structural_analysis;
    use cdc_verifier::structural::sync_detect::StructuralOptions;

    let sv = r#"
module offset_and_upto_ports (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic [7:4] desc_in,
    input  logic [0:3] asc_in,
    output logic       q_desc4_a,
    output logic       q_desc7_b,
    output logic       q_asc0_a,
    output logic       q_asc3_b
);
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin q_desc4_a <= 1'b0; q_asc0_a <= 1'b0; end
        else        begin q_desc4_a <= desc_in[4]; q_asc0_a <= asc_in[0]; end
    end
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin q_desc7_b <= 1'b0; q_asc3_b <= 1'b0; end
        else        begin q_desc7_b <= desc_in[7]; q_asc3_b <= asc_in[3]; end
    end
endmodule
"#;
    let (_tmp, nl) = elaborate_inline_sv("offset_and_upto_ports", sv);
    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports {rst_n desc_in[4] desc_in[5:6] asc_in[0] asc_in[1:2]}]\n\
         set_input_delay -clock clk_b 1.0 [get_ports {desc_in[7] asc_in[3]}]\n\
         set_output_delay -clock clk_a 1.0 [get_ports {q_desc4_a q_asc0_a}]\n\
         set_output_delay -clock clk_b 1.0 [get_ports {q_desc7_b q_asc3_b}]\n",
    )
    .unwrap();
    let setup = run_setup(
        &nl,
        None,
        Some(&sdc),
        SetupOptions {
            profile: RunProfile::Benchmark,
            clock_trace_depth: 16,
        },
    );
    assert!(
        setup.summary.findings.is_empty(),
        "expected zero setup findings when [7:4] and [0:3] lanes are constrained by HDL index: {:?}",
        setup.summary.findings
    );
    let plan = run_structural_analysis(
        &nl,
        &setup,
        &StructuralOptions {
            profile: RunProfile::Benchmark,
            ..StructuralOptions::default()
        },
    );
    assert!(
        plan.hard_violations.is_empty(),
        "desc_in[4]/asc_in[0] (clk_a) and desc_in[7]/asc_in[3] (clk_b) must map to the exact matching flops without cross-domain mismatch: {:?}",
        plan.hard_violations
    );
}

#[test]
fn deep_generated_clock_chain_past_33_hops_preserves_root_async_relation() {
    use cdc_verifier::structural::classifier::run_structural_analysis;
    use cdc_verifier::structural::sync_detect::StructuralOptions;

    let mut sv = String::from(
        "module deep_genclk_40 (\n\
             input  logic clk_a,\n\
             input  logic clk_b,\n\
             input  logic rst_n,\n\
             input  logic d_in,\n\
             output logic async_q\n\
         );\n",
    );
    let mut sdc = String::from(
        "create_clock -name clk_a -period 4.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 7.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 0.5 [get_ports {rst_n}]\n",
    );
    for i in 0..40 {
        let parent_clk = if i == 0 {
            "clk_a".to_string()
        } else {
            format!("div_{}", i - 1)
        };
        let parent_master = if i == 0 {
            "clk_a".to_string()
        } else {
            format!("gclk_{}", i - 1)
        };
        sv.push_str(&format!(
            "    logic div_{i};\n\
                 always_ff @(posedge {parent_clk} or negedge rst_n)\n\
                     if (!rst_n) div_{i} <= 1'b0; else div_{i} <= ~div_{i};\n"
        ));
        sdc.push_str(&format!(
            "create_generated_clock -name gclk_{i} -master_clock {parent_master} -divide_by 2 [get_nets div_{i}]\n"
        ));
    }
    sv.push_str(
        "    logic leaf_q;\n\
             always_ff @(posedge div_39 or negedge rst_n)\n\
                 if (!rst_n) leaf_q <= 1'b0; else leaf_q <= d_in;\n\
             always_ff @(posedge clk_b or negedge rst_n)\n\
                 if (!rst_n) async_q <= 1'b0; else async_q <= leaf_q;\n\
         endmodule\n",
    );
    sdc.push_str(
        "set_input_delay -clock gclk_39 0.5 [get_ports d_in]\n\
         set_output_delay -clock clk_b 0.5 [get_ports async_q]\n",
    );

    let (_tmp, nl) = elaborate_inline_sv("deep_genclk_40", &sv);
    let parsed_sdc = SdcConstraints::parse(&sdc).unwrap();
    let setup = run_setup(
        &nl,
        None,
        Some(&parsed_sdc),
        SetupOptions {
            profile: RunProfile::Benchmark,
            clock_trace_depth: 64,
        },
    );
    let plan = run_structural_analysis(
        &nl,
        &setup,
        &StructuralOptions {
            profile: RunProfile::Benchmark,
            ..StructuralOptions::default()
        },
    );
    let g39 = setup.domain_map.domain_by_name["gclk_39"];
    let cb = setup.domain_map.domain_by_name["clk_b"];
    assert_eq!(
        setup.domain_map.relation(g39, cb),
        cdc_verifier::model::ClockRelation::Asynchronous
    );
    assert!(
        plan.hard_violations.iter().any(|f| {
            f.code == "CDC-002"
                && f.src_domain.as_deref() == Some("gclk_39")
                && f.dst_domain.as_deref() == Some("clk_b")
        }),
        "40-hop generated clock derived from clk_a crossing into async clk_b must emit CDC-002: {:?}",
        plan.hard_violations
    );
}

#[test]
fn sdc_malformed_clock_numbers_and_generated_clock_cycles_emit_setup_002() {
    let sv = r#"
module sdc_bad_clk_nums (
    input  logic clk_a,
    output logic div_a,
    output logic div_b
);
    always_ff @(posedge clk_a) div_a <= ~div_a;
    always_ff @(posedge div_a) div_b <= ~div_b;
endmodule
"#;
    let (_tmp, nl) = elaborate_inline_sv("sdc_bad_clk_nums", sv);

    for (tag, sdc_src, want_detail) in [
        (
            "non_numeric_period",
            "create_clock -name clk_a -period ten [get_ports clk_a]\n\
             create_generated_clock -name g_a -source [get_ports clk_a] -divide_by 2 [get_nets div_a]\n\
             create_generated_clock -name g_b -source [get_nets div_a] -divide_by 2 [get_nets div_b]\n",
            "-period",
        ),
        (
            "zero_divide_by",
            "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
             create_generated_clock -name g_a -source [get_ports clk_a] -divide_by 0 [get_nets div_a]\n\
             create_generated_clock -name g_b -source [get_nets div_a] -divide_by 2 [get_nets div_b]\n",
            "-divide_by",
        ),
        (
            "misspelled_divide_by",
            "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
             create_generated_clock -name g_a -source [get_ports clk_a] -divide_by two [get_nets div_a]\n\
             create_generated_clock -name g_b -source [get_nets div_a] -divide_by 2 [get_nets div_b]\n",
            "-divide_by",
        ),
        (
            "negative_multiply_by",
            "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
             create_generated_clock -name g_a -source [get_ports clk_a] -multiply_by -2 [get_nets div_a]\n\
             create_generated_clock -name g_b -source [get_nets div_a] -divide_by 2 [get_nets div_b]\n",
            "-multiply_by",
        ),
        (
            "generated_clock_cycle",
            "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
             create_generated_clock -name g_a -master_clock clk_a -divide_by 2 [get_nets div_a]\n\
             create_generated_clock -name g_b -master_clock g_a -divide_by 2 [get_nets div_b]\n\
             create_generated_clock -name g_a -master_clock g_b -divide_by 2 [get_nets div_a]\n",
            "forms a master-clock cycle via `g_b`",
        ),
        (
            "unmatched_generated_clock_target",
            "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
             create_generated_clock -name g_typo -master_clock clk_a -divide_by 2 [get_nets missing_div]\n",
            "target matched no objects",
        ),
    ] {
        let sdc = SdcConstraints::parse(sdc_src).unwrap();
        let bm = run_setup(
            &nl,
            None,
            Some(&sdc),
            SetupOptions {
                profile: RunProfile::Benchmark,
                clock_trace_depth: 16,
            },
        );
        let setup_002: Vec<_> = bm
            .summary
            .findings
            .iter()
            .filter(|f| f.code == "SETUP-002" && f.severity == Severity::Error)
            .collect();
        assert!(
            setup_002.iter().any(|f| f.detail.contains(want_detail)),
            "expected SETUP-002 Error matching `{want_detail}` in Benchmark mode for `{tag}`, got: {:?}",
            bm.summary.findings
        );
        if tag == "generated_clock_cycle" {
            assert_eq!(setup_002.len(), 1, "{setup_002:?}");
        }
        if tag == "unmatched_generated_clock_target" {
            assert!(!bm.domain_map.domain_by_name.contains_key("g_typo"));
        }
        if tag == "misspelled_divide_by" {
            let ga = bm
                .domain_map
                .domain_by_name
                .get("g_a")
                .map(|id| &bm.domain_map.domains[id.0 as usize])
                .expect("g_a domain");
            assert_eq!(
                ga.period_ns, None,
                "malformed -divide_by must not silently inherit master period_ns"
            );
        }
    }
}

#[test]
fn clock_mux_with_one_resolved_and_one_over_depth_leg_is_unassigned() {
    let sv = r#"
module half_traced_clk_mux (
    input  logic clk_a,
    input  logic clk_b,
    input  logic sel,
    input  logic d_in,
    output logic q_out
);
    (* keep = "true" *) wire b1 = ~clk_b;
    (* keep = "true" *) wire b2 = ~b1;
    (* keep = "true" *) wire b3 = ~b2;
    (* keep = "true" *) wire b4 = ~b3;
    (* keep = "true" *) wire b5 = ~b4;
    wire mux_clk = sel ? b5 : clk_a;
    always_ff @(posedge mux_clk) q_out <= d_in;
endmodule
"#;
    let (_tmp, nl) = elaborate_inline_sv("half_traced_clk_mux", sv);
    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports {sel d_in}]\n",
    )
    .unwrap();
    let setup = run_setup(
        &nl,
        None,
        Some(&sdc),
        SetupOptions {
            profile: RunProfile::Benchmark,
            clock_trace_depth: 3,
        },
    );
    assert_eq!(setup.summary.unassigned_flops, 1);
    assert!(
        setup.summary.findings.iter().any(|f| f.code == "SETUP-001"),
        "expected SETUP-001 when one unpinned clock-mux leg exceeds trace depth: {:?}",
        setup.summary.findings
    );
}

#[test]
fn clock_mux_with_one_resolved_and_one_cyclic_leg_is_unassigned() {
    let sv = r#"
module half_cyclic_clk_mux (
    input  logic clk_a,
    input  logic sel,
    input  logic d_in,
    output logic q_out
);
    (* keep = "true" *) wire fb_inv;
    (* keep = "true" *) wire mux_clk = sel ? fb_inv : clk_a;
    assign fb_inv = ~mux_clk;
    always_ff @(posedge mux_clk) q_out <= d_in;
endmodule
"#;
    let (_tmp, nl) = elaborate_inline_sv("half_cyclic_clk_mux", sv);
    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         set_input_delay -clock clk_a 1.0 [get_ports {sel d_in}]\n",
    )
    .unwrap();
    let setup = run_setup(
        &nl,
        None,
        Some(&sdc),
        SetupOptions {
            profile: RunProfile::Benchmark,
            clock_trace_depth: 16,
        },
    );
    assert_eq!(setup.summary.assigned_flops, 0);
    assert_eq!(setup.summary.unassigned_flops, 1);
    assert!(
        setup
            .summary
            .findings
            .iter()
            .any(|f| f.code == "SETUP-001" && f.detail.contains("combinational cycle")),
        "resolved sibling leg must not hide cyclic clock-mux leg: {:?}",
        setup.summary.findings
    );
}

#[test]
fn ten_stage_reset_synchronizer_is_recognized_without_eight_stage_cap() {
    use cdc_verifier::structural::classifier::run_structural_analysis;
    use cdc_verifier::structural::sync_detect::StructuralOptions;

    let sv = r#"
module ten_stage_rst_sync (
    input  logic clk_a,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out
);
    (* reset_sync = "true" *) logic [9:0] rst_pipe;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) rst_pipe <= 10'd0;
        else        rst_pipe <= {rst_pipe[8:0], 1'b1};
    end

    wire sync_rst_n = rst_pipe[9];
    always_ff @(posedge clk_a or negedge sync_rst_n) begin
        if (!sync_rst_n) q_out <= 1'b0;
        else             q_out <= d_in;
    end
endmodule
"#;
    let (_tmp, nl) = elaborate_inline_sv("ten_stage_rst_sync", sv);
    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         set_input_delay -clock clk_a 1.0 [get_ports d_in]\n\
         set_output_delay -clock clk_a 1.0 [get_ports q_out]\n",
    )
    .unwrap();
    let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
    assert_eq!(setup.summary.reset_sync_chains, 1);
    assert_eq!(setup.reset_tree.reset_sync_chains[0].stage_bits.len(), 10);

    let plan = run_structural_analysis(&nl, &setup, &StructuralOptions::default());
    assert!(
        plan.rdc_findings.is_empty(),
        "10-stage reset synchronizer must be recognized cleanly without RDC warnings: {:?}",
        plan.rdc_findings
    );
}

#[test]
fn two_flop_reset_chain_shifting_x_is_not_certified_as_reset_synchronizer() {
    use cdc_verifier::structural::classifier::run_structural_analysis;
    use cdc_verifier::structural::sync_detect::StructuralOptions;

    let sv = r#"
module x_head_rst_sync (
    input  logic clk_a,
    input  logic clk_b,
    input  logic por_n,
    input  logic rst_in_n,
    input  logic d_in,
    output logic q_out
);
    logic rst_a_n;
    always_ff @(posedge clk_a or negedge por_n) begin
        if (!por_n) rst_a_n <= 1'b0;
        else        rst_a_n <= rst_in_n;
    end

    logic [1:0] rst_pipe;
    always_ff @(posedge clk_b or negedge rst_a_n) begin
        if (!rst_a_n) rst_pipe <= 2'b00;
        else          rst_pipe <= {rst_pipe[0], 1'bx};
    end

    wire sync_rst_n = rst_pipe[1];
    always_ff @(posedge clk_b or negedge sync_rst_n) begin
        if (!sync_rst_n) q_out <= 1'b0;
        else             q_out <= d_in;
    end
endmodule
"#;
    let (_tmp, nl) = elaborate_inline_sv("x_head_rst_sync", sv);
    let sdc = SdcConstraints::parse(
        "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
         create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
         set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
         set_input_delay -clock clk_a 1.0 [get_ports {por_n rst_in_n}]\n\
         set_input_delay -clock clk_b 1.0 [get_ports d_in]\n\
         set_output_delay -clock clk_b 1.0 [get_ports q_out]\n",
    )
    .unwrap();
    let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
    assert_eq!(
        setup.summary.reset_sync_chains, 0,
        "head stage shifting `1'bx` must not be certified as a reset synchronizer"
    );

    let plan = run_structural_analysis(&nl, &setup, &StructuralOptions::default());
    assert!(
        plan.rdc_findings.iter().any(|f| f.code == "RDC-002"),
        "uncertified `1'bx`-head reset chain must not be exempted from RDC-002: {:?}",
        plan.rdc_findings
    );
}

#[test]
fn invalid_create_clock_target_and_io_delay_clock_block_benchmark_pass_on_clean_design() {
    use cdc_verifier::model::{RunProfile, Severity, Verdict};
    use cdc_verifier::pipeline::run::{run_lint_on_netlist, LintRequest};

    let sv = r#"
module clean_single_clk (
    input  logic clk_a,
    input  logic d_in,
    output logic q_out
);
    always_ff @(posedge clk_a) q_out <= d_in;
endmodule
"#;
    let (_tmp, nl) = elaborate_inline_sv("clean_single_clk", sv);
    let base_sdc = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
                    set_input_delay -clock clk_a 1.0 [get_ports d_in]\n\
                    set_output_delay -clock clk_a 1.0 [get_ports q_out]\n";

    for (label, extra, profile, want_verdict, want_sev) in [
        (
            "clean_benchmark",
            "",
            RunProfile::Benchmark,
            Verdict::Pass,
            None,
        ),
        (
            "empty_create_clock_engineer",
            "create_clock -name clk_ghost -period 20.0 [get_ports no_such_port]\n\
             set_clock_groups -asynchronous -group {clk_a} -group {clk_ghost}\n",
            RunProfile::Engineer,
            Verdict::Pass,
            Some(Severity::Warning),
        ),
        (
            "empty_create_clock_benchmark",
            "create_clock -name clk_ghost -period 20.0 [get_ports no_such_port]\n\
             set_clock_groups -asynchronous -group {clk_a} -group {clk_ghost}\n",
            RunProfile::Benchmark,
            Verdict::Inconclusive,
            Some(Severity::Error),
        ),
        (
            "unknown_io_delay_engineer",
            "set_output_delay -clock no_such_clk 1.0 [get_ports q_out]\n",
            RunProfile::Engineer,
            Verdict::Pass,
            Some(Severity::Warning),
        ),
        (
            "unknown_io_delay_benchmark",
            "set_output_delay -clock no_such_clk 1.0 [get_ports q_out]\n",
            RunProfile::Benchmark,
            Verdict::Inconclusive,
            Some(Severity::Error),
        ),
    ] {
        let req = LintRequest {
            sdc: Some(SdcConstraints::parse(&format!("{base_sdc}{extra}")).unwrap()),
            profile,
            ..LintRequest::default()
        };
        let (_, _, rep) = run_lint_on_netlist(&nl, &req, None, None).unwrap();
        assert_eq!(rep.verdict, want_verdict, "{label}: {:?}", rep.findings);
        if let Some(sev) = want_sev {
            assert!(
                rep.findings
                    .iter()
                    .any(|f| f.code == "SETUP-002" && f.severity == sev),
                "{label}: {:?}",
                rep.findings
            );
        }
    }
}

#[test]
fn mixed_polarity_two_flop_reset_chain_is_not_certified_as_reset_synchronizer() {
    use cdc_verifier::structural::classifier::run_structural_analysis;
    use cdc_verifier::structural::sync_detect::StructuralOptions;

    for (label, stage2_rst_decl, stage2_edge, stage2_cond) in [
        ("posedge_vs_negedge", "", "posedge rst_a_n", "rst_a_n"),
        (
            "inverted_wire",
            "wire rst_a_inv = ~rst_a_n;",
            "negedge rst_a_inv",
            "!rst_a_inv",
        ),
    ] {
        let sv = format!(
            r#"
module mixed_pol_rst_sync (
    input  logic clk_a,
    input  logic clk_b,
    input  logic por_n,
    input  logic rst_in_n,
    input  logic d_in,
    output logic q_out
);
    logic rst_a_n;
    always_ff @(posedge clk_a or negedge por_n) begin
        if (!por_n) rst_a_n <= 1'b0;
        else        rst_a_n <= rst_in_n;
    end
    {stage2_rst_decl}
    logic s1, s2;
    always_ff @(posedge clk_b or negedge rst_a_n) begin
        if (!rst_a_n) s1 <= 1'b0;
        else          s1 <= 1'b1;
    end
    always_ff @(posedge clk_b or {stage2_edge}) begin
        if ({stage2_cond}) s2 <= 1'b0;
        else               s2 <= s1;
    end
    always_ff @(posedge clk_b or negedge s2) begin
        if (!s2) q_out <= 1'b0;
        else     q_out <= d_in;
    end
endmodule
"#
        );
        let (_tmp, nl) = elaborate_inline_sv("mixed_pol_rst_sync", &sv);
        let sdc = SdcConstraints::parse(
            "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
             create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
             set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
             set_input_delay -clock clk_a 1.0 [get_ports {por_n rst_in_n}]\n\
             set_input_delay -clock clk_b 1.0 [get_ports d_in]\n\
             set_output_delay -clock clk_b 1.0 [get_ports q_out]\n",
        )
        .unwrap();
        let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
        assert_eq!(
            setup.summary.reset_sync_chains, 0,
            "{label}: mixed-polarity reset stages must not be certified as a reset synchronizer"
        );
        let plan = run_structural_analysis(&nl, &setup, &StructuralOptions::default());
        assert!(
            plan.rdc_findings.iter().any(|f| f.code == "RDC-002"),
            "{label}: expected RDC-002 when mixed-polarity reset chain is rejected, got {:?}",
            plan.rdc_findings
        );
    }
}

const IO_DELAY_ORDER_BASE_SDC: &str = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
                                       create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
                                       set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n";

fn elaborate_io_delay_order_fixture() -> (tempfile::TempDir, cdc_verifier::ir::netlist::Netlist) {
    let sv = r#"
module io_delay_order_top (
    input  logic clk_a,
    input  logic clk_b,
    input  logic d_in,
    output logic q_out
);
    logic qa;
    always_ff @(posedge clk_a) qa <= d_in;
    always_ff @(posedge clk_b) q_out <= qa;
endmodule
"#;
    elaborate_inline_sv("io_delay_order_top", sv)
}

#[test]
fn same_clock_minmax_add_delay_io_constraints_do_not_emit_setup_002() {
    let (_tmp, nl) = elaborate_io_delay_order_fixture();
    let same_clk = SdcConstraints::parse(&format!(
        "{IO_DELAY_ORDER_BASE_SDC}\
         set_input_delay -min -clock clk_a 0.5 [get_ports d_in]\n\
         set_input_delay -max -add_delay -clock clk_a 2.0 [get_ports d_in]\n\
         set_output_delay -min -clock clk_b 0.5 [get_ports q_out]\n\
         set_output_delay -max -add_delay -clock clk_b 2.0 [get_ports q_out]\n"
    ))
    .unwrap();
    let ok_res = run_setup(
        &nl,
        None,
        Some(&same_clk),
        SetupOptions {
            profile: RunProfile::Benchmark,
            clock_trace_depth: 8,
        },
    );
    assert!(
        !ok_res
            .summary
            .findings
            .iter()
            .any(|f| f.code == "SETUP-002"),
        "repeated min/max -add_delay on the same clock must not emit SETUP-002: {:?}",
        ok_res.summary.findings
    );
    assert_eq!(ok_res.domain_map.input_port_bit_domain.len(), 1);
    assert_eq!(ok_res.domain_map.output_port_bit_domain.len(), 1);
}

#[test]
fn conflicting_multiclock_io_delays_emit_setup_002_independently_of_order() {
    let (_tmp, nl) = elaborate_io_delay_order_fixture();
    let ab = SdcConstraints::parse(&format!(
        "{IO_DELAY_ORDER_BASE_SDC}\
         set_input_delay -clock clk_a 1.0 [get_ports d_in]\n\
         set_input_delay -add_delay -clock clk_b 1.0 [get_ports d_in]\n\
         set_output_delay -clock clk_a 1.0 [get_ports q_out]\n\
         set_output_delay -add_delay -clock clk_b 1.0 [get_ports q_out]\n"
    ))
    .unwrap();
    let ba = SdcConstraints::parse(&format!(
        "{IO_DELAY_ORDER_BASE_SDC}\
         set_input_delay -clock clk_b 1.0 [get_ports d_in]\n\
         set_input_delay -add_delay -clock clk_a 1.0 [get_ports d_in]\n\
         set_output_delay -clock clk_b 1.0 [get_ports q_out]\n\
         set_output_delay -add_delay -clock clk_a 1.0 [get_ports q_out]\n"
    ))
    .unwrap();
    for (label, sdc) in [("clk_a_then_clk_b", &ab), ("clk_b_then_clk_a", &ba)] {
        let res = run_setup(
            &nl,
            None,
            Some(sdc),
            SetupOptions {
                profile: RunProfile::Benchmark,
                clock_trace_depth: 8,
            },
        );
        assert!(
            res.summary.findings.iter().any(|f| {
                f.code == "SETUP-002"
                    && f.severity == Severity::Error
                    && f.detail.contains("binds `d_in` to multiple clocks")
            }),
            "{label}: expected SETUP-002 on conflicting input clocks, got {:?}",
            res.summary.findings
        );
        assert!(
            res.domain_map.input_port_bit_domain.is_empty()
                && res.domain_map.output_port_bit_domain.is_empty(),
            "{label}: conflicting multi-clock I/O bindings must unbind port bits order-independently"
        );
    }
}

#[test]
fn vector_logic_not_clock_mux_select_evaluates_full_operand_under_case_analysis() {
    let sv = r#"
module vec_logic_not_clkmux (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic [1:0] mode,
    input  logic       d_in,
    output logic       q_out
);
    wire mux_clk = (!mode) ? clk_b : clk_a;
    always_ff @(posedge mux_clk) q_out <= d_in;
endmodule
"#;
    let (_tmp, nl) = elaborate_inline_sv("vec_logic_not_clkmux", sv);
    let base = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
                create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
                set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n";

    for (label, extra, want_dom, want_multi) in [
        (
            "mode_10_selects_clk_a",
            "set_case_analysis 1 [get_ports {mode[1]}]\nset_case_analysis 0 [get_ports {mode[0]}]\n",
            Some("clk_a"),
            0usize,
        ),
        (
            "mode_00_selects_clk_b",
            "set_case_analysis 0 [get_ports {mode[1]}]\nset_case_analysis 0 [get_ports {mode[0]}]\n",
            Some("clk_b"),
            0usize,
        ),
        (
            "mode_x0_unresolved_multiclock",
            "set_case_analysis 0 [get_ports {mode[0]}]\n",
            None,
            1usize,
        ),
    ] {
        let sdc = SdcConstraints::parse(&format!("{base}{extra}")).unwrap();
        let res = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
        assert_eq!(res.summary.multi_clock_flops, want_multi, "{label}");
        if let Some(dom) = want_dom {
            assert_eq!(
                res.summary.flops_by_domain.get(dom),
                Some(&1),
                "{label}: got {:?}",
                res.summary.flops_by_domain
            );
        }
    }
}

#[test]
fn dffsr_reset_synchronizer_fixture_counts_all_flops_as_reset_in_census() {
    use cdc_verifier::pipeline::run::{load_or_elaborate, LintRequest};

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dir = root.join("corpus/valid/v_rst_dffsr_sync_chain");
    let sdc = SdcConstraints::load(&dir.join("design.sdc")).unwrap();
    let (nl, _, _, _) = load_or_elaborate(&LintRequest {
        top: Some("v_rst_dffsr_sync_chain".into()),
        rtl_files: vec![dir.join("dut.sv")],
        sdc: Some(sdc.clone()),
        ..LintRequest::default()
    })
    .unwrap();
    let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
    assert_eq!(setup.summary.total_flops, 3);
    assert_eq!(setup.summary.reset_sync_chains, 1);
    assert_eq!(setup.summary.flops_by_reset.get("none"), None);
    assert_eq!(
        setup.summary.flops_by_reset.get("async:arst_n"),
        Some(&2),
        "{:?}",
        setup.summary.flops_by_reset
    );
    assert_eq!(
        setup
            .summary
            .flops_by_reset
            .get("async:arst_n (sync-release)"),
        Some(&1),
        "{:?}",
        setup.summary.flops_by_reset
    );
}

fn elaborate_gen_clock_edges_fixture() -> (cdc_verifier::ir::netlist::Netlist, SdcConstraints) {
    use cdc_verifier::pipeline::run::{load_or_elaborate, LintRequest};

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dir = root.join("corpus/external/rbcdc/good_gen_clock_edges_invert");
    let sdc = SdcConstraints::load(&dir.join("good_gen_clock_edges_invert.sdc")).unwrap();
    let (nl, _, _, _) = load_or_elaborate(&LintRequest {
        top: Some("good_gen_clock_edges_invert".into()),
        rtl_files: vec![dir.join("good_gen_clock_edges_invert.sv")],
        sdc: Some(sdc.clone()),
        ..LintRequest::default()
    })
    .unwrap();
    (nl, sdc)
}

#[test]
fn generated_clock_edges_divides_master_period() {
    let (nl, sdc) = elaborate_gen_clock_edges_fixture();
    let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
    for (clk_name, want_period) in [
        ("clk", Some(10.0)),
        ("clk_x", Some(6.0)),
        ("ck_div3", Some(30.0)),
        ("ck_inv", Some(10.0)),
        ("ck_gated", Some(10.0)),
    ] {
        let did = setup.domain_map.domain_by_name[clk_name];
        assert_eq!(
            setup.domain_map.domains[did.0 as usize].period_ns, want_period,
            "{clk_name}"
        );
    }
    assert!(
        !setup.summary.findings.iter().any(|f| f.code == "SETUP-002"),
        "clean `-edges {{1 3 7}}` must not emit SETUP-002: {:?}",
        setup.summary.findings
    );
}

#[test]
fn unsupported_generated_clock_waveforms_emit_setup_002_and_leave_period_unknown() {
    let (nl, _) = elaborate_gen_clock_edges_fixture();
    for (label, bad_gclk) in [
        (
            "odd_half_cycle_span",
            "create_generated_clock -name ck_bad -master_clock clk -source [get_ports clk] -edges {1 2 4} [get_pins div3_q]",
        ),
        (
            "two_edges_only",
            "create_generated_clock -name ck_bad -master_clock clk -source [get_ports clk] -edges {1 3} [get_pins div3_q]",
        ),
        (
            "edge_shift_unsupported",
            "create_generated_clock -name ck_bad -master_clock clk -source [get_ports clk] -edges {1 3 7} -edge_shift {0 0 1.5} [get_pins div3_q]",
        ),
        (
            "edges_plus_divide_by",
            "create_generated_clock -name ck_bad -master_clock clk -source [get_ports clk] -edges {1 3 7} -divide_by 3 [get_pins div3_q]",
        ),
    ] {
        let bad_sdc = SdcConstraints::parse(&format!(
            "create_clock -name clk -period 10.0 [get_ports clk]\n\
             create_clock -name clk_x -period 6.0 [get_ports clk_x]\n\
             {bad_gclk}\n\
             set_clock_groups -asynchronous -group {{clk}} -group {{clk_x}}\n"
        ))
        .unwrap();
        let bad_setup = run_setup(&nl, None, Some(&bad_sdc), SetupOptions::default());
        let did = bad_setup.domain_map.domain_by_name["ck_bad"];
        assert_eq!(
            bad_setup.domain_map.domains[did.0 as usize].period_ns, None,
            "{label}: unsupported generated-clock waveform must leave period unknown"
        );
        assert!(
            bad_setup
                .summary
                .findings
                .iter()
                .any(|f| f.code == "SETUP-002"),
            "{label}: expected SETUP-002 diagnostic, got {:?}",
            bad_setup.summary.findings
        );
    }
}

#[test]
fn reset_width_mismatch_and_unknown_reset_domain_emit_setup_002_while_omitted_domain_stays_clean() {
    use cdc_verifier::config::CdcConfig;

    let sv = r#"
module rst_cfg_diag_top (
    input  logic       clk_a,
    input  logic [1:0] rst_n,
    input  logic       d_in,
    output logic       q_out
);
    always_ff @(posedge clk_a or negedge rst_n[0]) begin
        if (!rst_n[0]) q_out <= 1'b0;
        else           q_out <= d_in;
    end
endmodule
"#;
    let (_tmp, nl) = elaborate_inline_sv("rst_cfg_diag_top", sv);
    let mk_cfg = |rst_json: &str| -> CdcConfig {
        serde_json::from_str(&format!(
            r#"{{
                "schema_version": "0.1",
                "top_module": "rst_cfg_diag_top",
                "mode": "multi_clock_cdc",
                "clocks": [
                    {{ "port": "clk_a", "width": 1, "domain_prefix": "A", "edge": "posedge" }}
                ],
                "resets": [ {rst_json} ],
                "port_domain_rules": [
                    {{ "port_prefix": "d_in", "domain_prefix": "A", "lanes": 1 }},
                    {{ "port_prefix": "q_out", "domain_prefix": "A", "lanes": 1 }}
                ]
            }}"#
        ))
        .unwrap()
    };

    for (label, profile, rst_json, want_needle) in [
        (
            "omitted_domain_clean",
            RunProfile::Engineer,
            r#"{ "port": "rst_n", "width": 2, "active_low": true, "sync_release": true }"#,
            None,
        ),
        (
            "width_mismatch",
            RunProfile::Benchmark,
            r#"{ "port": "rst_n", "width": 1, "domain_prefix": "A", "active_low": true, "sync_release": true }"#,
            Some("width mismatch"),
        ),
        (
            "unknown_reset_domain",
            RunProfile::Benchmark,
            r#"{ "port": "rst_n", "width": 2, "domain_prefix": "TYPO_", "active_low": true, "sync_release": true }"#,
            Some("unknown clock domain"),
        ),
    ] {
        let cfg = mk_cfg(rst_json);
        let res = run_setup(
            &nl,
            Some(&cfg),
            None,
            SetupOptions {
                profile,
                clock_trace_depth: 8,
            },
        );
        match want_needle {
            None => assert!(
                !res.summary.findings.iter().any(|f| f.code == "SETUP-002"),
                "{label}: intentionally omitted reset domain_prefix must not emit SETUP-002: {:?}",
                res.summary.findings
            ),
            Some(needle) => assert!(
                res.summary.findings.iter().any(|f| {
                    f.code == "SETUP-002"
                        && f.severity == Severity::Error
                        && f.detail.contains(needle)
                }),
                "{label}: expected SETUP-002 containing `{needle}`, got {:?}",
                res.summary.findings
            ),
        }
    }
}

#[test]
fn malformed_case_analysis_emits_setup_002_and_does_not_pin_clock_mux() {
    let sv = r#"
module bad_ca_clkmux (
    input  logic clk_a,
    input  logic clk_b,
    input  logic sel,
    input  logic d_in,
    output logic q_out
);
    wire clk_m = sel ? clk_b : clk_a;
    always_ff @(posedge clk_m) q_out <= d_in;
endmodule
"#;
    let (_tmp, nl) = elaborate_inline_sv("bad_ca_clkmux", sv);
    let base = "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
                create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
                set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n";
    for (label, bad_line) in [
        (
            "unknown_option",
            "set_case_analysis -quiet 0 [get_ports sel]\n",
        ),
        (
            "trailing_positional",
            "set_case_analysis 0 [get_ports sel] [get_ports d_in]\n",
        ),
    ] {
        let sdc = SdcConstraints::parse(&format!("{base}{bad_line}")).unwrap();
        let res = run_setup(
            &nl,
            None,
            Some(&sdc),
            SetupOptions {
                profile: RunProfile::Benchmark,
                clock_trace_depth: 8,
            },
        );
        assert_eq!(res.summary.multi_clock_flops, 1, "{label}");
        assert!(
            res.summary
                .findings
                .iter()
                .any(|f| f.code == "SETUP-002" && f.severity == Severity::Error),
            "{label}: expected SETUP-002 error, got {:?}",
            res.summary.findings
        );
    }
}
