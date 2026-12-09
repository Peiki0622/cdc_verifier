//! Qualification corpus regression suite:
//! - Schema and contract validation across `corpus/**/case.json`
//! - Partition count targets and debug sample selection
//! - Deterministic mutator byte-for-byte reproducibility (`generate_mutants.py --check`)
//! - Quality gates (`FP == 0`, `FN == 0`, strict precision `100%`, external precision `>= 90%`, `<= 120s`)
//!
//! In `--release` builds (or when `CDC_CORPUS=1` is set) execution covers every case in `corpus/`.
//! In debug builds without `CDC_CORPUS=1`, execution runs a stratified sample across every partition.

use cdc_verifier::corpus::runner::{
    format_report, run_corpus, summarize, CaseOutcome, QualificationSummary, RunnerOptions,
};
use cdc_verifier::corpus::{discover_cases, Case, CaseKind, CaseStatus, OriginType};
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

const DEBUG_SAMPLE_IDS: &[&str] = &[
    "v_single_2ff_level",
    "v_single_2ff_srst",
    "v_single_packed_shift",
    "v_single_toggle_pulse",
    "v_bus_gray_counter4",
    "v_bus_mcp_enable",
    "v_fifo_cummings_comb_read",
    "v_hs_4phase_req_ack",
    "v_rst_sync_single",
    "v_rst_dffsr_sync_chain",
    "v_io_output_sync_contracts",
    "v_clk_glitchless_mux",
    "b_ctrl_wwritten_to_rempty",
    "b_mem_write_addr_foreign",
    "b_clk_gate_and_data",
    "b_rst_polarity_mismatch",
    "b_rst_sync_deassert_stuck",
    "b_io_unconstrained_two_domains",
    "b_io_output_async_contract",
    "b_io_output_async_merge",
    "b_xpm_shallow_depth",
    "b_sem_reconv_skew",
    "m_single_2ff_level__m01_drop_stage",
    "m_single_2ff_level__m02_comb_before_sync_a",
    "m_single_2ff_level__m03_stage1_fanout",
    "m_single_2ff_level__m04_stage_corrupt_neg",
    "m_bus_gray_counter4__m05_gray_remove",
    "m_bus_mcp_enable__m06_bus_raw_sync",
    "m_bus_mcp_enable__m07_qualifier_bypass",
    "m_clk_glitchless_mux__m08_clock_misuse_mux",
    "m_single_2ff_level__m09_latch_capture",
    "m_rst_sync_single__m10_reset_sync_remove_bypass",
    "m_rst_sync_single__m11_reset_data_drive_comb",
    "m_fifo_cummings_comb_read__m12_semantic_fifo",
    "rbcdc.good_2ff_sync_srst",
    "rbcdc.good_object_false_path",
    "rbcdc.bad_comb_between_sync_stages",
    "rbcdc.bad_primary_reset_unsynced",
    "crux.gray_cdc",
    "crux.realistic_soc",
    "p_router_golden",
    "p_router_cdc_single_stage_pointer",
    "p_router_cdc_binary_pointer_crossing",
];

struct CachedCorpusRun {
    outcomes: Vec<CaseOutcome>,
    summary: QualificationSummary,
    report: String,
    wall_ms: u64,
    run_full: bool,
}

static CORPUS_RUN: OnceLock<CachedCorpusRun> = OnceLock::new();

fn corpus_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("corpus")
}

fn is_full_corpus_run() -> bool {
    !cfg!(debug_assertions) || std::env::var("CDC_CORPUS").ok().as_deref() == Some("1")
}

fn select_debug_sample(all_cases: Vec<Case>) -> Vec<Case> {
    all_cases
        .into_iter()
        .filter(|c| DEBUG_SAMPLE_IDS.contains(&c.spec.id.as_str()))
        .collect()
}

fn shared_corpus_run() -> &'static CachedCorpusRun {
    CORPUS_RUN.get_or_init(|| {
        let all_cases = discover_cases(&corpus_root()).expect("discover corpus");
        let run_full = is_full_corpus_run();
        let selected = if run_full {
            all_cases
        } else {
            select_debug_sample(all_cases)
        };
        let (outcomes, wall_ms) = run_corpus(
            &selected,
            &RunnerOptions {
                jobs: 3,
                filter: None,
                timeout_sec: 60,
                ..RunnerOptions::default()
            },
        )
        .expect("run_corpus");
        let summary = summarize(&outcomes, wall_ms);
        let report = format_report(&summary, &outcomes, false);
        CachedCorpusRun {
            outcomes,
            summary,
            report,
            wall_ms,
            run_full,
        }
    })
}

#[test]
fn corpus_schema_is_valid() {
    let cases =
        discover_cases(&corpus_root()).expect("all case.json files must pass schema validation");
    assert!(!cases.is_empty(), "qualification corpus must not be empty");
    for c in &cases {
        assert_eq!(c.spec.schema, "cdc-corpus/1");
        match c.spec.status {
            CaseStatus::Active => assert!(
                c.spec.skip_reason.is_none(),
                "active case `{}` must not carry skip_reason",
                c.spec.id
            ),
            CaseStatus::Skip => assert!(
                c.spec
                    .skip_reason
                    .as_deref()
                    .is_some_and(|r| !r.trim().is_empty()),
                "skipped case `{}` missing skip_reason",
                c.spec.id
            ),
        }
    }
}

