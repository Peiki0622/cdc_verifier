//! Multi-format report renderers: Text, Markdown, SARIF 2.1.0, and Graphviz DOT.

use crate::model::{CdcPlan, CdcReport, SetupSummary, Severity, Verdict};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fmt::Write as _;

/// Render concise terminal text report.
pub fn format_text(
    report: &CdcReport,
    setup: &SetupSummary,
    plan: &CdcPlan,
    frontend: &str,
    elab_ms: u64,
    load_ms: u64,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "=== CDC/RDC Structural Report: {} ===",
        report.top_module
    );
    let _ = writeln!(
        out,
        "Profile : {:?} | Verdict: {:?} ({})",
        report.profile, report.verdict, report.reason
    );
    let _ = writeln!(
        out,
        "Timing  : frontend={} elab={}ms | IR load={}ms | setup={}ms | structural={}ms",
        frontend, elab_ms, load_ms, setup.elapsed_ms, plan.structural_ms
    );
    let _ = writeln!(
        out,
        "Census  : {} FFs ({} assigned, {} unassigned) | {} latches | {} memories | {} reset-sync",
        setup.total_flops,
        setup.assigned_flops,
        setup.unassigned_flops,
        setup.total_latches,
        setup.total_memories,
        setup.reset_sync_chains
    );
    let gray_count = plan
        .sync_buses
        .iter()
        .filter(|b| b.structural_gray_hint)
        .count();
    let _ = writeln!(
        out,
        "Schemes : {} sync chains | {} sync buses ({} Gray) | {} qualified payloads | {} reconvergences | {} unclassified",
        plan.sync_chains.len(),
        plan.sync_buses.len(),
        gray_count,
        plan.payload_crossings.len(),
        plan.reconvergences.len(),
        plan.unclassified_crossings.len()
    );

    if !plan.domain_matrix.is_empty() {
        let _ = writeln!(out, "\nDomain Crossings:");
        for row in &plan.domain_matrix {
            let _ = writeln!(
                out,
                "  {:>8} -> {:<8} | chains={:<4} buses={:<3} payloads={:<4} reconv={:<3} violations={}",
                row.src_domain,
                row.dst_domain,
                row.sync_chains,
                row.sync_buses,
                row.payload_crossings,
                row.reconvergences,
                row.violations
            );
        }
    }

    if let Some(ref bs) = report.baseline {
        let _ = writeln!(
            out,
            "\nBaseline ({}): {} new, {} carried-over, {} resolved",
            bs.baseline_path, bs.new_count, bs.carried_over_count, bs.resolved_count
        );
    }

    if let Some(ref fs) = report.formal {
        let _ = writeln!(
            out,
            "\nFormal  : {} obligations ({} classes, {} reduced) | proven={} bounded={} cex={} timeout={} unknown={} err={} ({} ms)",
            fs.obligations,
            fs.equiv_classes,
            fs.equiv_reduced,
            fs.proven,
            fs.bounded_pass,
            fs.counterexamples,
            fs.timeouts,
            fs.unknown,
            fs.tool_errors,
            fs.elapsed_ms
        );
        for r in &fs.results {
            let vcd_note = r
                .vcd
                .as_deref()
                .map(|v| format!(" vcd={v}"))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "  [{:?}] {} ({} -> {}) {} [{}]{}",
                r.outcome, r.obligation_id, r.src_domain, r.dst_domain, r.sink, r.engine, vcd_note
            );
        }
    }

    if let Some(ref ds) = report.dynamic {
        let _ = writeln!(
            out,
            "\nDynamic : {:?} [{}] | cycles={} seeds={} | jitter={} x_win={} mons={} hits={} viols={} ({} ms)",
            ds.outcome,
            ds.simulator,
            ds.cycles,
            ds.seeds_run,
            ds.jitter_chains,
            ds.x_windows,
            ds.monitors,
            ds.activity_hits,
            ds.violations.len(),
            ds.elapsed_ms
        );
    }

    let errors = report
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .count();
    let warns = report
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Warning)
        .count();
    let infos = report
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Info)
        .count();
    let _ = writeln!(
        out,
        "\nFindings: {} error(s), {} warning(s), {} info(s), {} suppressed",
        errors,
        warns,
        infos,
        report.suppressed.len()
    );

    for f in &report.findings {
        let sev = match f.severity {
            Severity::Error => "ERROR",
            Severity::Warning => "WARN ",
            Severity::Info => "INFO ",
        };
        let dom_pair = match (&f.src_domain, &f.dst_domain) {
            (Some(s), Some(d)) => format!(" ({s}->{d})"),
            (None, Some(d)) => format!(" ({d})"),
            _ => String::new(),
        };
        let loc = f
            .src_loc
            .as_deref()
            .map(|l| format!(" @ {l}"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "  [{sev}] [{}]{dom_pair} {}{loc}: {}",
            f.code, f.sink, f.detail
        );
    }
    out
}

