//! Reset Domain Crossing (RDC) analysis engine (`RDC-001..005`).
//!
//! Semantics (see `docs/ARCHITECTURE.md` §RDC):
//! * every asynchronous control pin (`ARST`/`ALOAD`/`SET`/`CLR`) is traced back through
//!   buffers, inverters and Yosys set/clear *priority* muxes (constant data inputs) to its
//!   control roots; any other combinational logic on the way is `RDC-003`;
//! * each root gets a **release domain**: a raw input port is the accepted top-level convention
//!   unless the same port also feeds a recognised reset synchronizer (then direct use bypasses it);
//!   a reset-synchronizer tail releases in its own clock; any other flop releases in its own clock
//!   when its own resets are released locally, otherwise it is unsynchronized;
//! * a consumer released from an asynchronous domain, by an unsynchronized producer, or by a
//!   bypassed raw reset is `RDC-002`; reset-synchronizer stages are exempt;
//! * `RDC-004`: declared polarity mismatch, or a reset-generator flop whose value during reset
//!   does not assert its consumer;
//! * `RDC-001`: within synchronous clocks, a data source whose reset-assertion set is not
//!   contained in the destination's (the source can reset while the destination keeps sampling).

use crate::ir::cone::{trace_backward_cone_with_tracker, ConeLimits, EndpointKind, VisitTracker};
use crate::ir::netlist::{BitDriver, BitId, CellId, CellKind, Netlist};
use crate::model::{ClockRelation, Finding, RunProfile, Severity};
use crate::setup::census::SetupResult;
use crate::setup::clock_tree::eval_static_bit;
use crate::setup::domain_map::{DomainId, DomainMap};
use crate::setup::reset_tree::{
    eval_const_bit, match_reset_sync_bypass, primary_async_reset_of_flop_bit, trace_buf_not,
    ResetSyncChain,
};
use crate::structural::sync_detect::{
    cell_or_q_has_attr_ci, single_flop_domain, strip_trailing_bit_index, StructuralOptions,
};
use std::collections::{BTreeSet, HashMap, HashSet};

/// One asynchronous control input of a flop bit.
#[derive(Debug, Clone, Copy)]
struct AsyncCtrl {
    pin: &'static str,
    net: BitId,
    active_high: bool,
}

fn async_controls(nl: &Netlist, cid: CellId, pos: usize) -> Vec<AsyncCtrl> {
    let Some(ref ff) = nl.cell(cid).ff_info else {
        return Vec::new();
    };
    let mut v = Vec::new();
    if let Some(b) = ff.async_rst_bit {
        if !b.is_const() {
            v.push(AsyncCtrl {
                pin: if ff.is_aload { "ALOAD" } else { "ARST" },
                net: b,
                active_high: ff.async_rst_active_high,
            });
        }
    }
    if let Some(&b) = ff.set_bits.get(pos) {
        if !b.is_const() {
            v.push(AsyncCtrl {
                pin: "SET",
                net: b,
                active_high: ff.set_active_high,
            });
        }
    }
    if let Some(&b) = ff.clr_bits.get(pos) {
        if !b.is_const() {
            v.push(AsyncCtrl {
                pin: "CLR",
                net: b,
                active_high: ff.clr_active_high,
            });
        }
    }
    v
}

/// Control roots of an async control net.
#[derive(Debug, Clone, Default)]
struct CtrlTrace {
    /// `(root bit, inversion parity)`; parity is `None` behind a priority mux.
    roots: Vec<(BitId, Option<bool>)>,
    /// Name of the first genuine combinational cell found on the control path.
    comb: Option<String>,
    /// Leaves of that combinational cone (ports / flop outputs), for assertion sets.
    comb_leaves: Vec<BitId>,
    /// True if combinational leaf collection exceeded its node budget.
    truncated: bool,
}

fn trace_ctrl(
    nl: &Netlist,
    dm: &DomainMap,
    chains: &[ResetSyncChain],
    net: BitId,
    max_hops: usize,
) -> CtrlTrace {
    let mut t = CtrlTrace::default();
    trace_ctrl_rec(nl, dm, chains, net, Some(false), 0, max_hops, &mut t);
    t
}

#[allow(clippy::too_many_arguments)]
fn trace_ctrl_rec(
    nl: &Netlist,
    dm: &DomainMap,
    chains: &[ResetSyncChain],
    net: BitId,
    parity: Option<bool>,
    depth: usize,
    max_hops: usize,
    t: &mut CtrlTrace,
) {
    let (b, inv, incomplete) = trace_buf_not(nl, net, max_hops);
    if incomplete {
        t.truncated = true;
        return;
    }
    let parity = parity.map(|p| p ^ inv);
    if b.is_const() {
        return;
    }
    let Some(BitDriver::CellOut {
        cell_id, bit_pos, ..
    }) = nl.driver_of(b)
    else {
        t.roots.push((b, parity));
        return;
    };
    let cell = nl.cell(cell_id);
    if !cell.kind.is_combinational() {
        t.roots.push((b, parity));
        return;
    }
    if matches!(cell.kind, CellKind::Buf | CellKind::Not) {
        t.truncated = true;
        return;
    }
    let mux_cap = max_hops.min(32);
    if cell.kind == CellKind::Mux {
        if depth >= mux_cap {
            t.truncated = true;
            return;
        }
        let a = cell
            .input_bits("A")
            .and_then(|v| v.get(bit_pos as usize))
            .copied();
        let bb = cell
            .input_bits("B")
            .and_then(|v| v.get(bit_pos as usize))
            .copied();
        let s = cell.input_bits("S").and_then(|v| v.first()).copied();
        if let (Some(a), Some(bb), Some(s)) = (a, bb, s) {
            // Static `set_case_analysis` reset mux: follow only the selected branch transparently.
            if let Some(pinned) = eval_static_bit(nl, dm, s, 8) {
                trace_ctrl_rec(
                    nl,
                    dm,
                    chains,
                    if pinned { bb } else { a },
                    parity,
                    depth + 1,
                    max_hops,
                    t,
                );
                return;
            }
            // Yosys set/clear priority encoding: `$mux` trees whose data inputs are constants.
            let ca = eval_const_bit(nl, a);
            let cb = eval_const_bit(nl, bb);
            match (ca, cb) {
                (Some(true), Some(false)) => {
                    trace_ctrl_rec(
                        nl,
                        dm,
                        chains,
                        s,
                        parity.map(|p| !p),
                        depth + 1,
                        max_hops,
                        t,
                    );
                    return;
                }
                (Some(false), Some(true)) => {
                    trace_ctrl_rec(nl, dm, chains, s, parity, depth + 1, max_hops, t);
                    return;
                }
                (Some(false), None)
                    if parity == Some(false)
                        && is_priority_tree(nl, bb, depth + 1, mux_cap, max_hops) =>
                {
                    trace_ctrl_rec(nl, dm, chains, bb, parity, depth + 1, max_hops, t);
                    return;
                }
                (None, Some(false))
                    if parity == Some(false)
                        && is_priority_tree(nl, a, depth + 1, mux_cap, max_hops) =>
                {
                    trace_ctrl_rec(nl, dm, chains, a, parity, depth + 1, max_hops, t);
                    return;
                }
                _ if is_priority_tree(nl, a, depth + 1, mux_cap, max_hops)
                    && is_priority_tree(nl, bb, depth + 1, mux_cap, max_hops) =>
                {
                    trace_ctrl_rec(nl, dm, chains, s, None, depth + 1, max_hops, t);
                    for x in [a, bb] {
                        let (px, _, x_inc) = trace_buf_not(nl, x, max_hops);
                        if x_inc {
                            t.truncated = true;
                        } else if !px.is_const() {
                            trace_ctrl_rec(nl, dm, chains, x, None, depth + 1, max_hops, t);
                        }
                    }
                    return;
                }
                _ => {}
            }
        }
    }
    // Glitch-free async-assert / sync-deassert bypass gate (`rst_n & rst_sync_q`,
    // `(rst0_n & rst1_n) & rst_sync_q`, or active-high `rst | rst_sync_q`) where raw reset
    // ports bypass a single stage >= 2 of a valid reset synchronizer driven by a superset of
    // those exact raw reset ports with assertion-OR polarity.
    if let Some((chain_q, bypass_inv)) = match_reset_sync_bypass(nl, dm, chains, b, max_hops) {
        t.roots.push((chain_q, parity.map(|p| p ^ bypass_inv)));
        return;
    }
    if t.comb.is_none() {
        t.comb = Some(cell.name.clone());
    }
    collect_comb_leaves(nl, b, &mut t.comb_leaves, &mut t.truncated);
}

