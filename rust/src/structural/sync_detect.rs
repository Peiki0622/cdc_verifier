//! Bit-level synchronizer chain detection, hold-mux peeling, SyncBus grouping,
//! Gray-code structural hint detection, known CDC primitives, and qualifier propagation.

use crate::ir::netlist::{BitDriver, BitId, Cell, CellId, CellKind, Netlist};
use crate::model::{
    ClockEdge, ClockRelation, Finding, RunProfile, Severity, SyncBus, SyncChain, SyncScheme,
};
use crate::setup::census::SetupResult;
use crate::setup::clock_tree::ClockAssignStatus;
use crate::setup::domain_map::DomainId;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

#[derive(Debug, Clone)]
pub struct StructuralOptions {
    pub profile: RunProfile,
    pub min_sync_stages: usize,
    pub raw_multibit_limit: usize,
    pub sync_primitives: Vec<String>,
    pub allow_vendor_cdc_primitives: bool,
    pub max_cone_depth: usize,
    pub max_cone_bits: usize,
}

impl Default for StructuralOptions {
    fn default() -> Self {
        Self {
            profile: RunProfile::Engineer,
            min_sync_stages: 2,
            raw_multibit_limit: 8,
            sync_primitives: Vec::new(),
            allow_vendor_cdc_primitives: true,
            max_cone_depth: 512,
            max_cone_bits: 100_000,
        }
    }
}

/// Result of unwrapping a FF bit's explicit `EN` pin and any Yosys `proc` self-hold `$mux`es.
#[derive(Debug, Clone)]
pub struct HoldMuxView {
    pub enable_bits: Vec<BitId>,
    /// 1:1 parallel to `enable_bits`: exact path conditions `(cond_bit, active_when_one)` that MUST
    /// hold for that enable mux to be reached (`active_when_one == true` => forcing `cond_bit == 0`
    /// disables this branch; `active_when_one == false` => forcing `cond_bit == 1` disables this branch).
    pub enable_guards: Vec<Vec<(BitId, bool)>>,
    pub data_bits: Vec<BitId>,
    pub is_enabled: bool,
    /// Select bits of synchronous-reset/clear muxes (one branch constant); not counted as enables.
    pub srst_bits: Vec<BitId>,
    /// 1:1 parallel to `srst_bits`: exact path conditions guarding each synchronous-reset/clear mux.
    pub srst_guards: Vec<Vec<(BitId, bool)>>,
}

pub type BitSyncGroups = Vec<Vec<(DomainId, u32, bool)>>;

/// Output of the synchronizer & qualifier discovery pass.
#[derive(Debug)]
pub struct SyncDetectionResult {
    pub sync_chains: Vec<SyncChain>,
    pub sync_buses: Vec<SyncBus>,
    pub hard_violations: Vec<Finding>,
    /// FF bits already claimed as a stage of a detected sync chain (or reported sync defect).
    pub handled_ff_bits: HashSet<(CellId, u32)>,
    /// Synchronized tail bits -> `(src_domain, dst_domain, group_label)`.
    pub sync_tail_sources: HashMap<BitId, (DomainId, DomainId, String)>,
    /// Interned sync-group names indexed by `u16`.
    pub group_names: Vec<String>,
    /// Flat per-BitId forward-propagated qualifiers (`(DomainId, group_idx, comb_only)`).
    pub bit_sync_groups: BitSyncGroups,
    /// Bidirectional domain pairs `(a, b)` where sync chains exist in both `a->b` and `b->a`.
    pub bidirectional_sync_pairs: HashSet<(DomainId, DomainId)>,
    /// Recognized CDC primitive instances (so blackbox checks don't emit false CDC-BBX).
    pub recognized_primitive_cells: HashSet<CellId>,
    /// Per interned group: is it a Gray-coded bus (exempt from reconvergence)?
    pub group_is_gray: Vec<bool>,
    /// Per interned group: source bits of its member chains.
    pub group_src_bits: Vec<Vec<BitId>>,
    /// Per interned group: destination domain.
    pub group_dst_dom: Vec<Option<DomainId>>,
}

impl SyncDetectionResult {
    /// Collect all synchronized qualifier group names for `bit` (includes 1 local control FF hop).
    pub fn collect_qualifiers_for(
        &self,
        bit: BitId,
        dst: &mut BTreeMap<DomainId, BTreeSet<String>>,
    ) {
        let Some(entries) = self.bit_sync_groups.get(bit.index()) else {
            return;
        };
        for &(sd, gid, _) in entries {
            dst.entry(sd)
                .or_default()
                .insert(self.group_names[gid as usize].clone());
        }
    }

    /// Collect synchronized qualifiers eligible to act as a clean masking gate:
    /// - any purely combinational sync-tail descendant (`comb_only == true`, including Gray buses), OR
    /// - a 1-bit scalar local control FF (e.g. registered `rempty` / `valid` flag), excluding multi-bit counters.
    pub fn collect_mask_qualifiers_for(
        &self,
        nl: &Netlist,
        bit: BitId,
        dst: &mut BTreeMap<DomainId, BTreeSet<String>>,
    ) {
        let Some(entries) = self.bit_sync_groups.get(bit.index()) else {
            return;
        };
        let is_scalar_ctrl_ff = {
            let mut cur = peel_buf_only(nl, bit);
            // Allow a single unary negation (`!rempty_q`) around a 1-bit scalar control FF.
            if let Some(BitDriver::CellOut {
                cell_id, bit_pos, ..
            }) = nl.driver_of(cur)
            {
                let c = nl.cell(cell_id);
                if c.kind == CellKind::Not {
                    if let Some(&a) = c.input_bits("A").and_then(|v| v.get(bit_pos as usize)) {
                        cur = peel_buf_only(nl, a);
                    }
                }
            }
            match nl.driver_of(cur) {
                Some(BitDriver::CellOut { cell_id, .. }) => nl
                    .cell(cell_id)
                    .ff_info
                    .as_ref()
                    .is_some_and(|ff| ff.q_bits.len() == 1),
                _ => false,
            }
        };
        for &(sd, gid, comb_only) in entries {
            if comb_only || is_scalar_ctrl_ff {
                dst.entry(sd)
                    .or_default()
                    .insert(self.group_names[gid as usize].clone());
            }
        }
    }

    /// Collect purely combinational sync provenance (`comb_only == true`) for `CDC-006` reconvergence.
    pub fn collect_comb_sync_groups_for(
        &self,
        bit: BitId,
        dst: &mut BTreeMap<DomainId, BTreeSet<String>>,
    ) {
        let Some(entries) = self.bit_sync_groups.get(bit.index()) else {
            return;
        };
        for &(sd, gid, comb_only) in entries {
            if comb_only
                && !self
                    .group_is_gray
                    .get(gid as usize)
                    .copied()
                    .unwrap_or(false)
            {
                dst.entry(sd)
                    .or_default()
                    .insert(self.group_names[gid as usize].clone());
            }
        }
    }

    /// Non-Gray, comb-only sync group ids reaching `bit`, keyed by source domain.
    pub fn comb_group_ids_for(&self, bit: BitId, dst: &mut BTreeMap<DomainId, BTreeSet<u32>>) {
        let Some(entries) = self.bit_sync_groups.get(bit.index()) else {
            return;
        };
        for &(sd, gid, comb_only) in entries {
            if comb_only
                && !self
                    .group_is_gray
                    .get(gid as usize)
                    .copied()
                    .unwrap_or(false)
            {
                dst.entry(sd).or_default().insert(gid);
            }
        }
    }

    pub fn comb_group_count_for_domain(&self, bit: BitId, src_d: DomainId) -> usize {
        let Some(entries) = self.bit_sync_groups.get(bit.index()) else {
            return 0;
        };
        let mut gids: BTreeSet<u32> = BTreeSet::new();
        for &(sd, gid, comb_only) in entries {
            if sd == src_d
                && comb_only
                && !self
                    .group_is_gray
                    .get(gid as usize)
                    .copied()
                    .unwrap_or(false)
            {
                gids.insert(gid);
            }
        }
        gids.len()
    }

    pub fn collect_all_qualifier_names(&self, bit: BitId, out: &mut Vec<String>) -> bool {
        let Some(entries) = self.bit_sync_groups.get(bit.index()) else {
            return false;
        };
        let mut any = false;
        for &(_, gid, _) in entries {
            let name = &self.group_names[gid as usize];
            if !out.contains(name) {
                out.push(name.clone());
            }
            any = true;
        }
        any
    }
}

/// Unwrap explicit `EN` and self-holding `$mux`/`$pmux` feedback on a single FF bit.
pub fn peel_hold_mux(nl: &Netlist, cell_id: CellId, bit_pos: usize) -> HoldMuxView {
    let cell = nl.cell(cell_id);
    let Some(ref ff) = cell.ff_info else {
        return HoldMuxView {
            enable_bits: vec![],
            enable_guards: vec![],
            data_bits: vec![],
            is_enabled: false,
            srst_bits: vec![],
            srst_guards: vec![],
        };
    };

    let mut enable_bits = Vec::new();
    let mut enable_guards: Vec<Vec<(BitId, bool)>> = Vec::new();
    let mut path_guards: Vec<(BitId, bool)> = Vec::new();
    if let Some(en) = ff.en_bit {
        if !en.is_const() {
            enable_bits.push(en);
            enable_guards.push(Vec::new());
            path_guards.push((en, ff.en_active_high));
        }
    }

    let Some(&d_bit) = ff.d_bits.get(bit_pos) else {
        return HoldMuxView {
            enable_bits,
            enable_guards,
            data_bits: vec![],
            is_enabled: false,
            srst_bits: vec![],
            srst_guards: vec![],
        };
    };
    let Some(&q_bit) = ff.q_bits.get(bit_pos) else {
        let is_enabled = !enable_bits.is_empty();
        return HoldMuxView {
            enable_bits,
            enable_guards,
            data_bits: vec![d_bit],
            is_enabled,
            srst_bits: vec![],
            srst_guards: vec![],
        };
    };

    let mut data_bits = Vec::new();
    let mut srst_bits = Vec::new();
    let mut srst_guards: Vec<Vec<(BitId, bool)>> = Vec::new();
    if let Some(sr) = ff.sync_rst_bit {
        if !sr.is_const() {
            srst_bits.push(sr);
            srst_guards.push(Vec::new());
        }
    }
    peel_mux_recursive(
        nl,
        d_bit,
        q_bit,
        6,
        &mut path_guards,
        &mut enable_bits,
        &mut enable_guards,
        &mut data_bits,
        &mut srst_bits,
        &mut srst_guards,
    );

    let is_enabled = !enable_bits.is_empty();
    HoldMuxView {
        enable_bits,
        enable_guards,
        data_bits,
        is_enabled,
        srst_bits,
        srst_guards,
    }
}

#[allow(clippy::too_many_arguments)]
fn peel_mux_recursive(
    nl: &Netlist,
    cur_bit: BitId,
    q_bit: BitId,
    depth: usize,
    path_guards: &mut Vec<(BitId, bool)>,
    enable_bits: &mut Vec<BitId>,
    enable_guards: &mut Vec<Vec<(BitId, bool)>>,
    data_bits: &mut Vec<BitId>,
    srst_bits: &mut Vec<BitId>,
    srst_guards: &mut Vec<Vec<(BitId, bool)>>,
) {
    let peeled = peel_buf_only(nl, cur_bit);
    if peeled == q_bit {
        return;
    }
    if depth == 0 || peeled.is_const() {
        data_bits.push(peeled);
        return;
    }

    let Some(BitDriver::CellOut {
        cell_id, bit_pos, ..
    }) = nl.driver_of(peeled)
    else {
        data_bits.push(peeled);
        return;
    };

    let cell = nl.cell(cell_id);
    match cell.kind {
        CellKind::Mux => {
            let a = cell
                .input_bits("A")
                .and_then(|v| v.get(bit_pos as usize))
                .copied();
            let b = cell
                .input_bits("B")
                .and_then(|v| v.get(bit_pos as usize))
                .copied();
            let s = cell.input_bits("S").and_then(|v| v.first()).copied();

            if let (Some(ab), Some(bb), Some(sb)) = (a, b, s) {
                let a_holds = branch_holds_self(nl, ab, q_bit, 2);
                let b_holds = branch_holds_self(nl, bb, q_bit, 2);
                if a_holds && !b_holds {
                    if !sb.is_const() {
                        enable_bits.push(sb);
                        enable_guards.push(path_guards.clone());
                        path_guards.push((sb, true));
                    }
                    peel_mux_recursive(
                        nl,
                        bb,
                        q_bit,
                        depth - 1,
                        path_guards,
                        enable_bits,
                        enable_guards,
                        data_bits,
                        srst_bits,
                        srst_guards,
                    );
                    if !sb.is_const() {
                        path_guards.pop();
                    }
                    return;
                }
                if b_holds && !a_holds {
                    if !sb.is_const() {
                        enable_bits.push(sb);
                        enable_guards.push(path_guards.clone());
                        path_guards.push((sb, false));
                    }
                    peel_mux_recursive(
                        nl,
                        ab,
                        q_bit,
                        depth - 1,
                        path_guards,
                        enable_bits,
                        enable_guards,
                        data_bits,
                        srst_bits,
                        srst_guards,
                    );
                    if !sb.is_const() {
                        path_guards.pop();
                    }
                    return;
                }
                // Priority `if (c1) q <= v1; else if (c2) q <= v2;` chain lowered as nested `$mux`es
                // where at least one branch can still hold `q_bit` on an inner mux path.
                let a_can_hold = branch_can_hold_self(nl, ab, q_bit, depth.min(4));
                let b_can_hold = branch_can_hold_self(nl, bb, q_bit, depth.min(4));
                if a_can_hold || b_can_hold {
                    if !sb.is_const() {
                        enable_bits.push(sb);
                        enable_guards.push(path_guards.clone());
                    }
                    // `B` branch is reached only when `sb == 1`
                    if !sb.is_const() {
                        path_guards.push((sb, true));
                    }
                    peel_mux_recursive(
                        nl,
                        bb,
                        q_bit,
                        depth - 1,
                        path_guards,
                        enable_bits,
                        enable_guards,
                        data_bits,
                        srst_bits,
                        srst_guards,
                    );
                    if !sb.is_const() {
                        path_guards.pop();
                        path_guards.push((sb, false));
                    }
                    // `A` branch is reached only when `sb == 0`
                    peel_mux_recursive(
                        nl,
                        ab,
                        q_bit,
                        depth - 1,
                        path_guards,
                        enable_bits,
                        enable_guards,
                        data_bits,
                        srst_bits,
                        srst_guards,
                    );
                    if !sb.is_const() {
                        path_guards.pop();
                    }
                    return;
                }
                // Synchronous reset/clear mux: one branch constant, the other carries data.
                let a_const = peel_buf_only(nl, ab).is_const();
                let b_const = peel_buf_only(nl, bb).is_const();
                if a_const != b_const && !sb.is_const() {
                    srst_bits.push(sb);
                    srst_guards.push(path_guards.clone());
                    let other = if a_const { bb } else { ab };
                    path_guards.push((sb, a_const));
                    peel_mux_recursive(
                        nl,
                        other,
                        q_bit,
                        depth - 1,
                        path_guards,
                        enable_bits,
                        enable_guards,
                        data_bits,
                        srst_bits,
                        srst_guards,
                    );
                    path_guards.pop();
                    return;
                }
            }
            data_bits.push(peeled);
        }
        CellKind::Pmux => {
            let a = cell
                .input_bits("A")
                .and_then(|v| v.get(bit_pos as usize))
                .copied();
            if a.map(|ab| peel_buf_only(nl, ab) == q_bit).unwrap_or(false) {
                let s_vec: Vec<BitId> =
                    cell.input_bits("S").map(|s| s.to_vec()).unwrap_or_default();
                for &sb in &s_vec {
                    if !sb.is_const() {
                        enable_bits.push(sb);
                        enable_guards.push(path_guards.clone());
                    }
                }
                let width = cell.output_bits("Y").map(|y| y.len()).unwrap_or(1).max(1);
                if let Some(b_bits) = cell.input_bits("B") {
                    let lanes = b_bits.len() / width;
                    for lane in 0..lanes {
                        if let Some(&lb) = b_bits.get(lane * width + bit_pos as usize) {
                            let lane_sb = s_vec.get(lane).copied().filter(|b| !b.is_const());
                            if let Some(sb) = lane_sb {
                                path_guards.push((sb, true));
                            }
                            peel_mux_recursive(
                                nl,
                                lb,
                                q_bit,
                                depth - 1,
                                path_guards,
                                enable_bits,
                                enable_guards,
                                data_bits,
                                srst_bits,
                                srst_guards,
                            );
                            if lane_sb.is_some() {
                                path_guards.pop();
                            }
                        }
                    }
                }
                return;
            }
            data_bits.push(peeled);
        }
        _ => data_bits.push(peeled),
    }
}

/// True if `bit` can hold `q_bit` on at least one branch of a nested `$mux`/`$pmux` tree.
fn branch_can_hold_self(nl: &Netlist, bit: BitId, q_bit: BitId, depth: usize) -> bool {
    let p = peel_buf_only(nl, bit);
    if p == q_bit {
        return true;
    }
    if depth == 0 || p.is_const() {
        return false;
    }
    let Some(BitDriver::CellOut {
        cell_id, bit_pos, ..
    }) = nl.driver_of(p)
    else {
        return false;
    };
    let cell = nl.cell(cell_id);
    match cell.kind {
        CellKind::Mux => {
            let a = cell
                .input_bits("A")
                .and_then(|v| v.get(bit_pos as usize))
                .copied();
            let b = cell
                .input_bits("B")
                .and_then(|v| v.get(bit_pos as usize))
                .copied();
            a.is_some_and(|ab| branch_can_hold_self(nl, ab, q_bit, depth - 1))
                || b.is_some_and(|bb| branch_can_hold_self(nl, bb, q_bit, depth - 1))
        }
        CellKind::Pmux => {
            let a = cell
                .input_bits("A")
                .and_then(|v| v.get(bit_pos as usize))
                .copied();
            if a.is_some_and(|ab| branch_can_hold_self(nl, ab, q_bit, depth - 1)) {
                return true;
            }
            let width = cell.output_bits("Y").map(|y| y.len()).unwrap_or(1).max(1);
            if let Some(b_bits) = cell.input_bits("B") {
                let lanes = b_bits.len() / width;
                for lane in 0..lanes {
                    if let Some(&lb) = b_bits.get(lane * width + bit_pos as usize) {
                        if branch_can_hold_self(nl, lb, q_bit, depth - 1) {
                            return true;
                        }
                    }
                }
            }
            false
        }
        _ => false,
    }
}

/// True if `bit` equals `q_bit` directly or via a mux whose branches are only `q_bit` or constants.
fn branch_holds_self(nl: &Netlist, bit: BitId, q_bit: BitId, depth: usize) -> bool {
    let p = peel_buf_only(nl, bit);
    if p == q_bit {
        return true;
    }
    if depth == 0 || p.is_const() {
        return false;
    }
    if let Some(BitDriver::CellOut {
        cell_id, bit_pos, ..
    }) = nl.driver_of(p)
    {
        let cell = nl.cell(cell_id);
        if cell.kind == CellKind::Mux {
            let a = cell
                .input_bits("A")
                .and_then(|v| v.get(bit_pos as usize))
                .copied();
            let b = cell
                .input_bits("B")
                .and_then(|v| v.get(bit_pos as usize))
                .copied();
            if let (Some(ab), Some(bb)) = (a, b) {
                let a_self = branch_holds_self(nl, ab, q_bit, depth - 1);
                let b_self = branch_holds_self(nl, bb, q_bit, depth - 1);
                return (a_self && (bb.is_const() || b_self))
                    || (b_self && (ab.is_const() || a_self));
            }
        }
    }
    false
}

/// Follow `$buf` cells and constant-select `$mux` aliases backwards only
/// (stops at any real logic gate or sequential cell).
pub fn peel_buf_only(nl: &Netlist, mut bit: BitId) -> BitId {
    for _ in 0..16 {
        if bit.is_const() {
            return bit;
        }
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(bit)
        else {
            return bit;
        };
        let cell = nl.cell(cell_id);
        if cell.kind == CellKind::Buf {
            if let Some(&a) = cell.input_bits("A").and_then(|v| v.get(bit_pos as usize)) {
                bit = a;
                continue;
            }
        } else if cell.kind == CellKind::Mux {
            if let Some(sv) = cell
                .input_bits("S")
                .and_then(|v| v.first())
                .and_then(|&s| crate::setup::reset_tree::eval_const_bit(nl, s))
            {
                let pin = if sv { "B" } else { "A" };
                if let Some(&inp) = cell.input_bits(pin).and_then(|v| v.get(bit_pos as usize)) {
                    bit = inp;
                    continue;
                }
            }
        }
        break;
    }
    bit
}

/// Collect all real sinks of `bit` by looking through `$buf` cells and constant-select `$mux`
/// aliases, plus whether any visited bit drives a top-level output port.
fn real_sinks_through_bufs(nl: &Netlist, start_bit: BitId) -> (Vec<(CellId, u16, u32)>, bool) {
    let mut out = Vec::new();
    let mut out_port_loaded = false;
    let mut queue = VecDeque::new();
    let mut seen = BTreeSet::new();
    queue.push_back(start_bit);
    seen.insert(start_bit);

    while let Some(b) = queue.pop_front() {
        out_port_loaded |= nl.output_port_sinks.contains_key(&b);
        for sink in nl.sinks_of(b) {
            let cell = nl.cell(sink.cell_id);
            if cell.kind == CellKind::Buf {
                if let Some(&y) = cell
                    .output_bits("Y")
                    .and_then(|v| v.get(sink.bit_pos as usize))
                {
                    if seen.insert(y) {
                        queue.push_back(y);
                    }
                    continue;
                }
            } else if cell.kind == CellKind::Mux {
                if let Some(sv) = cell
                    .input_bits("S")
                    .and_then(|v| v.first())
                    .and_then(|&s| crate::setup::reset_tree::eval_const_bit(nl, s))
                {
                    let pin_name = cell
                        .inputs
                        .get(sink.pin_idx as usize)
                        .map(|(n, _)| n.as_str())
                        .unwrap_or("");
                    if (sv && pin_name == "B") || (!sv && pin_name == "A") {
                        if let Some(&y) = cell
                            .output_bits("Y")
                            .and_then(|v| v.get(sink.bit_pos as usize))
                        {
                            if seen.insert(y) {
                                queue.push_back(y);
                            }
                            continue;
                        }
                    } else if (sv && pin_name == "A") || (!sv && pin_name == "B") {
                        // Dead unselected branch of a constant-select `$mux`.
                        continue;
                    }
                }
            }
            out.push((sink.cell_id, sink.pin_idx, sink.bit_pos));
        }
    }
    (out, out_port_loaded)
}

/// True when every source in the combinational fan-in of `bit` is local to `dst_dom`
/// (constant, a port not typed to an asynchronous domain, or a flop not asynchronous to `dst_dom`).
/// Used to accept synchronous-reset selects on synchronizer stages.
pub fn select_is_local(nl: &Netlist, setup: &SetupResult, dst_dom: DomainId, bit: BitId) -> bool {
    let dm = &setup.domain_map;
    let mut stack = vec![bit];
    let mut seen: HashSet<BitId> = HashSet::new();
    while let Some(b) = stack.pop() {
        if b.is_const() || !seen.insert(b) {
            continue;
        }
        if seen.len() > 256 {
            return false;
        }
        match nl.driver_of(b) {
            None => {}
            Some(BitDriver::Port { .. }) => {
                if let Some(&d) = dm.input_port_bit_domain.get(&b) {
                    if dm.relation(d, dst_dom) == ClockRelation::Asynchronous {
                        return false;
                    }
                }
            }
            Some(BitDriver::CellOut { cell_id, .. }) => {
                let cell = nl.cell(cell_id);
                if cell.kind.is_flop() {
                    if let Some((d, _)) = single_flop_domain(setup, cell_id) {
                        if dm.relation(d, dst_dom) == ClockRelation::Asynchronous {
                            return false;
                        }
                    }
                } else if cell.kind.is_combinational() {
                    for (_, ins) in &cell.inputs {
                        stack.extend(ins.iter().copied());
                    }
                } else {
                    return false;
                }
            }
        }
    }
    true
}