fn md_cell(raw: &str) -> String {
    raw.replace('\r', "").replace('\n', " ").replace('|', "\\|")
}

/// Render GitHub-flavored Markdown report.
pub fn format_markdown(report: &CdcReport, setup: &SetupSummary, plan: &CdcPlan) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# CDC/RDC Report — `{}`\n", report.top_module);
    let badge = match report.verdict {
        Verdict::Pass => "PASS",
        Verdict::Fail => "FAIL",
        Verdict::Inconclusive => "INCONCLUSIVE",
        Verdict::Error => "ERROR",
    };
    let _ = writeln!(out, "- **Verdict**: `{badge}` — {}", report.reason);
    let _ = writeln!(out, "- **Profile**: `{:?}`", report.profile);
    let _ = writeln!(
        out,
        "- **Flop Census**: `{}` assigned / `{}` total (`{}` unassigned, `{}` latches, `{}` reset-sync chains)",
        setup.assigned_flops,
        setup.total_flops,
        setup.unassigned_flops,
        setup.total_latches,
        setup.reset_sync_chains
    );
    let _ = writeln!(
        out,
        "- **Analysis Time**: setup `{} ms`, structural/RDC `{} ms`\n",
        setup.elapsed_ms, plan.structural_ms
    );

    if !plan.domain_matrix.is_empty() {
        let _ = writeln!(out, "## Domain Crossing Matrix\n");
        let _ = writeln!(
            out,
            "| Source | Dest | Sync Chains | Sync Buses | Qualified Payloads | Reconvergences | Violations |"
        );
        let _ = writeln!(out, "|---|---|---:|---:|---:|---:|---:|");
        for r in &plan.domain_matrix {
            let _ = writeln!(
                out,
                "| `{}` | `{}` | {} | {} | {} | {} | {} |",
                md_cell(&r.src_domain),
                md_cell(&r.dst_domain),
                r.sync_chains,
                r.sync_buses,
                r.payload_crossings,
                r.reconvergences,
                r.violations
            );
        }
        let _ = writeln!(out);
    }

    if let Some(ref fs) = report.formal {
        let _ = writeln!(
            out,
            "## Formal Obligations ({} total, {} ms)\n",
            fs.obligations, fs.elapsed_ms
        );
        let _ = writeln!(
            out,
            "- **Summary**: `proven={}`, `bounded_pass={}`, `counterexamples={}`, `timeouts={}`, `unknown={}`, `tool_errors={}`, `equiv_reduced={}`\n",
            fs.proven,
            fs.bounded_pass,
            fs.counterexamples,
            fs.timeouts,
            fs.unknown,
            fs.tool_errors,
            fs.equiv_reduced
        );
        if !fs.results.is_empty() {
            let _ = writeln!(
                out,
                "| ID | Kind | Domains | Sink | Outcome | Engine | Time (ms) | Witness |"
            );
            let _ = writeln!(out, "|---|---|---|---|---|---|---:|---|");
            for r in &fs.results {
                let wit = r
                    .vcd
                    .as_deref()
                    .map(|v| format!("`{}`", md_cell(v)))
                    .unwrap_or_else(|| "-".into());
                let _ = writeln!(
                    out,
                    "| `{}` | `{}` | `{} -> {}` | `{}` | `{:?}` | `{}` | {} | {} |",
                    md_cell(&r.obligation_id),
                    md_cell(r.kind.id()),
                    md_cell(&r.src_domain),
                    md_cell(&r.dst_domain),
                    md_cell(&r.sink),
                    r.outcome,
                    md_cell(&r.engine),
                    r.elapsed_ms,
                    wit
                );
            }
            let _ = writeln!(out);
        }
    }

    if let Some(ref ds) = report.dynamic {
        let _ = writeln!(
            out,
            "## Dynamic Metastability & X Simulation ({} ms)\n",
            ds.elapsed_ms
        );
        let _ = writeln!(
            out,
            "- **Summary**: `outcome={:?}`, `simulator={}`, `cycles={}`, `seeds={}`, `jitter_chains={}`, `x_windows={}`, `monitors={}`, `activity_hits={}`, `violations={}`\n",
            ds.outcome,
            ds.simulator,
            ds.cycles,
            ds.seeds_run,
            ds.jitter_chains,
            ds.x_windows,
            ds.monitors,
            ds.activity_hits,
            ds.violations.len()
        );
    }

    let _ = writeln!(out, "## Findings ({})\n", report.findings.len());
    if report.findings.is_empty() {
        let _ = writeln!(out, "_No active findings._");
    } else {
        let _ = writeln!(out, "| Severity | Rule | Domains | Sink | Detail |");
        let _ = writeln!(out, "|---|---|---|---|---|");
        for f in &report.findings {
            let doms = match (&f.src_domain, &f.dst_domain) {
                (Some(s), Some(d)) => format!("`{} -> {}`", md_cell(s), md_cell(d)),
                (None, Some(d)) => format!("`{}`", md_cell(d)),
                (Some(s), None) => format!("`{}`", md_cell(s)),
                (None, None) => "-".to_string(),
            };
            let _ = writeln!(
                out,
                "| `{:?}` | `{}` | {} | `{}` | {} |",
                f.severity,
                md_cell(&f.code),
                doms,
                md_cell(&f.sink),
                md_cell(&f.detail)
            );
        }
    }
    out
}