fn is_priority_tree(
    nl: &Netlist,
    bit: BitId,
    depth: usize,
    mux_cap: usize,
    max_hops: usize,
) -> bool {
    let (b, _, incomplete) = trace_buf_not(nl, bit, max_hops);
    if incomplete {
        return false;
    }
    if b.is_const() {
        return true;
    }
    if depth > mux_cap {
        return false;
    }
    let Some(BitDriver::CellOut {
        cell_id, bit_pos, ..
    }) = nl.driver_of(b)
    else {
        return false;
    };
    let cell = nl.cell(cell_id);
    if cell.kind != CellKind::Mux {
        return false;
    }
    let a = cell
        .input_bits("A")
        .and_then(|v| v.get(bit_pos as usize))
        .copied();
    let bb = cell
        .input_bits("B")
        .and_then(|v| v.get(bit_pos as usize))
        .copied();
    match (a, bb) {
        (Some(a), Some(bb)) => {
            is_priority_tree(nl, a, depth + 1, mux_cap, max_hops)
                && is_priority_tree(nl, bb, depth + 1, mux_cap, max_hops)
        }
        _ => false,
    }
}

fn collect_comb_leaves(nl: &Netlist, start: BitId, out: &mut Vec<BitId>, truncated: &mut bool) {
    let mut stack = vec![start];
    let mut seen: HashSet<BitId> = HashSet::new();
    while let Some(b) = stack.pop() {
        if b.is_const() || !seen.insert(b) {
            continue;
        }
        if seen.len() > 256 {
            *truncated = true;
            continue;
        }
        match nl.driver_of(b) {
            Some(BitDriver::CellOut { cell_id, .. })
                if nl.cell(cell_id).kind.is_combinational() =>
            {
                for (_, ins) in &nl.cell(cell_id).inputs {
                    stack.extend(ins.iter().copied());
                }
            }
            Some(_) => {
                if !out.contains(&b) {
                    out.push(b);
                }
            }
            None => {}
        }
    }
}

/// Release classification of a control root.
#[derive(Debug, Clone, PartialEq)]
enum Release {
    Port(BitId),
    Synced(DomainId),
    /// Producer flop whose own reset release is foreign to its clock.
    Unsynced(String),
    Unknown,
}

struct RdcCtx<'a> {
    nl: &'a Netlist,
    setup: &'a SetupResult,
    allow_intent_attrs: bool,
    max_cone_depth: usize,
    truncated_cones: usize,
    chain_stage_bits: HashSet<(CellId, u32)>,
    chain_stage_pins: HashSet<(CellId, u32, &'static str)>,
    chain_stage_roots: HashMap<(CellId, u32), BitId>,
    chain_tail_dom: HashMap<BitId, DomainId>,
    /// Raw reset ports that feed a recognised reset synchronizer -> domains of those chains.
    bypass_ports: HashMap<BitId, BTreeSet<DomainId>>,
    release_memo: HashMap<BitId, Release>,
    in_progress: HashSet<BitId>,
    assert_memo: HashMap<BitId, (BTreeSet<BitId>, usize)>,
}

fn flop_bit_of(nl: &Netlist, bit: BitId) -> Option<(CellId, usize)> {
    match nl.driver_of(bit)? {
        BitDriver::CellOut {
            cell_id, bit_pos, ..
        } if nl.cell(cell_id).kind.is_flop() => Some((cell_id, bit_pos as usize)),
        _ => None,
    }
}

impl<'a> RdcCtx<'a> {
    fn new(
        nl: &'a Netlist,
        setup: &'a SetupResult,
        profile: RunProfile,
        max_cone_depth: usize,
    ) -> Self {
        let mut ctx = Self {
            nl,
            setup,
            allow_intent_attrs: profile != RunProfile::Benchmark,
            max_cone_depth,
            truncated_cones: 0,
            chain_stage_bits: HashSet::new(),
            chain_stage_pins: HashSet::new(),
            chain_stage_roots: HashMap::new(),
            chain_tail_dom: HashMap::new(),
            bypass_ports: HashMap::new(),
            release_memo: HashMap::new(),
            in_progress: HashSet::new(),
            assert_memo: HashMap::new(),
        };
        // Collect all root bits that actually drive at least one flop's async reset/set/clear pin.
        // A 2-FF `d = 1'b1` chain whose output only feeds data/handshake logic (never an ARST pin)
        // is a reset-release status flag, not a reset synchronizer, and must not trigger RDC-002 bypass.
        let mut arst_driven_roots: HashSet<BitId> = HashSet::new();
        for &cid in &nl.flop_cells {
            let Some(ref ff) = nl.cell(cid).ff_info else {
                continue;
            };
            let bits = ff.d_bits.len().min(ff.q_bits.len()).max(1);
            for pos in 0..bits {
                for c in async_controls(nl, cid, pos) {
                    let t = trace_ctrl(
                        nl,
                        &setup.domain_map,
                        &setup.reset_tree.reset_sync_chains,
                        c.net,
                        max_cone_depth,
                    );
                    for (r, _) in t.roots {
                        arst_driven_roots.insert(r);
                    }
                }
            }
        }

        for chain in &setup.reset_tree.reset_sync_chains {
            if chain.deassert_stuck {
                continue;
            }
            ctx.chain_stage_bits
                .extend(chain.stage_bits.iter().copied());
            for (&(scid, spos), &spin) in chain.stage_bits.iter().zip(&chain.stage_pins) {
                ctx.chain_stage_pins.insert((scid, spos, spin));
                ctx.chain_stage_roots
                    .insert((scid, spos), chain.raw_reset_bit);
            }
            let tail_dom = chain
                .stages
                .last()
                .and_then(|&cid| single_flop_domain(setup, cid).map(|(d, _)| d));
            let mut drives_async_ctrl = arst_driven_roots.contains(&chain.output_bit);
            if let Some(d) = tail_dom {
                for &(scid, spos) in chain.stage_bits.iter().skip(1) {
                    if let Some(q) = nl
                        .cell(scid)
                        .ff_info
                        .as_ref()
                        .and_then(|f| f.q_bits.get(spos as usize))
                        .copied()
                    {
                        if arst_driven_roots.contains(&q) {
                            drives_async_ctrl = true;
                        }
                        ctx.chain_tail_dom.insert(q, d);
                    }
                }
                ctx.chain_tail_dom.insert(chain.output_bit, d);
            }
            let port_sync_released_for_dom = tail_dom.is_some_and(|d| {
                setup
                    .domain_map
                    .declared_resets
                    .get(&chain.raw_reset_bit)
                    .is_some_and(|decl| decl.sync_release && decl.expected_domain == Some(d))
            });
            if drives_async_ctrl
                && !port_sync_released_for_dom
                && matches!(
                    nl.driver_of(chain.raw_reset_bit),
                    Some(BitDriver::Port { .. })
                )
            {
                let e = ctx.bypass_ports.entry(chain.raw_reset_bit).or_default();
                if let Some(d) = tail_dom {
                    e.insert(d);
                }
            }
        }
        ctx
    }