/// Real sinks of `start_bit`, looking through `$buf`s and through synchronous-reset muxes
/// (`S ? const : x` / `S ? x : const` with a select local to `dst_dom`), plus whether any visited
/// net drives a top-level output port.
pub fn sinks_through_srst(
    nl: &Netlist,
    setup: &SetupResult,
    dst_dom: DomainId,
    start_bit: BitId,
) -> (Vec<(CellId, u16, u32)>, bool) {
    let mut out = Vec::new();
    let mut out_port_loaded = false;
    let mut frontier = vec![(start_bit, 0usize)];
    let mut seen = BTreeSet::new();
    while let Some((b, depth)) = frontier.pop() {
        let (buf_sinks, buf_port) = real_sinks_through_bufs(nl, b);
        out_port_loaded |= buf_port;
        for (cid, pin_idx, bpos) in buf_sinks {
            let cell = nl.cell(cid);
            let pin = cell
                .inputs
                .get(pin_idx as usize)
                .map(|(n, _)| n.as_str())
                .unwrap_or("");
            if cell.kind == CellKind::Mux && (pin == "A" || pin == "B") && depth < 4 {
                let other = if pin == "A" { "B" } else { "A" };
                let other_const = cell
                    .input_bits(other)
                    .and_then(|v| v.get(bpos as usize))
                    .map(|&ob| peel_buf_only(nl, ob).is_const())
                    .unwrap_or(false);
                let sel = cell.input_bits("S").and_then(|v| v.first()).copied();
                if other_const {
                    if let (Some(sel), Some(&y)) = (
                        sel,
                        cell.output_bits("Y").and_then(|v| v.get(bpos as usize)),
                    ) {
                        if select_is_local(nl, setup, dst_dom, sel) && seen.insert(y) {
                            frontier.push((y, depth + 1));
                            continue;
                        }
                    }
                }
            }
            out.push((cid, pin_idx, bpos));
        }
    }
    (out, out_port_loaded)
}

/// Resolve a sink returned by [`sinks_through_srst`] into the "logical D" view: returns the
/// flop bit if `(cid, pin)` is a flop `D` pin.
fn is_flop_d_sink(nl: &Netlist, cid: CellId, pin_idx: u16) -> bool {
    let cell = nl.cell(cid);
    cell.kind.is_flop()
        && cell
            .inputs
            .get(pin_idx as usize)
            .map(|(n, _)| n == "D")
            .unwrap_or(false)
}

/// Do all synchronous-reset selects of `(cid, bit)` stay local to `dst_dom`?
pub fn srst_local(
    nl: &Netlist,
    setup: &SetupResult,
    dst_dom: DomainId,
    view: &HoldMuxView,
) -> bool {
    view.srst_bits
        .iter()
        .all(|&b| select_is_local(nl, setup, dst_dom, b))
}

fn canonical_srst_bit(nl: &Netlist, mut bit: BitId) -> BitId {
    for _ in 0..8 {
        bit = peel_buf_only(nl, bit);
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(bit)
        else {
            break;
        };
        let cell = nl.cell(cell_id);
        let out_w = cell.output_bits("Y").map(|y| y.len()).unwrap_or(1);
        if matches!(cell.type_name.as_str(), "$not" | "$_NOT_") {
            if let Some(&ab) = cell
                .input_bits("A")
                .filter(|a| a.len() == out_w)
                .and_then(|a| a.get(bit_pos as usize))
            {
                bit = ab;
                continue;
            }
        } else if cell.type_name == "$logic_not" {
            if let Some(&ab) = cell
                .input_bits("A")
                .filter(|a| a.len() == 1)
                .and_then(|a| a.first())
            {
                bit = ab;
                continue;
            }
        }
        break;
    }
    bit
}

fn is_reset_source_bit(nl: &Netlist, setup: &SetupResult, canon_bit: BitId) -> bool {
    if setup.domain_map.reset_port_bits.contains(&canon_bit)
        || matches!(nl.driver_of(canon_bit), Some(BitDriver::Port { .. }))
    {
        return true;
    }
    setup
        .reset_tree
        .reset_sync_chains
        .iter()
        .any(|c| canonical_srst_bit(nl, c.output_bit) == canon_bit)
}

/// Is this source bit (or the flop driving it) annotated `(* cdc_gray *)`?
fn source_declared_gray(nl: &Netlist, bit: BitId) -> bool {
    let b = peel_buf_only(nl, bit);
    if bit_has_attr_ci(nl, b, "cdc_gray") || bit_has_attr_ci(nl, bit, "cdc_gray") {
        return true;
    }
    match nl.driver_of(b) {
        Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) if nl.cell(cell_id).kind.is_flop() => {
            cell_or_q_has_attr_ci(nl, cell_id, bit_pos as usize, "cdc_gray")
        }
        _ => false,
    }
}

/// Does this flop bit declare synchronizer intent (attribute outside `Benchmark` mode, or conventional naming)?
pub fn has_sync_intent(nl: &Netlist, cid: CellId, bit_pos: usize, allow_attrs: bool) -> bool {
    if allow_attrs {
        for key in ["async_reg", "cdc_sync", "cdc_sync_stage", "synchronizer"] {
            if cell_or_q_has_attr_ci(nl, cid, bit_pos, key) {
                return true;
            }
        }
    }
    let name_matches = |label: &str| {
        let leaf = label
            .rsplit('.')
            .next()
            .unwrap_or(label)
            .to_ascii_lowercase();
        [
            "sync", "meta", "cdc", "async", "_ff1", "_ff2", "_s0", "_s1", "_s2", "_q1", "_q2",
            "synchr",
        ]
        .iter()
        .any(|k| leaf.contains(k))
    };
    let cell = nl.cell(cid);
    if let Some(ref ff) = cell.ff_info {
        if let Some(&q) = ff.q_bits.get(bit_pos) {
            if name_matches(&nl.bit_label(q)) {
                return true;
            }
        }
        // If one bit of a vector flop is aliased to a top-level output port (e.g. `assign out[3] = gray_sync2[3]`),
        // sibling bits of the same flop cell still carry the synchronizer register name.
        if ff.q_bits.len() > 1 && ff.q_bits.iter().any(|&q| name_matches(&nl.bit_label(q))) {
            return true;
        }
    }
    name_matches(&cell.name)
}

pub fn bit_has_attr_ci(nl: &Netlist, bit: BitId, key: &str) -> bool {
    nl.bit_attrs.get(&bit).is_some_and(|list| {
        list.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case(key) && crate::ir::netlist::attr_value_is_enabled(v)
        })
    })
}

pub fn cell_or_q_has_attr_ci(nl: &Netlist, cell_id: CellId, bit_pos: usize, key: &str) -> bool {
    let cell = nl.cell(cell_id);
    if cell.has_attr_ci(key) {
        return true;
    }
    if let Some(ref ff) = cell.ff_info {
        if let Some(&q) = ff.q_bits.get(bit_pos) {
            if bit_has_attr_ci(nl, q, key) {
                return true;
            }
        }
    }
    false
}

/// Single-domain helper for a FF cell.
/// Single effective domain of a FF cell. Flops clocked by several mutually exclusive modes of
/// one clock source use the first mode (relations of exclusive modes are merged in `DomainMap`).
pub fn single_flop_domain(setup: &SetupResult, cell_id: CellId) -> Option<(DomainId, ClockEdge)> {
    match setup.clock_tree.flop_assignments.get(&cell_id)? {
        ClockAssignStatus::Assigned {
            domains,
            effective_edge,
            ..
        } if domains.len() == 1 || setup.domain_map.all_exclusive(domains) => {
            Some((domains[0], *effective_edge))
        }
        _ => None,
    }
}

/// Return `true` when `bit` is a declared quasi-static input port bit (from sealed `cdc.json`)
/// or a same-domain register (up to 2 hops, e.g. `if (idle) cfg_q <= cfg_port`) whose data inputs
/// come solely from declared quasi-static bits and constants.
pub fn is_quasi_static_bit(nl: &Netlist, setup: &SetupResult, bit: BitId) -> bool {
    fn rec(nl: &Netlist, setup: &SetupResult, bit: BitId, hops: usize) -> bool {
        let dm = &setup.domain_map;
        if dm.quasi_static_port_bits.is_empty() {
            return false;
        }
        let peeled = peel_buf_only(nl, bit);
        if dm.quasi_static_port_bits.contains(&peeled) {
            return true;
        }
        if hops == 0 {
            return false;
        }
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(peeled)
        else {
            return false;
        };
        let cell = nl.cell(cell_id);
        if !cell.kind.is_flop() {
            return false;
        }
        let Some((ff_dom, _)) = single_flop_domain(setup, cell_id) else {
            return false;
        };
        let hold = peel_hold_mux(nl, cell_id, bit_pos as usize);
        if hold.data_bits.is_empty() {
            return false;
        }
        let mut saw_non_const = false;
        let ok = hold.data_bits.iter().all(|&db| {
            let p = peel_buf_only(nl, db);
            if p.is_const() || p == peeled {
                return true;
            }
            saw_non_const = true;
            // Ensure source stays synchronous to `ff_dom` (never cross async domains without sync).
            let same_dom = match nl.driver_of(p) {
                Some(BitDriver::Port { .. }) => dm
                    .input_port_bit_domain
                    .get(&p)
                    .map(|&pdom| dm.relation(pdom, ff_dom) == ClockRelation::Synchronous)
                    .unwrap_or(true),
                Some(BitDriver::CellOut {
                    cell_id: src_cid, ..
                }) if nl.cell(src_cid).kind.is_flop() => single_flop_domain(setup, src_cid)
                    .map(|(sdom, _)| dm.relation(sdom, ff_dom) == ClockRelation::Synchronous)
                    .unwrap_or(false),
                _ => false,
            };
            same_dom && rec(nl, setup, p, hops - 1)
        });
        ok && saw_non_const
    }
    rec(nl, setup, bit, 2)
}

/// Check if a source bit belongs to a declared domain (either from a FF or a typed input port).
pub fn direct_source_domain(
    nl: &Netlist,
    setup: &SetupResult,
    bit: BitId,
) -> Option<(DomainId, String, Option<CellId>, bool)> {
    let peeled = peel_buf_only(nl, bit);
    let driver = nl.driver_of(peeled)?;
    let allow_static_attr = setup.profile != RunProfile::Benchmark;
    match driver {
        BitDriver::Port { port_idx, bit_pos } => {
            let dom = *setup.domain_map.input_port_bit_domain.get(&peeled)?;
            let port = &nl.ports[port_idx as usize];
            let name = port.display_bit(bit_pos as usize);
            let is_static = setup.domain_map.quasi_static_port_bits.contains(&peeled)
                || (allow_static_attr && bit_has_attr_ci(nl, peeled, "cdc_static"));
            Some((dom, name, None, is_static))
        }
        BitDriver::CellOut {
            cell_id, bit_pos, ..
        } => {
            let cell = nl.cell(cell_id);
            if cell.kind.is_flop() {
                let (dom, _) = single_flop_domain(setup, cell_id)?;
                let name = nl.bit_label(peeled);
                let is_static = is_quasi_static_bit(nl, setup, peeled)
                    || (allow_static_attr
                        && cell_or_q_has_attr_ci(nl, cell_id, bit_pos as usize, "cdc_static"));
                return Some((dom, name, Some(cell_id), is_static));
            }
            if matches!(cell.kind, CellKind::MemV2 | CellKind::MemRdV2) {
                let mem = cell.mem_info.as_ref()?;
                let w = cell
                    .parameters
                    .get("WIDTH")
                    .and_then(|s| crate::ir::netlist::parse_yosys_bitstring_u64(s))
                    .map(|v| (v as usize).max(1))
                    .unwrap_or(1);
                let rport = if cell.kind == CellKind::MemRdV2 {
                    0
                } else {
                    (bit_pos as usize) / w
                };
                let clocked = mem
                    .port_clocks
                    .iter()
                    .find(|p| !p.is_write && p.port_index == rport)
                    .is_some_and(|p| p.clocked);
                if clocked {
                    if let Some(ClockAssignStatus::Assigned { domains, .. }) = setup
                        .clock_tree
                        .mem_port_assignments
                        .get(&(cell_id, false, rport))
                    {
                        if domains.len() == 1 {
                            let rd_dom = domains[0];
                            let norm_id = mem.memid.trim_start_matches('\\');
                            let has_async_writer = nl.mem_cells.iter().any(|&wcid| {
                                let wc = nl.cell(wcid);
                                matches!(wc.kind, CellKind::MemV2 | CellKind::MemWrV2)
                                    && wc.mem_info.as_ref().is_some_and(|wm| {
                                        wm.memid.trim_start_matches('\\') == norm_id
                                            && wm.port_clocks.iter().any(|pc| {
                                                pc.is_write
                                                    && pc.clocked
                                                    && setup
                                                        .clock_tree
                                                        .mem_port_assignments
                                                        .get(&(wcid, true, pc.port_index))
                                                        .is_some_and(|st| {
                                                            if let ClockAssignStatus::Assigned {
                                                                domains: wds,
                                                                ..
                                                            } = st
                                                            {
                                                                wds.iter().any(|&wd| {
                                                                    setup
                                                                        .domain_map
                                                                        .relation(wd, rd_dom)
                                                                        == ClockRelation::Asynchronous
                                                                })
                                                            } else {
                                                                false
                                                            }
                                                        })
                                            })
                                    })
                            });
                            if !has_async_writer {
                                return Some((rd_dom, nl.bit_label(peeled), Some(cell_id), false));
                            }
                        }
                    }
                }
            }
            None
        }
    }
}

pub fn is_known_cdc_primitive(type_name: &str, user_primitives: &[String]) -> bool {
    let lower = type_name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "xpm_cdc_single"
            | "xpm_cdc_array_single"
            | "xpm_cdc_gray"
            | "xpm_cdc_handshake"
            | "xpm_cdc_pulse"
            | "prim_flop_2sync"
            | "prim_pulse_sync"
            | "prim_fifo_async"
            | "prim_fifo_async_simple"
            | "cdc_2phase"
            | "cdc_4phase"
            | "cdc_fifo_gray"
    ) {
        return true;
    }
    user_primitives
        .iter()
        .any(|p| p.eq_ignore_ascii_case(type_name))
}