/// Render standard SARIF 2.1.0 JSON for GitHub Code Scanning and IDE integration.
pub fn format_sarif(report: &CdcReport) -> String {
    let mut rules_seen = BTreeSet::new();
    let mut rules_json: Vec<Value> = Vec::new();
    let mut results_json: Vec<Value> = Vec::new();

    let mut push_rule = |code: &str| {
        if rules_seen.insert(code.to_string()) {
            rules_json.push(json!({
                "id": code,
                "name": code,
                "shortDescription": { "text": rule_description(code) }
            }));
        }
    };

    for f in &report.findings {
        push_rule(&f.code);
        results_json.push(sarif_result_entry(f, None));
    }

    for sup in &report.suppressed {
        push_rule(&sup.finding.code);
        results_json.push(sarif_result_entry(
            &sup.finding,
            Some((&sup.source, &sup.reason)),
        ));
    }

    let mut driver = json!({
        "name": "cdc-verify",
        "version": env!("CARGO_PKG_VERSION"),
        "rules": rules_json
    });
    if let Some(repo) = option_env!("CARGO_PKG_REPOSITORY").filter(|s| !s.is_empty()) {
        driver["informationUri"] = json!(repo);
    }

    let sarif = json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [
            {
                "tool": {
                    "driver": driver
                },
                "results": results_json
            }
        ]
    });

    serde_json::to_string_pretty(&sarif).unwrap()
}