    fn release(&mut self, root: BitId) -> Release {
        if let Some(r) = self.release_memo.get(&root) {
            return r.clone();
        }
        if !self.in_progress.insert(root) {
            return Release::Unknown;
        }
        let r = self.compute_release(root);
        self.in_progress.remove(&root);
        self.release_memo.insert(root, r.clone());
        r
    }

    fn compute_release(&mut self, root: BitId) -> Release {
        let nl = self.nl;
        match nl.driver_of(root) {
            Some(BitDriver::Port { .. }) => return Release::Port(root),
            None => return Release::Unknown,
            _ => {}
        }
        let Some((pcid, ppos)) = flop_bit_of(nl, root) else {
            return Release::Unknown;
        };
        let Some((pdom, _)) = single_flop_domain(self.setup, pcid) else {
            return Release::Unknown;
        };
        if let Some(&d) = self.chain_tail_dom.get(&root) {
            return Release::Synced(d);
        }
        let dm = &self.setup.domain_map;
        for c in async_controls(nl, pcid, ppos) {
            let t = trace_ctrl(
                nl,
                dm,
                &self.setup.reset_tree.reset_sync_chains,
                c.net,
                self.max_cone_depth,
            );
            if t.truncated {
                self.truncated_cones += 1;
                return Release::Unknown;
            }
            for (r, _) in t.roots {
                if r == root {
                    continue;
                }
                match self.release(r) {
                    Release::Port(p)
                        if self
                            .bypass_ports
                            .get(&p)
                            .map(|ds| ds.contains(&pdom))
                            .unwrap_or(false) =>
                    {
                        return Release::Unsynced(format!(
                            "its own reset `{}` bypasses a reset synchronizer",
                            nl.bit_label(p)
                        ));
                    }
                    Release::Synced(d) if dm.relation(d, pdom) == ClockRelation::Asynchronous => {
                        return Release::Unsynced(format!(
                            "its own reset is released in asynchronous domain `{}`",
                            dm.domain_name(d)
                        ));
                    }
                    Release::Unsynced(why) => return Release::Unsynced(why),
                    _ => {}
                }
            }
        }
        Release::Synced(pdom)
    }

    /// Set of reset roots whose assertion asynchronously changes flop bit `q`, plus whether the
    /// traversal hit a depth or combinational-cone budget (`truncated`).
    fn assert_set(&mut self, q: BitId) -> (BTreeSet<BitId>, bool) {
        let mut visiting = HashSet::new();
        let ((set, trunc, _), _) = self.assert_set_rec(q, 0, &mut visiting);
        (set, trunc)
    }

    fn assert_set_rec(
        &mut self,
        q: BitId,
        depth: usize,
        visiting: &mut HashSet<BitId>,
    ) -> ((BTreeSet<BitId>, bool, usize), bool) {
        if depth > 8 {
            return ((BTreeSet::new(), true, 0), false);
        }
        if let Some((s, hops)) = self.assert_memo.get(&q) {
            if depth + *hops <= 8 {
                return ((s.clone(), false, *hops), false);
            }
        }
        if !visiting.insert(q) {
            return ((BTreeSet::new(), false, 0), true);
        }
        let mut set = BTreeSet::new();
        let mut truncated = false;
        let mut max_hops = 0usize;
        let mut hit_cycle = false;
        let nl = self.nl;
        if let Some((cid, pos)) = flop_bit_of(nl, q) {
            for c in async_controls(nl, cid, pos) {
                let t = trace_ctrl(
                    nl,
                    &self.setup.domain_map,
                    &self.setup.reset_tree.reset_sync_chains,
                    c.net,
                    self.max_cone_depth,
                );
                truncated |= t.truncated;
                let mut roots: Vec<BitId> = t.roots.iter().map(|r| r.0).collect();
                roots.extend(t.comb_leaves.iter().copied());
                for r in roots {
                    if r == q {
                        continue;
                    }
                    set.insert(r);
                    if flop_bit_of(nl, r).is_some() {
                        let ((sub, sub_trunc, sub_hops), sub_cycle) =
                            self.assert_set_rec(r, depth + 1, visiting);
                        set.extend(sub);
                        truncated |= sub_trunc;
                        max_hops = max_hops.max(1 + sub_hops);
                        hit_cycle |= sub_cycle;
                    }
                }
            }
        }
        visiting.remove(&q);
        if !truncated && !hit_cycle {
            self.assert_memo.insert(q, (set.clone(), max_hops));
        }
        ((set, truncated, max_hops), hit_cycle)
    }

    /// Is the producer flop bit a dedicated reset generator (its reset value is meant to assert
    /// consumers)?
    fn is_reset_generator(&self, cid: CellId, pos: usize) -> bool {
        let nl = self.nl;
        if self.chain_stage_bits.contains(&(cid, pos as u32))
            || (self.allow_intent_attrs
                && (cell_or_q_has_attr_ci(nl, cid, pos, "reset_sync")
                    || cell_or_q_has_attr_ci(nl, cid, pos, "rst_sync")))
        {
            return true;
        }
        let Some(ref ff) = nl.cell(cid).ff_info else {
            return false;
        };
        let Some(&raw_d) = ff.d_bits.get(pos) else {
            return false;
        };
        let (d, _, d_inc) = trace_buf_not(nl, raw_d, self.max_cone_depth);
        if d_inc {
            return false;
        }
        if d.is_const() {
            return true;
        }
        // D shifts the producer's own reset (`rst_q <= rst_n` style)
        if let Some(arst) = ff.async_rst_bit {
            let (arst_root, _, arst_inc) = trace_buf_not(nl, arst, self.max_cone_depth);
            if arst_inc {
                return false;
            }
            if arst_root == d {
                return true;
            }
            if let Some((pc, pp)) = flop_bit_of(nl, d) {
                if let Some(ref pff) = nl.cell(pc).ff_info {
                    let pd = pff
                        .d_bits
                        .get(pp)
                        .map(|&x| trace_buf_not(nl, x, self.max_cone_depth))
                        .filter(|&(_, _, inc)| !inc)
                        .map(|(b, _, _)| b);
                    let parst = pff
                        .async_rst_bit
                        .map(|a| trace_buf_not(nl, a, self.max_cone_depth))
                        .filter(|&(_, _, inc)| !inc)
                        .map(|(b, _, _)| b);
                    if parst == Some(arst_root)
                        && (pd == Some(arst_root) || pd.is_some_and(|x| x.is_const()))
                    {
                        return true;
                    }
                }
            }
        }
        false
    }
}

