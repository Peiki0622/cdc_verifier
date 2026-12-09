//! Structural CDC & RDC classifier producing `CdcPlan`.

use crate::ir::netlist::Netlist;
use crate::model::{CdcPlan, CrossingSummaryRow, Severity};
use crate::setup::census::SetupResult;
use crate::structural::rdc::evaluate_rdc_rules;
use crate::structural::rules::evaluate_cdc_rules;
use crate::structural::sync_detect::{detect_synchronizers, StructuralOptions};
use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

/// Run structural CDC and RDC analysis and return the unified `CdcPlan`.
pub fn run_structural_analysis(
    nl: &Netlist,
    setup: &SetupResult,
    opts: &StructuralOptions,
) -> CdcPlan {
    let start = Instant::now();
    let mut eff_opts = opts.clone();
    eff_opts.min_sync_stages = eff_opts.min_sync_stages.max(2);
    eff_opts.raw_multibit_limit = eff_opts.raw_multibit_limit.max(2);

    let syncs = detect_synchronizers(nl, setup, &eff_opts);
    let rules = evaluate_cdc_rules(nl, setup, &syncs, &eff_opts);
    let (rdc_findings, rdc_truncated_cones) = evaluate_rdc_rules(nl, setup, &eff_opts);

    let mut hard_violations = Vec::new();
    let mut seen_fp = HashSet::new();
    for f in syncs
        .hard_violations
        .into_iter()
        .chain(rules.hard_violations.into_iter())
    {
        if seen_fp.insert(f.fingerprint()) {
            hard_violations.push(f);
        }
    }

    let mut matrix_map: BTreeMap<(String, String), CrossingSummaryRow> = BTreeMap::new();
    fn get_row<'a>(
        m: &'a mut BTreeMap<(String, String), CrossingSummaryRow>,
        s: &str,
        d: &str,
    ) -> &'a mut CrossingSummaryRow {
        m.entry((s.to_string(), d.to_string()))
            .or_insert_with(|| CrossingSummaryRow {
                src_domain: s.to_string(),
                dst_domain: d.to_string(),
                sync_chains: 0,
                sync_buses: 0,
                payload_crossings: 0,
                reconvergences: 0,
                violations: 0,
            })
    }

    for sc in &syncs.sync_chains {
        get_row(&mut matrix_map, &sc.src_domain, &sc.dst_domain).sync_chains += 1;
    }
    for sb in &syncs.sync_buses {
        get_row(&mut matrix_map, &sb.src_domain, &sb.dst_domain).sync_buses += 1;
    }
    for pc in &rules.payload_crossings {
        get_row(&mut matrix_map, &pc.src_domain, &pc.dst_domain).payload_crossings += 1;
    }
    for rc in &rules.reconvergences {
        get_row(&mut matrix_map, &rc.src_domain, &rc.dst_domain).reconvergences += 1;
    }
    for f in hard_violations.iter().chain(rdc_findings.iter()) {
        if f.severity == Severity::Error {
            if let (Some(ref s), Some(ref d)) = (&f.src_domain, &f.dst_domain) {
                get_row(&mut matrix_map, s, d).violations += 1;
            }
        }
    }

    CdcPlan {
        schema_version: "0.2".to_string(),
        top_module: nl.top_module.clone(),
        hard_violations,
        rdc_findings,
        sync_chains: syncs.sync_chains,
        sync_buses: syncs.sync_buses,
        payload_crossings: rules.payload_crossings,
        reconvergences: rules.reconvergences,
        unclassified_crossings: rules.unclassified_crossings,
        domain_matrix: matrix_map.into_values().collect(),
        truncated_cones: rules.truncated_cones + rdc_truncated_cones,
        structural_ms: start.elapsed().as_millis() as u64,
    }
}