fn sarif_result_entry(f: &crate::model::Finding, suppression: Option<(&str, &str)>) -> Value {
    let level = match f.severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
        Severity::Info => "note",
    };

    let locations = if let Some(ref src) = f.src_loc {
        let (uri, line) = parse_yosys_src(src);
        vec![json!({
            "physicalLocation": {
                "artifactLocation": { "uri": uri },
                "region": { "startLine": line }
            }
        })]
    } else {
        vec![]
    };

    let mut obj = json!({
        "ruleId": f.code,
        "level": level,
        "message": { "text": format!("{}: {}", f.sink, f.detail) },
        "locations": locations,
        "partialFingerprints": {
            "cdcVerifyFingerprint/v1": f.fingerprint()
        },
        "properties": {
            "engine": f.engine,
            "witness": f.witness
        }
    });

    if let Some((kind, reason)) = suppression {
        obj["suppressions"] = json!([{
            "kind": if kind == "waiver" { "external" } else { "inSource" },
            "justification": reason
        }]);
    }
    obj
}

fn parse_yosys_src(src: &str) -> (String, usize) {
    // Yosys format examples: `path/to/file.sv:42.3-45.10` or `file.sv:12`
    let first = src.split('|').next().unwrap_or(src);
    if let Some((file, rest)) = first.rsplit_once(':') {
        let line_str = rest.split(['.', '-']).next().unwrap_or("1");
        let line = line_str.parse::<usize>().unwrap_or(1).max(1);
        return (file.to_string(), line);
    }
    (first.to_string(), 1)
}

fn rule_description(code: &str) -> &'static str {
    match code {
        "SETUP-001" => "Flip-flop clock pin could not be traced to a declared clock domain",
        "SETUP-002" => "Undeclared clock port or invalid clock constraint",
        "SETUP-003" => "Top-level data input port has no assigned clock domain",
        "SETUP-004" => "Multiple unresolved clocks or non-constant async load data on flip-flop",
        "SETUP-005" => "Inferred level-sensitive latch",
        "CDC-001" => "Unsynchronized clock domain crossing",
        "CDC-002" => "Insufficient synchronizer chain depth",
        "CDC-003" => "Combinational logic before synchronizer stage-1 (glitch hazard)",
        "CDC-004" => "Multi-bit bus synchronized without recognized Gray-code encoding",
        "CDC-005" => "Structural synchronizer defect (stage-1 multi-fanout, inter-stage logic, or edge mismatch)",
        "CDC-006" => "Reconvergence of multiple independently synchronized paths from the same source domain",
        "CDC-007" => "Qualified payload data crossing (FIFO / MCP / handshake)",
        "CDC-008" => "Clock network hazard (clock-as-data or glitchy combinational clock)",
        "CDC-009" => "Cross-domain signal landing on level-sensitive latch",
        "CDC-010" => "Unconstrained top-level input port captured by sequential logic",
        "CDC-011" => "Top-level output port timing contract mismatch, async merge, or missing contract",
        "CDC-012" => "Functional data-hold violation: source payload changes during destination capture window",
        "CDC-013" => "Fast-to-slow pulse/event loss across clock domain crossing",
        "CDC-014" => "Closed-loop CDC handshake protocol / payload stability violation",
        "CDC-015" => "Asynchronous FIFO full/empty pointer protection violation (overflow or underflow)",
        "CDC-DYN" => "Dynamic metastability / X-injection simulation inconclusive or tool failure",
        "CDC-SDC" => "Cross-domain path exempted by object-level set_false_path",
        "CDC-BBX" => "Unrecognized multi-clock blackbox boundary",
        "RDC-001" => "Reset domain crossing between distinct asynchronous reset sources",
        "RDC-002" => "Asynchronous reset crosses clock domain without reset synchronizer",
        "RDC-003" => "Combinational logic or data register driving asynchronous reset",
        "RDC-004" => "Reset polarity mismatch against declared reset specification",
        "RDC-005" => "Reset synchronizer deassertion constant matches asserted reset level",
        _ => "CDC/RDC verification finding",
    }
}