/// Normalize hierarchy indices (`[0]`, `[12]`) into `[*]` to build structural equivalence keys.
pub fn canonical_equivalence_key(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let bytes = path.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(close_rel) = path[i + 1..].find(']') {
                let inner = &path[i + 1..i + 1 + close_rel];
                if !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit()) {
                    out.push_str("[*]");
                    i = i + 1 + close_rel + 1;
                    continue;
                }
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// Strip trailing `[N]` bit index from a wire label (`foo[2]` -> `foo`).
pub fn strip_trailing_bit_index(name: &str) -> &str {
    if let Some(open) = name.rfind('[') {
        if name.ends_with(']')
            && name[open + 1..name.len() - 1]
                .bytes()
                .all(|b| b.is_ascii_digit())
        {
            return &name[..open];
        }
    }
    name
}

/// Detect direct synchronizer chains, CDC primitives, SyncBuses, and Gray-code structural hints,
/// and propagate synchronized qualifiers forward.
pub fn detect_synchronizers(
    nl: &Netlist,
    setup: &SetupResult,
    opts: &StructuralOptions,
) -> SyncDetectionResult {
    let eff_opts;
    let opts = if opts.min_sync_stages < 2 || opts.raw_multibit_limit < 2 {
        eff_opts = StructuralOptions {
            min_sync_stages: opts.min_sync_stages.max(2),
            raw_multibit_limit: opts.raw_multibit_limit.max(2),
            ..opts.clone()
        };
        &eff_opts
    } else {
        opts
    };
    let dm = &setup.domain_map;
    let mut sync_chains = Vec::new();
    let mut hard_violations = Vec::new();
    let mut handled_ff_bits: HashSet<(CellId, u32)> = HashSet::new();
    let mut sync_tail_sources: HashMap<BitId, (DomainId, DomainId, String)> = HashMap::new();
    let mut recognized_primitive_cells: HashSet<CellId> = HashSet::new();
    let mut directed_sync_pairs: HashSet<(DomainId, DomainId)> = HashSet::new();

    // Recognized CDC primitives (XPM / OpenTitan / `--sync-primitive`)
    for &cid in &nl.blackbox_cells {
        if opts.profile == RunProfile::Benchmark && nl.retained_hierarchy_cells.contains(&cid) {
            continue;
        }
        let cell = nl.cell(cid);
        let prim_ok = if opts.allow_vendor_cdc_primitives {
            is_known_cdc_primitive(&cell.type_name, &opts.sync_primitives)
        } else {
            opts.sync_primitives
                .iter()
                .any(|p| p.eq_ignore_ascii_case(&cell.type_name))
        };
        if !prim_ok {
            continue;
        }
        let (Some(src_d), Some(dst_d)) = infer_primitive_domains(nl, setup, cell) else {
            continue;
        };
        let mut unparseable_depth = false;
        let mut shallow_depths: Vec<(&str, u64)> = Vec::new();
        for param_key in ["DEST_SYNC_FF", "SRC_SYNC_FF", "NUM_STAGES", "SYNC_STAGES"] {
            if let Some(val) = cell.parameters.get(param_key) {
                match crate::ir::netlist::parse_yosys_bitstring_u64(val) {
                    Some(stages) => {
                        if (stages as usize) < opts.min_sync_stages {
                            shallow_depths.push((param_key, stages));
                        }
                    }
                    None => {
                        unparseable_depth = true;
                        break;
                    }
                }
            }
        }
        if unparseable_depth {
            continue;
        }
        recognized_primitive_cells.insert(cid);

        for (param_key, stages) in &shallow_depths {
            hard_violations.push(Finding::structural(
                Severity::Error,
                "CDC-002",
                Some(dm.domain_name(src_d).to_string()),
                Some(dm.domain_name(dst_d).to_string()),
                Some(cell.type_name.clone()),
                cell.name.clone(),
                format!(
                    "CDC primitive `{}` (`{}`) configures {param_key}={stages}, below required min_sync_stages={}",
                    cell.name, cell.type_name, opts.min_sync_stages
                ),
                cell.src.clone(),
            ));
        }

        if shallow_depths.is_empty() {
            directed_sync_pairs.insert((src_d, dst_d));
            let is_xpm = cell.type_name.to_ascii_lowercase().starts_with("xpm_cdc_");
            let dst_group = format!("prim:{}", cell.name);
            let src_group = format!("prim:{}:src", cell.name);
            for (pin_name, out_bits) in &cell.outputs {
                let is_src_domain_out = is_xpm && pin_name.to_ascii_lowercase().starts_with("src_");
                if is_src_domain_out {
                    directed_sync_pairs.insert((dst_d, src_d));
                }
                for &ob in out_bits {
                    if !ob.is_const() {
                        if is_src_domain_out {
                            sync_tail_sources.insert(ob, (dst_d, src_d, src_group.clone()));
                        } else {
                            sync_tail_sources.insert(ob, (src_d, dst_d, dst_group.clone()));
                        }
                    }
                }
            }
        }
    }

    // Direct FF-to-FF (and Port-to-FF) bit-level synchronizer chains
    let mut chain_counter = 0usize;
    for &stage1_cid in &nl.flop_cells {
        let Some((dst_dom, dst_edge)) = single_flop_domain(setup, stage1_cid) else {
            continue;
        };
        let stage1_cell = nl.cell(stage1_cid);
        let Some(ref ff1) = stage1_cell.ff_info else {
            continue;
        };
        let width = ff1.d_bits.len().min(ff1.q_bits.len());

        for bit_pos in 0..width {
            let hold = peel_hold_mux(nl, stage1_cid, bit_pos);
            let q_bit = ff1.q_bits[bit_pos];
            let d_bit = if hold.data_bits.len() == 1 {
                hold.data_bits[0]
            } else {
                ff1.d_bits[bit_pos]
            };

            // Must be direct wire/buf from an async source domain to qualify as a sync chain head
            let Some((src_dom, src_name, _src_cell, is_static)) =
                direct_source_domain(nl, setup, d_bit)
            else {
                continue;
            };
            if dm.relation(src_dom, dst_dom) != ClockRelation::Asynchronous {
                continue;
            }
            if is_static {
                continue;
            }

            // If stage-1 has an enable or hold-mux, it is not a free-running sync FF; defer
            // classification to `rules.rs` (for example, an MCP or handshake capture register).
            if hold.is_enabled || !srst_local(nl, setup, dst_dom, &hold) {
                continue;
            }

            let base_srst: BTreeSet<BitId> = hold
                .srst_bits
                .iter()
                .map(|&b| canonical_srst_bit(nl, b))
                .collect();
            let mut stage_cells: Vec<(CellId, usize, BitId)> = vec![(stage1_cid, bit_pos, q_bit)];
            let mut cur_q = q_bit;
            let mut structural_defect: Option<(String, String)> = None;

            loop {
                let (sinks, out_port_loaded) = sinks_through_srst(nl, setup, dst_dom, cur_q);

                let mut next_ff_candidates = Vec::new();
                let mut other_sinks = Vec::new();

                for (sink_cid, pin_idx, sink_bpos) in &sinks {
                    let sink_cell = nl.cell(*sink_cid);
                    let pin_name = sink_cell
                        .inputs
                        .get(*pin_idx as usize)
                        .map(|(n, _)| n.as_str())
                        .unwrap_or("");
                    if is_flop_d_sink(nl, *sink_cid, *pin_idx) {
                        next_ff_candidates.push((*sink_cid, *sink_bpos as usize));
                    } else {
                        other_sinks.push((*sink_cid, pin_name.to_string()));
                    }
                }

                // Stage 1 (metastable stage) must have single fanout to stage 2 only.
                if stage_cells.len() == 1 {
                    if next_ff_candidates.len() == 1 && other_sinks.is_empty() && !out_port_loaded {
                        let (next_cid, next_bpos) = next_ff_candidates[0];
                        if stage_cells
                            .iter()
                            .any(|(c, b, _)| *c == next_cid && *b == next_bpos)
                        {
                            break;
                        }
                        if let Some((next_dom, next_edge)) = single_flop_domain(setup, next_cid) {
                            let next_hold = peel_hold_mux(nl, next_cid, next_bpos);
                            if next_dom != dst_dom {
                                break;
                            }
                            if next_edge != dst_edge {
                                structural_defect = Some((
                                    "CDC-005".into(),
                                    format!(
                                        "synchronizer stage-2 `{}` uses opposite clock edge from stage-1 `{}`",
                                        nl.bit_label(nl.cell(next_cid).ff_info.as_ref().unwrap().q_bits[next_bpos]),
                                        nl.bit_label(q_bit)
                                    ),
                                ));
                                break;
                            }
                            if next_hold.is_enabled || !srst_local(nl, setup, dst_dom, &next_hold) {
                                structural_defect = Some((
                                    "CDC-005".into(),
                                    format!(
                                        "synchronizer stage-2 `{}` has clock-enable/hold-mux gating",
                                        nl.bit_label(nl.cell(next_cid).ff_info.as_ref().unwrap().q_bits[next_bpos])
                                    ),
                                ));
                                break;
                            }
                            // If stage-1 has a synchronous mux-to-const gate (`srst_bits`) that is
                            // not shared by stage-2 and is not a reset source (e.g. a gated MCP
                            // capture flop `batch_meta <= take_batch ? batch : '0` followed by a
                            // same-domain pipeline stage `batch_sync <= batch_meta`), do not merge
                            // into a 2-FF synchronizer; break so line 1542 defers to `rules.rs`.
                            if !base_srst.is_empty() {
                                let next_srst: BTreeSet<BitId> = next_hold
                                    .srst_bits
                                    .iter()
                                    .map(|&b| canonical_srst_bit(nl, b))
                                    .collect();
                                let has_unshared_non_reset_gate = base_srst.iter().any(|&sb| {
                                    !next_srst.contains(&sb) && !is_reset_source_bit(nl, setup, sb)
                                });
                                if has_unshared_non_reset_gate {
                                    break;
                                }
                            }
                            let next_q =
                                nl.cell(next_cid).ff_info.as_ref().unwrap().q_bits[next_bpos];
                            stage_cells.push((next_cid, next_bpos, next_q));
                            cur_q = next_q;
                            continue;
                        }
                        break;
                    } else if next_ff_candidates.len() == 1
                        && (!other_sinks.is_empty() || out_port_loaded)
                    {
                        // Stage-1 drives stage-2 and also fans out to other logic -> CDC-005.
                        let (next_cid, next_bpos) = next_ff_candidates[0];
                        if single_flop_domain(setup, next_cid)
                            .map(|(d, _)| d == dst_dom)
                            .unwrap_or(false)
                        {
                            let next_q =
                                nl.cell(next_cid).ff_info.as_ref().unwrap().q_bits[next_bpos];
                            stage_cells.push((next_cid, next_bpos, next_q));
                            structural_defect = Some((
                                "CDC-005".into(),
                                format!(
                                    "synchronizer stage-1 `{}` has multi-fanout ({} total sinks); metastable output leaks before stage-2",
                                    nl.bit_label(q_bit),
                                    sinks.len() + usize::from(out_port_loaded)
                                ),
                            ));
                        }
                        break;
                    } else if next_ff_candidates.len() > 1 {
                        // Stage-1 forks directly into multiple FFs -> CDC-005.
                        structural_defect = Some((
                            "CDC-005".into(),
                            format!(
                                "synchronizer stage-1 `{}` fans out to {} flip-flops in `{}`",
                                nl.bit_label(q_bit),
                                next_ff_candidates.len(),
                                dm.domain_name(dst_dom)
                            ),
                        ));
                        break;
                    } else {
                        // Check if stage-1 drives combinational logic which then feeds another FF in dst_dom
                        // vs pure 1-stage synchronizer (`CDC-002`)
                        if other_sinks.len() == 1 && !out_port_loaded {
                            let (comb_cid, _) = other_sinks[0];
                            let comb_cell = nl.cell(comb_cid);
                            if comb_cell.kind.is_combinational() {
                                if let Some(y_bits) = comb_cell.output_bits("Y") {
                                    if y_bits.len() == 1 {
                                        let (next_sinks, next_port_loaded) =
                                            real_sinks_through_bufs(nl, y_bits[0]);
                                        if next_sinks.len() == 1 && !next_port_loaded {
                                            let (n_cid, n_pin_idx, n_bpos) = next_sinks[0];
                                            if is_flop_d_sink(nl, n_cid, n_pin_idx)
                                                && single_flop_domain(setup, n_cid)
                                                    .map(|(d, _)| d == dst_dom)
                                                    .unwrap_or(false)
                                                && has_sync_intent(
                                                    nl,
                                                    stage1_cid,
                                                    bit_pos,
                                                    opts.profile != RunProfile::Benchmark,
                                                )
                                                && has_sync_intent(
                                                    nl,
                                                    n_cid,
                                                    n_bpos as usize,
                                                    opts.profile != RunProfile::Benchmark,
                                                )
                                            {
                                                structural_defect = Some((
                                                    "CDC-005".into(),
                                                    format!(
                                                        "combinational cell `{}` (`{}`) inserted between synchronizer stages after `{}`",
                                                        comb_cell.name, comb_cell.type_name, nl.bit_label(q_bit)
                                                    ),
                                                ));
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        break;
                    }
                } else {
                    // Stage >= 2: extend chain if it cleanly feeds a 3rd/4th sync stage
                    if next_ff_candidates.len() == 1 && other_sinks.is_empty() && !out_port_loaded {
                        let (next_cid, next_bpos) = next_ff_candidates[0];
                        if stage_cells
                            .iter()
                            .any(|(c, b, _)| *c == next_cid && *b == next_bpos)
                        {
                            break;
                        }
                        if let Some((next_dom, next_edge)) = single_flop_domain(setup, next_cid) {
                            let nh = peel_hold_mux(nl, next_cid, next_bpos);
                            if next_dom == dst_dom
                                && next_edge == dst_edge
                                && !nh.is_enabled
                                && nh
                                    .srst_bits
                                    .iter()
                                    .all(|&b| base_srst.contains(&canonical_srst_bit(nl, b)))
                                && srst_local(nl, setup, dst_dom, &nh)
                            {
                                let next_q =
                                    nl.cell(next_cid).ff_info.as_ref().unwrap().q_bits[next_bpos];
                                stage_cells.push((next_cid, next_bpos, next_q));
                                cur_q = next_q;
                                continue;
                            }
                        }
                    }
                    break;
                }
            }

            let fp_exempt_line = if setup.path_exceptions.is_empty() {
                None
            } else {
                setup.path_exceptions.exempt_line(
                    nl,
                    Some(peel_buf_only(nl, d_bit)),
                    src_dom,
                    stage1_cid,
                    Some(bit_pos),
                    true,
                    Some(d_bit),
                    dst_dom,
                )
            };

            if let Some((code, detail)) = structural_defect {
                for &(cid, bp, _) in &stage_cells {
                    handled_ff_bits.insert((cid, bp as u32));
                }
                if let Some(sdc_line) = fp_exempt_line {
                    hard_violations.push(Finding::structural(
                        Severity::Info,
                        "CDC-SDC",
                        Some(dm.domain_name(src_dom).to_string()),
                        Some(dm.domain_name(dst_dom).to_string()),
                        Some(strip_trailing_bit_index(&src_name).to_string()),
                        strip_trailing_bit_index(&nl.bit_label(q_bit)).to_string(),
                        format!("crossing exempted by object-level set_false_path (SDC line {sdc_line})"),
                        stage1_cell.src.clone(),
                    ));
                    continue;
                }
                hard_violations.push(Finding::structural(
                    Severity::Error,
                    code,
                    Some(dm.domain_name(src_dom).to_string()),
                    Some(dm.domain_name(dst_dom).to_string()),
                    Some(src_name),
                    nl.bit_label(q_bit),
                    detail,
                    stage1_cell.src.clone(),
                ));
                continue;
            }

            if stage_cells.len() < opts.min_sync_stages {
                // A lone flop with a synchronous clear/reset (e.g. `addr_q <= drive_cmd ? req_addr : '0`)
                // may be an MCP/handshake capture register qualified by `srst`; defer to `rules.rs`.
                if stage_cells.len() == 1 && !hold.srst_bits.is_empty() {
                    continue;
                }
                handled_ff_bits.insert((stage1_cid, bit_pos as u32));
                if let Some(sdc_line) = fp_exempt_line {
                    hard_violations.push(Finding::structural(
                        Severity::Info,
                        "CDC-SDC",
                        Some(dm.domain_name(src_dom).to_string()),
                        Some(dm.domain_name(dst_dom).to_string()),
                        Some(strip_trailing_bit_index(&src_name).to_string()),
                        strip_trailing_bit_index(&nl.bit_label(q_bit)).to_string(),
                        format!("crossing exempted by object-level set_false_path (SDC line {sdc_line})"),
                        stage1_cell.src.clone(),
                    ));
                    continue;
                }
                // A lone capture flop without synchronizer intent is a missing synchronizer (CDC-001);
                // a recognizable synchronizer below `min_sync_stages` is CDC-002.
                let allow_attrs = opts.profile != RunProfile::Benchmark;
                let intent = stage_cells.len() > 1
                    || stage_cells
                        .iter()
                        .any(|&(c, b, _)| has_sync_intent(nl, c, b, allow_attrs));
                let (code, detail) = if intent {
                    (
                        "CDC-002",
                        format!(
                            "insufficient synchronizer depth on {} -> {}: found {} stage(s), required >= {}",
                            dm.domain_name(src_dom),
                            dm.domain_name(dst_dom),
                            stage_cells.len(),
                            opts.min_sync_stages
                        ),
                    )
                } else {
                    (
                        "CDC-001",
                        format!(
                            "missing synchronizer on {} -> {} crossing: `{}` captured by single flop `{}`",
                            dm.domain_name(src_dom),
                            dm.domain_name(dst_dom),
                            src_name,
                            nl.bit_label(q_bit)
                        ),
                    )
                };
                hard_violations.push(Finding::structural(
                    Severity::Error,
                    code,
                    Some(dm.domain_name(src_dom).to_string()),
                    Some(dm.domain_name(dst_dom).to_string()),
                    Some(src_name),
                    nl.bit_label(q_bit),
                    detail,
                    stage1_cell.src.clone(),
                ));
                continue;
            }

            // Valid N-FF synchronizer chain.
            for &(cid, bp, _) in &stage_cells {
                handled_ff_bits.insert((cid, bp as u32));
            }
            let tail_q = stage_cells.last().unwrap().2;
            let scheme = if is_pulse_toggle_tail(nl, setup, dst_dom, tail_q) {
                SyncScheme::PulseToggle
            } else {
                SyncScheme::FlopChain
            };

            chain_counter += 1;
            let chain_id = format!("sync_{chain_counter}");
            directed_sync_pairs.insert((src_dom, dst_dom));

            let stage_names: Vec<String> = stage_cells
                .iter()
                .map(|&(_, _, qb)| nl.bit_label(qb))
                .collect();
            let stage_cell_ids: Vec<u32> = stage_cells.iter().map(|&(c, _, _)| c.0).collect();

            sync_chains.push(SyncChain {
                chain_id,
                src_domain: dm.domain_name(src_dom).to_string(),
                dst_domain: dm.domain_name(dst_dom).to_string(),
                src_name,
                src_bit_id: peel_buf_only(nl, d_bit).0,
                stage_names,
                stage_cell_ids,
                stage1_q_bit_id: q_bit.0,
                tail_q_bit_id: tail_q.0,
                depth: stage_cells.len(),
                scheme,
                src_loc: stage1_cell.src.clone(),
            });
        }
    }

    let (sync_buses, chain_to_group) =
        group_sync_buses(nl, setup, opts, &mut sync_chains, &mut hard_violations);

    for (idx, sc) in sync_chains.iter().enumerate() {
        let src_d = dm.domain_by_name[&sc.src_domain];
        let dst_d = dm.domain_by_name[&sc.dst_domain];
        let gid = chain_to_group
            .get(&idx)
            .cloned()
            .unwrap_or_else(|| sc.chain_id.clone());
        sync_tail_sources.insert(BitId(sc.tail_q_bit_id), (src_d, dst_d, gid));
    }

    let mut bidirectional_sync_pairs = HashSet::new();
    for &(a, b) in &directed_sync_pairs {
        if directed_sync_pairs.contains(&(b, a)) {
            bidirectional_sync_pairs.insert((a, b));
            bidirectional_sync_pairs.insert((b, a));
        }
    }

    let (group_names, bit_sync_groups) = propagate_sync_qualifiers(nl, setup, &sync_tail_sources);
    let gray_bus_ids: HashSet<&str> = sync_buses
        .iter()
        .filter(|b| b.structural_gray_hint)
        .map(|b| b.bus_id.as_str())
        .collect();
    let mut group_is_gray: Vec<bool> = group_names
        .iter()
        .map(|g| gray_bus_ids.contains(g.as_str()))
        .collect();
    let gid_of: HashMap<&str, usize> = group_names
        .iter()
        .enumerate()
        .map(|(i, g)| (g.as_str(), i))
        .collect();
    let mut group_src_bits: Vec<Vec<BitId>> = vec![Vec::new(); group_names.len()];
    for (idx, sc) in sync_chains.iter().enumerate() {
        let g = chain_to_group
            .get(&idx)
            .cloned()
            .unwrap_or_else(|| sc.chain_id.clone());
        if let Some(&gi) = gid_of.get(g.as_str()) {
            group_src_bits[gi].push(BitId(sc.src_bit_id));
        }
    }

    // In Engineer mode, standalone source registers annotated `(* cdc_gray *)` are exempt from
    // reconvergence; Benchmark mode grants Gray reconvergence exemption only to multi-bit
    // `SyncBus` groups backed by an `OBL-GRAY` formal proof obligation.
    if opts.profile != RunProfile::Benchmark {
        for (gi, bits) in group_src_bits.iter().enumerate() {
            if !bits.is_empty() && bits.iter().all(|&b| source_declared_gray(nl, b)) {
                group_is_gray[gi] = true;
            }
        }
    }
    let mut group_dst_dom: Vec<Option<DomainId>> = vec![None; group_names.len()];
    for (_, (_, dst_d, g)) in sync_tail_sources.iter() {
        if let Some(&gi) = gid_of.get(g.as_str()) {
            group_dst_dom[gi] = Some(*dst_d);
        }
    }

    SyncDetectionResult {
        group_is_gray,
        group_src_bits,
        group_dst_dom,
        sync_chains,
        sync_buses,
        hard_violations,
        handled_ff_bits,
        sync_tail_sources,
        group_names,
        bit_sync_groups,
        bidirectional_sync_pairs,
        recognized_primitive_cells,
    }
}

fn parse_trailing_bit_index(name: &str) -> Option<usize> {
    let trimmed = name.trim_end();
    if !trimmed.ends_with(']') {
        return None;
    }
    let open = trimmed.rfind('[')?;
    trimmed[open + 1..trimmed.len() - 1].parse::<usize>().ok()
}

/// Try partitioning a multi-bit bus into equal-width contiguous Gray-coded sub-buses
/// (e.g. a 2D packed SystemVerilog array `logic [N-1:0][W-1:0] gray_arr` flattened to `N*W` bits).
/// Returns contiguous index chunks `(lane_idxs, lo_bit, hi_bit)` iff every lane independently
/// satisfies structural Gray encoding (`detect_gray_code_hint(...).0 == true`).
fn split_packed_gray_lanes(
    nl: &Netlist,
    sync_chains: &[SyncChain],
    idxs: &[usize],
    allow_shadow: bool,
) -> Option<Vec<(Vec<usize>, usize, usize)>> {
    let n = idxs.len();
    if n < 4 {
        return None;
    }
    let mut ordered: Vec<(usize, usize)> = idxs
        .iter()
        .enumerate()
        .map(|(pos, &ci)| {
            let key = parse_trailing_bit_index(&sync_chains[ci].src_name)
                .or_else(|| {
                    sync_chains[ci]
                        .stage_names
                        .last()
                        .and_then(|s| parse_trailing_bit_index(s))
                })
                .unwrap_or(pos);
            (key, ci)
        })
        .collect();
    ordered.sort_by_key(|&(k, ci)| (k, sync_chains[ci].src_bit_id));

    // Prefer the largest valid Gray lane width so a 4-bit Gray lane is kept intact
    // rather than being split into two 2-bit slices.
    for lw in (2..n).rev() {
        if n % lw != 0 {
            continue;
        }
        let mut lanes = Vec::with_capacity(n / lw);
        let mut all_ok = true;
        for chunk in ordered.chunks(lw) {
            let chunk_idxs: Vec<usize> = chunk.iter().map(|&(_, ci)| ci).collect();
            let mut chunk_src_bits: Vec<u32> = chunk_idxs
                .iter()
                .map(|&ci| sync_chains[ci].src_bit_id)
                .collect();
            chunk_src_bits.sort_unstable();
            chunk_src_bits.dedup();
            if chunk_src_bits.len() != lw
                || !detect_gray_code_hint(nl, &chunk_src_bits, allow_shadow).0
            {
                all_ok = false;
                break;
            }
            let lo = chunk.first().map(|&(k, _)| k).unwrap_or(0);
            let hi = chunk.last().map(|&(k, _)| k).unwrap_or(lo + lw - 1);
            lanes.push((chunk_idxs, lo, hi));
        }
        if all_ok {
            return Some(lanes);
        }
    }
    None
}

/// Check whether every bit of a packed multi-bit synchronized register is an independent 1-bit
/// status flag (e.g. `logic [1:0] rx_xoff_state` for two independent channels) rather than a
/// correlated multi-bit value (binary counter, data word, or shared-decoder one-hot vector).
///
/// Soundness requires BOTH:
/// 1. Source independence: each bit is flop-driven, has non-empty non-quasi-static local source
///    support, and no two bits share any non-quasi-static driving flop Q bit, primary input port,
///    or combinational gate in their immediate source update cones.
/// 2. Destination independence: no two synchronized tail bits ever meet in the same destination
///    combinational cell or destination flop capture cone.
fn are_independent_1bit_flags(
    nl: &Netlist,
    setup: &SetupResult,
    sync_chains: &[SyncChain],
    idxs: &[usize],
) -> bool {
    if idxs.len() < 2 {
        return false;
    }
    let dm = &setup.domain_map;
    let src_bit_set: HashSet<BitId> = idxs
        .iter()
        .map(|&ci| peel_buf_only(nl, BitId(sync_chains[ci].src_bit_id)))
        .collect();
    if src_bit_set.len() != idxs.len() {
        return false;
    }

    // 1. Source-side pairwise disjointness.
    let mut seen_src_comb: HashSet<CellId> = HashSet::new();
    let mut seen_src_qcells: HashSet<CellId> = HashSet::new();
    let mut seen_src_ports: HashSet<String> = HashSet::new();

    for &ci in idxs {
        let q = peel_buf_only(nl, BitId(sync_chains[ci].src_bit_id));
        let Some(BitDriver::CellOut {
            cell_id: q_cid,
            bit_pos: q_bpos,
            ..
        }) = nl.driver_of(q)
        else {
            return false;
        };
        let q_cell = nl.cell(q_cid);
        if !q_cell.kind.is_flop() {
            return false;
        }
        let Some(ref ff) = q_cell.ff_info else {
            return false;
        };
        let hold = peel_hold_mux(nl, q_cid, q_bpos as usize);
        let mut queue: VecDeque<BitId> = hold
            .data_bits
            .iter()
            .copied()
            .chain(hold.enable_bits.iter().copied())
            .chain(ff.en_bit)
            .filter(|b| !b.is_const())
            .collect();
        let mut local_seen: HashSet<BitId> = queue.iter().copied().collect();
        let mut local_comb: HashSet<CellId> = HashSet::new();
        let mut local_qcells: HashSet<CellId> = HashSet::new();
        let mut local_ports: HashSet<String> = HashSet::new();

        while let Some(cur) = queue.pop_front() {
            let p = peel_buf_only(nl, cur);
            if p.is_const() || p == q {
                continue;
            }
            if dm.quasi_static_port_bits.contains(&p)
                || is_quasi_static_bit(nl, setup, p)
                || dm.clock_port_bits.contains(&p)
                || dm.reset_port_bits.contains(&p)
            {
                continue;
            }
            if src_bit_set.contains(&p) {
                // Cross-bit dependency within the same bus (e.g. binary counter/shift reg).
                return false;
            }
            match nl.driver_of(p) {
                Some(BitDriver::Port { port_idx, .. }) => {
                    let pname = nl.ports[port_idx as usize].name.clone();
                    local_ports.insert(pname);
                }
                Some(BitDriver::CellOut { cell_id, .. }) => {
                    let c = nl.cell(cell_id);
                    if c.kind.is_flop() {
                        local_qcells.insert(cell_id);
                    } else if c.kind.is_combinational() {
                        if local_comb.len() > 256 {
                            return false;
                        }
                        local_comb.insert(cell_id);
                        for (_, ins) in &c.inputs {
                            for &ib in ins {
                                if !ib.is_const() && local_seen.insert(ib) {
                                    queue.push_back(ib);
                                }
                            }
                        }
                    } else {
                        return false;
                    }
                }
                _ => {}
            }
        }

        if local_qcells.is_empty() && local_ports.is_empty() {
            return false;
        }
        if !local_comb.is_disjoint(&seen_src_comb)
            || !local_qcells.is_disjoint(&seen_src_qcells)
            || !local_ports.is_disjoint(&seen_src_ports)
        {
            return false;
        }
        seen_src_comb.extend(local_comb);
        seen_src_qcells.extend(local_qcells);
        seen_src_ports.extend(local_ports);
    }

    // 2. Destination-side pairwise disjointness (no reconvergence in combinational or flop cones).
    let mut seen_dst_comb: HashSet<CellId> = HashSet::new();
    let mut seen_dst_ff_sinks: HashSet<(CellId, u32)> = HashSet::new();

    for &ci in idxs {
        let tail = peel_buf_only(nl, BitId(sync_chains[ci].tail_q_bit_id));
        let mut queue: VecDeque<BitId> = VecDeque::from([tail]);
        let mut local_bits: HashSet<BitId> = HashSet::from([tail]);
        let mut local_comb: HashSet<CellId> = HashSet::new();
        let mut local_ff_sinks: HashSet<(CellId, u32)> = HashSet::new();

        while let Some(cur) = queue.pop_front() {
            for &crate::ir::netlist::BitSink {
                cell_id: cid,
                pin_idx,
                bit_pos: bpos,
            } in nl.sinks_of(cur)
            {
                let c = nl.cell(cid);
                if c.kind.is_flop() {
                    let pin = c.inputs.get(pin_idx as usize).map(|(k, _)| k.as_str());
                    if pin == Some("D") {
                        local_ff_sinks.insert((cid, bpos));
                    } else {
                        // Control pin (EN / SRST / ARST) affects every bit of the flop.
                        local_ff_sinks.insert((cid, u32::MAX));
                    }
                } else if c.kind.is_combinational() {
                    if local_comb.len() > 256 {
                        return false;
                    }
                    local_comb.insert(cid);
                    for (_, outs) in &c.outputs {
                        for &ob in outs {
                            if !ob.is_const() && local_bits.insert(ob) {
                                queue.push_back(ob);
                            }
                        }
                    }
                }
            }
        }

        if !local_comb.is_disjoint(&seen_dst_comb)
            || !local_ff_sinks.is_disjoint(&seen_dst_ff_sinks)
        {
            return false;
        }
        seen_dst_comb.extend(local_comb);
        seen_dst_ff_sinks.extend(local_ff_sinks);
    }

    true
}

/// Detect whether a multi-bit synchronized vector is a packed bank of structurally independent
/// 1-bit toggle-pulse channels (e.g. `toggle_q[k] <= toggle_q[k] ^ fire[k]` or `seen_q[k]` return
/// acks) rather than a single correlated Gray counter.
///
/// Requires all three:
/// 1. Every bit is a self-toggle flop (`q[k] <= q[k] ^ m[k]` or `en[k] ? ~q[k] : q[k]`).
/// 2. Source cones (modulo clocks, resets, quasi-static bits, and self-feedback) are strictly
///    pairwise disjoint across bits (no cross-bit carry/dependency, disjoint cells/flops/port bits).
/// 3. Destination side is either a per-bit toggle-to-pulse detector (`is_pulse_toggle_tail`) on
///    every bit OR strictly pairwise disjoint destination cones (as in per-bit ack feedback).
fn are_independent_toggle_channels(
    nl: &Netlist,
    setup: &SetupResult,
    sync_chains: &[SyncChain],
    idxs: &[usize],
) -> bool {
    if idxs.len() < 2 {
        return false;
    }
    let dm = &setup.domain_map;
    let src_bit_set: HashSet<BitId> = idxs
        .iter()
        .map(|&ci| peel_buf_only(nl, BitId(sync_chains[ci].src_bit_id)))
        .collect();
    if src_bit_set.len() != idxs.len() {
        return false;
    }

    // 1. Self-toggle structure on every bit (not `(b >> 1) ^ b` and not Johnson counter).
    let mut q_bits: Vec<BitId> = Vec::with_capacity(idxs.len());
    let mut per_bit_arms: Vec<Vec<BitId>> = Vec::with_capacity(idxs.len());
    for &ci in idxs {
        let q = peel_buf_only(nl, BitId(sync_chains[ci].src_bit_id));
        q_bits.push(q);
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(q)
        else {
            return false;
        };
        let cell = nl.cell(cell_id);
        if !cell.kind.is_flop() {
            return false;
        }
        let view = peel_hold_mux(nl, cell_id, bit_pos as usize);
        let mut arms = Vec::new();
        let ok = !view.data_bits.is_empty()
            && view
                .data_bits
                .iter()
                .all(|&db| collect_gray_update_arms(nl, db, Some(q), 6, &mut arms));
        if !ok || arms.is_empty() {
            return false;
        }
        per_bit_arms.push(arms);
    }
    let max_arms = per_bit_arms.iter().map(Vec::len).max().unwrap_or(0);
    if max_arms == 0 || max_arms > 2 {
        return false;
    }
    let all_self_toggle = (0..max_arms).all(|arm_idx| {
        let slice: Vec<BitId> = per_bit_arms
            .iter()
            .map(|v| v[arm_idx.min(v.len() - 1)])
            .collect();
        is_self_toggle_arms(nl, &q_bits, &slice)
    });
    if !all_self_toggle {
        return false;
    }

    // 2. Source-side strict pairwise disjointness (lane-aware for word-level bitwise cells,
    //    allowing distinct bit_pos of a trigger port).
    let mut seen_src_comb: HashSet<(CellId, u32)> = HashSet::new();
    let mut seen_src_qbits: HashSet<BitId> = HashSet::new();
    let mut seen_src_port_bits: HashSet<(u32, u32)> = HashSet::new();

    for &ci in idxs {
        let q = peel_buf_only(nl, BitId(sync_chains[ci].src_bit_id));
        let Some(BitDriver::CellOut {
            cell_id: q_cid,
            bit_pos: q_bpos,
            ..
        }) = nl.driver_of(q)
        else {
            return false;
        };
        let Some(ref ff) = nl.cell(q_cid).ff_info else {
            return false;
        };
        let hold = peel_hold_mux(nl, q_cid, q_bpos as usize);
        let mut queue: VecDeque<BitId> = hold
            .data_bits
            .iter()
            .copied()
            .chain(hold.enable_bits.iter().copied())
            .chain(ff.en_bit)
            .filter(|b| !b.is_const())
            .collect();
        let mut local_seen: HashSet<BitId> = queue.iter().copied().collect();
        let mut local_comb: HashSet<(CellId, u32)> = HashSet::new();
        let mut local_qbits: HashSet<BitId> = HashSet::new();
        let mut local_port_bits: HashSet<(u32, u32)> = HashSet::new();

        while let Some(cur) = queue.pop_front() {
            let p = peel_buf_only(nl, cur);
            if p.is_const() || p == q {
                continue;
            }
            if dm.quasi_static_port_bits.contains(&p)
                || is_quasi_static_bit(nl, setup, p)
                || dm.clock_port_bits.contains(&p)
                || dm.reset_port_bits.contains(&p)
            {
                continue;
            }
            if src_bit_set.contains(&p) {
                return false;
            }
            match nl.driver_of(p) {
                Some(BitDriver::Port { port_idx, bit_pos }) => {
                    local_port_bits.insert((port_idx, bit_pos));
                }
                Some(BitDriver::CellOut {
                    cell_id, bit_pos, ..
                }) => {
                    let c = nl.cell(cell_id);
                    if c.kind.is_flop() {
                        local_qbits.insert(p);
                    } else if c.kind.is_combinational() {
                        if local_comb.len() > 256 {
                            return false;
                        }
                        let lane_bitwise = matches!(
                            c.kind,
                            CellKind::And
                                | CellKind::Or
                                | CellKind::Xor
                                | CellKind::Not
                                | CellKind::Buf
                                | CellKind::Bwmux
                        ) || matches!(c.type_name.as_str(), "$xnor" | "$_XNOR_");
                        if lane_bitwise {
                            local_comb.insert((cell_id, bit_pos));
                            let pos = bit_pos as usize;
                            for (_, ins) in &c.inputs {
                                if let Some(&ib) = ins.get(pos).or_else(|| {
                                    (ins.len() == 1).then(|| &ins[0])
                                }) {
                                    if !ib.is_const() && local_seen.insert(ib) {
                                        queue.push_back(ib);
                                    }
                                }
                            }
                        } else if c.kind == CellKind::Mux {
                            local_comb.insert((cell_id, bit_pos));
                            let pos = bit_pos as usize;
                            for (pin, ins) in &c.inputs {
                                if pin == "S" {
                                    for &ib in ins {
                                        if !ib.is_const() && local_seen.insert(ib) {
                                            queue.push_back(ib);
                                        }
                                    }
                                } else if let Some(&ib) = ins.get(pos) {
                                    if !ib.is_const() && local_seen.insert(ib) {
                                        queue.push_back(ib);
                                    }
                                }
                            }
                        } else {
                            local_comb.insert((cell_id, u32::MAX));
                            for (_, ins) in &c.inputs {
                                for &ib in ins {
                                    if !ib.is_const() && local_seen.insert(ib) {
                                        queue.push_back(ib);
                                    }
                                }
                            }
                        }
                    } else {
                        return false;
                    }
                }
                _ => {}
            }
        }

        if local_qbits.is_empty() && local_port_bits.is_empty() {
            return false;
        }
        if !local_comb.is_disjoint(&seen_src_comb)
            || !local_qbits.is_disjoint(&seen_src_qbits)
            || !local_port_bits.is_disjoint(&seen_src_port_bits)
        {
            return false;
        }
        seen_src_comb.extend(local_comb);
        seen_src_qbits.extend(local_qbits);
        seen_src_port_bits.extend(local_port_bits);
    }

    has_independent_toggle_dst_cones(nl, setup, sync_chains, idxs)
}

/// Destination-side independence check shared by forward toggle channels and return ack echo banks:
/// either every bit feeds a per-bit toggle-to-pulse detector (`is_pulse_toggle_tail`), OR all bits
/// have strictly pairwise disjoint destination cones (lane-aware for bitwise cells).
fn has_independent_toggle_dst_cones(
    nl: &Netlist,
    setup: &SetupResult,
    sync_chains: &[SyncChain],
    idxs: &[usize],
) -> bool {
    let dm = &setup.domain_map;
    // 3a. Every bit feeds a per-bit toggle-to-pulse detector in `dst_dom`.
    let Some(&dst_dom) = dm.domain_by_name.get(&sync_chains[idxs[0]].dst_domain) else {
        return false;
    };
    let all_pulse_tails = idxs.iter().all(|&ci| {
        sync_chains[ci].scheme == SyncScheme::PulseToggle
            || is_pulse_toggle_tail(nl, setup, dst_dom, BitId(sync_chains[ci].tail_q_bit_id))
    });
    if all_pulse_tails {
        return true;
    }

    // 3b. Otherwise, require pairwise disjoint destination cones (lane-aware for bitwise cells).
    let mut seen_dst_comb: HashSet<(CellId, u32)> = HashSet::new();
    let mut seen_dst_ff_sinks: HashSet<(CellId, u32)> = HashSet::new();
    for &ci in idxs {
        let tail = peel_buf_only(nl, BitId(sync_chains[ci].tail_q_bit_id));
        let mut queue: VecDeque<BitId> = VecDeque::from([tail]);
        let mut local_bits: HashSet<BitId> = HashSet::from([tail]);
        let mut local_comb: HashSet<(CellId, u32)> = HashSet::new();
        let mut local_ff_sinks: HashSet<(CellId, u32)> = HashSet::new();
        while let Some(cur) = queue.pop_front() {
            for &crate::ir::netlist::BitSink {
                cell_id: cid,
                pin_idx,
                bit_pos: bpos,
            } in nl.sinks_of(cur)
            {
                let c = nl.cell(cid);
                let pin = c.inputs.get(pin_idx as usize).map(|(k, _)| k.as_str());
                if c.kind.is_flop() {
                    if pin == Some("D") {
                        local_ff_sinks.insert((cid, bpos));
                    } else {
                        local_ff_sinks.insert((cid, u32::MAX));
                    }
                } else if c.kind.is_combinational() {
                    if local_comb.len() > 256 {
                        return false;
                    }
                    let lane_bitwise = matches!(
                        c.kind,
                        CellKind::And
                            | CellKind::Or
                            | CellKind::Xor
                            | CellKind::Not
                            | CellKind::Buf
                            | CellKind::Bwmux
                    ) || matches!(c.type_name.as_str(), "$xnor" | "$_XNOR_")
                        || (c.kind == CellKind::Mux && pin != Some("S"));
                    if lane_bitwise {
                        local_comb.insert((cid, bpos));
                        let pos = bpos as usize;
                        for (_, outs) in &c.outputs {
                            if let Some(&ob) = outs.get(pos) {
                                if !ob.is_const() && local_bits.insert(ob) {
                                    queue.push_back(ob);
                                }
                            }
                        }
                    } else {
                        local_comb.insert((cid, u32::MAX));
                        for (_, outs) in &c.outputs {
                            for &ob in outs {
                                if !ob.is_const() && local_bits.insert(ob) {
                                    queue.push_back(ob);
                                }
                            }
                        }
                    }
                }
            }
        }
        if !local_comb.is_disjoint(&seen_dst_comb)
            || !local_ff_sinks.is_disjoint(&seen_dst_ff_sinks)
        {
            return false;
        }
        seen_dst_comb.extend(local_comb);
        seen_dst_ff_sinks.extend(local_ff_sinks);
    }
    true
}

/// Detect the return-ack echo bank of a certified independent multi-channel toggle handshake
/// (e.g. `ack <= req_sync; sync_ack(ack -> ack_sync); busy = req ^ ack_sync;` or direct 0-FF
/// echo `sync_ack(req_sync -> ack_sync)`).
///
/// Soundness requirements:
/// 1. Every bit's source is either directly a certified `PulseToggle` tail bit from the reverse
///    domain pair `(dst_dom -> src_dom)` or a pure un-enabled 1-FF copy of a distinct certified
///    `PulseToggle` tail bit from `(dst_dom -> src_dom)`.
/// 2. Destination side satisfies strict lane-aware pairwise destination cone disjointness
///    (`has_independent_toggle_dst_cones`), so any reconverging return bank is still rejected.
/// Check whether every lane in `idxs` is a 1-bit return-echo of a distinct certified reverse
/// toggle tail in `toggle_tails` (0-FF direct, or 1-FF whose `$mux`/`$pmux` D-tree selects only
/// from `{partner_tail, q, CONST_0, CONST_X}` and references `partner_tail`).
fn is_toggle_ack_echo_sources(
    nl: &Netlist,
    sync_chains: &[SyncChain],
    idxs: &[usize],
    toggle_tails: &HashMap<BitId, (String, String, bool)>,
) -> Option<bool> {
    if idxs.len() < 2 {
        return None;
    }
    let src_dom = &sync_chains[idxs[0]].src_domain;
    let dst_dom = &sync_chains[idxs[0]].dst_domain;
    let mut matched_tails: HashSet<BitId> = HashSet::with_capacity(idxs.len());
    let mut any_pass1 = false;

    fn collect_echo_tails(
        nl: &Netlist,
        bit: BitId,
        q: BitId,
        src_dom: &str,
        dst_dom: &str,
        toggle_tails: &HashMap<BitId, (String, String, bool)>,
        depth: usize,
        found_tail: &mut Option<(BitId, bool)>,
    ) -> bool {
        let p = peel_buf_only(nl, bit);
        if p == BitId::CONST_0 || p == BitId::CONST_X || p == q {
            return true;
        }
        if let Some((fwd_src, fwd_dst, from_p1)) = toggle_tails.get(&p) {
            if fwd_src == dst_dom && fwd_dst == src_dom {
                match *found_tail {
                    None => {
                        *found_tail = Some((p, *from_p1));
                        return true;
                    }
                    Some((prev, _)) if prev == p => return true,
                    Some(_) => return false,
                }
            }
        }
        if p.is_const() || depth == 0 {
            return false;
        }
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(p)
        else {
            return false;
        };
        let c = nl.cell(cell_id);
        let pos = bit_pos as usize;
        match c.kind {
            CellKind::Mux => {
                let (Some(a), Some(b)) = (c.input_bits("A"), c.input_bits("B")) else {
                    return false;
                };
                let (Some(&ab), Some(&bb)) = (a.get(pos), b.get(pos)) else {
                    return false;
                };
                collect_echo_tails(nl, ab, q, src_dom, dst_dom, toggle_tails, depth - 1, found_tail)
                    && collect_echo_tails(nl, bb, q, src_dom, dst_dom, toggle_tails, depth - 1, found_tail)
            }
            CellKind::Pmux => {
                let (Some(s), Some(a), Some(b)) =
                    (c.input_bits("S"), c.input_bits("A"), c.input_bits("B"))
                else {
                    return false;
                };
                let out_w = c.output_bits("Y").map(|y| y.len()).unwrap_or(1);
                if s.is_empty() || b.len() != s.len() * out_w || pos >= a.len() {
                    return false;
                }
                if !collect_echo_tails(nl, a[pos], q, src_dom, dst_dom, toggle_tails, depth - 1, found_tail) {
                    return false;
                }
                for lane in 0..s.len() {
                    if !collect_echo_tails(
                        nl,
                        b[lane * out_w + pos],
                        q,
                        src_dom,
                        dst_dom,
                        toggle_tails,
                        depth - 1,
                        found_tail,
                    ) {
                        return false;
                    }
                }
                true
            }
            _ => false,
        }
    }

    for &ci in idxs {
        let q = peel_buf_only(nl, BitId(sync_chains[ci].src_bit_id));
        let matched = if let Some((fwd_src, fwd_dst, from_p1)) = toggle_tails.get(&q) {
            if fwd_src == dst_dom && fwd_dst == src_dom {
                Some((q, *from_p1))
            } else {
                None
            }
        } else if let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(q)
        {
            let cell = nl.cell(cell_id);
            if cell.kind.is_flop() {
                if let Some(&d_bit) = cell.ff_info.as_ref().and_then(|ff| ff.d_bits.get(bit_pos as usize)) {
                    let mut found_tail = None;
                    if collect_echo_tails(nl, d_bit, q, src_dom, dst_dom, toggle_tails, 8, &mut found_tail) {
                        found_tail
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let Some((tail_bit, from_p1)) = matched else {
            return None;
        };
        if !matched_tails.insert(tail_bit) {
            return None;
        }
        if from_p1 {
            any_pass1 = true;
        }
    }
    Some(any_pass1)
}

/// Check whether a certified `GrayBus` is a per-bit self-toggle bank (`q[k] <= ~q[k]`,
/// `q[k] <= q[k] ^ mask[k]`, or indexed single-bit toggle `q[ptr] <= ~q[ptr]`), so its
/// sync tail bits can be harvested for reverse ack-echo recognition.
fn is_self_toggle_bus(nl: &Netlist, src_bit_ids: &[u32]) -> bool {
    let n = src_bit_ids.len();
    if n < 2 {
        return false;
    }
    let mut q_bits: Vec<BitId> = Vec::with_capacity(n);
    let mut d_bits: Vec<BitId> = Vec::with_capacity(n);
    let mut arms: Vec<BitId> = Vec::with_capacity(n);
    for &raw_b in src_bit_ids {
        let q = peel_buf_only(nl, BitId(raw_b));
        q_bits.push(q);
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(q)
        else {
            return false;
        };
        let cell = nl.cell(cell_id);
        if !cell.kind.is_flop() {
            return false;
        }
        let Some(&db) = cell
            .ff_info
            .as_ref()
            .and_then(|ff| ff.d_bits.get(bit_pos as usize))
        else {
            return false;
        };
        d_bits.push(db);
        let view = peel_hold_mux(nl, cell_id, bit_pos as usize);
        if view.data_bits.len() == 1 {
            arms.push(view.data_bits[0]);
        }
    }
    if is_indexed_single_bit_toggle(nl, &q_bits, &d_bits) {
        return true;
    }
    arms.len() == n && is_self_toggle_arms(nl, &q_bits, &arms)
}

/// Recognize a bidirectional paired 4-phase per-lane req/ack handshake bank between two domains
/// (e.g. ping-pong 2-slot `bus_cmd_req[1:0]` <-> `lf_cmd_ack[1:0]`):
/// - Both groups have identical width `W in 2..=16`, reversed `(src_domain, dst_domain)`, and
///   neither carries `cdc_gray`.
/// - Every lane source flop in both groups is a pure 1-bit set/reset level register (`peel_hold_mux`
///   data arms are strictly constants `0`/`1`, `CONST_X`, or its own paired reverse sync tail bit;
///   zero arithmetic or data-bus copying).
/// - For every lane `k`, `fwd[k]`'s flop control/data cone references `rev_tail[k]` AND `rev[k]`'s
///   flop control/data cone references `fwd_tail[k]`.
///
/// Paired banks are split into individual 1-bit `SyncChain`s so `CDC-004` does not false-positive,
/// while `CDC-006` / formal `OBL-RECONV` continues to verify any destination reconvergence under
/// independent +/-1-cycle metastability skew.
fn is_paired_4phase_req_ack_pair(
    nl: &Netlist,
    sync_chains: &[SyncChain],
    fwd_idxs: &[usize],
    rev_idxs: &[usize],
) -> bool {
    let w = fwd_idxs.len();
    if !(2..=16).contains(&w) || rev_idxs.len() != w {
        return false;
    }
    let sort_lanes = |idxs: &[usize]| -> Vec<usize> {
        let mut v: Vec<(Option<usize>, u32, usize)> = idxs
            .iter()
            .map(|&i| {
                let sc = &sync_chains[i];
                let bi = sc
                    .src_name
                    .rsplit_once('[')
                    .and_then(|(_, r)| r.strip_suffix(']'))
                    .and_then(|s| s.parse::<usize>().ok());
                (bi, sc.src_bit_id, i)
            })
            .collect();
        v.sort_by_key(|&(bi, sb, i)| (bi, sb, i));
        v.into_iter().map(|(_, _, i)| i).collect()
    };
    let fwd_sorted = sort_lanes(fwd_idxs);
    let rev_sorted = sort_lanes(rev_idxs);

    let lane_ok = |src_chain: &SyncChain, partner_tail: BitId| -> bool {
        let q = peel_buf_only(nl, BitId(src_chain.src_bit_id));
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(q)
        else {
            return false;
        };
        let cell = nl.cell(cell_id);
        if !cell.kind.is_flop() {
            return false;
        }
        let Some(d_root) = cell
            .ff_info
            .as_ref()
            .and_then(|ff| ff.d_bits.get(bit_pos as usize).copied())
        else {
            return false;
        };
        // Verify the flop's data tree (peeling `$mux`/`$pmux` control trees and indexed bit-set/clear
        // `(q & ~mask) | set_mask` emitted by `req[slot] <= 1'b1/1'b0`) only assigns `{0, 1, x, q,
        // partner_tail}` — never arithmetic (`$add`/`$sub`) or arbitrary multi-bit data copying.
        fn is_set_reset_data(
            nl: &Netlist,
            bit: BitId,
            q: BitId,
            partner_tail: BitId,
            depth: usize,
            seen_const_data: &mut bool,
        ) -> bool {
            let p = peel_buf_only(nl, bit);
            if p == BitId::CONST_0 || p == BitId::CONST_1 || p == partner_tail {
                *seen_const_data = true;
                return true;
            }
            if p == BitId::CONST_X || p == q {
                return true;
            }
            if p.is_const() || depth == 0 {
                return false;
            }
            let Some(BitDriver::CellOut {
                cell_id: cid,
                bit_pos: pos,
                ..
            }) = nl.driver_of(p)
            else {
                return false;
            };
            let c = nl.cell(cid);
            let pos = pos as usize;
            let touches_q = |nl: &Netlist, root: BitId, q: BitId| -> bool {
                let mut st = vec![(root, 0usize)];
                let mut vis = HashSet::new();
                while let Some((b, d)) = st.pop() {
                    let pb = peel_buf_only(nl, b);
                    if pb == q {
                        return true;
                    }
                    if pb.is_const() || d >= 4 || !vis.insert(pb) {
                        continue;
                    }
                    if let Some(BitDriver::CellOut { cell_id: scid, bit_pos: spos, .. }) = nl.driver_of(pb) {
                        let sc = nl.cell(scid);
                        if matches!(sc.type_name.as_str(), "$and" | "$_AND_" | "$or" | "$_OR_" | "$mux" | "$_MUX_") {
                            for pin in ["A", "B"] {
                                if let Some(&ib) = sc.input_bits(pin).and_then(|v| v.get(spos as usize)) {
                                    st.push((ib, d + 1));
                                }
                            }
                        }
                    }
                }
                false
            };
            match c.kind {
                CellKind::Mux => {
                    let (Some(a), Some(b)) = (c.input_bits("A"), c.input_bits("B")) else {
                        return false;
                    };
                    let (Some(&ab), Some(&bb)) = (a.get(pos), b.get(pos)) else {
                        return false;
                    };
                    is_set_reset_data(nl, ab, q, partner_tail, depth - 1, seen_const_data)
                        && is_set_reset_data(nl, bb, q, partner_tail, depth - 1, seen_const_data)
                }
                CellKind::Pmux => {
                    let (Some(s), Some(a), Some(b)) =
                        (c.input_bits("S"), c.input_bits("A"), c.input_bits("B"))
                    else {
                        return false;
                    };
                    let out_w = c.output_bits("Y").map(|y| y.len()).unwrap_or(1);
                    if s.is_empty() || b.len() != s.len() * out_w || pos >= a.len() {
                        return false;
                    }
                    if !is_set_reset_data(nl, a[pos], q, partner_tail, depth - 1, seen_const_data) {
                        return false;
                    }
                    for lane in 0..s.len() {
                        if !is_set_reset_data(
                            nl,
                            b[lane * out_w + pos],
                            q,
                            partner_tail,
                            depth - 1,
                            seen_const_data,
                        ) {
                            return false;
                        }
                    }
                    true
                }
                CellKind::And | CellKind::Or
                    if matches!(c.type_name.as_str(), "$and" | "$_AND_" | "$or" | "$_OR_") =>
                {
                    // Indexed bit-clear `q & ~mask` or bit-set `(q & ~mask) | set_mask`:
                    // require one operand to be a set-reset expression referencing `q` itself.
                    let (Some(a), Some(b)) = (c.input_bits("A"), c.input_bits("B")) else {
                        return false;
                    };
                    let (Some(&ab), Some(&bb)) = (a.get(pos), b.get(pos)) else {
                        return false;
                    };
                    let a_q = touches_q(nl, ab, q);
                    let b_q = touches_q(nl, bb, q);
                    if a_q && !b_q && is_set_reset_data(nl, ab, q, partner_tail, depth - 1, seen_const_data) {
                        *seen_const_data = true;
                        true
                    } else if b_q && !a_q && is_set_reset_data(nl, bb, q, partner_tail, depth - 1, seen_const_data) {
                        *seen_const_data = true;
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            }
        }
        let mut seen_const_data = false;
        if !is_set_reset_data(nl, d_root, q, partner_tail, 10, &mut seen_const_data)
            || !seen_const_data
        {
            return false;
        }
        // Verify partner's reverse sync tail bit reaches this flop's D / EN combinational cone.
        let mut seen: HashSet<BitId> = HashSet::new();
        let mut stack: Vec<(BitId, usize)> = Vec::new();
        if let Some(ff) = &cell.ff_info {
            if let Some(&db) = ff.d_bits.get(bit_pos as usize) {
                stack.push((db, 0));
            }
            if let Some(eb) = ff.en_bit {
                stack.push((eb, 0));
            }
        }
        while let Some((b, depth)) = stack.pop() {
            let p = peel_buf_only(nl, b);
            if p == partner_tail {
                return true;
            }
            if p.is_const() || depth >= 10 || !seen.insert(p) {
                continue;
            }
            if let Some(BitDriver::CellOut { cell_id: cid, .. }) = nl.driver_of(p) {
                let c = nl.cell(cid);
                if c.kind.is_combinational() {
                    for (_, ins) in &c.inputs {
                        for &ib in ins {
                            stack.push((ib, depth + 1));
                        }
                    }
                }
            }
        }
        false
    };

    for k in 0..w {
        let fc = &sync_chains[fwd_sorted[k]];
        let rc = &sync_chains[rev_sorted[k]];
        let f_tail = peel_buf_only(nl, BitId(fc.tail_q_bit_id));
        let r_tail = peel_buf_only(nl, BitId(rc.tail_q_bit_id));
        if !lane_ok(fc, r_tail) || !lane_ok(rc, f_tail) {
            return false;
        }
    }
    true
}

fn group_sync_buses(
    nl: &Netlist,
    setup: &SetupResult,
    opts: &StructuralOptions,
    sync_chains: &mut [SyncChain],
    hard_violations: &mut Vec<Finding>,
) -> (Vec<SyncBus>, HashMap<usize, String>) {
    let mut bus_groups: BTreeMap<(String, String, String, String), Vec<usize>> = BTreeMap::new();
    for (idx, sc) in sync_chains.iter().enumerate() {
        let src_base = strip_trailing_bit_index(&sc.src_name).to_string();
        let dst_base = strip_trailing_bit_index(sc.stage_names.last().unwrap()).to_string();
        bus_groups
            .entry((
                sc.src_domain.clone(),
                sc.dst_domain.clone(),
                src_base,
                dst_base,
            ))
            .or_default()
            .push(idx);
    }

    let mut sync_buses = Vec::new();
    let mut bus_counter = 0usize;
    let mut chain_to_group: HashMap<usize, String> = HashMap::new();
    // Certified `PulseToggle` sync-tail bits -> `(fwd_src_domain, fwd_dst_domain, from_pass1_pulse)`
    // for Pass 2 return-ack echo recognition.
    let mut toggle_tails: HashMap<BitId, (String, String, bool)> = HashMap::new();
    let mut pass2_groups: Vec<((String, String, String, String), Vec<usize>, Vec<u32>, bool, bool)> =
        Vec::new();

    // Pass 1: handle 1-bit chains and forward independent multi-channel toggle banks.
    for ((src_dom_name, dst_dom_name, src_base, dst_base), idxs) in bus_groups {
        let mut src_bits: Vec<u32> = idxs.iter().map(|&i| sync_chains[i].src_bit_id).collect();
        src_bits.sort_unstable();
        src_bits.dedup();
        if src_bits.len() < 2 {
            for &i in &idxs {
                chain_to_group.insert(i, sync_chains[i].chain_id.clone());
            }
            continue;
        }

        let (structural_gray, attr_gray) =
            detect_gray_code_hint(nl, &src_bits, opts.profile == RunProfile::Benchmark);

        // Packed vector of structurally independent 1-bit toggle-pulse channels (e.g. per-bit
        // sticky doorbells): `is_self_toggle_arms` fires on them, so classify them as
        // `PulseToggle` BEFORE treating them as a single Gray counter.
        if !attr_gray && are_independent_toggle_channels(nl, setup, sync_chains, &idxs) {
            bus_counter += 1;
            let bus_id = format!("bus_{bus_counter}");
            let tail_bits: Vec<u32> = idxs.iter().map(|&i| sync_chains[i].tail_q_bit_id).collect();
            let min_depth = idxs
                .iter()
                .map(|&i| sync_chains[i].depth)
                .min()
                .unwrap_or(2);
            for &i in &idxs {
                chain_to_group.insert(i, bus_id.clone());
                sync_chains[i].scheme = SyncScheme::PulseToggle;
                let tail_b = peel_buf_only(nl, BitId(sync_chains[i].tail_q_bit_id));
                toggle_tails.insert(tail_b, (src_dom_name.clone(), dst_dom_name.clone(), true));
            }
            sync_buses.push(SyncBus {
                bus_id,
                src_domain: src_dom_name,
                dst_domain: dst_dom_name,
                src_base_name: src_base.clone(),
                dst_base_name: dst_base,
                width: idxs.len(),
                src_bit_ids: src_bits,
                tail_q_bit_ids: tail_bits,
                min_depth,
                structural_gray_hint: false,
                attr_only_gray_hint: false,
                scheme: SyncScheme::PulseToggle,
                equivalence_key: canonical_equivalence_key(&src_base),
            });
            continue;
        }

        pass2_groups.push((
            (src_dom_name, dst_dom_name, src_base, dst_base),
            idxs,
            src_bits,
            structural_gray,
            attr_gray,
        ));
    }

    // Pre-identify bidirectional paired 4-phase per-lane req/ack banks among non-Gray Pass-2 groups,
    // including: (a) vector <-> vector reverse banks, (b) vector <-> W reverse 1-bit scalar chains,
    // and (c) 3rd-domain observer buses synchronizing the exact same certified 4-phase source bits.
    let mut paired_4phase_groups: HashSet<usize> = HashSet::new();
    let mut paired_4phase_src_bitsets: HashSet<Vec<u32>> = HashSet::new();
    for i in 0..pass2_groups.len() {
        if paired_4phase_groups.contains(&i) {
            continue;
        }
        let ((ref src_i, ref dst_i, _, _), ref idxs_i, ref sb_i, sg_i, ag_i) = pass2_groups[i];
        if sg_i || ag_i {
            continue;
        }
        let mut matched_vec = false;
        for j in (i + 1)..pass2_groups.len() {
            if paired_4phase_groups.contains(&j) {
                continue;
            }
            let ((ref src_j, ref dst_j, _, _), ref idxs_j, ref sb_j, sg_j, ag_j) = pass2_groups[j];
            if sg_j || ag_j || src_i != dst_j || dst_i != src_j || idxs_i.len() != idxs_j.len() {
                continue;
            }
            if is_paired_4phase_req_ack_pair(nl, sync_chains, idxs_i, idxs_j) {
                paired_4phase_groups.insert(i);
                paired_4phase_groups.insert(j);
                paired_4phase_src_bitsets.insert(sb_i.clone());
                paired_4phase_src_bitsets.insert(sb_j.clone());
                matched_vec = true;
                break;
            }
        }
        // Fallback (b): check if a Pass-2 bank (`W in 2..=16`) pairs 1-to-1 with `W` individual
        // reverse 1-bit `SyncChain`s (either `dst_i -> src_i` directly, e.g. `bus_cmd_req_q[1:0]`
        // <-> `{lf_cmd_ack_0, lf_cmd_ack_1}`, or between `src_i` and a peer domain `peer_dom` when
        // `dst_i` is a 3rd observer domain like `slot_ack_q -> KEY_CLK` in `chacha`).
        if !matched_vec && (2..=16).contains(&idxs_i.len()) {
            let mut rev_by_peer: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
            for (ci, sc) in sync_chains.iter().enumerate() {
                if sc.dst_domain == *src_i
                    && sc.src_domain != *src_i
                    && chain_to_group.get(&ci).is_some_and(|g| g == &sc.chain_id)
                {
                    rev_by_peer.entry(sc.src_domain.as_str()).or_default().push(ci);
                }
            }
            let mut matched_1bit = false;
            for (peer_dom, rev_candidates) in rev_by_peer {
                if rev_candidates.len() < idxs_i.len() {
                    continue;
                }
                // For each lane of `idxs_i`, find a forward chain `src_i -> peer_dom` sharing its
                // exact `src_bit_id` (self if `peer_dom == dst_i`, else a Pass-1 1-bit chain).
                let fwd_to_peer: Option<Vec<usize>> = if peer_dom == dst_i.as_str() {
                    Some(idxs_i.clone())
                } else {
                    let mut v = Vec::with_capacity(idxs_i.len());
                    for &fi in idxs_i {
                        let sb = sync_chains[fi].src_bit_id;
                        if let Some((pi, _)) = sync_chains.iter().enumerate().find(|(ci, sc)| {
                            sc.src_domain == *src_i
                                && sc.dst_domain == peer_dom
                                && sc.src_bit_id == sb
                                && chain_to_group.get(ci).is_some_and(|g| g == &sc.chain_id)
                        }) {
                            v.push(pi);
                        } else {
                            break;
                        }
                    }
                    (v.len() == idxs_i.len()).then_some(v)
                };
                let Some(fwd_lanes) = fwd_to_peer else {
                    continue;
                };
                let mut used_rev: HashSet<usize> = HashSet::new();
                let mut matched_cnt = 0usize;
                for &fi in &fwd_lanes {
                    let mut found = None;
                    for &ri in &rev_candidates {
                        if used_rev.contains(&ri) {
                            continue;
                        }
                        if is_paired_4phase_req_ack_pair(nl, sync_chains, &[fi, fi], &[ri, ri]) {
                            found = Some(ri);
                            break;
                        }
                    }
                    if let Some(ri) = found {
                        used_rev.insert(ri);
                        matched_cnt += 1;
                    } else {
                        break;
                    }
                }
                if matched_cnt == idxs_i.len() {
                    matched_1bit = true;
                    break;
                }
            }
            if matched_1bit {
                paired_4phase_groups.insert(i);
                paired_4phase_src_bitsets.insert(sb_i.clone());
            }
        }
    }

    // Also harvest certified Pass-2 self-toggle Gray buses' tails into `toggle_tails` so their
    // reverse ack-echo banks (e.g. `dst_seen_tog_q`, `clr_ack_tog`) are recognized in Pass 2.
    for ((ref src_dom_name, ref dst_dom_name, _, _), ref idxs, ref src_bits, sg, ag) in &pass2_groups
    {
        if *sg && !*ag && is_self_toggle_bus(nl, src_bits) {
            for &i in idxs {
                let tail_b = peel_buf_only(nl, BitId(sync_chains[i].tail_q_bit_id));
                toggle_tails.insert(tail_b, (src_dom_name.clone(), dst_dom_name.clone(), false));
            }
        }
    }

    // Pass 2: recognize return-ack echo banks of certified Pass-1 `PulseToggle` / Pass-2 self-toggle
    // buses, then classify remaining multi-bit buses (independent flags, packed Gray lanes, GrayBus, CDC-004).
    for (
        g_idx,
        (
            (src_dom_name, dst_dom_name, src_base, dst_base),
            idxs,
            src_bits,
            structural_gray,
            attr_gray,
        ),
    ) in pass2_groups.into_iter().enumerate()
    {
        if paired_4phase_groups.contains(&g_idx)
            || (!structural_gray && !attr_gray && paired_4phase_src_bitsets.contains(&src_bits))
        {
            for &i in &idxs {
                chain_to_group.insert(i, sync_chains[i].chain_id.clone());
            }
            continue;
        }
        let gray_hint = structural_gray || attr_gray;

        if !attr_gray && !toggle_tails.is_empty() {
            if is_toggle_ack_echo_sources(nl, sync_chains, &idxs, &toggle_tails).is_some()
                && has_independent_toggle_dst_cones(nl, setup, sync_chains, &idxs)
            {
                bus_counter += 1;
                let bus_id = format!("bus_{bus_counter}");
                let tail_bits: Vec<u32> = idxs.iter().map(|&i| sync_chains[i].tail_q_bit_id).collect();
                let min_depth = idxs
                    .iter()
                    .map(|&i| sync_chains[i].depth)
                    .min()
                    .unwrap_or(2);
                for &i in &idxs {
                    chain_to_group.insert(i, bus_id.clone());
                    sync_chains[i].scheme = SyncScheme::PulseToggle;
                }
                sync_buses.push(SyncBus {
                    bus_id,
                    src_domain: src_dom_name,
                    dst_domain: dst_dom_name,
                    src_base_name: src_base.clone(),
                    dst_base_name: dst_base,
                    width: idxs.len(),
                    src_bit_ids: src_bits,
                    tail_q_bit_ids: tail_bits,
                    min_depth,
                    structural_gray_hint: false,
                    attr_only_gray_hint: false,
                    scheme: SyncScheme::PulseToggle,
                    equivalence_key: canonical_equivalence_key(&src_base),
                });
                continue;
            }
        }

        // Packed vector of structurally independent 1-bit status flags (disjoint source &
        // destination cones): keep each bit as an independent 1-bit `SyncChain`, even if a
        // self-toggle update pattern happened to trigger `structural_gray`.
        if !attr_gray && are_independent_1bit_flags(nl, setup, sync_chains, &idxs) {
            for &i in &idxs {
                chain_to_group.insert(i, sync_chains[i].chain_id.clone());
            }
            continue;
        }

        // 2D packed independent Gray counters (e.g. `logic [7:0][3:0] db_gray` flattened to 32b):
        // split into per-lane `SyncBus`es so CDC-004 does not false-positive and each lane still
        // receives its own formal `OBL-GRAY` proof obligation.
        if !gray_hint {
            if let Some(lanes) = split_packed_gray_lanes(
                nl,
                sync_chains,
                &idxs,
                opts.profile == RunProfile::Benchmark,
            ) {
                for (lane_idxs, lo, hi) in lanes {
                    bus_counter += 1;
                    let bus_id = format!("bus_{bus_counter}");
                    let mut lane_src_bits: Vec<u32> = lane_idxs
                        .iter()
                        .map(|&i| sync_chains[i].src_bit_id)
                        .collect();
                    lane_src_bits.sort_unstable();
                    lane_src_bits.dedup();
                    let lane_tail_bits: Vec<u32> = lane_idxs
                        .iter()
                        .map(|&i| sync_chains[i].tail_q_bit_id)
                        .collect();
                    let min_depth = lane_idxs
                        .iter()
                        .map(|&i| sync_chains[i].depth)
                        .min()
                        .unwrap_or(2);
                    for &i in &lane_idxs {
                        chain_to_group.insert(i, bus_id.clone());
                        sync_chains[i].scheme = SyncScheme::GrayBus;
                    }
                    sync_buses.push(SyncBus {
                        bus_id,
                        src_domain: src_dom_name.clone(),
                        dst_domain: dst_dom_name.clone(),
                        src_base_name: format!("{src_base}[{hi}:{lo}]"),
                        dst_base_name: format!("{dst_base}[{hi}:{lo}]"),
                        width: lane_idxs.len(),
                        src_bit_ids: lane_src_bits,
                        tail_q_bit_ids: lane_tail_bits,
                        min_depth,
                        structural_gray_hint: true,
                        attr_only_gray_hint: false,
                        scheme: SyncScheme::GrayBus,
                        equivalence_key: canonical_equivalence_key(&src_base),
                    });
                }
                continue;
            }
        }

        bus_counter += 1;
        let bus_id = format!("bus_{bus_counter}");
        let tail_bits: Vec<u32> = idxs.iter().map(|&i| sync_chains[i].tail_q_bit_id).collect();
        let min_depth = idxs
            .iter()
            .map(|&i| sync_chains[i].depth)
            .min()
            .unwrap_or(2);

        let scheme = if gray_hint {
            SyncScheme::GrayBus
        } else {
            SyncScheme::FlopChain
        };

        for &i in &idxs {
            chain_to_group.insert(i, bus_id.clone());
            if gray_hint {
                sync_chains[i].scheme = SyncScheme::GrayBus;
            }
        }

        if !gray_hint {
            let detail = if idxs.len() > opts.raw_multibit_limit {
                format!(
                    "wide multi-bit bus `{src_base}` ({}-bit > limit {}) synchronized via 2-FF chain into `{dst_base}` without Gray-code encoding",
                    idxs.len(),
                    opts.raw_multibit_limit
                )
            } else {
                format!(
                    "multi-bit bus `{src_base}` ({}-bit) synchronized via 2-FF chain into `{dst_base}` without recognized Gray-code encoding",
                    idxs.len()
                )
            };
            let first_loc = sync_chains[idxs[0]].src_loc.clone();
            hard_violations.push(Finding::structural(
                Severity::Error,
                "CDC-004",
                Some(src_dom_name.clone()),
                Some(dst_dom_name.clone()),
                Some(src_base.clone()),
                dst_base.clone(),
                detail,
                first_loc,
            ));
        }

        sync_buses.push(SyncBus {
            bus_id,
            src_domain: src_dom_name,
            dst_domain: dst_dom_name,
            src_base_name: src_base.clone(),
            dst_base_name: dst_base,
            width: idxs.len(),
            src_bit_ids: src_bits,
            tail_q_bit_ids: tail_bits,
            min_depth,
            structural_gray_hint: gray_hint,
            attr_only_gray_hint: attr_gray && !structural_gray,
            scheme,
            equivalence_key: canonical_equivalence_key(&src_base),
        });
    }
    (sync_buses, chain_to_group)
}

/// Detect whether `tail_q` feeds a toggle-to-pulse edge detector (`tail_q ^ delay_q`).
fn is_pulse_toggle_tail(
    nl: &Netlist,
    setup: &SetupResult,
    dst_dom: DomainId,
    tail_q: BitId,
) -> bool {
    let canon_tail = peel_buf_only(nl, tail_q);
    let (srst_sinks, _) = sinks_through_srst(nl, setup, dst_dom, tail_q);
    let mut delayed_qs = HashSet::new();
    for (cid, pin_idx, bpos) in srst_sinks {
        if !is_flop_d_sink(nl, cid, pin_idx)
            || single_flop_domain(setup, cid).is_none_or(|(d, _)| d != dst_dom)
        {
            continue;
        }
        let Some(ref ff) = nl.cell(cid).ff_info else {
            continue;
        };
        if ff.en_bit.is_some()
            || ff
                .sync_rst_bit
                .is_some_and(|s| !select_is_local(nl, setup, dst_dom, s))
        {
            continue;
        }
        if let Some(&dq) = ff.q_bits.get(bpos as usize) {
            delayed_qs.insert(peel_buf_only(nl, dq));
        }
    }
    let (buf_sinks, _) = real_sinks_through_bufs(nl, tail_q);
    for (cid, _, bpos) in buf_sinks {
        let cell = nl.cell(cid);
        let is_xor = matches!(cell.type_name.as_str(), "$xor" | "$_XOR_")
            || (cell.type_name == "$ne"
                && cell.input_bits("A").is_some_and(|a| a.len() == 1)
                && cell.input_bits("B").is_some_and(|b| b.len() == 1));
        if !is_xor {
            continue;
        }
        let (Some(&a), Some(&b)) = (
            cell.input_bits("A").and_then(|v| v.get(bpos as usize)),
            cell.input_bits("B").and_then(|v| v.get(bpos as usize)),
        ) else {
            continue;
        };
        let (pa, pb) = (peel_buf_only(nl, a), peel_buf_only(nl, b));
        if (pa == canon_tail && delayed_qs.contains(&pb))
            || (pb == canon_tail && delayed_qs.contains(&pa))
        {
            return true;
        }
        // Also recognize `event = tail_q ^ seen_q; seen_q <= seen_q ^ event;` where Yosys retains
        // the double-XOR before `seen_q.D` instead of folding `seen_q ^ (tail_q ^ seen_q)` to `tail_q`.
        let other = if pa == canon_tail {
            pb
        } else if pb == canon_tail {
            pa
        } else {
            continue;
        };
        let Some(BitDriver::CellOut {
            cell_id: seen_cid,
            bit_pos: seen_bpos,
            ..
        }) = nl.driver_of(other)
        else {
            continue;
        };
        if !nl.cell(seen_cid).kind.is_flop()
            || single_flop_domain(setup, seen_cid).is_none_or(|(d, _)| d != dst_dom)
        {
            continue;
        }
        let Some(xor_y) = cell
            .outputs
            .first()
            .and_then(|(_, ys)| ys.get(bpos as usize))
            .copied()
        else {
            continue;
        };
        let canon_y = peel_buf_only(nl, xor_y);
        let seen_hold = peel_hold_mux(nl, seen_cid, seen_bpos as usize);
        let feeds_self_xor = seen_hold.data_bits.iter().any(|&db| {
            let pdb = peel_buf_only(nl, db);
            let Some(BitDriver::CellOut {
                cell_id: d_cid,
                bit_pos: d_bpos,
                ..
            }) = nl.driver_of(pdb)
            else {
                return false;
            };
            let dc = nl.cell(d_cid);
            if !matches!(dc.type_name.as_str(), "$xor" | "$_XOR_") {
                return false;
            }
            let (Some(&da), Some(&db2)) = (
                dc.input_bits("A").and_then(|v| v.get(d_bpos as usize)),
                dc.input_bits("B").and_then(|v| v.get(d_bpos as usize)),
            ) else {
                return false;
            };
            let (pda, pdb2) = (peel_buf_only(nl, da), peel_buf_only(nl, db2));
            (pda == other && pdb2 == canon_y) || (pdb2 == other && pda == canon_y)
        });
        if feeds_self_xor {
            return true;
        }
    }
    false
}

/// If `bit` is driven by a constant right-shift-by-1 cell (`$shr` / `$sshr` with constant `B == 1`),
/// return the shifted source bit `A[bit_pos + 1]`; otherwise return `peel_buf_only(nl, bit)`.
fn peel_const_shr1_or_self(nl: &Netlist, bit: BitId) -> BitId {
    let p = peel_buf_only(nl, bit);
    if p.is_const() {
        return p;
    }
    let Some(BitDriver::CellOut {
        cell_id, bit_pos, ..
    }) = nl.driver_of(p)
    else {
        return p;
    };
    let cell = nl.cell(cell_id);
    if matches!(cell.type_name.as_str(), "$shr" | "$sshr") {
        if let (Some(a_bits), Some(b_bits)) = (cell.input_bits("A"), cell.input_bits("B")) {
            let b_is_one = !b_bits.is_empty()
                && b_bits[0] == BitId::CONST_1
                && b_bits[1..].iter().all(|&b| b == BitId::CONST_0);
            if b_is_one {
                let idx = (bit_pos as usize) + 1;
                if let Some(&src) = a_bits.get(idx) {
                    return peel_buf_only(nl, src);
                }
            }
        }
    }
    p
}

/// Structural equivalence of two combinational cone bits up to bounded `depth`.
///
/// Recognizes duplicated pure-combinational expressions that Yosys emits when an RTL
/// expression is written inline twice before CSE (e.g. `(ptr + 1) ^ ((ptr + 1) >> 1)`
/// produces two distinct `$add` cells with identical inputs).
fn bits_structurally_equiv(nl: &Netlist, a: BitId, b: BitId, depth: usize) -> bool {
    let pa = peel_buf_only(nl, a);
    let pb = peel_buf_only(nl, b);
    if pa == pb {
        return true;
    }
    if depth == 0 || pa.is_const() || pb.is_const() {
        return false;
    }
    let (
        Some(BitDriver::CellOut {
            cell_id: c1,
            pin_idx: p1,
            bit_pos: pos1,
        }),
        Some(BitDriver::CellOut {
            cell_id: c2,
            pin_idx: p2,
            bit_pos: pos2,
        }),
    ) = (nl.driver_of(pa), nl.driver_of(pb))
    else {
        return false;
    };
    if pos1 != pos2 {
        return false;
    }
    let cell1 = nl.cell(c1);
    let cell2 = nl.cell(c2);
    if !cell1.kind.is_combinational()
        || cell1.type_name != cell2.type_name
        || cell1.inputs.len() != cell2.inputs.len()
        || cell1.parameters != cell2.parameters
    {
        return false;
    }
    let out1 = cell1.outputs.get(p1 as usize).map(|(k, _)| k.as_str());
    let out2 = cell2.outputs.get(p2 as usize).map(|(k, _)| k.as_str());
    if out1 != out2 {
        return false;
    }

    let slice_equiv = |v1: &[BitId], v2: &[BitId]| -> bool {
        v1.len() == v2.len()
            && v1
                .iter()
                .zip(v2.iter())
                .all(|(&x, &y)| bits_structurally_equiv(nl, x, y, depth - 1))
    };

    let commutative_ab = matches!(
        cell1.type_name.as_str(),
        "$add" | "$and" | "$or" | "$xor" | "$eq" | "$ne" | "$mul" | "$_AND_" | "$_OR_" | "$_XOR_"
    );
    if commutative_ab {
        if let (Some(a1), Some(b1), Some(a2), Some(b2)) = (
            cell1.input_bits("A"),
            cell1.input_bits("B"),
            cell2.input_bits("A"),
            cell2.input_bits("B"),
        ) {
            return (slice_equiv(a1, a2) && slice_equiv(b1, b2))
                || (slice_equiv(a1, b2) && slice_equiv(b1, a2));
        }
    }

    cell1.inputs.iter().all(|(pin, bits1)| {
        cell2
            .input_bits(pin)
            .is_some_and(|bits2| slice_equiv(bits1, bits2))
    })
}

fn is_gray_shift_xor_cell(nl: &Netlist, xor_cid: CellId, min_width: usize) -> bool {
    let cell = nl.cell(xor_cid);
    if cell.kind != CellKind::Xor {
        return false;
    }
    let (Some(a), Some(b)) = (cell.input_bits("A"), cell.input_bits("B")) else {
        return false;
    };
    let w = a.len().min(b.len());
    if w < min_width.max(2) {
        return false;
    }
    // Duplicated pre-CSE cones such as `(ptr + 1) ^ ((ptr + 1) >> 1)` match via structural equivalence.
    let match_ab = (0..w - 1)
        .filter(|&k| {
            let ak = peel_const_shr1_or_self(nl, a[k]);
            bits_structurally_equiv(nl, ak, b[k + 1], 4)
        })
        .count();
    if match_ab == w - 1 {
        return true;
    }
    let match_ba = (0..w - 1)
        .filter(|&k| {
            let bk = peel_const_shr1_or_self(nl, b[k]);
            bits_structurally_equiv(nl, bk, a[k + 1], 4)
        })
        .count();
    match_ba == w - 1
}

fn is_bit_blasted_gray_arms(nl: &Netlist, arms: &[BitId]) -> bool {
    let n = arms.len();
    if n < 2 {
        return false;
    }
    let mut msbs = Vec::new();
    let mut pairs = Vec::new();
    for &arm in arms {
        let b = peel_buf_only(nl, arm);
        if let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(b)
        {
            let c = nl.cell(cell_id);
            if c.kind == CellKind::Xor {
                let pos = bit_pos as usize;
                let a = c.input_bits("A").and_then(|v| v.get(pos)).copied();
                let bb = c.input_bits("B").and_then(|v| v.get(pos)).copied();
                match (a, bb) {
                    (Some(u), Some(v)) if u.const_bool() == Some(false) => msbs.push(v),
                    (Some(u), Some(v)) if v.const_bool() == Some(false) => msbs.push(u),
                    (Some(u), Some(v)) if !u.is_const() && !v.is_const() => pairs.push((u, v)),
                    _ => return false,
                }
                continue;
            }
        }
        if b.is_const() {
            return false;
        }
        msbs.push(b);
    }
    if msbs.len() != 1 || pairs.len() != n - 1 {
        return false;
    }
    let mut cur = msbs[0];
    while !pairs.is_empty() {
        let cur_peeled = peel_const_shr1_or_self(nl, cur);
        let Some((idx, next_bit)) = pairs.iter().enumerate().find_map(|(i, &(u, v))| {
            if bits_structurally_equiv(nl, cur_peeled, u, 4) {
                Some((i, v))
            } else if bits_structurally_equiv(nl, cur_peeled, v, 4) {
                Some((i, u))
            } else {
                None
            }
        }) else {
            return false;
        };
        pairs.swap_remove(idx);
        cur = next_bit;
    }
    true
}

/// Peel nested `Mux`/`Pmux`/`Bmux`/`Bwmux` trees on a Gray-register D-input, dropping self-hold
/// loops (`q_bit`) and constant-0 reset/default branches, and deduplicating structurally identical
/// update expressions (e.g. `bin2gray(ptr + 1)` assigned from multiple FSM `case` branches).
fn collect_gray_update_arms(
    nl: &Netlist,
    bit: BitId,
    q_bit: Option<BitId>,
    depth: usize,
    out: &mut Vec<BitId>,
) -> bool {
    let mut saw_const_zero = false;
    collect_gray_update_arms_ex(nl, bit, q_bit, depth, out, &mut saw_const_zero)
}

fn collect_gray_update_arms_ex(
    nl: &Netlist,
    bit: BitId,
    q_bit: Option<BitId>,
    depth: usize,
    out: &mut Vec<BitId>,
    saw_const_zero: &mut bool,
) -> bool {
    let p = peel_buf_only(nl, bit);
    if p == BitId::CONST_0 {
        *saw_const_zero = true;
        return true;
    }
    if q_bit.is_some_and(|q| p == q) || p == BitId::CONST_X {
        return true;
    }
    if p.is_const() {
        return false;
    }
    if depth > 0 {
        if let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(p)
        {
            let c = nl.cell(cell_id);
            let bpos = bit_pos as usize;
            match c.kind {
                CellKind::Mux | CellKind::Bwmux => {
                    let (Some(a), Some(b)) = (c.input_bits("A"), c.input_bits("B")) else {
                        return false;
                    };
                    let (Some(&ab), Some(&bb)) = (a.get(bpos), b.get(bpos)) else {
                        return false;
                    };
                    return collect_gray_update_arms_ex(
                        nl,
                        ab,
                        q_bit,
                        depth - 1,
                        out,
                        saw_const_zero,
                    ) && collect_gray_update_arms_ex(
                        nl,
                        bb,
                        q_bit,
                        depth - 1,
                        out,
                        saw_const_zero,
                    );
                }
                CellKind::Pmux => {
                    let (Some(a), Some(b), Some(y)) =
                        (c.input_bits("A"), c.input_bits("B"), c.output_bits("Y"))
                    else {
                        return false;
                    };
                    let w = y.len().max(1);
                    let Some(&ab) = a.get(bpos) else {
                        return false;
                    };
                    if !collect_gray_update_arms_ex(nl, ab, q_bit, depth - 1, out, saw_const_zero) {
                        return false;
                    }
                    let lanes = b.len() / w;
                    for lane in 0..lanes {
                        if let Some(&bb) = b.get(lane * w + bpos) {
                            if !collect_gray_update_arms_ex(
                                nl,
                                bb,
                                q_bit,
                                depth - 1,
                                out,
                                saw_const_zero,
                            ) {
                                return false;
                            }
                        }
                    }
                    return true;
                }
                CellKind::Bmux => {
                    let (Some(a), Some(y)) = (c.input_bits("A"), c.output_bits("Y")) else {
                        return false;
                    };
                    let w = y.len().max(1);
                    let lanes = a.len() / w;
                    for lane in 0..lanes {
                        if let Some(&ab) = a.get(lane * w + bpos) {
                            if !collect_gray_update_arms_ex(
                                nl,
                                ab,
                                q_bit,
                                depth - 1,
                                out,
                                saw_const_zero,
                            ) {
                                return false;
                            }
                        }
                    }
                    return true;
                }
                _ => {}
            }
        }
    }
    if !out
        .iter()
        .any(|&existing| bits_structurally_equiv(nl, existing, p, 4))
    {
        out.push(p);
    }
    out.len() <= 2
}

fn is_inverted_of(nl: &Netlist, arm: BitId, target: BitId) -> bool {
    let p = peel_buf_only(nl, arm);
    let Some(BitDriver::CellOut {
        cell_id, bit_pos, ..
    }) = nl.driver_of(p)
    else {
        return false;
    };
    let c = nl.cell(cell_id);
    if c.kind == CellKind::Not {
        return c
            .input_bits("A")
            .and_then(|v| v.get(bit_pos as usize))
            .is_some_and(|&a| peel_buf_only(nl, a) == target);
    }
    if c.type_name == "$logic_not" {
        return c
            .input_bits("A")
            .is_some_and(|v| v.len() == 1 && peel_buf_only(nl, v[0]) == target);
    }
    if c.kind == CellKind::Xor {
        if let (Some(a), Some(b)) = (c.input_bits("A"), c.input_bits("B")) {
            let pos = bit_pos as usize;
            if let (Some(&ab), Some(&bb)) = (a.get(pos), b.get(pos)) {
                let pa = peel_buf_only(nl, ab);
                let pb = peel_buf_only(nl, bb);
                return (pa == BitId::CONST_1 && pb == target)
                    || (pb == BitId::CONST_1 && pa == target);
            }
        }
    }
    false
}

/// Detect N-bit Johnson / twisted-ring Gray counter: `{q[n-2:0], ~q[n-1]}` or `{~q[0], q[n-1:1]}`.
fn is_johnson_counter_arms(nl: &Netlist, q_bits: &[BitId], arms: &[BitId]) -> bool {
    let n = q_bits.len();
    if n < 2 || arms.len() != n {
        return false;
    }
    // Check both bit orderings (q_bits may be sorted by BitId, not necessarily LSB-to-MSB).
    // In a Johnson counter, every arm[i] equals some distinct q[j] EXCEPT exactly one arm[i]
    // equals !q[j], and the resulting permutation is a single N-cycle.
    let mut next_idx: Vec<usize> = Vec::with_capacity(n);
    let mut inv_count = 0usize;
    for &arm in arms {
        let pa = peel_buf_only(nl, arm);
        if let Some(j) = q_bits.iter().position(|&q| q == pa) {
            next_idx.push(j);
        } else if let Some(j) = q_bits.iter().position(|&q| is_inverted_of(nl, pa, q)) {
            next_idx.push(j);
            inv_count += 1;
        } else {
            return false;
        }
    }
    if inv_count != 1 {
        return false;
    }
    let mut visited = vec![false; n];
    let mut cur = 0usize;
    for _ in 0..n {
        if visited[cur] {
            return false;
        }
        visited[cur] = true;
        cur = next_idx[cur];
    }
    cur == 0
}

/// If `src_bit_ids` is driven by an N-bit Johnson / twisted-ring Gray counter
/// (`{q[n-2:0], ~q[n-1]}` or `{~q[0], q[n-1:1]}`), return the bit IDs ordered canonically
/// from LSB (`b_0`, which receives `~b_{n-1}`) to MSB (`b_{n-1}`), so the Johnson state
/// index in `0..2N-1` is `b_{n-1} ? (2N - popcount(b)) : popcount(b)`.
pub(crate) fn canonical_johnson_order(nl: &Netlist, src_bit_ids: &[u32]) -> Option<Vec<u32>> {
    let n = src_bit_ids.len();
    if n < 2 {
        return None;
    }
    let mut q_bits: Vec<BitId> = Vec::with_capacity(n);
    let mut arms: Vec<BitId> = Vec::with_capacity(n);
    for &raw_b in src_bit_ids {
        let peeled = peel_buf_only(nl, BitId(raw_b));
        q_bits.push(peeled);
        let BitDriver::CellOut {
            cell_id, bit_pos, ..
        } = nl.driver_of(peeled)?
        else {
            return None;
        };
        if !nl.cell(cell_id).kind.is_flop() {
            return None;
        }
        let view = peel_hold_mux(nl, cell_id, bit_pos as usize);
        if view.data_bits.is_empty() {
            return None;
        }
        let mut bit_arms = Vec::new();
        for &db in &view.data_bits {
            if !collect_gray_update_arms(nl, db, Some(peeled), 6, &mut bit_arms) {
                return None;
            }
        }
        if bit_arms.len() != 1 {
            return None;
        }
        arms.push(bit_arms[0]);
    }

    let mut next_idx: Vec<usize> = Vec::with_capacity(n);
    let mut inv_pos: Option<usize> = None;
    for (i, &arm) in arms.iter().enumerate() {
        let pa = peel_buf_only(nl, arm);
        if let Some(j) = q_bits.iter().position(|&q| q == pa) {
            next_idx.push(j);
        } else if let Some(j) = q_bits.iter().position(|&q| is_inverted_of(nl, pa, q)) {
            if inv_pos.is_some() {
                return None;
            }
            inv_pos = Some(i);
            next_idx.push(j);
        } else {
            return None;
        }
    }
    let inv_bit = inv_pos?;
    let mut visited = vec![false; n];
    let mut rev_order: Vec<usize> = Vec::with_capacity(n);
    let mut cur = next_idx[inv_bit];
    for _ in 0..n {
        if visited[cur] {
            return None;
        }
        visited[cur] = true;
        rev_order.push(cur);
        cur = next_idx[cur];
    }
    if cur != next_idx[inv_bit] || rev_order.last() != Some(&inv_bit) {
        return None;
    }
    rev_order.reverse();
    Some(rev_order.into_iter().map(|idx| src_bit_ids[idx]).collect())
}

/// Exhaustively verify whether a small (`2 <= n <= 6`) combinational next-state function
/// `next_bits = f(q_bits, extra)` (incorporating optional per-bit flop clock enables `EN ? D : Q`)
/// satisfies strict Gray adjacency `popcount(next ^ q) <= 1` for every state assignment (with at
/// least one state change). Recognizes direct Gray step functions (`gray_step()`), `opt_dff`-sliced
/// Return `Some((size, width, init_bits))` if `c` is a small read-only combinational ROM
/// (`$mem_v2` with `WR_PORTS == 0`, `RD_PORTS == 1`, async read, `OFFSET == 0`, `SIZE <= 64`,
/// `WIDTH <= 8`, and a full `SIZE * WIDTH` `INIT` bitstring) such as Yosys `proc_rom` output
/// for a `case`-table Gray counter (`next_gray12`, `next_done_gray`).
fn comb_rom_info(c: &Cell) -> Option<(usize, usize, &str)> {
    if c.kind != CellKind::MemV2 {
        return None;
    }
    let wr_ports = c
        .parameters
        .get("WR_PORTS")
        .and_then(|s| crate::ir::netlist::parse_yosys_bitstring_u64(s))
        .unwrap_or(1);
    let rd_ports = c
        .parameters
        .get("RD_PORTS")
        .and_then(|s| crate::ir::netlist::parse_yosys_bitstring_u64(s))
        .unwrap_or(0);
    let offset = c
        .parameters
        .get("OFFSET")
        .and_then(|s| crate::ir::netlist::parse_yosys_bitstring_u64(s))
        .unwrap_or(0);
    let size = c
        .parameters
        .get("SIZE")
        .and_then(|s| crate::ir::netlist::parse_yosys_bitstring_u64(s))
        .unwrap_or(0) as usize;
    let width = c
        .parameters
        .get("WIDTH")
        .and_then(|s| crate::ir::netlist::parse_yosys_bitstring_u64(s))
        .unwrap_or(0) as usize;
    let rd_clk_en = c
        .parameters
        .get("RD_CLK_ENABLE")
        .map(String::as_str)
        .unwrap_or("1");
    let init = c.parameters.get("INIT").map(String::as_str)?;
    let addr = c.input_bits("RD_ADDR")?;
    if wr_ports == 0
        && rd_ports == 1
        && offset == 0
        && (1..=64).contains(&size)
        && (1..=8).contains(&width)
        && !rd_clk_en.contains('1')
        && !addr.is_empty()
        && addr.len() <= 6
        && init.len() == size * width
    {
        Some((size, width, init))
    } else {
        None
    }
}

/// per-bit enabled Gray counters, `case`-table Gray FSMs, and up/down Gray counters.
fn is_combinational_gray_next_state(
    nl: &Netlist,
    q_bits: &[BitId],
    next_bits: &[BitId],
    en_bits: Option<&[Option<(BitId, bool)>]>,
) -> bool {
    let n = q_bits.len();
    if !(2..=6).contains(&n) || next_bits.len() != n {
        return false;
    }
    let q_set: HashSet<BitId> = q_bits.iter().copied().collect();
    if q_set.len() != n {
        return false;
    }
    let max_extra = if n == 2 {
        6
    } else if n <= 5 {
        2
    } else {
        1
    };
    let mut extra_bits: Vec<BitId> = Vec::new();
    let mut visited_bits: HashSet<BitId> = HashSet::new();
    let mut visited_cells: HashSet<CellId> = HashSet::new();
    let mut rq_memo: HashMap<BitId, bool> = HashMap::new();

    fn is_ext_comparator(nl: &Netlist, c: &Cell, q_set: &HashSet<BitId>) -> bool {
        matches!(
            c.type_name.as_str(),
            "$eq" | "$eqx" | "$ne" | "$nex" | "$lt" | "$le" | "$gt" | "$ge"
        ) && c.inputs.iter().any(|(_, ins)| {
            ins.iter().any(|&ib| {
                let pb = peel_buf_only(nl, ib);
                pb != BitId::CONST_0 && pb != BitId::CONST_1 && !q_set.contains(&pb)
            })
        })
    }

    fn bit_reaches_q(
        nl: &Netlist,
        bit: BitId,
        q_set: &HashSet<BitId>,
        memo: &mut HashMap<BitId, bool>,
        depth: usize,
    ) -> bool {
        let p = peel_buf_only(nl, bit);
        if q_set.contains(&p) {
            return true;
        }
        if p.is_const() || depth > 16 {
            return false;
        }
        if let Some(&v) = memo.get(&p) {
            return v;
        }
        memo.insert(p, false);
        let res = match nl.driver_of(p) {
            Some(BitDriver::CellOut { cell_id, .. }) => {
                let c = nl.cell(cell_id);
                if comb_rom_info(c).is_some() {
                    c.input_bits("RD_ADDR").is_some_and(|ins| {
                        ins.iter()
                            .any(|&ib| bit_reaches_q(nl, ib, q_set, memo, depth + 1))
                    })
                } else if !c.kind.is_combinational() || is_ext_comparator(nl, c, q_set) {
                    false
                } else {
                    c.inputs.iter().any(|(_, ins)| {
                        ins.iter()
                            .any(|&ib| bit_reaches_q(nl, ib, q_set, memo, depth + 1))
                    })
                }
            }
            _ => false,
        };
        memo.insert(p, res);
        res
    }

    let mut stack: Vec<(BitId, usize)> = next_bits.iter().map(|&b| (b, 0)).collect();
    if let Some(ens) = en_bits {
        for &(eb, _) in ens.iter().flatten() {
            stack.push((eb, 0));
        }
    }

    while let Some((b, depth)) = stack.pop() {
        let p = peel_buf_only(nl, b);
        if p == BitId::CONST_0 || p == BitId::CONST_1 || p == BitId::CONST_X || q_set.contains(&p)
        {
            continue;
        }
        if p.is_const() || depth > 16 {
            return false;
        }
        if !visited_bits.insert(p) {
            continue;
        }
        // Sound over-approximation: any 1-bit sub-expression that does not depend on `q_bits`
        // (modulo external comparators like `tx_g == ack_sync`) is abstracted as a single free
        // boolean `extra_bit`, handling arbitrarily complex shared step-enable cones cleanly.
        if !bit_reaches_q(nl, p, &q_set, &mut rq_memo, 0) {
            if !extra_bits.contains(&p) {
                extra_bits.push(p);
                if extra_bits.len() > max_extra {
                    return false;
                }
            }
            continue;
        }
        match nl.driver_of(p) {
            Some(BitDriver::CellOut { cell_id, .. }) => {
                let c = nl.cell(cell_id);
                if comb_rom_info(c).is_some() {
                    if visited_cells.insert(cell_id) && visited_cells.len() > 64 {
                        return false;
                    }
                    if let Some(addr) = c.input_bits("RD_ADDR") {
                        for &ib in addr {
                            stack.push((ib, depth + 1));
                        }
                    }
                    continue;
                }
                if !c.kind.is_combinational() {
                    return false;
                }
                if visited_cells.insert(cell_id) && visited_cells.len() > 64 {
                    return false;
                }
                for (_, ins) in &c.inputs {
                    for &ib in ins {
                        stack.push((ib, depth + 1));
                    }
                }
            }
            _ => return false,
        }
    }

    fn eval_comb_bit(
        nl: &Netlist,
        bit: BitId,
        env: &HashMap<BitId, bool>,
        memo: &mut HashMap<BitId, bool>,
        depth: usize,
    ) -> Option<bool> {
        let p = peel_buf_only(nl, bit);
        if p == BitId::CONST_0 {
            return Some(false);
        }
        if p == BitId::CONST_1 {
            return Some(true);
        }
        if p.is_const() || depth > 20 {
            return None;
        }
        if let Some(&v) = env.get(&p) {
            return Some(v);
        }
        if let Some(&v) = memo.get(&p) {
            return Some(v);
        }
        let BitDriver::CellOut {
            cell_id, bit_pos, ..
        } = nl.driver_of(p)?
        else {
            return None;
        };
        let c = nl.cell(cell_id);
        let pos = bit_pos as usize;
        let eval_at = |pin: &str, idx: usize, m: &mut HashMap<BitId, bool>| -> Option<bool> {
            let b = *c.input_bits(pin)?.get(idx)?;
            eval_comb_bit(nl, b, env, m, depth + 1)
        };
        let eval_any = |pin: &str, m: &mut HashMap<BitId, bool>| -> Option<bool> {
            let bits = c.input_bits(pin)?;
            let mut any = false;
            for &b in bits {
                if eval_comb_bit(nl, b, env, m, depth + 1)? {
                    any = true;
                }
            }
            Some(any)
        };
        let res = match c.type_name.as_str() {
            "$buf" | "$_BUF_" | "$pos" => eval_at("A", pos, memo)?,
            "$not" | "$_NOT_" => !eval_at("A", pos, memo)?,
            "$logic_not" => !eval_any("A", memo)?,
            "$and" | "$_AND_" => eval_at("A", pos, memo)? && eval_at("B", pos, memo)?,
            "$or" | "$_OR_" => eval_at("A", pos, memo)? || eval_at("B", pos, memo)?,
            "$xor" | "$_XOR_" => eval_at("A", pos, memo)? ^ eval_at("B", pos, memo)?,
            "$xnor" | "$_XNOR_" => !(eval_at("A", pos, memo)? ^ eval_at("B", pos, memo)?),
            "$_NAND_" => !(eval_at("A", pos, memo)? && eval_at("B", pos, memo)?),
            "$_NOR_" => !(eval_at("A", pos, memo)? || eval_at("B", pos, memo)?),
            "$_ANDNOT_" => eval_at("A", pos, memo)? && !eval_at("B", pos, memo)?,
            "$_ORNOT_" => eval_at("A", pos, memo)? || !eval_at("B", pos, memo)?,
            "$logic_and" => eval_any("A", memo)? && eval_any("B", memo)?,
            "$logic_or" => eval_any("A", memo)? || eval_any("B", memo)?,
            "$reduce_or" | "$reduce_bool" => eval_any("A", memo)?,
            "$reduce_and" => {
                let bits = c.input_bits("A")?;
                let mut all = true;
                for &b in bits {
                    if !eval_comb_bit(nl, b, env, memo, depth + 1)? {
                        all = false;
                    }
                }
                all
            }
            "$reduce_xor" => {
                let bits = c.input_bits("A")?;
                let mut par = false;
                for &b in bits {
                    par ^= eval_comb_bit(nl, b, env, memo, depth + 1)?;
                }
                par
            }
            "$reduce_xnor" => {
                let bits = c.input_bits("A")?;
                let mut par = false;
                for &b in bits {
                    par ^= eval_comb_bit(nl, b, env, memo, depth + 1)?;
                }
                !par
            }
            "$mux" | "$_MUX_" => {
                let s = eval_at("S", 0, memo)?;
                if s {
                    eval_at("B", pos, memo)?
                } else {
                    eval_at("A", pos, memo)?
                }
            }
            "$bwmux" => {
                let s = eval_at("S", pos, memo)?;
                if s {
                    eval_at("B", pos, memo)?
                } else {
                    eval_at("A", pos, memo)?
                }
            }
            "$pmux" => {
                let s_bits = c.input_bits("S")?;
                let y_w = c.output_bits("Y")?.len().max(1);
                let mut chosen: Option<usize> = None;
                for (lane, &sb) in s_bits.iter().enumerate() {
                    if eval_comb_bit(nl, sb, env, memo, depth + 1)? {
                        if chosen.is_some() {
                            return None;
                        }
                        chosen = Some(lane);
                    }
                }
                match chosen {
                    Some(lane) => eval_at("B", lane * y_w + pos, memo)?,
                    None => eval_at("A", pos, memo)?,
                }
            }
            "$eq" | "$eqx" | "$ne" | "$nex" => {
                let a = c.input_bits("A")?;
                let b = c.input_bits("B")?;
                let w = a.len().max(b.len());
                let mut eq = true;
                for i in 0..w {
                    let av = match a.get(i) {
                        Some(&bit) => eval_comb_bit(nl, bit, env, memo, depth + 1)?,
                        None => false,
                    };
                    let bv = match b.get(i) {
                        Some(&bit) => eval_comb_bit(nl, bit, env, memo, depth + 1)?,
                        None => false,
                    };
                    if av != bv {
                        eq = false;
                    }
                }
                if matches!(c.type_name.as_str(), "$ne" | "$nex") {
                    !eq
                } else {
                    eq
                }
            }
            "$add" => {
                let a = c.input_bits("A")?;
                let b = c.input_bits("B")?;
                let y_w = c.output_bits("Y")?.len();
                if y_w == 0 || y_w > 8 || pos >= y_w {
                    return None;
                }
                let mut av = 0usize;
                for (i, &bit) in a.iter().take(y_w).enumerate() {
                    if eval_comb_bit(nl, bit, env, memo, depth + 1)? {
                        av |= 1usize << i;
                    }
                }
                let mut bv = 0usize;
                for (i, &bit) in b.iter().take(y_w).enumerate() {
                    if eval_comb_bit(nl, bit, env, memo, depth + 1)? {
                        bv |= 1usize << i;
                    }
                }
                let sum = av.wrapping_add(bv);
                ((sum >> pos) & 1) != 0
            }
            "$mem_v2" => {
                let (size, width, init) = comb_rom_info(c)?;
                if pos >= width {
                    return None;
                }
                let addr_bits = c.input_bits("RD_ADDR")?;
                let mut addr = 0usize;
                for (i, &ab) in addr_bits.iter().enumerate() {
                    if eval_comb_bit(nl, ab, env, memo, depth + 1)? {
                        addr |= 1usize << i;
                    }
                }
                if addr >= size {
                    return None;
                }
                let bit_idx = addr * width + pos;
                let ch = init.as_bytes().get(init.len().checked_sub(1 + bit_idx)?)?;
                match *ch {
                    b'0' => false,
                    b'1' => true,
                    _ => return None,
                }
            }
            _ => return None,
        };
        memo.insert(p, res);
        Some(res)
    }

    // Extract constant reset state if every bit of `q_bits` has a known constant async/sync reset.
    let reset_init: Option<usize> = {
        let mut init = 0usize;
        let mut all_const = true;
        for (i, &qb) in q_bits.iter().enumerate() {
            let rst_bit = match nl.driver_of(qb) {
                Some(BitDriver::CellOut {
                    cell_id, bit_pos, ..
                }) => nl
                    .cell(cell_id)
                    .ff_info
                    .as_ref()
                    .and_then(|ff| ff.arst_values.get(bit_pos as usize).copied().flatten()),
                _ => None,
            };
            match rst_bit {
                Some(v) => {
                    if v {
                        init |= 1usize << i;
                    }
                }
                None => {
                    all_const = false;
                    break;
                }
            }
        }
        all_const.then_some(init)
    };

    let total_vars = n + extra_bits.len();
    let mut env: HashMap<BitId, bool> = HashMap::with_capacity(total_vars);
    let mut memo: HashMap<BitId, bool> = HashMap::new();
    let eval_step = |q_val: usize,
                     extra_mask: usize,
                     env: &mut HashMap<BitId, bool>,
                     memo: &mut HashMap<BitId, bool>|
     -> Option<usize> {
        env.clear();
        memo.clear();
        for (i, &qb) in q_bits.iter().enumerate() {
            env.insert(qb, ((q_val >> i) & 1) != 0);
        }
        for (j, &eb) in extra_bits.iter().enumerate() {
            env.insert(eb, ((extra_mask >> j) & 1) != 0);
        }
        let mut next_val = 0usize;
        for (i, &nb) in next_bits.iter().enumerate() {
            let enabled = match en_bits.and_then(|ens| ens.get(i).copied().flatten()) {
                Some((eb, active_high)) => eval_comb_bit(nl, eb, env, memo, 0)? == active_high,
                None => true,
            };
            let v = if enabled {
                eval_comb_bit(nl, nb, env, memo, 0)?
            } else {
                ((q_val >> i) & 1) != 0
            };
            if v {
                next_val |= 1usize << i;
            }
        }
        Some(next_val)
    };

    let extra_combos = 1usize << extra_bits.len();
    if let Some(init_val) = reset_init {
        // Sound reachable-state BFS from the hardware reset value: certifies non-power-of-2
        // Gray rings (e.g. 12-state symmetric 4-bit Gray code for DEPTH=6 FIFOs) whose
        // unreachable states hit `default: '0`, while still rejecting any reachable multi-bit jump.
        let mut visited: HashSet<usize> = HashSet::new();
        let mut queue: VecDeque<usize> = VecDeque::new();
        visited.insert(init_val);
        queue.push_back(init_val);
        while let Some(q_val) = queue.pop_front() {
            for em in 0..extra_combos {
                let Some(next_val) = eval_step(q_val, em, &mut env, &mut memo) else {
                    return false;
                };
                if (next_val ^ q_val).count_ones() > 1 {
                    return false;
                }
                if visited.insert(next_val) {
                    queue.push_back(next_val);
                }
            }
        }
        visited.len() >= 2
    } else {
        let mut any_change = false;
        for q_val in 0..(1usize << n) {
            for em in 0..extra_combos {
                let Some(next_val) = eval_step(q_val, em, &mut env, &mut memo) else {
                    return false;
                };
                if (next_val ^ q_val).count_ones() > 1 {
                    return false;
                }
                if next_val != q_val {
                    any_change = true;
                }
            }
        }
        any_change
    }
}

/// Recognize Yosys's exact indexed single-bit toggle pattern for `q[ptr] <= ~q[ptr]`:
/// `D = (Q & ~($shift(1, neg_idx))) | ($shift(~$shiftx(Q, idx), neg_idx))`
/// (with commutative `$or`/`$and` operands). By construction, `popcount(D ^ Q) <= 1` on every edge.
fn is_indexed_single_bit_toggle(nl: &Netlist, q_bits: &[BitId], d_bits: &[BitId]) -> bool {
    let n = q_bits.len();
    if n < 2 || d_bits.len() != n {
        return false;
    }
    let Some(BitDriver::CellOut {
        cell_id: root_cid, ..
    }) = nl.driver_of(peel_buf_only(nl, d_bits[0]))
    else {
        return false;
    };
    let root_cell = nl.cell(root_cid);
    // Pattern A (`yosys+slang`): `$bwmux(A=Q, B={N{~$bmux(Q, idx)}}, S=$demux('1', idx))`
    if root_cell.type_name == "$bwmux" {
        let mut d_pos: Vec<usize> = Vec::with_capacity(n);
        for &db in d_bits {
            match nl.driver_of(peel_buf_only(nl, db)) {
                Some(BitDriver::CellOut {
                    cell_id, bit_pos, ..
                }) if cell_id == root_cid => d_pos.push(bit_pos as usize),
                _ => return false,
            }
        }
        let (Some(a), Some(b), Some(s)) = (
            root_cell.input_bits("A"),
            root_cell.input_bits("B"),
            root_cell.input_bits("S"),
        ) else {
            return false;
        };
        if !d_pos
            .iter()
            .enumerate()
            .all(|(i, &p)| a.get(p).is_some_and(|&bit| peel_buf_only(nl, bit) == q_bits[i]))
        {
            return false;
        }
        // `S` must come from `$demux(A='1', S=idx)` on every bit in `d_pos`.
        let Some(BitDriver::CellOut {
            cell_id: dm_cid, ..
        }) = nl.driver_of(peel_buf_only(nl, *s.get(d_pos[0]).unwrap_or(&BitId::CONST_X)))
        else {
            return false;
        };
        let dm = nl.cell(dm_cid);
        if dm.type_name != "$demux" {
            return false;
        }
        if !d_pos.iter().all(|&p| {
            matches!(
                nl.driver_of(peel_buf_only(nl, *s.get(p).unwrap_or(&BitId::CONST_X))),
                Some(BitDriver::CellOut { cell_id, bit_pos, .. }) if cell_id == dm_cid && bit_pos as usize == p
            )
        }) {
            return false;
        }
        let (Some(dm_a), Some(dm_s)) = (dm.input_bits("A"), dm.input_bits("S")) else {
            return false;
        };
        if dm_a.len() != 1 || peel_buf_only(nl, dm_a[0]) != BitId::CONST_1 {
            return false;
        }
        // All `B[p]` must be the same inverted bit `$not($bmux(Q, idx))` with matching `idx`.
        let b0 = peel_buf_only(nl, *b.get(d_pos[0]).unwrap_or(&BitId::CONST_X));
        if !d_pos
            .iter()
            .all(|&p| b.get(p).is_some_and(|&bit| peel_buf_only(nl, bit) == b0))
        {
            return false;
        }
        let Some(BitDriver::CellOut {
            cell_id: inv_cid, ..
        }) = nl.driver_of(b0)
        else {
            return false;
        };
        let inv = nl.cell(inv_cid);
        if !matches!(inv.type_name.as_str(), "$not" | "$_NOT_" | "$logic_not") {
            return false;
        }
        let Some(inv_a) = inv.input_bits("A") else {
            return false;
        };
        if inv_a.len() != 1 {
            return false;
        }
        let Some(BitDriver::CellOut {
            cell_id: bm_cid, ..
        }) = nl.driver_of(peel_buf_only(nl, inv_a[0]))
        else {
            return false;
        };
        let bm = nl.cell(bm_cid);
        if !matches!(bm.type_name.as_str(), "$bmux" | "$shiftx") {
            return false;
        }
        let (Some(bm_a), Some(bm_s)) = (
            bm.input_bits("A"),
            bm.input_bits("S").or_else(|| bm.input_bits("B")),
        ) else {
            return false;
        };
        return bm_s.len() == dm_s.len()
            && bm_s
                .iter()
                .zip(dm_s.iter())
                .all(|(&x, &y)| peel_buf_only(nl, x) == peel_buf_only(nl, y))
            && d_pos
                .iter()
                .enumerate()
                .all(|(i, &p)| bm_a.get(p).is_some_and(|&bit| peel_buf_only(nl, bit) == q_bits[i]));
    }
    // Pattern B (`read_verilog`): `$or($and(Q, ~$shift(1, -idx)), $shift(~$shiftx(Q, idx), -idx))`
    let or_cid = root_cid;
    let or_cell = root_cell;
    if or_cell.kind != CellKind::Or {
        return false;
    }
    // All `d_bits` must come from distinct bit positions of the same `$or` cell.
    let mut d_pos: Vec<usize> = Vec::with_capacity(n);
    for &db in d_bits {
        match nl.driver_of(peel_buf_only(nl, db)) {
            Some(BitDriver::CellOut {
                cell_id, bit_pos, ..
            }) if cell_id == or_cid => d_pos.push(bit_pos as usize),
            _ => return false,
        }
    }
    let (Some(or_a), Some(or_b)) = (or_cell.input_bits("A"), or_cell.input_bits("B")) else {
        return false;
    };
    let check_order = |and_side: &[BitId], sh_side: &[BitId]| -> bool {
        if and_side.len() < n || sh_side.len() < n {
            return false;
        }
        // `and_side` must be `$and(Q, $not($shift('1', neg_idx)))` on every bit in `d_pos`.
        let Some(BitDriver::CellOut {
            cell_id: and_cid, ..
        }) = nl.driver_of(peel_buf_only(nl, and_side[d_pos[0]]))
        else {
            return false;
        };
        let and_cell = nl.cell(and_cid);
        if and_cell.kind != CellKind::And {
            return false;
        }
        if !d_pos.iter().all(|&p| {
            matches!(
                nl.driver_of(peel_buf_only(nl, and_side[p])),
                Some(BitDriver::CellOut { cell_id, bit_pos, .. }) if cell_id == and_cid && bit_pos as usize == p
            )
        }) {
            return false;
        }
        let (Some(aa), Some(ab)) = (and_cell.input_bits("A"), and_cell.input_bits("B")) else {
            return false;
        };
        let (q_side, not_mask_side) = if d_pos
            .iter()
            .enumerate()
            .all(|(i, &p)| aa.get(p).is_some_and(|&b| peel_buf_only(nl, b) == q_bits[i]))
        {
            (aa, ab)
        } else if d_pos
            .iter()
            .enumerate()
            .all(|(i, &p)| ab.get(p).is_some_and(|&b| peel_buf_only(nl, b) == q_bits[i]))
        {
            (ab, aa)
        } else {
            return false;
        };
        let _ = q_side;
        // `not_mask_side` must be `$not($shift('1', neg_idx))`
        let Some(BitDriver::CellOut {
            cell_id: not_cid, ..
        }) = nl.driver_of(peel_buf_only(nl, not_mask_side[d_pos[0]]))
        else {
            return false;
        };
        let not_cell = nl.cell(not_cid);
        if not_cell.kind != CellKind::Not {
            return false;
        }
        let Some(not_a) = not_cell.input_bits("A") else {
            return false;
        };
        let Some(BitDriver::CellOut {
            cell_id: msh_cid, ..
        }) = nl.driver_of(peel_buf_only(nl, *not_a.get(d_pos[0]).unwrap_or(&BitId::CONST_X)))
        else {
            return false;
        };
        let msh_cell = nl.cell(msh_cid);
        if !matches!(msh_cell.type_name.as_str(), "$shift" | "$shl") {
            return false;
        }
        let Some(msh_a) = msh_cell.input_bits("A") else {
            return false;
        };
        let is_one_const = !msh_a.is_empty()
            && peel_buf_only(nl, msh_a[0]) == BitId::CONST_1
            && msh_a[1..].iter().all(|&b| peel_buf_only(nl, b) == BitId::CONST_0);
        if !is_one_const {
            return false;
        }
        let Some(msh_b) = msh_cell.input_bits("B") else {
            return false;
        };

        // `sh_side` must be `$shift($not($shiftx(Q, idx)), neg_idx)` with matching shift index `B`.
        let Some(BitDriver::CellOut {
            cell_id: dsh_cid, ..
        }) = nl.driver_of(peel_buf_only(nl, sh_side[d_pos[0]]))
        else {
            return false;
        };
        let dsh_cell = nl.cell(dsh_cid);
        if !matches!(dsh_cell.type_name.as_str(), "$shift" | "$shl") {
            return false;
        }
        if !d_pos.iter().all(|&p| {
            matches!(
                nl.driver_of(peel_buf_only(nl, sh_side[p])),
                Some(BitDriver::CellOut { cell_id, bit_pos, .. }) if cell_id == dsh_cid && bit_pos as usize == p
            )
        }) {
            return false;
        }
        let (Some(dsh_a), Some(dsh_b)) = (dsh_cell.input_bits("A"), dsh_cell.input_bits("B"))
        else {
            return false;
        };
        if dsh_a.len() != 1 || dsh_b.len() != msh_b.len() {
            return false;
        }
        // Shift index `B` of bit-clear mask and toggled-bit insert must match bit-for-bit
        // (peeling `$neg` and Yosys `proc_mux` `CONST_X`-arm don't-care muxes).
        let peel_x_mux = |mut b: BitId| -> BitId {
            for _ in 0..4 {
                b = peel_buf_only(nl, b);
                if let Some(BitDriver::CellOut {
                    cell_id, bit_pos, ..
                }) = nl.driver_of(b)
                {
                    let c = nl.cell(cell_id);
                    if c.kind == CellKind::Mux {
                        let p = bit_pos as usize;
                        if let (Some(&ab), Some(&bb)) = (
                            c.input_bits("A").and_then(|v| v.get(p)),
                            c.input_bits("B").and_then(|v| v.get(p)),
                        ) {
                            let pa = peel_buf_only(nl, ab);
                            let pb = peel_buf_only(nl, bb);
                            if pa == BitId::CONST_X {
                                b = pb;
                                continue;
                            }
                            if pb == BitId::CONST_X {
                                b = pa;
                                continue;
                            }
                        }
                    }
                }
                break;
            }
            b
        };
        let idx_match = dsh_b
            .iter()
            .zip(msh_b.iter())
            .all(|(&x, &y)| peel_x_mux(x) == peel_x_mux(y))
            || {
                let d_neg = nl.driver_of(peel_buf_only(nl, dsh_b[0]));
                let m_neg = nl.driver_of(peel_buf_only(nl, msh_b[0]));
                match (d_neg, m_neg) {
                    (
                        Some(BitDriver::CellOut { cell_id: dc, .. }),
                        Some(BitDriver::CellOut { cell_id: mc, .. }),
                    ) if nl.cell(dc).type_name == "$neg" && nl.cell(mc).type_name == "$neg" => {
                        match (nl.cell(dc).input_bits("A"), nl.cell(mc).input_bits("A")) {
                            (Some(da), Some(ma)) => {
                                da.len() == ma.len()
                                    && da
                                        .iter()
                                        .zip(ma.iter())
                                        .all(|(&x, &y)| peel_x_mux(x) == peel_x_mux(y))
                            }
                            _ => false,
                        }
                    }
                    _ => false,
                }
            };
        if !idx_match {
            return false;
        }
        // `dsh_a[0]` must be `$not($shiftx(Q, ...))` (or `$logic_not($shiftx(Q, ...))`) reading `Q`.
        let Some(BitDriver::CellOut {
            cell_id: inv_cid, ..
        }) = nl.driver_of(peel_buf_only(nl, dsh_a[0]))
        else {
            return false;
        };
        let inv_cell = nl.cell(inv_cid);
        if !matches!(inv_cell.type_name.as_str(), "$not" | "$_NOT_" | "$logic_not") {
            return false;
        }
        let Some(inv_a) = inv_cell.input_bits("A") else {
            return false;
        };
        if inv_a.len() != 1 {
            return false;
        }
        let Some(BitDriver::CellOut {
            cell_id: shx_cid, ..
        }) = nl.driver_of(peel_buf_only(nl, inv_a[0]))
        else {
            return false;
        };
        let shx_cell = nl.cell(shx_cid);
        if shx_cell.type_name != "$shiftx" {
            return false;
        }
        let Some(shx_a) = shx_cell.input_bits("A") else {
            return false;
        };
        d_pos
            .iter()
            .enumerate()
            .all(|(i, &p)| shx_a.get(p).is_some_and(|&b| peel_buf_only(nl, b) == q_bits[i]))
    };
    check_order(or_a, or_b) || check_order(or_b, or_a)
}

/// Soundly certify a small (`2..=6`-bit) Gray register whose next-state is computed as a
/// combinational LUT / mux-chain over 1..=2 co-clocked small binary index/phase flops
/// (combined width `2..=6`, e.g. `ridx_q[3:0]` or `(slot_q[2:0], phase_q)`).
/// Runs exact reachable-state BFS over joint `(idx_val, q_val)` from hardware async reset
/// (honoring hardware `$adffe` enables on both `q` and index flops) and requires
/// `popcount(next_q ^ q_val) <= 1` on EVERY reachable transition (with `>= 2` Gray states).
fn is_indexed_gray_lut(nl: &Netlist, q_bits: &[BitId], d_bits: &[BitId]) -> bool {
    let n = q_bits.len();
    if !(2..=6).contains(&n) || d_bits.len() != n {
        return false;
    }
    // Extract constant reset state `q_init`, clock bit, and per-bit `$adffe` enables of `q_bits`.
    let mut q_init = 0usize;
    let mut q_clk: Option<BitId> = None;
    let mut q_cells: HashSet<CellId> = HashSet::new();
    let mut q_en_per_bit: Vec<Option<(BitId, bool)>> = Vec::with_capacity(n);
    for (i, &qb) in q_bits.iter().enumerate() {
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(qb)
        else {
            return false;
        };
        q_cells.insert(cell_id);
        let Some(ff) = nl.cell(cell_id).ff_info.as_ref() else {
            return false;
        };
        let Some(rv) = ff.arst_values.get(bit_pos as usize).copied().flatten() else {
            return false;
        };
        if rv {
            q_init |= 1usize << i;
        }
        let Some(raw_clk) = ff.clk_bit else {
            return false;
        };
        let clk = peel_buf_only(nl, raw_clk);
        match q_clk {
            None => q_clk = Some(clk),
            Some(prev) if prev == clk => {}
            Some(_) => return false,
        }
        q_en_per_bit.push(ff.en_bit.map(|eb| (peel_buf_only(nl, eb), ff.en_active_high)));
    }
    let Some(clk_bit) = q_clk else {
        return false;
    };

    // Walk `d_bits` backwards along the LUT mux/ROM/bitwise/comparator/adder datapath (skipping
    // unrelated 1-bit enable selects on `$mux.S` once inside the index counter) to find 1..=2
    // co-clocked index/phase flop cells (combined width `2..=6` with constant async reset).
    let mut seen_bits: HashSet<BitId> = HashSet::new();
    let mut seen_cells: HashSet<CellId> = HashSet::new();
    let mut stack: Vec<(BitId, usize, bool)> = d_bits.iter().map(|&b| (b, 0, false)).collect();
    let mut cand_flops: Vec<CellId> = Vec::new();
    let mut cand_flop_set: HashSet<CellId> = HashSet::new();
    while let Some((b, dep, in_idx)) = stack.pop() {
        let p = peel_buf_only(nl, b);
        if p.is_const() || dep > 24 || !seen_bits.insert(p) {
            continue;
        }
        if let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(p) {
            let c = nl.cell(cell_id);
            if c.kind.is_flop() {
                if !q_cells.contains(&cell_id) {
                    if let Some(ff) = c.ff_info.as_ref() {
                        if (1..=6).contains(&ff.q_bits.len())
                            && ff.clk_bit.is_some_and(|cb| peel_buf_only(nl, cb) == clk_bit)
                            && ff.arst_values.len() == ff.q_bits.len()
                            && ff.arst_values.iter().all(Option::is_some)
                            && cand_flop_set.insert(cell_id)
                        {
                            cand_flops.push(cell_id);
                        }
                    }
                }
                continue;
            }
            if comb_rom_info(c).is_some() {
                if seen_cells.insert(cell_id) && seen_cells.len() > 128 {
                    return false;
                }
                if let Some(addr) = c.input_bits("RD_ADDR") {
                    for &ib in addr {
                        stack.push((ib, dep + 1, true));
                    }
                }
            } else if !in_idx && matches!(c.kind, CellKind::Mux | CellKind::Pmux) {
                if seen_cells.insert(cell_id) && seen_cells.len() > 128 {
                    return false;
                }
                for (pin, ins) in &c.inputs {
                    if pin == "S" {
                        for &sb in ins {
                            // Descend `$eq`/`$ne` selectors (e.g. `slot == 5`) or direct/muxed phase bit.
                            if let Some(BitDriver::CellOut { cell_id: scid, .. }) =
                                nl.driver_of(peel_buf_only(nl, sb))
                            {
                                let sc = nl.cell(scid);
                                if matches!(sc.type_name.as_str(), "$eq" | "$eqx" | "$ne" | "$nex")
                                {
                                    for (_, sins) in &sc.inputs {
                                        for &ib in sins {
                                            stack.push((ib, dep + 1, true));
                                        }
                                    }
                                } else if sc.kind.is_flop()
                                    || (sc.kind == CellKind::Mux
                                        && sc.input_bits("S").is_some_and(|ss| {
                                            ss.iter().any(|&ssb| {
                                                matches!(
                                                    nl.driver_of(peel_buf_only(nl, ssb)),
                                                    Some(BitDriver::CellOut { cell_id: sscid, .. })
                                                        if matches!(
                                                            nl.cell(sscid).type_name.as_str(),
                                                            "$eq" | "$eqx" | "$ne" | "$nex"
                                                        )
                                                )
                                            })
                                        }))
                                {
                                    stack.push((sb, dep + 1, true));
                                }
                            }
                        }
                    } else {
                        for &ib in ins {
                            stack.push((ib, dep + 1, false));
                        }
                    }
                }
            } else if !in_idx
                && matches!(
                    c.type_name.as_str(),
                    "$not" | "$_NOT_" | "$xor" | "$_XOR_" | "$xnor" | "$_XNOR_" | "$buf" | "$_BUF_"
                )
            {
                if seen_cells.insert(cell_id) && seen_cells.len() > 128 {
                    return false;
                }
                for (_, ins) in &c.inputs {
                    for &ib in ins {
                        stack.push((ib, dep + 1, false));
                    }
                }
            } else if in_idx && c.kind.is_combinational() {
                if seen_cells.insert(cell_id) && seen_cells.len() > 128 {
                    return false;
                }
                for (pin, ins) in &c.inputs {
                    if matches!(c.kind, CellKind::Mux | CellKind::Pmux) && pin == "S" {
                        continue;
                    }
                    for &ib in ins {
                        stack.push((ib, dep + 1, true));
                    }
                }
            }
        }
    }
    if cand_flops.is_empty() || cand_flops.len() > 2 {
        return false;
    }
    let mut idx_q: Vec<BitId> = Vec::new();
    let mut idx_d: Vec<BitId> = Vec::new();
    let mut idx_en_per_bit: Vec<Option<(BitId, bool)>> = Vec::new();
    let mut idx_init = 0usize;
    for &cid in &cand_flops {
        let ff = nl.cell(cid).ff_info.as_ref().unwrap();
        let en = ff.en_bit.map(|eb| (peel_buf_only(nl, eb), ff.en_active_high));
        for (k, &qb) in ff.q_bits.iter().enumerate() {
            let bit_idx = idx_q.len();
            if bit_idx >= 6 {
                return false;
            }
            idx_q.push(peel_buf_only(nl, qb));
            idx_d.push(ff.d_bits[k]);
            idx_en_per_bit.push(en);
            if ff.arst_values[k].unwrap_or(false) {
                idx_init |= 1usize << bit_idx;
            }
        }
    }
    let idx_w = idx_q.len();
    if !(2..=6).contains(&idx_w) {
        return false;
    }
    let idx_q_set: HashSet<BitId> = idx_q.iter().copied().collect();
    let q_bit_set: HashSet<BitId> = q_bits.iter().map(|&b| peel_buf_only(nl, b)).collect();

    // Collect free external 1-bit variables (not depending on `idx_q`) across `d_bits` and `idx_d`.
    // Hardware `$adffe` enables are added directly as free 1-bit booleans (sound over-approximation:
    // avoids expanding `wr_full`/`rd_empty` cones that feed back from `q_bits` or crossbar logic).
    let mut extra_bits: Vec<BitId> = Vec::new();
    for &(eb, _) in q_en_per_bit.iter().chain(idx_en_per_bit.iter()).flatten() {
        if !idx_q_set.contains(&eb) && !extra_bits.contains(&eb) {
            extra_bits.push(eb);
            if extra_bits.len() > 2 {
                return false;
            }
        }
    }
    let mut rq_memo: HashMap<BitId, bool> = HashMap::new();
    fn reaches_idx(
        nl: &Netlist,
        bit: BitId,
        idx_set: &HashSet<BitId>,
        memo: &mut HashMap<BitId, bool>,
        dep: usize,
    ) -> bool {
        let p = peel_buf_only(nl, bit);
        if idx_set.contains(&p) {
            return true;
        }
        if p.is_const() || dep > 20 {
            return false;
        }
        if let Some(&v) = memo.get(&p) {
            return v;
        }
        memo.insert(p, false);
        let r = match nl.driver_of(p) {
            Some(BitDriver::CellOut { cell_id, .. }) => {
                let c = nl.cell(cell_id);
                if comb_rom_info(c).is_some() {
                    c.input_bits("RD_ADDR")
                        .is_some_and(|ins| ins.iter().any(|&ib| reaches_idx(nl, ib, idx_set, memo, dep + 1)))
                } else if c.kind.is_combinational() {
                    c.inputs
                        .iter()
                        .any(|(_, ins)| ins.iter().any(|&ib| reaches_idx(nl, ib, idx_set, memo, dep + 1)))
                } else {
                    false
                }
            }
            _ => false,
        };
        memo.insert(p, r);
        r
    }

    let mut vbits: HashSet<BitId> = HashSet::new();
    let mut vcells: HashSet<CellId> = HashSet::new();
    let mut st: Vec<(BitId, usize)> = d_bits
        .iter()
        .chain(idx_d.iter())
        .map(|&b| (b, 0))
        .collect();
    while let Some((b, dep)) = st.pop() {
        let p = peel_buf_only(nl, b);
        if p == BitId::CONST_0
            || p == BitId::CONST_1
            || idx_q_set.contains(&p)
            || q_bit_set.contains(&p)
        {
            continue;
        }
        if p.is_const() || dep > 24 {
            return false;
        }
        if !vbits.insert(p) {
            continue;
        }
        if !reaches_idx(nl, p, &idx_q_set, &mut rq_memo, 0) {
            if !extra_bits.contains(&p) {
                extra_bits.push(p);
                if extra_bits.len() > 2 {
                    return false;
                }
            }
            continue;
        }
        match nl.driver_of(p) {
            Some(BitDriver::CellOut { cell_id, .. }) => {
                let c = nl.cell(cell_id);
                if comb_rom_info(c).is_some() {
                    if vcells.insert(cell_id) && vcells.len() > 128 {
                        return false;
                    }
                    if let Some(addr) = c.input_bits("RD_ADDR") {
                        for &ib in addr {
                            st.push((ib, dep + 1));
                        }
                    }
                } else if c.kind.is_combinational() {
                    if vcells.insert(cell_id) && vcells.len() > 128 {
                        return false;
                    }
                    for (_, ins) in &c.inputs {
                        for &ib in ins {
                            st.push((ib, dep + 1));
                        }
                    }
                } else {
                    return false;
                }
            }
            _ => return false,
        }
    }

    fn eval_bit(
        nl: &Netlist,
        bit: BitId,
        env: &HashMap<BitId, bool>,
        memo: &mut HashMap<BitId, bool>,
        depth: usize,
    ) -> Option<bool> {
        let p = peel_buf_only(nl, bit);
        if p == BitId::CONST_0 {
            return Some(false);
        }
        if p == BitId::CONST_1 {
            return Some(true);
        }
        if p.is_const() || depth > 28 {
            return None;
        }
        if let Some(&v) = env.get(&p) {
            return Some(v);
        }
        if let Some(&v) = memo.get(&p) {
            return Some(v);
        }
        let BitDriver::CellOut {
            cell_id, bit_pos, ..
        } = nl.driver_of(p)?
        else {
            return None;
        };
        let c = nl.cell(cell_id);
        let pos = bit_pos as usize;
        let eval_at = |pin: &str, idx: usize, m: &mut HashMap<BitId, bool>| -> Option<bool> {
            let b = *c.input_bits(pin)?.get(idx)?;
            eval_bit(nl, b, env, m, depth + 1)
        };
        let eval_any = |pin: &str, m: &mut HashMap<BitId, bool>| -> Option<bool> {
            let bits = c.input_bits(pin)?;
            let mut any = false;
            for &b in bits {
                if eval_bit(nl, b, env, m, depth + 1)? {
                    any = true;
                }
            }
            Some(any)
        };
        let res = match c.type_name.as_str() {
            "$buf" | "$_BUF_" | "$pos" => eval_at("A", pos, memo)?,
            "$not" | "$_NOT_" => !eval_at("A", pos, memo)?,
            "$logic_not" => !eval_any("A", memo)?,
            "$and" | "$_AND_" => eval_at("A", pos, memo)? && eval_at("B", pos, memo)?,
            "$or" | "$_OR_" => eval_at("A", pos, memo)? || eval_at("B", pos, memo)?,
            "$xor" | "$_XOR_" => eval_at("A", pos, memo)? ^ eval_at("B", pos, memo)?,
            "$xnor" | "$_XNOR_" => eval_at("A", pos, memo)? == eval_at("B", pos, memo)?,
            "$logic_and" => eval_any("A", memo)? && eval_any("B", memo)?,
            "$logic_or" => eval_any("A", memo)? || eval_any("B", memo)?,
            "$reduce_or" | "$reduce_bool" => eval_any("A", memo)?,
            "$reduce_and" => {
                let mut all = true;
                for &b in c.input_bits("A")? {
                    if !eval_bit(nl, b, env, memo, depth + 1)? {
                        all = false;
                    }
                }
                all
            }
            "$mux" | "$_MUX_" => {
                if eval_at("S", 0, memo)? {
                    eval_at("B", pos, memo)?
                } else {
                    eval_at("A", pos, memo)?
                }
            }
            "$bwmux" => {
                if eval_at("S", pos, memo)? {
                    eval_at("B", pos, memo)?
                } else {
                    eval_at("A", pos, memo)?
                }
            }
            "$pmux" => {
                let s_bits = c.input_bits("S")?;
                let y_w = c.output_bits("Y")?.len().max(1);
                let mut chosen: Option<usize> = None;
                for (lane, &sb) in s_bits.iter().enumerate() {
                    if eval_bit(nl, sb, env, memo, depth + 1)? {
                        if chosen.is_some() {
                            return None;
                        }
                        chosen = Some(lane);
                    }
                }
                match chosen {
                    Some(lane) => eval_at("B", lane * y_w + pos, memo)?,
                    None => eval_at("A", pos, memo)?,
                }
            }
            "$eq" | "$eqx" | "$ne" | "$nex" => {
                let a = c.input_bits("A")?;
                let b = c.input_bits("B")?;
                let w = a.len().max(b.len());
                let mut eq = true;
                for i in 0..w {
                    let av = match a.get(i) {
                        Some(&bit) => eval_bit(nl, bit, env, memo, depth + 1)?,
                        None => false,
                    };
                    let bv = match b.get(i) {
                        Some(&bit) => eval_bit(nl, bit, env, memo, depth + 1)?,
                        None => false,
                    };
                    if av != bv {
                        eq = false;
                    }
                }
                if matches!(c.type_name.as_str(), "$ne" | "$nex") {
                    !eq
                } else {
                    eq
                }
            }
            "$add" => {
                let a = c.input_bits("A")?;
                let b = c.input_bits("B")?;
                let y_w = c.output_bits("Y")?.len();
                if y_w == 0 || y_w > 8 || pos >= y_w {
                    return None;
                }
                let (mut av, mut bv) = (0usize, 0usize);
                for (i, &bit) in a.iter().take(y_w).enumerate() {
                    if eval_bit(nl, bit, env, memo, depth + 1)? {
                        av |= 1usize << i;
                    }
                }
                for (i, &bit) in b.iter().take(y_w).enumerate() {
                    if eval_bit(nl, bit, env, memo, depth + 1)? {
                        bv |= 1usize << i;
                    }
                }
                ((av.wrapping_add(bv) >> pos) & 1) != 0
            }
            "$mem_v2" => {
                let (size, width, init) = comb_rom_info(c)?;
                if pos >= width {
                    return None;
                }
                let mut addr = 0usize;
                for (i, &ab) in c.input_bits("RD_ADDR")?.iter().enumerate() {
                    if eval_bit(nl, ab, env, memo, depth + 1)? {
                        addr |= 1usize << i;
                    }
                }
                if addr >= size {
                    return None;
                }
                let ch = init.as_bytes().get(init.len().checked_sub(1 + addr * width + pos)?)?;
                match *ch {
                    b'0' => false,
                    b'1' => true,
                    _ => return None,
                }
            }
            _ => return None,
        };
        memo.insert(p, res);
        Some(res)
    }

    // Joint reachable-state BFS over `(idx_val, q_val)` from hardware reset `(idx_init, q_init)`.
    let mut env: HashMap<BitId, bool> = HashMap::with_capacity(idx_w + extra_bits.len());
    let mut memo: HashMap<BitId, bool> = HashMap::new();
    let mut visited: HashSet<(usize, usize)> = HashSet::new();
    let mut seen_q: HashSet<usize> = HashSet::new();
    let mut queue: VecDeque<(usize, usize)> = VecDeque::new();
    visited.insert((idx_init, q_init));
    seen_q.insert(q_init);
    queue.push_back((idx_init, q_init));
    let extra_combos = 1usize << extra_bits.len();

    while let Some((iv, qv)) = queue.pop_front() {
        if visited.len() > 128 {
            return false;
        }
        for em in 0..extra_combos {
            env.clear();
            memo.clear();
            for (i, &ib) in idx_q.iter().enumerate() {
                env.insert(ib, ((iv >> i) & 1) != 0);
            }
            for (i, &qb) in q_bits.iter().enumerate() {
                env.insert(peel_buf_only(nl, qb), ((qv >> i) & 1) != 0);
            }
            for (j, &eb) in extra_bits.iter().enumerate() {
                env.insert(eb, ((em >> j) & 1) != 0);
            }
            let mut next_q = 0usize;
            for (i, &db) in d_bits.iter().enumerate() {
                let q_en = match q_en_per_bit[i] {
                    Some((eb, ah)) => {
                        let Some(v) = eval_bit(nl, eb, &env, &mut memo, 0) else {
                            return false;
                        };
                        v == ah
                    }
                    None => true,
                };
                let bit_val = if q_en {
                    let Some(b) = eval_bit(nl, db, &env, &mut memo, 0) else {
                        return false;
                    };
                    b
                } else {
                    ((qv >> i) & 1) != 0
                };
                if bit_val {
                    next_q |= 1usize << i;
                }
            }
            if (next_q ^ qv).count_ones() > 1 {
                return false;
            }
            let mut next_i = 0usize;
            for (i, &idb) in idx_d.iter().enumerate() {
                let i_en = match idx_en_per_bit[i] {
                    Some((eb, ah)) => {
                        let Some(v) = eval_bit(nl, eb, &env, &mut memo, 0) else {
                            return false;
                        };
                        v == ah
                    }
                    None => true,
                };
                let bit_val = if i_en {
                    let Some(b) = eval_bit(nl, idb, &env, &mut memo, 0) else {
                        return false;
                    };
                    b
                } else {
                    ((iv >> i) & 1) != 0
                };
                if bit_val {
                    next_i |= 1usize << i;
                }
            }
            seen_q.insert(next_q);
            if visited.insert((next_i, next_q)) {
                queue.push_back((next_i, next_q));
            }
        }
    }
    seen_q.len() >= 2
}

/// Detect direct Gray-space / per-bit self-toggle registers:
/// - `q[k] <= en[k] ? ~q[k] : q[k]` (every arm is `$not(q[k])`), or
/// - `q[k] <= q[k] ^ toggle_mask[k]` (every arm is `$xor(q[k], m[k])`, no `$add`).
/// Formal `OBL-GRAY` still proves `popcount(q ^ $past(q)) <= 1`.
fn is_self_toggle_arms(nl: &Netlist, q_bits: &[BitId], arms: &[BitId]) -> bool {
    let n = q_bits.len();
    if n < 2 || arms.len() != n {
        return false;
    }
    q_bits.iter().zip(arms.iter()).all(|(&q, &a)| {
        if is_inverted_of(nl, a, q) {
            return true;
        }
        let pa = peel_buf_only(nl, a);
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(pa)
        else {
            return false;
        };
        let c = nl.cell(cell_id);
        if c.kind != CellKind::Xor {
            return false;
        }
        let pos = bit_pos as usize;
        let Some(&ab) = c.input_bits("A").and_then(|v| v.get(pos)) else {
            return false;
        };
        let Some(&bb) = c.input_bits("B").and_then(|v| v.get(pos)) else {
            return false;
        };
        let pa_in = peel_buf_only(nl, ab);
        let pb_in = peel_buf_only(nl, bb);
        (pa_in == q && !pb_in.is_const()) || (pb_in == q && !pa_in.is_const())
    })
}

fn arms_match_gray_xor(nl: &Netlist, arms: &[BitId]) -> bool {
    let n = arms.len();
    if n < 2 {
        return false;
    }
    if let Some(BitDriver::CellOut {
        cell_id: first_xor, ..
    }) = nl.driver_of(arms[0])
    {
        let mut positions = BTreeSet::new();
        let same_xor = arms.iter().all(|&db| match nl.driver_of(db) {
            Some(BitDriver::CellOut {
                cell_id, bit_pos, ..
            }) if cell_id == first_xor => positions.insert(bit_pos),
            _ => false,
        });
        if same_xor && positions.len() == n && is_gray_shift_xor_cell(nl, first_xor, n) {
            return true;
        }
    }
    is_bit_blasted_gray_arms(nl, arms)
}

/// Determine whether a multi-bit synchronized source bus has Gray-code evidence, returning
/// `(structural_gray, attr_cdc_gray)` across `(b >> 1) ^ b`, Johnson counters, self-toggle Gray
/// registers, and (in benchmark mode, backed by formal `OBL-GRAY`) delayed shadow copies of Gray
/// registers.
fn detect_gray_code_hint(nl: &Netlist, src_bit_ids: &[u32], allow_shadow: bool) -> (bool, bool) {
    fn rec(nl: &Netlist, src_bit_ids: &[u32], depth: usize) -> (bool, bool) {
        let n = src_bit_ids.len();
        if n < 2 {
            return (false, false);
        }

        let mut attr_gray = false;
        let mut q_bits: Vec<BitId> = Vec::with_capacity(n);
        let mut raw_d_bits: Option<Vec<BitId>> = Some(Vec::with_capacity(n));
        let mut raw_en_bits: Option<Vec<Option<(BitId, bool)>>> = Some(Vec::with_capacity(n));
        let mut peeled_next_bits: Option<Vec<BitId>> = Some(Vec::with_capacity(n));
        let mut per_bit_views: Vec<Option<HoldMuxView>> = Vec::with_capacity(n);

        for &raw_b in src_bit_ids {
            let b = BitId(raw_b);
            if bit_has_attr_ci(nl, b, "cdc_gray") {
                attr_gray = true;
            }
            let peeled = peel_buf_only(nl, b);
            q_bits.push(peeled);
            match nl.driver_of(peeled) {
                Some(BitDriver::CellOut {
                    cell_id, bit_pos, ..
                }) => {
                    let cell = nl.cell(cell_id);
                    if cell_or_q_has_attr_ci(nl, cell_id, bit_pos as usize, "cdc_gray") {
                        attr_gray = true;
                    }
                    if cell.kind.is_flop() {
                        if let Some((d_bit, en_opt)) = cell.ff_info.as_ref().and_then(|ff| {
                            ff.d_bits
                                .get(bit_pos as usize)
                                .copied()
                                .map(|d| (d, ff.en_bit.map(|eb| (eb, ff.en_active_high))))
                        }) {
                            if let Some(ref mut v) = raw_d_bits {
                                v.push(d_bit);
                            }
                            if let Some(ref mut ev) = raw_en_bits {
                                ev.push(en_opt);
                            }
                        } else {
                            raw_d_bits = None;
                            raw_en_bits = None;
                        }
                        let view = peel_hold_mux(nl, cell_id, bit_pos as usize);
                        if view.data_bits.len() == 1 {
                            if let Some(ref mut v) = peeled_next_bits {
                                v.push(view.data_bits[0]);
                            }
                        } else {
                            peeled_next_bits = None;
                        }
                        per_bit_views.push(Some(view));
                    } else {
                        raw_d_bits = None;
                        raw_en_bits = None;
                        peeled_next_bits = None;
                        per_bit_views.push(None);
                    }
                }
                _ => {
                    raw_d_bits = None;
                    raw_en_bits = None;
                    peeled_next_bits = None;
                    per_bit_views.push(None);
                }
            }
        }

        // Direct combinational Gray next-state check (e.g. `gray_step()`, LUT/`case` Gray FSM):
        // check raw `ff.d_bits` with per-bit `EN ? D : Q` FIRST (handling Yosys `opt_dff`
        // sliced enables like `EN[1] = en & q[0]`), then raw `D` alone (shared wide enable),
        // then peeled `view.data_bits`.
        if let Some(ref d_bits) = raw_d_bits {
            if is_indexed_single_bit_toggle(nl, &q_bits, d_bits) {
                return (true, attr_gray);
            }
            if let Some(ref en_bits) = raw_en_bits {
                if is_combinational_gray_next_state(nl, &q_bits, d_bits, Some(en_bits)) {
                    return (true, attr_gray);
                }
            }
            if is_combinational_gray_next_state(nl, &q_bits, d_bits, None) {
                return (true, attr_gray);
            }
            if is_indexed_gray_lut(nl, &q_bits, d_bits) {
                return (true, attr_gray);
            }
        }
        if let Some(ref next_bits) = peeled_next_bits {
            if is_indexed_single_bit_toggle(nl, &q_bits, next_bits) {
                return (true, attr_gray);
            }
            if is_combinational_gray_next_state(nl, &q_bits, next_bits, None) {
                return (true, attr_gray);
            }
            if is_indexed_gray_lut(nl, &q_bits, next_bits) {
                return (true, attr_gray);
            }
        }

        let mut per_bit_arms: Vec<Vec<BitId>> = Vec::with_capacity(n);
        let mut bit_has_const_zero: Vec<bool> = Vec::with_capacity(n);
        for (idx, &peeled) in q_bits.iter().enumerate() {
            let mut bit_arms = Vec::new();
            let mut saw_zero = false;
            let ok = match per_bit_views[idx] {
                Some(ref view) => {
                    // `peel_hold_mux` peels top-level synchronous clear-to-0 muxes into
                    // `view.srst_bits`, so a non-empty `srst_bits` records a `CONST_0` clear arm.
                    if !view.srst_bits.is_empty() {
                        saw_zero = true;
                    }
                    !view.data_bits.is_empty()
                        && view.data_bits.iter().all(|&db| {
                            collect_gray_update_arms_ex(
                                nl,
                                db,
                                Some(peeled),
                                12,
                                &mut bit_arms,
                                &mut saw_zero,
                            )
                        })
                }
                None => collect_gray_update_arms_ex(
                    nl,
                    peeled,
                    None,
                    12,
                    &mut bit_arms,
                    &mut saw_zero,
                ),
            };
            if !ok || bit_arms.is_empty() {
                return (false, attr_gray);
            }
            per_bit_arms.push(bit_arms);
            bit_has_const_zero.push(saw_zero);
        }

        let max_arms = per_bit_arms.iter().map(Vec::len).max().unwrap_or(0);
        if max_arms == 0 || max_arms > 2 {
            return (false, attr_gray);
        }
        // Synchronous clear-to-{0, 1} arm (e.g. `gray_count <= {15'b0, event_bit}`):
        // exactly 1 bit has 2 arms (`[gray_arm, clear_bit]` in either order) while all other
        // `n-1` bits have only 1 primary Gray arm plus a `CONST_0` clear branch. Check whether
        // either arm of that single bit forms a valid Gray update with the other `n-1` bits.
        // Formal `OBL-GRAY` still verifies single-bit transitions on the full bus.
        if max_arms == 2 && n >= 3 {
            let multi_idxs: Vec<usize> = per_bit_arms
                .iter()
                .enumerate()
                .filter_map(|(i, v)| (v.len() == 2).then_some(i))
                .collect();
            if multi_idxs.len() == 1
                && per_bit_arms
                    .iter()
                    .zip(bit_has_const_zero.iter())
                    .all(|(v, &has_z)| v.len() == 2 || (v.len() == 1 && has_z))
            {
                let k = multi_idxs[0];
                let any_gray = (0..2).any(|cand| {
                    let slice: Vec<BitId> = per_bit_arms
                        .iter()
                        .enumerate()
                        .map(|(i, v)| if i == k { v[cand] } else { v[0] })
                        .collect();
                    arms_match_gray_xor(nl, &slice)
                        || is_johnson_counter_arms(nl, &q_bits, &slice)
                        || is_self_toggle_arms(nl, &q_bits, &slice)
                });
                if any_gray {
                    return (true, attr_gray);
                }
            }
        }
        let all_gray = (0..max_arms).all(|arm_idx| {
            let slice: Vec<BitId> = per_bit_arms
                .iter()
                .map(|v| v[arm_idx.min(v.len() - 1)])
                .collect();
            if arms_match_gray_xor(nl, &slice)
                || is_johnson_counter_arms(nl, &q_bits, &slice)
                || is_self_toggle_arms(nl, &q_bits, &slice)
            {
                return true;
            }
            // Delayed / shadow copy of a Gray-coded flop (e.g. `published_gray <= write_gray`).
            if depth > 0
                && slice.iter().zip(q_bits.iter()).all(|(&s, &q)| {
                    s != q
                        && matches!(
                            nl.driver_of(s),
                            Some(BitDriver::CellOut { cell_id, .. }) if nl.cell(cell_id).kind.is_flop()
                        )
                })
            {
                let next_ids: Vec<u32> = slice.iter().map(|b| b.0).collect();
                let (sub_gray, _) = rec(nl, &next_ids, depth - 1);
                return sub_gray;
            }
            false
        });
        (all_gray, attr_gray)
    }
    rec(nl, src_bit_ids, if allow_shadow { 2 } else { 0 })
}

/// Infer `(src_domain, dst_domain)` for a recognized CDC blackbox primitive from its clock pins.
fn infer_primitive_domains(
    nl: &Netlist,
    setup: &SetupResult,
    cell: &Cell,
) -> (Option<DomainId>, Option<DomainId>) {
    let dm = &setup.domain_map;
    let mut src_dom = None;
    let mut dst_dom = None;
    let mut fallback_clks = Vec::new();

    for (pin, bits) in &cell.inputs {
        let Some(&b) = bits.first() else {
            continue;
        };
        let dom = dm
            .bit_to_clock_domains
            .get(&peel_buf_only(nl, b))
            .and_then(|v| v.first().copied());
        let Some(d) = dom else {
            continue;
        };
        let lower = pin.to_ascii_lowercase();
        if lower.contains("src") || lower.contains("wr") {
            src_dom = Some(d);
        } else if lower.contains("dst") || lower.contains("dest") || lower.contains("rd") {
            dst_dom = Some(d);
        } else if lower.contains("clk") || lower == "c" {
            fallback_clks.push(d);
        }
    }

    if dst_dom.is_none() && fallback_clks.len() == 1 {
        dst_dom = Some(fallback_clks[0]);
    }
    if src_dom.is_none() {
        for (pin, bits) in &cell.inputs {
            let lower = pin.to_ascii_lowercase();
            if lower.contains("clk") || lower.contains("rst") {
                continue;
            }
            if let Some(&b) = bits.first() {
                if let Some((d, _, _, _)) = direct_source_domain(nl, setup, b) {
                    src_dom = Some(d);
                    break;
                }
            }
        }
    }
    (src_dom, dst_dom)
}

/// Forward-propagate interned `(src_domain, group_id, comb_only)` qualifiers from sync chain tails
/// through narrow control combinational logic (width <= 8), up to 2 pure pass-through pipeline FF
/// stages (preserving `comb_only = true` so `s3_a <= s2_a; s3_b <= s2_b; y <= s3_a & s3_b` cannot
/// hide `CDC-006` reconvergence), and at most 1 general local control FF hop (`comb_only = false`).
fn propagate_sync_qualifiers(
    nl: &Netlist,
    setup: &SetupResult,
    sync_tails: &HashMap<BitId, (DomainId, DomainId, String)>,
) -> (Vec<String>, BitSyncGroups) {
    let mut group_names: Vec<String> = Vec::new();
    let mut group_id_map: HashMap<String, u32> = HashMap::new();
    let mut bit_groups: Vec<Vec<(DomainId, u32, bool)>> = vec![Vec::new(); nl.num_bits];
    // Queue entries: `(bit, src_d, dst_d, gid, ff_hops, comb_only, pure_sync, pipe_hops)`
    // `pure_sync` stays `true` only along direct sync-tail -> buf/not -> pure pass-through FF
    // paths (never after multi-input combinational logic), so `s3_a <= s2_a; s3_b <= s2_b;
    // y <= s3_a & s3_b` is caught as `CDC-006` without duplicating already-reconverged flops.
    let mut queue: VecDeque<(BitId, DomainId, DomainId, u32, u8, bool, bool, u8)> = VecDeque::new();

    let insert_entry = |list: &mut Vec<(DomainId, u32, bool)>,
                        src_d: DomainId,
                        gid: u32,
                        comb_only: bool|
     -> bool {
        if let Some(existing) = list.iter_mut().find(|(s, g, _)| *s == src_d && *g == gid) {
            if comb_only && !existing.2 {
                existing.2 = true;
                return true;
            }
            return false;
        }
        list.push((src_d, gid, comb_only));
        true
    };

    let mut sorted_tails: Vec<_> = sync_tails.iter().collect();
    sorted_tails.sort_by_key(|(b, _)| b.0);
    for (&tail_bit, &(src_d, dst_d, ref gname)) in sorted_tails {
        let gid = *group_id_map.entry(gname.clone()).or_insert_with(|| {
            let id = group_names.len() as u32;
            group_names.push(gname.clone());
            id
        });
        if insert_entry(&mut bit_groups[tail_bit.index()], src_d, gid, true) {
            queue.push_back((tail_bit, src_d, dst_d, gid, 0, true, true, 0));
        }
    }

    while let Some((bit, src_d, dst_d, gid, ff_hops, comb_only, pure_sync, pipe_hops)) =
        queue.pop_front()
    {
        for sink in nl.sinks_of(bit) {
            let cell = nl.cell(sink.cell_id);
            if cell.kind.is_combinational() {
                let next_pure = pure_sync && matches!(cell.kind, CellKind::Buf | CellKind::Not);
                for (_, out_bits) in &cell.outputs {
                    // Qualifiers are control signals (<= 8 bits); do not flood wide data buses.
                    if out_bits.len() > 8 {
                        continue;
                    }
                    for &ob in out_bits {
                        if ob.is_const() {
                            continue;
                        }
                        if insert_entry(&mut bit_groups[ob.index()], src_d, gid, comb_only) {
                            queue.push_back((
                                ob, src_d, dst_d, gid, ff_hops, comb_only, next_pure, pipe_hops,
                            ));
                        }
                    }
                }
            } else if cell.kind.is_flop()
                && single_flop_domain(setup, sink.cell_id)
                    .map(|(d, _)| d == dst_d)
                    .unwrap_or(false)
            {
                if let Some(ref ff) = cell.ff_info {
                    // Check per-lane pure pass-through / inverted pipeline delay register (`s3 <= s2`):
                    // unenabled, no active sync reset, fed directly from a `pure_sync` sync-tail wire.
                    // Preserves `comb_only = true` for up to 2 pipeline hops so adding a local pipeline
                    // register cannot mask `CDC-006` reconvergence skew.
                    let unenabled_no_srst = ff.en_bit.is_none_or(|en| {
                        crate::setup::reset_tree::eval_const_bit(nl, en) == Some(ff.en_active_high)
                    }) && ff.sync_rst_bit.is_none_or(|sr| {
                        crate::setup::reset_tree::eval_const_bit(nl, sr)
                            == Some(!ff.sync_rst_active_high)
                    });
                    let mut handled_passthrough = false;
                    if comb_only && pure_sync && pipe_hops < 2 && unenabled_no_srst {
                        let w = ff.d_bits.len().min(ff.q_bits.len());
                        for pos in 0..w {
                            if peel_buf_only(nl, ff.d_bits[pos]) == bit {
                                let qb = ff.q_bits[pos];
                                if !qb.is_const()
                                    && insert_entry(&mut bit_groups[qb.index()], src_d, gid, true)
                                {
                                    queue.push_back((
                                        qb,
                                        src_d,
                                        dst_d,
                                        gid,
                                        ff_hops,
                                        true,
                                        true,
                                        pipe_hops + 1,
                                    ));
                                }
                                handled_passthrough = true;
                            }
                        }
                    }
                    if !handled_passthrough && ff_hops == 0 && ff.q_bits.len() <= 8 {
                        for &qb in &ff.q_bits {
                            if qb.is_const() {
                                continue;
                            }
                            if insert_entry(&mut bit_groups[qb.index()], src_d, gid, false) {
                                queue.push_back((
                                    qb, src_d, dst_d, gid, 1, false, false, pipe_hops,
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    (group_names, bit_groups)
}