/// Evaluate `RDC-001..005` across all flops, returning `(findings, truncated_cones)`.
pub fn evaluate_rdc_rules(
    nl: &Netlist,
    setup: &SetupResult,
    opts: &StructuralOptions,
) -> (Vec<Finding>, usize) {
    let dm = &setup.domain_map;
    let mut ctx = RdcCtx::new(nl, setup, opts.profile, opts.max_cone_depth);
    let mut findings = Vec::new();
    let mut truncated_cones = 0usize;
    let mut seen = HashSet::new();
    let mut tracker = VisitTracker::new(nl.num_bits);
    // (raw port, clock) -> consumer bits using a port that is synchronized only in other clocks
    #[allow(clippy::type_complexity)]
    let mut unsynced_groups: std::collections::BTreeMap<
        (BitId, DomainId),
        Vec<(CellId, usize, &'static str, Option<String>)>,
    > = std::collections::BTreeMap::new();
    let mut push = |f: Finding, findings: &mut Vec<Finding>| {
        if seen.insert(f.fingerprint()) {
            findings.push(f);
        }
    };

    // RDC-005: reset synchronizer head loads the asserted reset value (chain stuck in reset)
    for chain in &setup.reset_tree.reset_sync_chains {
        if !chain.deassert_stuck {
            continue;
        }
        let tail_cid = chain.stages.last().copied();
        let dom_name = tail_cid
            .and_then(|c| single_flop_domain(setup, c))
            .map(|(d, _)| dm.domain_name(d).to_string());
        let src_loc = tail_cid.and_then(|c| nl.cell(c).src.clone());
        let sink = strip_trailing_bit_index(&nl.bit_label(chain.output_bit)).to_string();
        push(
            Finding::rdc(
                Severity::Error,
                "RDC-005",
                None,
                dom_name,
                Some(chain.raw_reset_source.clone()),
                sink.clone(),
                format!(
                    "reset synchronizer `{sink}` (reset `{}`) shifts its asserted reset value on deassertion (output permanently stuck in reset)",
                    chain.raw_reset_source
                ),
                src_loc,
            ),
            &mut findings,
        );
    }

    type RdcSeedTrace = (bool, Vec<(CellId, DomainId, BitId)>);
    let mut dom_untimed_roots: HashMap<DomainId, BTreeSet<BitId>> = HashMap::new();
    let mut rdc_seed_cache: HashMap<BitId, RdcSeedTrace> = HashMap::new();
    for &cid in &nl.flop_cells {
        let Some(ref ff) = nl.cell(cid).ff_info else {
            continue;
        };
        let Some((d, _)) = single_flop_domain(setup, cid) else {
            continue;
        };
        for &qb in &ff.q_bits {
            let (roots, trunc) = ctx.assert_set(qb);
            if trunc {
                truncated_cones += 1;
            }
            for r in roots {
                if !assertion_is_timed(nl, setup, r, d) {
                    dom_untimed_roots.entry(d).or_default().insert(r);
                }
            }
        }
    }

    for &cid in &nl.flop_cells {
        let cell = nl.cell(cid);
        let Some(ref ff) = cell.ff_info else {
            continue;
        };
        let disp = nl.flop_display_name(cid);
        let dst_base = strip_trailing_bit_index(&disp).to_string();
        let dst_dom = single_flop_domain(setup, cid).map(|(d, _)| d);
        let dst_dom_name = dst_dom.map(|d| dm.domain_name(d).to_string());
        let per_bit = !ff.set_bits.is_empty() || !ff.clr_bits.is_empty();
        let ctrl_positions = if per_bit { ff.q_bits.len().max(1) } else { 1 };

        for pos in 0..ctrl_positions {
            let ctrls = async_controls(nl, cid, pos);
            if ctrls.is_empty() {
                continue;
            }
            let chain_root = ctx.chain_stage_roots.get(&(cid, pos as u32)).copied();
            for c in ctrls {
                if ctx.chain_stage_pins.contains(&(cid, pos as u32, c.pin)) {
                    continue;
                }
                let t = trace_ctrl(
                    nl,
                    dm,
                    &setup.reset_tree.reset_sync_chains,
                    c.net,
                    opts.max_cone_depth,
                );
                if t.truncated {
                    truncated_cones += 1;
                }
                if let Some(ref comb) = t.comb {
                    push(
                        Finding::rdc(
                            Severity::Error,
                            "RDC-003",
                            None,
                            dst_dom_name.clone(),
                            Some(comb.clone()),
                            dst_base.clone(),
                            format!(
                                "combinational logic (`{comb}`) drives asynchronous {} pin of `{disp}` without a local reset synchronizer (reset glitch hazard)",
                                c.pin
                            ),
                            cell.src.clone(),
                        ),
                        &mut findings,
                    );
                    continue;
                }
                for &(root, parity) in &t.roots {
                    if chain_root == Some(root) {
                        continue;
                    }
                    let root_name = nl.bit_label(root);
                    let rel = ctx.release(root);
                    match rel {
                        Release::Port(p) => {
                            if let Some(decl) = dm.declared_resets.get(&p) {
                                if let Some(inv) = parity {
                                    let eff_low = (!c.active_high) ^ inv;
                                    if c.pin != "SET" && eff_low != decl.active_low {
                                        push(
                                            Finding::rdc(
                                                Severity::Error,
                                                "RDC-004",
                                                None,
                                                dst_dom_name.clone(),
                                                Some(decl.name.clone()),
                                                dst_base.clone(),
                                                format!(
                                                    "reset polarity mismatch on `{disp}`: `{}` declared {}, but FF triggers {}",
                                                    decl.name,
                                                    if decl.active_low { "active-low" } else { "active-high" },
                                                    if eff_low { "active-low" } else { "active-high" }
                                                ),
                                                cell.src.clone(),
                                            ),
                                            &mut findings,
                                        );
                                    }
                                }
                                if let (Some(rd), Some(fd)) = (decl.expected_domain, dst_dom) {
                                    if !decl.sync_release
                                        && dm.relation(rd, fd) == ClockRelation::Asynchronous
                                    {
                                        push(
                                            Finding::rdc(
                                                Severity::Error,
                                                "RDC-002",
                                                Some(dm.domain_name(rd).to_string()),
                                                dst_dom_name.clone(),
                                                Some(decl.name.clone()),
                                                dst_base.clone(),
                                                format!(
                                                    "async reset `{}` (domain `{}`) drives FF `{disp}` in asynchronous domain `{}` without a reset synchronizer",
                                                    decl.name,
                                                    dm.domain_name(rd),
                                                    dm.domain_name(fd)
                                                ),
                                                cell.src.clone(),
                                            ),
                                            &mut findings,
                                        );
                                    }
                                }
                            }
                            if let Some(sync_doms) = ctx.bypass_ports.get(&p) {
                                let same_dom =
                                    dst_dom.map(|d| sync_doms.contains(&d)).unwrap_or(false);
                                if same_dom {
                                    push(
                                        Finding::rdc(
                                            Severity::Error,
                                            "RDC-002",
                                            None,
                                            dst_dom_name.clone(),
                                            Some(root_name.clone()),
                                            dst_base.clone(),
                                            format!(
                                                "raw reset `{root_name}` drives {} of `{disp}` directly, bypassing the reset synchronizer that exists for this clock",
                                                c.pin
                                            ),
                                            cell.src.clone(),
                                        ),
                                        &mut findings,
                                    );
                                } else if let Some(d) = dst_dom {
                                    let native_sync_released = dm
                                        .declared_resets
                                        .get(&p)
                                        .is_some_and(|decl| {
                                            decl.sync_release && decl.expected_domain == Some(d)
                                        });
                                    if !native_sync_released {
                                        unsynced_groups
                                            .entry((p, d))
                                            .or_default()
                                            .push((cid, pos, c.pin, cell.src.clone()));
                                    }
                                }
                            }
                        }
                        Release::Synced(d) => {
                            if let Some(fd) = dst_dom {
                                if dm.relation(d, fd) == ClockRelation::Asynchronous {
                                    push(
                                        Finding::rdc(
                                            Severity::Error,
                                            "RDC-002",
                                            Some(dm.domain_name(d).to_string()),
                                            dst_dom_name.clone(),
                                            Some(root_name.clone()),
                                            dst_base.clone(),
                                            format!(
                                                "reset `{root_name}` is released in clock `{}` but drives {} of `{disp}` in asynchronous clock `{}` without a reset synchronizer",
                                                dm.domain_name(d),
                                                c.pin,
                                                dm.domain_name(fd)
                                            ),
                                            cell.src.clone(),
                                        ),
                                        &mut findings,
                                    );
                                }
                            }
                        }
                        Release::Unsynced(ref why) => push(
                            Finding::rdc(
                                Severity::Error,
                                "RDC-002",
                                None,
                                dst_dom_name.clone(),
                                Some(root_name.clone()),
                                dst_base.clone(),
                                format!(
                                    "reset generator `{root_name}` drives {} of `{disp}` but its release is not synchronized: {why}",
                                    c.pin
                                ),
                                cell.src.clone(),
                            ),
                            &mut findings,
                        ),
                        Release::Unknown => {}
                    }

                    // RDC-004: producer value during reset vs consumer active level
                    if c.pin != "SET" {
                        if let (Some(inv), Some((pc, pp))) = (parity, flop_bit_of(nl, root)) {
                            let pv = nl
                                .cell(pc)
                                .ff_info
                                .as_ref()
                                .and_then(|f| f.arst_values.get(pp).copied().flatten())
                                .or_else(|| {
                                    primary_async_reset_of_flop_bit(nl, dm, pc, pp)
                                        .and_then(|(_, _, v)| v)
                                });
                            let sync_producer = match (single_flop_domain(setup, pc), dst_dom) {
                                (Some((pd, _)), Some(dd)) => {
                                    dm.relation(pd, dd) == ClockRelation::Synchronous
                                }
                                _ => false,
                            };
                            if let Some(v) = pv {
                                if (ctx.is_reset_generator(pc, pp) || sync_producer)
                                    && (v ^ inv) != c.active_high
                                {
                                    push(
                                        Finding::rdc(
                                            Severity::Error,
                                            "RDC-004",
                                            None,
                                            dst_dom_name.clone(),
                                            Some(root_name.clone()),
                                            dst_base.clone(),
                                            format!(
                                                "reset generator `{root_name}` outputs {} while in reset, but {} of `{disp}` is active-{} (consumer is never reset / stays in reset)",
                                                u8::from(v ^ inv),
                                                c.pin,
                                                if c.active_high { "high" } else { "low" }
                                            ),
                                            cell.src.clone(),
                                        ),
                                        &mut findings,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        // RDC-001: reset-domain data crossing within synchronous clocks
        let Some(dst_d) = dst_dom else {
            continue;
        };
        let mut group_roots = BTreeSet::new();
        for other in &dm.domains {
            if dm.relation(other.id, dst_d) == ClockRelation::Synchronous {
                if let Some(roots) = dom_untimed_roots.get(&other.id) {
                    group_roots.extend(roots.iter().copied());
                }
            }
        }
        if group_roots.is_empty() {
            continue;
        }
        let foreign_or_unsynced = group_roots.iter().any(|&r| match ctx.release(r) {
            Release::Synced(rd) => dm.relation(rd, dst_d) == ClockRelation::Asynchronous,
            Release::Unsynced(_) => true,
            _ => false,
        });
        let partial_or_foreign = group_roots.len() > 1 || foreign_or_unsynced;
        let bits_to_check = ff.d_bits.len().min(ff.q_bits.len());
        for pos in 0..bits_to_check {
            if ctx.chain_stage_bits.contains(&(cid, pos as u32)) {
                continue;
            }
            let qb = ff.q_bits[pos];
            let (dst_set, dst_trunc) = ctx.assert_set(qb);
            if dst_trunc {
                truncated_cones += 1;
            }
            if !dst_trunc && !dst_set.is_empty() && group_roots.iter().all(|r| dst_set.contains(r))
            {
                continue;
            }
            let seeds: Vec<BitId> = if !dst_set.is_empty() || foreign_or_unsynced {
                let mut s = vec![ff.d_bits[pos]];
                s.extend(ff.en_bit.into_iter().filter(|b| !b.is_const()));
                s.extend(ff.sync_rst_bit.into_iter().filter(|b| !b.is_const()));
                s
            } else {
                let hold = crate::structural::sync_detect::peel_hold_mux(nl, cid, pos);
                if hold.is_enabled && !hold.enable_bits.is_empty() {
                    // An unreset storage/FIFO-array element whose write enable is **provably forced
                    // to its disabled/hold state** whenever ANY untimed reset root active in this
                    // clock group asserts (verified with exact reset-value polarity through 3-valued
                    // evaluation of `EN` and self-holding `$mux`/`$pmux` trees) cannot capture a
                    // reset-assertion glitch and is standard ASIC/FPGA RAM style, not an `RDC-001`
                    // crossing. Inverted (`!rst_flag_q`) or disjunctive (`push || rst_flag_q`)
                    // enables fail 3-valued evaluation and remain flagged.
                    if flop_write_disabled_under_reset(
                        nl,
                        setup,
                        &mut ctx,
                        dst_d,
                        &group_roots,
                        cid,
                        pos,
                    ) {
                        continue;
                    }
                }
                if partial_or_foreign {
                    let mut s = vec![ff.d_bits[pos]];
                    s.extend(ff.en_bit.into_iter().filter(|b| !b.is_const()));
                    s.extend(ff.sync_rst_bit.into_iter().filter(|b| !b.is_const()));
                    s
                } else {
                    hold.data_bits
                }
            };
            for seed in seeds {
                if seed.is_const() {
                    continue;
                }
                let (was_truncated, flop_eps) = rdc_seed_cache.entry(seed).or_insert_with(|| {
                    let trace = trace_backward_cone_with_tracker(
                        nl,
                        seed,
                        ConeLimits {
                            max_depth: opts.max_cone_depth,
                            max_visited_bits: opts.max_cone_bits,
                        },
                        &mut tracker,
                    );
                    let eps = trace
                        .endpoints
                        .into_iter()
                        .filter_map(|ep| {
                            let EndpointKind::SequentialCell { cell_id: src_cid } = ep.kind else {
                                return None;
                            };
                            if !nl.cell(src_cid).kind.is_flop() {
                                return None;
                            }
                            let (src_d, _) = single_flop_domain(setup, src_cid)?;
                            if flop_bit_of(nl, ep.bit).map(|(c, _)| c) != Some(src_cid) {
                                return None;
                            }
                            Some((src_cid, src_d, ep.bit))
                        })
                        .collect();
                    (trace.truncated, eps)
                });
                if *was_truncated {
                    truncated_cones += 1;
                }
                for &(src_cid, src_d, src_bit) in flop_eps.iter() {
                    if src_cid == cid || dm.relation(src_d, dst_d) != ClockRelation::Synchronous {
                        continue;
                    }
                    let (src_set, src_trunc) = ctx.assert_set(src_bit);
                    if src_trunc {
                        truncated_cones += 1;
                    }
                    // Assertions launched synchronously to this clock (constrained ports, flops of a
                    // synchronous clock) are timed by STA and are not reset-domain crossings.
                    let extra: Vec<String> = src_set
                        .difference(&dst_set)
                        .filter(|&&b| !assertion_is_timed(nl, setup, b, dst_d))
                        .take(3)
                        .map(|&b| nl.bit_label(b))
                        .collect();
                    if extra.is_empty() {
                        continue;
                    }
                    let src_disp = nl.flop_display_name(src_cid);
                    let src_base = strip_trailing_bit_index(&src_disp).to_string();
                    push(
                        Finding::rdc(
                            Severity::Error,
                            "RDC-001",
                            Some(dm.domain_name(src_d).to_string()),
                            Some(dm.domain_name(dst_d).to_string()),
                            Some(src_base),
                            dst_base.clone(),
                            format!(
                                "reset domain crossing in clock `{}`: `{src_disp}` can be reset by [{}] while `{disp}` is not",
                                dm.domain_name(dst_d),
                                extra.join(", ")
                            ),
                            cell.src.clone(),
                        ),
                        &mut findings,
                    );
                }
            }
        }
    }

    // Raw port synchronized in some clocks but used directly by >= 2 flop bits of another clock
    // (deassertion reaches them in different cycles).
    for ((p, d), users) in unsynced_groups {
        if users.len() < 2 {
            continue;
        }
        let pname = nl.bit_label(p);
        for (cid, _pos, pin, src) in users {
            let disp = nl.flop_display_name(cid);
            push(
                Finding::rdc(
                    Severity::Error,
                    "RDC-002",
                    None,
                    Some(dm.domain_name(d).to_string()),
                    Some(pname.clone()),
                    strip_trailing_bit_index(&disp).to_string(),
                    format!(
                        "raw reset `{pname}` is synchronized for other clocks but drives {pin} of `{disp}` in `{}` without a reset synchronizer",
                        dm.domain_name(d)
                    ),
                    src,
                ),
                &mut findings,
            );
        }
    }

    (findings, truncated_cones + ctx.truncated_cones)
}

fn assertion_is_timed(nl: &Netlist, setup: &SetupResult, root: BitId, dst_d: DomainId) -> bool {
    let dm = &setup.domain_map;
    match nl.driver_of(root) {
        Some(BitDriver::Port { .. }) => dm
            .input_port_bit_domain
            .get(&root)
            .map(|&d| dm.relation(d, dst_d) == ClockRelation::Synchronous)
            .unwrap_or(false),
        Some(BitDriver::CellOut { cell_id, .. }) if nl.cell(cell_id).kind.is_flop() => {
            single_flop_domain(setup, cell_id)
                .map(|(d, _)| dm.relation(d, dst_d) == ClockRelation::Synchronous)
                .unwrap_or(false)
        }
        _ => false,
    }
}

/// Return `true` iff unreset storage flop `(cid, pos)` is provably write-disabled (cannot capture
/// new data) whenever ANY untimed reset root `r ∈ group_roots` asserts.
fn flop_write_disabled_under_reset(
    nl: &Netlist,
    setup: &SetupResult,
    ctx: &mut RdcCtx<'_>,
    dst_d: DomainId,
    group_roots: &BTreeSet<BitId>,
    cid: CellId,
    pos: usize,
) -> bool {
    let Some(ref ff) = nl.cell(cid).ff_info else {
        return false;
    };
    let (Some(&d_bit), Some(&q_bit)) = (ff.d_bits.get(pos), ff.q_bits.get(pos)) else {
        return false;
    };
    group_roots.iter().all(|&root| {
        if let Some(en_b) = ff.en_bit.filter(|b| !b.is_const()) {
            let ev = eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, en_b, 16);
            if ev == Some(!ff.en_active_high) {
                return true;
            }
            if ev != Some(ff.en_active_high)
                && conj_has_reset_ptr_decode(
                    nl,
                    setup,
                    ctx,
                    dst_d,
                    root,
                    en_b,
                    ff.en_active_high,
                    12,
                )
            {
                return true;
            }
        }
        if hold_under_root_assert(nl, setup, ctx, dst_d, root, d_bit, q_bit, 8) {
            return true;
        }
        // Self-holding mux (`if (wr_en && (wptr == 0)) entry <= d;`) lowered without `$dffe`:
        // accept iff `d_bit` is a direct self-hold mux whose active select is conjunctively
        // gated by a multi-bit pointer `$eq` reset by `root` (and not forced active in reset).
        self_hold_mux_has_reset_ptr_decode(nl, setup, ctx, dst_d, root, d_bit, q_bit)
    })
}

/// Check if `d_bit` is a self-holding `$mux` (`S ? d : q` or `S ? q : d`) whose active enable
/// condition `S` is not forced active during `root` assertion and conjunctively contains a
/// multi-bit address/pointer `$eq(ptr, C)` fully reset by `root`.
#[allow(clippy::too_many_arguments)]
fn self_hold_mux_has_reset_ptr_decode(
    nl: &Netlist,
    setup: &SetupResult,
    ctx: &mut RdcCtx<'_>,
    dst_d: DomainId,
    root: BitId,
    d_bit: BitId,
    q_bit: BitId,
) -> bool {
    let p = crate::structural::sync_detect::peel_buf_only(nl, d_bit);
    let Some(BitDriver::CellOut {
        cell_id, bit_pos, ..
    }) = nl.driver_of(p)
    else {
        return false;
    };
    let cell = nl.cell(cell_id);
    if cell.kind != CellKind::Mux {
        return false;
    }
    let (Some(&a), Some(&b), Some(&s)) = (
        cell.input_bits("A").and_then(|v| v.get(bit_pos as usize)),
        cell.input_bits("B").and_then(|v| v.get(bit_pos as usize)),
        cell.input_bits("S").and_then(|v| v.first()),
    ) else {
        return false;
    };
    let active_high = if crate::structural::sync_detect::peel_buf_only(nl, a) == q_bit {
        true
    } else if crate::structural::sync_detect::peel_buf_only(nl, b) == q_bit {
        false
    } else {
        return false;
    };
    let ev = eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, s, 16);
    ev != Some(active_high)
        && conj_has_reset_ptr_decode(nl, setup, ctx, dst_d, root, s, active_high, 12)
}

/// Check whether `bit == active_high` conjunctively requires a multi-bit (`>= 2` bits) constant
/// address/pointer equality `$eq(ptr, C)` where every bit of `ptr` is driven by synchronous flops
/// asynchronously reset by `root` (e.g. `wr_en && (wptr_q == 2'd0)` for FIFO slot 0).
/// Strictly rejects disjunctive (`||`) expressions and inverted 1-bit flags (`!rst_flag_q`).
#[allow(clippy::too_many_arguments)]
fn conj_has_reset_ptr_decode(
    nl: &Netlist,
    setup: &SetupResult,
    ctx: &mut RdcCtx<'_>,
    dst_d: DomainId,
    root: BitId,
    bit: BitId,
    active_high: bool,
    depth: usize,
) -> bool {
    if depth == 0 || bit.is_const() {
        return false;
    }
    let p = crate::structural::sync_detect::peel_buf_only(nl, bit);
    let Some(BitDriver::CellOut {
        cell_id, bit_pos, ..
    }) = nl.driver_of(p)
    else {
        return false;
    };
    let cell = nl.cell(cell_id);
    let out_w = cell.output_bits("Y").map(|y| y.len()).unwrap_or(1);
    match cell.type_name.as_str() {
        "$not" | "$_NOT_" => cell
            .input_bits("A")
            .and_then(|v| v.get(bit_pos as usize))
            .is_some_and(|&ab| {
                conj_has_reset_ptr_decode(nl, setup, ctx, dst_d, root, ab, !active_high, depth - 1)
            }),
        "$logic_not" => {
            let Some(a) = cell.input_bits("A") else {
                return false;
            };
            if a.len() == 1 {
                conj_has_reset_ptr_decode(nl, setup, ctx, dst_d, root, a[0], !active_high, depth - 1)
            } else if active_high && a.len() >= 2 {
                // Yosys lowers `ptr == 0` on multi-bit pointers to `$logic_not(ptr)`.
                let dm = &setup.domain_map;
                a.iter().all(|&vb| {
                    let vp = crate::structural::sync_detect::peel_buf_only(nl, vb);
                    let Some(BitDriver::CellOut { cell_id: fc, .. }) = nl.driver_of(vp) else {
                        return false;
                    };
                    if !nl.cell(fc).kind.is_flop() {
                        return false;
                    }
                    let Some((src_d, _)) = single_flop_domain(setup, fc) else {
                        return false;
                    };
                    if dm.relation(src_d, dst_d) != ClockRelation::Synchronous {
                        return false;
                    }
                    let (aset, _) = ctx.assert_set(vp);
                    aset.contains(&root)
                })
            } else {
                false
            }
        }
        "$and" | "$_AND_" | "$_ANDNOT_" | "$logic_and" if active_high => {
            let (ab, bb, b_hi) = if cell.type_name == "$logic_and" {
                let (Some(a), Some(b)) = (
                    cell.input_bits("A").filter(|v| v.len() == 1),
                    cell.input_bits("B").filter(|v| v.len() == 1),
                ) else {
                    return false;
                };
                (a[0], b[0], true)
            } else {
                let (Some(a), Some(b)) = (
                    cell.input_bits("A").filter(|v| v.len() == out_w),
                    cell.input_bits("B").filter(|v| v.len() == out_w),
                ) else {
                    return false;
                };
                let (Some(&ab), Some(&bb)) = (a.get(bit_pos as usize), b.get(bit_pos as usize))
                else {
                    return false;
                };
                (ab, bb, cell.type_name != "$_ANDNOT_")
            };
            conj_has_reset_ptr_decode(nl, setup, ctx, dst_d, root, ab, true, depth - 1)
                || conj_has_reset_ptr_decode(nl, setup, ctx, dst_d, root, bb, b_hi, depth - 1)
        }
        "$reduce_and" if active_high => cell.input_bits("A").is_some_and(|a| {
            a.iter()
                .any(|&ab| conj_has_reset_ptr_decode(nl, setup, ctx, dst_d, root, ab, true, depth - 1))
        }),
        "$eq" | "$eqx" if active_high => {
            let Some((_, var_bits, _)) = crate::structural::rules::const_cmp_operands(nl, cell)
            else {
                return false;
            };
            if var_bits.len() < 2 {
                return false;
            }
            let dm = &setup.domain_map;
            var_bits.iter().all(|&vb| {
                let vp = crate::structural::sync_detect::peel_buf_only(nl, vb);
                let Some(BitDriver::CellOut { cell_id: fc, .. }) = nl.driver_of(vp) else {
                    return false;
                };
                if !nl.cell(fc).kind.is_flop() {
                    return false;
                }
                let Some((src_d, _)) = single_flop_domain(setup, fc) else {
                    return false;
                };
                if dm.relation(src_d, dst_d) != ClockRelation::Synchronous {
                    return false;
                }
                let (aset, _) = ctx.assert_set(vp);
                aset.contains(&root)
            })
        }
        _ => false,
    }
}

/// Return `true` iff `d_bit` provably evaluates to `q_bit` (self-hold) when reset `root` asserts.
#[allow(clippy::too_many_arguments)]
fn hold_under_root_assert(
    nl: &Netlist,
    setup: &SetupResult,
    ctx: &mut RdcCtx<'_>,
    dst_d: DomainId,
    root: BitId,
    d_bit: BitId,
    q_bit: BitId,
    depth: usize,
) -> bool {
    let p = crate::structural::sync_detect::peel_buf_only(nl, d_bit);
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
    let out_w = cell.output_bits("Y").map(|y| y.len()).unwrap_or(1);
    match cell.kind {
        CellKind::Mux => {
            let (Some(a), Some(b), Some(s)) = (
                cell.input_bits("A")
                    .and_then(|v| v.get(bit_pos as usize))
                    .copied(),
                cell.input_bits("B")
                    .and_then(|v| v.get(bit_pos as usize))
                    .copied(),
                cell.input_bits("S").and_then(|v| v.first()).copied(),
            ) else {
                return false;
            };
            match eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, s, 16) {
                Some(false) => hold_under_root_assert(nl, setup, ctx, dst_d, root, a, q_bit, depth - 1),
                Some(true) => hold_under_root_assert(nl, setup, ctx, dst_d, root, b, q_bit, depth - 1),
                None => {
                    hold_under_root_assert(nl, setup, ctx, dst_d, root, a, q_bit, depth - 1)
                        && hold_under_root_assert(nl, setup, ctx, dst_d, root, b, q_bit, depth - 1)
                }
            }
        }
        CellKind::Pmux => {
            let (Some(s_bits), Some(a_bits), Some(b_bits)) = (
                cell.input_bits("S"),
                cell.input_bits("A"),
                cell.input_bits("B"),
            ) else {
                return false;
            };
            let lanes = s_bits.len();
            if lanes == 0 || b_bits.len() != lanes * out_w {
                return false;
            }
            let Some(&ab) = a_bits.get(bit_pos as usize) else {
                return false;
            };
            let mut any_unknown = false;
            for (lane, &sb) in s_bits.iter().enumerate() {
                match eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, sb, 16) {
                    Some(true) => {
                        let bb = b_bits[lane * out_w + bit_pos as usize];
                        return hold_under_root_assert(
                            nl,
                            setup,
                            ctx,
                            dst_d,
                            root,
                            bb,
                            q_bit,
                            depth - 1,
                        );
                    }
                    Some(false) => {}
                    None => any_unknown = true,
                }
            }
            if !any_unknown {
                hold_under_root_assert(nl, setup, ctx, dst_d, root, ab, q_bit, depth - 1)
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Three-valued evaluation (`Some(false) = 0`, `Some(true) = 1`, `None = X`) of `bit` assuming
/// reset root `root` is asserted: every synchronous flop bit whose `assert_set` contains `root`
/// takes its known `arst_value`, and `root` itself takes its declared/chain assertion polarity.
fn eval_bit_when_root_asserts(
    nl: &Netlist,
    setup: &SetupResult,
    ctx: &mut RdcCtx<'_>,
    dst_d: DomainId,
    root: BitId,
    bit: BitId,
    depth: usize,
) -> Option<bool> {
    let p = crate::structural::sync_detect::peel_buf_only(nl, bit);
    if let Some(v) = p.const_bool() {
        return Some(v);
    }
    let dm = &setup.domain_map;
    if p == root {
        if let Some(decl) = dm.declared_resets.get(&root) {
            return Some(!decl.active_low);
        }
        if let Some(ch) = setup
            .reset_tree
            .reset_sync_chains
            .iter()
            .find(|c| c.output_bit == root)
        {
            return Some(ch.output_assert_val);
        }
    }
    let Some(BitDriver::CellOut {
        cell_id, bit_pos, ..
    }) = nl.driver_of(p)
    else {
        return None;
    };
    let cell = nl.cell(cell_id);
    if cell.kind.is_flop() {
        let (src_d, _) = single_flop_domain(setup, cell_id)?;
        if dm.relation(src_d, dst_d) != ClockRelation::Synchronous {
            return None;
        }
        let (aset, _) = ctx.assert_set(p);
        if aset.contains(&root) {
            return cell
                .ff_info
                .as_ref()
                .and_then(|ff| ff.arst_values.get(bit_pos as usize).copied().flatten());
        }
        return None;
    }
    if depth == 0 {
        return None;
    }
    let out_w = cell.output_bits("Y").map(|y| y.len()).unwrap_or(1);
    let eval_and = |a: Option<bool>, b: Option<bool>| match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    };
    let eval_or = |a: Option<bool>, b: Option<bool>| match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    };
    let eval_reduce_or = |bits: &[BitId], ctx: &mut RdcCtx<'_>| {
        let mut all_zero = true;
        for &b in bits {
            match eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, b, depth - 1) {
                Some(true) => return Some(true),
                Some(false) => {}
                None => all_zero = false,
            }
        }
        if all_zero {
            Some(false)
        } else {
            None
        }
    };

    match cell.type_name.as_str() {
        "$not" | "$_NOT_" => {
            let ab = *cell.input_bits("A")?.get(bit_pos as usize)?;
            eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, ab, depth - 1).map(|v| !v)
        }
        "$logic_not" => {
            let a = cell.input_bits("A")?;
            eval_reduce_or(a, ctx).map(|v| !v)
        }
        "$and" | "$_AND_" | "$_ANDNOT_" | "$_NAND_" => {
            let ab = *cell
                .input_bits("A")
                .filter(|v| v.len() == out_w)?
                .get(bit_pos as usize)?;
            let bb = *cell
                .input_bits("B")
                .filter(|v| v.len() == out_w)?
                .get(bit_pos as usize)?;
            let va = eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, ab, depth - 1);
            let vb = eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, bb, depth - 1);
            let vb = if cell.type_name == "$_ANDNOT_" {
                vb.map(|v| !v)
            } else {
                vb
            };
            let res = eval_and(va, vb);
            if cell.type_name == "$_NAND_" {
                res.map(|v| !v)
            } else {
                res
            }
        }
        "$logic_and" => {
            let a = cell.input_bits("A")?;
            let b = cell.input_bits("B")?;
            let va = eval_reduce_or(a, ctx);
            if va == Some(false) {
                return Some(false);
            }
            let vb = eval_reduce_or(b, ctx);
            eval_and(va, vb)
        }
        "$or" | "$_OR_" | "$_ORNOT_" | "$_NOR_" => {
            let ab = *cell
                .input_bits("A")
                .filter(|v| v.len() == out_w)?
                .get(bit_pos as usize)?;
            let bb = *cell
                .input_bits("B")
                .filter(|v| v.len() == out_w)?
                .get(bit_pos as usize)?;
            let va = eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, ab, depth - 1);
            let vb = eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, bb, depth - 1);
            let vb = if cell.type_name == "$_ORNOT_" {
                vb.map(|v| !v)
            } else {
                vb
            };
            let res = eval_or(va, vb);
            if cell.type_name == "$_NOR_" {
                res.map(|v| !v)
            } else {
                res
            }
        }
        "$logic_or" => {
            let a = cell.input_bits("A")?;
            let b = cell.input_bits("B")?;
            let va = eval_reduce_or(a, ctx);
            if va == Some(true) {
                return Some(true);
            }
            let vb = eval_reduce_or(b, ctx);
            eval_or(va, vb)
        }
        "$xor" | "$_XOR_" | "$xnor" | "$_XNOR_" => {
            let ab = *cell
                .input_bits("A")
                .filter(|v| v.len() == out_w)?
                .get(bit_pos as usize)?;
            let bb = *cell
                .input_bits("B")
                .filter(|v| v.len() == out_w)?
                .get(bit_pos as usize)?;
            let va = eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, ab, depth - 1)?;
            let vb = eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, bb, depth - 1)?;
            let res = va ^ vb;
            Some(if matches!(cell.type_name.as_str(), "$xnor" | "$_XNOR_") {
                !res
            } else {
                res
            })
        }
        "$reduce_xor" | "$reduce_xnor" => {
            let a = cell.input_bits("A")?;
            let mut acc = false;
            for &ab in a {
                acc ^= eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, ab, depth - 1)?;
            }
            Some(if cell.type_name == "$reduce_xnor" {
                !acc
            } else {
                acc
            })
        }
        "$reduce_and" => {
            let a = cell.input_bits("A")?;
            let mut all_one = true;
            for &ab in a {
                match eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, ab, depth - 1) {
                    Some(false) => return Some(false),
                    Some(true) => {}
                    None => all_one = false,
                }
            }
            if all_one {
                Some(true)
            } else {
                None
            }
        }
        "$reduce_or" | "$reduce_bool" => {
            let a = cell.input_bits("A")?;
            eval_reduce_or(a, ctx)
        }
        "$eq" | "$eqx" | "$ne" | "$nex" => {
            let a = cell.input_bits("A")?;
            let b = cell.input_bits("B")?;
            let max_len = a.len().max(b.len());
            let mut all_eq = true;
            for i in 0..max_len {
                let va = a
                    .get(i)
                    .map(|&ab| eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, ab, depth - 1))
                    .unwrap_or(Some(false));
                let vb = b
                    .get(i)
                    .map(|&bb| eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, bb, depth - 1))
                    .unwrap_or(Some(false));
                match (va, vb) {
                    (Some(x), Some(y)) if x != y => {
                        return Some(matches!(cell.type_name.as_str(), "$ne" | "$nex"));
                    }
                    (Some(_), Some(_)) => {}
                    _ => all_eq = false,
                }
            }
            if all_eq {
                Some(matches!(cell.type_name.as_str(), "$eq" | "$eqx"))
            } else {
                None
            }
        }
        _ if cell.kind == CellKind::Mux => {
            let s = *cell.input_bits("S")?.first()?;
            let a = *cell.input_bits("A")?.get(bit_pos as usize)?;
            let b = *cell.input_bits("B")?.get(bit_pos as usize)?;
            match eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, s, depth - 1) {
                Some(false) => eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, a, depth - 1),
                Some(true) => eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, b, depth - 1),
                None => {
                    let va = eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, a, depth - 1);
                    let vb = eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, b, depth - 1);
                    if va.is_some() && va == vb {
                        va
                    } else {
                        None
                    }
                }
            }
        }
        _ if cell.kind == CellKind::Pmux => {
            let s_bits = cell.input_bits("S")?;
            let a_bits = cell.input_bits("A")?;
            let b_bits = cell.input_bits("B")?;
            let lanes = s_bits.len();
            if lanes == 0 || b_bits.len() != lanes * out_w {
                return None;
            }
            let ab = *a_bits.get(bit_pos as usize)?;
            let mut any_unknown = false;
            for (lane, &sb) in s_bits.iter().enumerate() {
                match eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, sb, depth - 1) {
                    Some(true) => {
                        let bb = b_bits[lane * out_w + bit_pos as usize];
                        return eval_bit_when_root_asserts(
                            nl,
                            setup,
                            ctx,
                            dst_d,
                            root,
                            bb,
                            depth - 1,
                        );
                    }
                    Some(false) => {}
                    None => any_unknown = true,
                }
            }
            if !any_unknown {
                eval_bit_when_root_asserts(nl, setup, ctx, dst_d, root, ab, depth - 1)
            } else {
                None
            }
        }
        _ => None,
    }
}