fn dot_esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

/// Render Graphviz DOT domain crossing graph.
pub fn format_dot(setup: &SetupSummary, plan: &CdcPlan) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "digraph \"{}\" {{", dot_esc(&plan.top_module));
    let _ = writeln!(out, "  rankdir=LR;");
    let _ = writeln!(
        out,
        "  node [shape=box, style=filled, fillcolor=\"#eef4fb\", fontname=\"Helvetica\"];"
    );

    for (dom, cnt) in &setup.flops_by_domain {
        let esc_dom = dot_esc(dom);
        let _ = writeln!(out, "  \"{esc_dom}\" [label=\"{esc_dom}\\n({cnt} FFs)\"];");
    }

    for row in &plan.domain_matrix {
        let color = if row.violations > 0 {
            "#d32f2f"
        } else if row.payload_crossings > 0 || row.reconvergences > 0 {
            "#f57c00"
        } else {
            "#2e7d32"
        };
        let label = dot_esc(&format!(
            "sync={} bus={} pay={} viol={}",
            row.sync_chains, row.sync_buses, row.payload_crossings, row.violations
        ));
        let _ = writeln!(
            out,
            "  \"{}\" -> \"{}\" [label=\"{label}\", color=\"{color}\", fontcolor=\"{color}\"];",
            dot_esc(&row.src_domain),
            dot_esc(&row.dst_domain)
        );
    }

    let _ = writeln!(out, "}}");
    out
}

/// Render a structured pipeline `stage_reports/<stage>.json` payload.
pub fn format_stage_report(
    report: &CdcReport,
    setup: &SetupSummary,
    plan: &CdcPlan,
    stage_name: &str,
    point_id: &str,
    feature: &str,
) -> String {
    let (status, pt_result) = match report.verdict {
        Verdict::Pass => ("pass", "pass"),
        Verdict::Fail | Verdict::Inconclusive => ("fail", "fail"),
        Verdict::Error => ("error", "error"),
    };

    let gray_buses = plan
        .sync_buses
        .iter()
        .filter(|b| b.structural_gray_hint)
        .count();
    let detail = if report.verdict == Verdict::Pass {
        let mut s = format!(
            "{}/{} FFs assigned, {} sync chains, {} buses ({} Gray), {} qualified payloads, 0 violations",
            setup.assigned_flops,
            setup.total_flops,
            plan.sync_chains.len(),
            plan.sync_buses.len(),
            gray_buses,
            plan.payload_crossings.len()
        );
        if let Some(ref fs) = report.formal {
            let _ = write!(
                s,
                "; formal: {}/{} passed ({} reduced)",
                fs.proven + fs.bounded_pass,
                fs.obligations,
                fs.equiv_reduced
            );
        }
        if let Some(ref ds) = report.dynamic {
            let _ = write!(
                s,
                "; dynamic: {:?} ({}, {} cycles)",
                ds.outcome, ds.simulator, ds.cycles
            );
        }
        let def_rec = report
            .metrics
            .get("reconvergence_deferred")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let def_gray = report
            .metrics
            .get("gray_buses_deferred")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if def_rec > 0 || def_gray > 0 {
            let mut parts = Vec::new();
            if def_rec > 0 {
                parts.push(format!("{def_rec} reconvergence(s)"));
            }
            if def_gray > 0 {
                parts.push(format!("{def_gray} attr-only Gray bus(es)"));
            }
            let _ = write!(s, " ({} deferred to formal)", parts.join(", "));
        }
        s
    } else {
        let fmt_finding = |f: &crate::model::Finding| -> String {
            let dom = match (&f.src_domain, &f.dst_domain) {
                (Some(a), Some(b)) => format!(" ({a}->{b})"),
                (None, Some(b)) => format!(" ({b})"),
                _ => String::new(),
            };
            let loc = f
                .src_loc
                .as_deref()
                .map(|l| format!(" @ {l}"))
                .unwrap_or_default();
            format!(
                "[{:?}] {}{dom}: {}{loc}: {}",
                f.severity, f.code, f.sink, f.detail
            )
        };
        let mut lines: Vec<String> = report
            .findings
            .iter()
            .filter(|f| f.severity == Severity::Error)
            .take(40)
            .map(fmt_finding)
            .collect();
        if lines.is_empty() {
            lines.push(report.reason.clone());
            lines.extend(report.findings.iter().take(40).map(fmt_finding));
        }
        lines.join("\n")
    };

    let mut metrics = report.metrics.clone();
    metrics.insert("seq_by_domain".into(), json!(setup.flops_by_domain));

    let payload = json!({
        "stage": stage_name,
        "status": status,
        "reason": report.reason,
        "points": [
            {
                "id": point_id,
                "feature": feature,
                "subcheck": feature,
                "result": pt_result,
                "detail": detail,
            }
        ],
        "metrics": metrics,
    });
    let mut text = serde_json::to_string_pretty(&payload).unwrap();
    text.push('\n');
    text
}

