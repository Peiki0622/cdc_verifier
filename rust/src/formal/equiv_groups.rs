//! Hierarchical equivalence-class reduction with verified cutpoint over-approximation,
//! per-subgroup full-cone non-vacuity checking, and exact full-cone DAG isomorphism fallback.

use super::{FormalObligation, FormalOutcome, FormalResult, ObligationKind};
use indexmap::IndexMap;

#[derive(Debug, Clone)]
pub struct EquivPlan {
    /// Cutpoint-class representatives (always the maximum-`depth_hint` member of each class).
    pub representative_indices: Vec<usize>,
    /// For each obligation `i`, its cutpoint-class representative index (`depth_hint[rep] >= depth_hint[i]`).
    pub member_rep: Vec<usize>,
    /// For each obligation `i`, its exact un-cut full-cone isomorphism representative index
    /// (`depth_hint[full_rep] >= depth_hint[i]`).
    pub full_member_rep: Vec<usize>,
    pub num_classes: usize,
}

pub fn build_equiv_plan(obligations: &[FormalObligation]) -> EquivPlan {
    let mut classes: IndexMap<(ObligationKind, String), Vec<usize>> = IndexMap::new();
    let mut full_classes: IndexMap<(ObligationKind, String), Vec<usize>> = IndexMap::new();

    for (idx, obl) in obligations.iter().enumerate() {
        classes
            .entry((obl.kind, obl.equiv_key.clone()))
            .or_default()
            .push(idx);
        full_classes
            .entry((obl.kind, obl.full_equiv_key.clone()))
            .or_default()
            .push(idx);
    }

    let mut full_member_rep = vec![0usize; obligations.len()];
    for (_, fmembers) in &full_classes {
        let frep = *fmembers
            .iter()
            .max_by_key(|&&i| obligations[i].depth_hint)
            .unwrap_or(&fmembers[0]);
        for &m in fmembers {
            full_member_rep[m] = frep;
        }
    }

    let mut representative_indices = Vec::with_capacity(classes.len());
    let mut member_rep = vec![0usize; obligations.len()];

    for (_, members) in &classes {
        let rep = *members
            .iter()
            .max_by_key(|&&i| obligations[i].depth_hint)
            .unwrap_or(&members[0]);
        representative_indices.push(rep);
        for &m in members {
            member_rep[m] = rep;
        }
    }

    representative_indices.sort_unstable();
    representative_indices.dedup();
    let num_classes = classes.len();

    EquivPlan {
        representative_indices,
        member_rep,
        full_member_rep,
        num_classes,
    }
}

pub fn expand_equiv_results(
    obligations: &[FormalObligation],
    plan: &EquivPlan,
    solved: &IndexMap<usize, FormalResult>,
) -> Vec<FormalResult> {
    obligations
        .iter()
        .enumerate()
        .map(|(idx, obl)| {
            if let Some(exact) = solved.get(&idx) {
                return exact.clone();
            }
            let full_rep = plan.full_member_rep[idx];
            if let Some(rep) = solved.get(&full_rep) {
                return FormalResult {
                    obligation_id: obl.id.clone(),
                    kind: obl.kind,
                    src_domain: obl.src_domain.clone(),
                    dst_domain: obl.dst_domain.clone(),
                    sink: obl.sink.clone(),
                    outcome: rep.outcome,
                    engine: format!("{}(full-equiv:{})", rep.engine, rep.obligation_id),
                    elapsed_ms: 0,
                    vcd: rep.vcd.clone(),
                    cover_hits: rep.cover_hits,
                    log_tail: String::new(),
                    src_loc: obl.src_loc.clone(),
                };
            }
            FormalResult {
                obligation_id: obl.id.clone(),
                kind: obl.kind,
                src_domain: obl.src_domain.clone(),
                dst_domain: obl.dst_domain.clone(),
                sink: obl.sink.clone(),
                outcome: FormalOutcome::Unknown,
                engine: "none".into(),
                elapsed_ms: 0,
                vcd: None,
                cover_hits: 0,
                log_tail: "unverified equivalence peer".into(),
                src_loc: obl.src_loc.clone(),
            }
        })
        .collect()
}