#[test]
fn corpus_counts_meet_targets() {
    let cases = discover_cases(&corpus_root()).expect("discover corpus");
    let count = |orig: OriginType, kind: CaseKind| {
        cases
            .iter()
            .filter(|c| c.spec.origin.kind == orig && c.spec.kind == kind)
            .count()
    };

    let self_valid = count(OriginType::SelfWritten, CaseKind::Valid);
    let self_buggy = count(OriginType::SelfWritten, CaseKind::Buggy);
    let mutant_buggy = count(OriginType::Mutant, CaseKind::Buggy);
    let ext_valid = count(OriginType::External, CaseKind::Valid);
    let ext_buggy = count(OriginType::External, CaseKind::Buggy);
    let proj_total =
        count(OriginType::Project, CaseKind::Valid) + count(OriginType::Project, CaseKind::Buggy);

    let total_valid = cases
        .iter()
        .filter(|c| c.spec.kind == CaseKind::Valid)
        .count();
    let total_buggy = cases
        .iter()
        .filter(|c| c.spec.kind == CaseKind::Buggy)
        .count();

    assert!(
        self_valid >= 41,
        "expected >= 41 self valid cases, got {self_valid}"
    );
    assert!(
        self_buggy >= 17,
        "expected >= 17 self manual buggy cases, got {self_buggy}"
    );
    assert!(
        mutant_buggy >= 72,
        "expected >= 72 generated mutants, got {mutant_buggy}"
    );
    assert!(
        ext_valid >= 75,
        "expected >= 75 external valid cases, got {ext_valid}"
    );
    assert!(
        ext_buggy >= 80,
        "expected >= 80 external buggy cases, got {ext_buggy}"
    );
    assert!(
        proj_total >= 13,
        "expected >= 13 project cases, got {proj_total}"
    );
    assert!(
        total_valid >= 135,
        "expected >= 135 valid cases total, got {total_valid}"
    );
    assert!(
        total_buggy >= 180,
        "expected >= 180 buggy cases total, got {total_buggy}"
    );
}

#[test]
fn corpus_debug_sample_selection_covers_all_partitions() {
    let subset = select_debug_sample(discover_cases(&corpus_root()).expect("discover corpus"));
    let found: HashSet<&str> = subset.iter().map(|c| c.spec.id.as_str()).collect();
    let missing: Vec<&str> = DEBUG_SAMPLE_IDS
        .iter()
        .copied()
        .filter(|id| !found.contains(id))
        .collect();
    assert!(
        missing.is_empty(),
        "missing debug corpus sample IDs: {missing:?}"
    );
    for orig in [
        OriginType::SelfWritten,
        OriginType::Mutant,
        OriginType::External,
        OriginType::Project,
    ] {
        assert!(
            subset.iter().any(|c| c.spec.origin.kind == orig),
            "debug sample missing origin {orig:?}"
        );
    }
}

#[test]
fn mutator_is_deterministic() {
    let script = corpus_root().join("mutator").join("generate_mutants.py");
    assert!(
        script.is_file(),
        "mutator script missing at {}",
        script.display()
    );
    let run_full = is_full_corpus_run();
    let out = match Command::new("python3")
        .arg("-B")
        .arg(&script)
        .arg("--check")
        .output()
    {
        Ok(out) => out,
        Err(err) if !run_full && err.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("python3 not found in debug mode; skipping mutator determinism check");
            return;
        }
        Err(err) => panic!("failed to launch python3 for mutator --check: {err}"),
    };
    assert!(
        out.status.success(),
        "mutator --check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn corpus_execution_has_no_harness_errors() {
    let run = shared_corpus_run();
    assert!(!run.outcomes.is_empty(), "expected executed corpus cases");
    assert!(
        run.summary.harness_errors.is_empty(),
        "unexpected corpus harness errors: {:?}\n\n{}",
        run.summary.harness_errors,
        run.report
    );
}

#[test]
fn corpus_qualification_gates_pass() {
    let run = shared_corpus_run();
    if run.run_full {
        let mut discovered_ids: Vec<String> = discover_cases(&corpus_root())
            .expect("discover corpus")
            .into_iter()
            .map(|c| c.spec.id)
            .collect();
        discovered_ids.sort();
        let mut executed_ids: Vec<String> = run.outcomes.iter().map(|o| o.id.clone()).collect();
        executed_ids.sort();
        assert_eq!(
            executed_ids, discovered_ids,
            "executed corpus outcome IDs do not match discovered full corpus"
        );
        assert_eq!(
            (
                run.summary.valid_active,
                run.summary.buggy_active,
                run.summary.skipped,
            ),
            (143, 218, 9),
            "executed full-corpus active/skipped counts drifted from documented (143, 218, 9)"
        );
    }
    let failures = run.summary.gate_failures(0.90);
    assert!(
        failures.is_empty(),
        "qualification gates failed: {failures:?}\n\n{}",
        run.report
    );
}

#[test]
fn corpus_wall_time_within_budget() {
    let run = shared_corpus_run();
    if run.run_full {
        assert!(
            run.wall_ms <= 120_000,
            "full qualification corpus exceeded 120s budget ({} ms)\n\n{}",
            run.wall_ms,
            run.report
        );
    }
}