/// Render an error-status pipeline `stage_reports/<stage>.json` when elaboration/config loading fails.
pub fn format_stage_error(stage_name: &str, reason: &str) -> String {
    let payload = json!({
        "stage": stage_name,
        "status": "error",
        "reason": reason,
        "points": [],
        "metrics": {},
    });
    let mut text = serde_json::to_string_pretty(&payload).unwrap();
    text.push('\n');
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formal::{FormalOutcome, FormalResult, FormalSummary, ObligationKind};
    use crate::model::{CrossingSummaryRow, EngineStatus, Finding, RunProfile};
    use std::collections::BTreeMap;

    fn count_unescaped_pipes(line: &str) -> usize {
        let bytes = line.as_bytes();
        let mut count = 0usize;
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'|' {
                count += 1;
            }
            i += 1;
        }
        count
    }

    #[test]
    fn format_markdown_escapes_pipe_delimiters_in_all_variable_table_cells() {
        let setup = SetupSummary {
            top_module: "escaped_pipe_percent_mcp".into(),
            profile: RunProfile::Engineer,
            total_wires: 4,
            total_wire_bits: 10,
            total_cells: 4,
            total_flops: 2,
            assigned_flops: 2,
            unassigned_flops: 0,
            multi_clock_flops: 0,
            total_latches: 0,
            total_memories: 0,
            total_blackboxes: 0,
            flops_by_domain: BTreeMap::new(),
            flops_by_reset: BTreeMap::new(),
            reset_sync_chains: 0,
            unconstrained_input_ports: Vec::new(),
            unassigned_flop_names: Vec::new(),
            elapsed_ms: 1,
            findings: Vec::new(),
        };
        let plan = CdcPlan {
            schema_version: "0.2".into(),
            top_module: "escaped_pipe_percent_mcp".into(),
            hard_violations: Vec::new(),
            rdc_findings: Vec::new(),
            sync_chains: Vec::new(),
            sync_buses: Vec::new(),
            payload_crossings: Vec::new(),
            reconvergences: Vec::new(),
            unclassified_crossings: Vec::new(),
            domain_matrix: vec![CrossingSummaryRow {
                src_domain: "clk|a".into(),
                dst_domain: "clk|b".into(),
                sync_chains: 1,
                sync_buses: 0,
                payload_crossings: 1,
                reconvergences: 0,
                violations: 1,
            }],
            truncated_cones: 0,
            structural_ms: 1,
        };
        let formal = FormalSummary::from_results(
            vec![FormalResult {
                obligation_id: "OBL-STABILITY:1".into(),
                kind: ObligationKind::Stability,
                src_domain: "clk|a".into(),
                dst_domain: "clk|b".into(),
                sink: "dst|pay%0d_q".into(),
                outcome: FormalOutcome::Counterexample,
                engine: "sby|bmc".into(),
                elapsed_ms: 5,
                vcd: Some("/tmp/trace|0.vcd".into()),
                cover_hits: 0,
                log_tail: String::new(),
                src_loc: None,
            }],
            1,
            0,
            5,
        );
        let finding = Finding::structural(
            Severity::Error,
            "CDC-012",
            Some("clk|a".into()),
            Some("clk|b".into()),
            Some("pay_a".into()),
            "dst|pay%0d_q",
            "payload changed during capture | witness",
            None,
        );
        let report = CdcReport {
            schema_version: "0.2".into(),
            top_module: "escaped_pipe_percent_mcp".into(),
            profile: RunProfile::Engineer,
            verdict: Verdict::Fail,
            reason: "1 violation".into(),
            engines: BTreeMap::from([("formal".into(), EngineStatus::Fail)]),
            metrics: BTreeMap::new(),
            findings: vec![finding],
            suppressed: Vec::new(),
            carried_over: Vec::new(),
            baseline: None,
            formal: Some(formal),
            dynamic: None,
        };

        let md = format_markdown(&report, &setup, &plan);
        assert!(md.contains("`dst\\|pay%0d_q`"), "{md}");
        let mut expected_pipes: Option<usize> = None;
        for line in md.lines() {
            if line.starts_with('|') {
                let n = count_unescaped_pipes(line);
                if let Some(exp) = expected_pipes {
                    assert_eq!(n, exp, "malformed Markdown table row: {line}");
                } else {
                    expected_pipes = Some(n);
                }
            } else {
                expected_pipes = None;
            }
        }
    }

    #[test]
    fn format_dot_escapes_quotes_and_backslashes_in_identifiers_and_labels() {
        let dom_a = r#"clk\"a\l"#;
        let dom_b = r#"clk\b"1"#;
        let setup = SetupSummary {
            top_module: r#"top\"mod"#.into(),
            profile: RunProfile::Engineer,
            total_wires: 1,
            total_wire_bits: 1,
            total_cells: 1,
            total_flops: 3,
            assigned_flops: 3,
            unassigned_flops: 0,
            multi_clock_flops: 0,
            total_latches: 0,
            total_memories: 0,
            total_blackboxes: 0,
            flops_by_domain: BTreeMap::from([(dom_a.into(), 2), (dom_b.into(), 1)]),
            flops_by_reset: BTreeMap::new(),
            reset_sync_chains: 0,
            unconstrained_input_ports: Vec::new(),
            unassigned_flop_names: Vec::new(),
            elapsed_ms: 1,
            findings: Vec::new(),
        };
        let plan = CdcPlan {
            schema_version: "0.2".into(),
            top_module: r#"top\"mod"#.into(),
            hard_violations: Vec::new(),
            rdc_findings: Vec::new(),
            sync_chains: Vec::new(),
            sync_buses: Vec::new(),
            payload_crossings: Vec::new(),
            reconvergences: Vec::new(),
            unclassified_crossings: Vec::new(),
            domain_matrix: vec![CrossingSummaryRow {
                src_domain: dom_a.into(),
                dst_domain: dom_b.into(),
                sync_chains: 1,
                sync_buses: 0,
                payload_crossings: 0,
                reconvergences: 0,
                violations: 0,
            }],
            truncated_cones: 0,
            structural_ms: 1,
        };

        let dot = format_dot(&setup, &plan);
        assert!(dot.contains(r#"digraph "top\\\"mod" {"#), "{dot}");
        assert!(
            dot.contains(r#"  "clk\\\"a\\l" [label="clk\\\"a\\l\n(2 FFs)"];"#),
            "{dot}"
        );
        assert!(dot.contains(r#"  "clk\\\"a\\l" -> "clk\\b\"1" ["#), "{dot}");
    }
}
