//! Obligation generation: pure derivation of 6 CDC formal proof obligations from `CdcPlan` + `Netlist`.

use super::harness::{cone_isomorphism_key_until, default_cut_mode, CutMode};
use super::{ClockPinProbe, FormalObligation, ObligationKind, ObligationSpec};
use crate::config::VerifyPolicy;
use crate::ir::netlist::{BitDriver, BitId, CellId, CellKind, Netlist, PortDir};
use crate::model::{CdcPlan, SyncBus, SyncScheme};
use crate::setup::census::SetupResult;
use crate::setup::domain_map::DomainId;
use crate::structural::sync_detect::{
    direct_source_domain, peel_buf_only, peel_hold_mux, single_flop_domain,
    strip_trailing_bit_index,
};
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::time::Instant;

#[derive(Debug, Clone, Copy)]
pub struct ObligationOptions {
    pub gray: bool,
    pub stability: bool,
    pub pulse: bool,
    pub meta_injection: bool,
}

impl Default for ObligationOptions {
    fn default() -> Self {
        Self::from_policy(&VerifyPolicy::default())
    }
}

impl ObligationOptions {
    pub fn from_policy(p: &VerifyPolicy) -> Self {
        Self {
            gray: p.enable_formal_gray,
            stability: p.enable_formal_stability,
            pulse: p.enable_formal_pulse,
            meta_injection: p.enable_meta_injection,
        }
    }
}

pub fn generate_obligations(
    nl: &Netlist,
    setup: &SetupResult,
    plan: &CdcPlan,
    opts: ObligationOptions,
) -> Vec<FormalObligation> {
    generate_obligations_until(nl, setup, plan, opts, None).0
}

pub fn generate_obligations_until(
    nl: &Netlist,
    setup: &SetupResult,
    plan: &CdcPlan,
    opts: ObligationOptions,
    deadline: Option<Instant>,
) -> (Vec<FormalObligation>, bool) {
    let mut out = Vec::new();
    let mut budget_exhausted = deadline.is_some_and(|dl| Instant::now() >= dl);
    if !budget_exhausted {
        gen_reconvergence(
            nl,
            setup,
            plan,
            opts.meta_injection,
            deadline,
            &mut budget_exhausted,
            &mut out,
        );
    }
    if opts.gray && !budget_exhausted {
        gen_gray(nl, plan, deadline, &mut budget_exhausted, &mut out);
    }
    let mut fifo_w_buses = HashSet::new();
    if !budget_exhausted {
        fifo_w_buses = gen_fifo(nl, setup, plan, deadline, &mut budget_exhausted, &mut out);
    }
    if !budget_exhausted {
        gen_payload_stability_and_handshake(
            nl,
            setup,
            plan,
            opts.stability,
            &fifo_w_buses,
            deadline,
            &mut budget_exhausted,
            &mut out,
        );
    }
    if opts.pulse && !budget_exhausted {
        gen_pulse(nl, setup, plan, deadline, &mut budget_exhausted, &mut out);
    }
    if !budget_exhausted && deadline.is_some_and(|dl| Instant::now() >= dl) {
        budget_exhausted = true;
    }
    (out, budget_exhausted)
}

/// Populate cutpoint and full-cone DAG isomorphism keys for formal equivalence reduction.
/// Returns `true` if `deadline` expired before all keys were computed.
pub fn populate_equiv_keys_until(
    nl: &Netlist,
    setup: &SetupResult,
    obligations: &mut [FormalObligation],
    deadline: Option<Instant>,
) -> bool {
    let mut budget_exhausted = deadline.is_some_and(|dl| Instant::now() >= dl);
    for (seq, obl) in obligations.iter_mut().enumerate() {
        let (ak, fk) = iso_keys(nl, setup, &obl.spec, seq, deadline, &mut budget_exhausted);
        obl.equiv_key = ak;
        obl.full_equiv_key = fk;
    }
    budget_exhausted
}

fn unkeyed_pair(seq: usize) -> (String, String) {
    (format!("UNKEYED_ABS_{seq}"), format!("UNKEYED_FULL_{seq}"))
}

fn iso_keys(
    nl: &Netlist,
    setup: &SetupResult,
    spec: &ObligationSpec,
    seq: usize,
    deadline: Option<Instant>,
    budget_exhausted: &mut bool,
) -> (String, String) {
    if !*budget_exhausted {
        let abs_mode = default_cut_mode(spec);
        if let Some(ak) = cone_isomorphism_key_until(nl, setup, spec, abs_mode, deadline) {
            if let Some(fk) = cone_isomorphism_key_until(nl, setup, spec, CutMode::Full, deadline) {
                return (ak, fk);
            }
        }
        *budget_exhausted = true;
    }
    (format!("TIMEOUT_ABS_{seq}"), format!("TIMEOUT_FULL_{seq}"))
}

fn parse_trailing_index(label: &str) -> usize {
    if let Some(open) = label.rfind('[') {
        if label.ends_with(']') {
            if let Ok(idx) = label[open + 1..label.len() - 1].parse::<usize>() {
                return idx;
            }
        }
    }
    0
}

/// Return a `SyncBus`'s source bits in strict LSB-to-MSB (`[0..width-1]`) order.
fn ordered_bus_bits(nl: &Netlist, plan: &CdcPlan, bus: &SyncBus) -> Vec<u32> {
    for (name, bits) in &nl.netnames {
        if name == &bus.src_base_name && bits.len() == bus.width {
            let candidate: Vec<u32> = bits.iter().map(|b| b.0).collect();
            let set_a: HashSet<u32> = candidate.iter().copied().collect();
            let set_b: HashSet<u32> = bus.src_bit_ids.iter().copied().collect();
            if set_a == set_b {
                return candidate;
            }
        }
    }
    let mut indexed: Vec<(usize, u32)> = plan
        .sync_chains
        .iter()
        .filter(|c| {
            c.src_domain == bus.src_domain
                && c.dst_domain == bus.dst_domain
                && strip_trailing_bit_index(&c.src_name) == bus.src_base_name
        })
        .map(|c| (parse_trailing_index(&c.src_name), c.src_bit_id))
        .collect();
    if indexed.len() == bus.width {
        indexed.sort_by_key(|&(i, _)| i);
        return indexed.into_iter().map(|(_, b)| b).collect();
    }
    let mut fallback = bus.src_bit_ids.clone();
    fallback.sort_by_key(|&b| parse_trailing_index(&nl.bit_label(BitId(b))));
    fallback
}

fn flop_clock_probe(nl: &Netlist, cid: CellId) -> Option<ClockPinProbe> {
    let ff = nl.cell(cid).ff_info.as_ref()?;
    let cb = ff.clk_bit.filter(|b| !b.is_const())?;
    Some(ClockPinProbe {
        bit_id: cb.0,
        edge: ff.clk_edge,
    })
}

pub fn domain_clock_probe(
    nl: &Netlist,
    setup: &SetupResult,
    dom_name: &str,
    hint_flop: Option<CellId>,
) -> Option<ClockPinProbe> {
    if let Some(probe) = hint_flop.and_then(|cid| flop_clock_probe(nl, cid)) {
        return Some(probe);
    }
    let &dom_id = setup.domain_map.domain_by_name.get(dom_name)?;
    let dom_edge = setup.domain_map.domains[dom_id.0 as usize].edge;
    let mut clk_bits = setup
        .domain_map
        .bit_to_clock_domains
        .iter()
        .filter(|(&bit, doms)| !bit.is_const() && doms.contains(&dom_id))
        .map(|(&bit, _)| bit.0);
    if let Some(first_bit) = clk_bits.next() {
        return clk_bits.all(|b| b == first_bit).then_some(ClockPinProbe {
            bit_id: first_bit,
            edge: dom_edge,
        });
    }
    let mut flop_probes = nl.flop_cells.iter().filter_map(|&cid| {
        let (d, edge) = single_flop_domain(setup, cid)?;
        if d != dom_id {
            return None;
        }
        let cb = nl
            .cell(cid)
            .ff_info
            .as_ref()
            .and_then(|f| f.clk_bit)
            .filter(|b| !b.is_const())?;
        Some(ClockPinProbe { bit_id: cb.0, edge })
    });
    let first_probe = flop_probes.next()?;
    flop_probes.all(|p| p == first_probe).then_some(first_probe)
}

pub fn domain_clock_probe_for_bits(
    nl: &Netlist,
    setup: &SetupResult,
    dom_name: &str,
    bits: &[u32],
) -> Option<ClockPinProbe> {
    let &dom_id = setup.domain_map.domain_by_name.get(dom_name)?;
    let starts: Vec<BitId> = bits
        .iter()
        .map(|&b| BitId(b))
        .filter(|b| !b.is_const())
        .collect();
    let mut queue: VecDeque<BitId> = starts.iter().copied().collect();
    let mut seen: HashSet<BitId> = starts.into_iter().collect();
    let mut found_probe: Option<ClockPinProbe> = None;

    while let Some(cur) = queue.pop_front() {
        let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(cur) else {
            continue;
        };
        let cell = nl.cell(cell_id);
        if cell.kind.is_flop() {
            if single_flop_domain(setup, cell_id).is_some_and(|(d, _)| d == dom_id) {
                let Some(probe) = flop_clock_probe(nl, cell_id) else {
                    continue;
                };
                match found_probe {
                    None => found_probe = Some(probe),
                    Some(prev) if prev == probe => {}
                    Some(_) => return None,
                }
            }
        } else if cell.kind.is_combinational() && seen.len() < 4096 {
            for (_, ins) in &cell.inputs {
                for &ib in ins {
                    if !ib.is_const() && seen.insert(ib) {
                        queue.push_back(ib);
                    }
                }
            }
        }
    }

    found_probe.or_else(|| domain_clock_probe(nl, setup, dom_name, None))
}

/// Minimum sequential-flop hop distance inside a single clock domain `dom_id` (`<= max_seq_hops`).
fn min_same_domain_hops(
    nl: &Netlist,
    setup: &SetupResult,
    dom_id: DomainId,
    targets: &HashSet<BitId>,
    starts: &[BitId],
    max_seq_hops: usize,
) -> Option<usize> {
    if targets.is_empty() || starts.is_empty() {
        return None;
    }
    let mut best: Option<usize> = None;
    let mut queue: VecDeque<(BitId, usize)> = starts.iter().map(|&b| (b, 0)).collect();
    let mut seen: HashSet<(BitId, usize)> = starts.iter().map(|&b| (b, 0)).collect();
    while let Some((cur, hop)) = queue.pop_front() {
        if cur.is_const() || best.is_some_and(|b| hop >= b) {
            continue;
        }
        if targets.contains(&cur) {
            best = Some(hop);
            if hop == 0 {
                return Some(0);
            }
            continue;
        }
        let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(cur) else {
            continue;
        };
        let cell = nl.cell(cell_id);
        if cell.kind.is_combinational() && seen.len() < 4096 {
            for (_, ins) in &cell.inputs {
                for &ib in ins {
                    if !ib.is_const() && seen.insert((ib, hop)) {
                        queue.push_back((ib, hop));
                    }
                }
            }
        } else if cell.kind.is_flop() && hop < max_seq_hops {
            let Some((fdom, _)) = single_flop_domain(setup, cell_id) else {
                continue;
            };
            if fdom != dom_id {
                continue;
            }
            if let Some(ref ff) = cell.ff_info {
                let iter = ff
                    .d_bits
                    .iter()
                    .copied()
                    .chain(ff.en_bit)
                    .chain(ff.sync_rst_bit);
                for ib in iter {
                    if !ib.is_const() && seen.insert((ib, hop + 1)) {
                        queue.push_back((ib, hop + 1));
                    }
                }
            }
        }
    }
    best
}

fn same_domain_cone_reaches(
    nl: &Netlist,
    setup: &SetupResult,
    dom_id: DomainId,
    targets: &HashSet<BitId>,
    starts: &[BitId],
    max_seq_hops: usize,
) -> bool {
    min_same_domain_hops(nl, setup, dom_id, targets, starts, max_seq_hops).is_some()
}

fn common_prefix_len(a: &str, b: &str) -> usize {
    a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count()
}

fn gen_reconvergence(
    nl: &Netlist,
    setup: &SetupResult,
    plan: &CdcPlan,
    meta_injection: bool,
    deadline: Option<Instant>,
    budget_exhausted: &mut bool,
    out: &mut Vec<FormalObligation>,
) {
    if !meta_injection {
        return;
    }
    for (r_idx, r) in plan.reconvergences.iter().enumerate() {
        if *budget_exhausted || deadline.is_some_and(|dl| Instant::now() >= dl) {
            *budget_exhausted = true;
            break;
        }
        if r.via_mux_only {
            continue;
        }
        let mut lane_src_bits: Vec<u32> = Vec::new();
        let mut stage1_cells: Vec<CellId> = Vec::new();
        let mut depth_hint = 2usize;

        for gid in &r.sync_groups {
            if let Some(b) = plan.sync_buses.iter().find(|b| &b.bus_id == gid) {
                lane_src_bits.extend(ordered_bus_bits(nl, plan, b));
                depth_hint = depth_hint.max(b.min_depth);
                for c in plan.sync_chains.iter().filter(|c| {
                    c.src_domain == b.src_domain
                        && c.dst_domain == b.dst_domain
                        && b.src_bit_ids.contains(&c.src_bit_id)
                }) {
                    if let Some(&s1) = c.stage_cell_ids.first() {
                        stage1_cells.push(CellId(s1));
                    }
                }
            } else {
                for c in plan.sync_chains.iter().filter(|c| &c.chain_id == gid) {
                    // Preserve duplicate source bits across distinct sync chains: two independent
                    // stage-1 flops fed by the same source bit still resolve metastability independently.
                    lane_src_bits.push(c.src_bit_id);
                    depth_hint = depth_hint.max(c.depth);
                    if let Some(&s1) = c.stage_cell_ids.first() {
                        stage1_cells.push(CellId(s1));
                    }
                }
            }
        }
        if lane_src_bits.len() < 2 {
            continue;
        }
        let dst_probe = if let Some(&first_s1) = stage1_cells.first() {
            flop_clock_probe(nl, first_s1).filter(|p| {
                stage1_cells[1..]
                    .iter()
                    .all(|&c| flop_clock_probe(nl, c) == Some(*p))
            })
        } else {
            domain_clock_probe(nl, setup, &r.dst_domain, None)
        };
        let Some(dst_clk) = dst_probe else {
            continue;
        };

        let spec = ObligationSpec::Reconvergence {
            lane_src_bits,
            dst_clk,
        };
        let (equiv_key, full_equiv_key) = unkeyed_pair(out.len());
        let ord = r
            .reconv_id
            .strip_prefix("reconv_")
            .filter(|s| !s.is_empty())
            .map_or_else(|| (r_idx + 1).to_string(), str::to_string);
        let id = format!("{}:{ord}", ObligationKind::Reconvergence.id());
        out.push(FormalObligation {
            id,
            kind: ObligationKind::Reconvergence,
            src_domain: r.src_domain.clone(),
            dst_domain: r.dst_domain.clone(),
            sink: r.sink.clone(),
            spec,
            equiv_key,
            full_equiv_key,
            depth_hint: depth_hint + 8,
            src_loc: r.src_loc.clone(),
        });
    }
}

fn gen_gray(
    nl: &Netlist,
    plan: &CdcPlan,
    deadline: Option<Instant>,
    budget_exhausted: &mut bool,
    out: &mut Vec<FormalObligation>,
) {
    let mut idx = 0usize;
    for b in plan.sync_buses.iter().filter(|b| b.structural_gray_hint) {
        if *budget_exhausted || deadline.is_some_and(|dl| Instant::now() >= dl) {
            *budget_exhausted = true;
            break;
        }
        let bus_bits = ordered_bus_bits(nl, plan, b);
        if bus_bits.len() < 2 {
            continue;
        }
        let spec = ObligationSpec::Gray { bus_bits };
        let (equiv_key, full_equiv_key) = unkeyed_pair(out.len());
        idx += 1;
        let id = format!("{}:{idx}", ObligationKind::Gray.id());
        out.push(FormalObligation {
            id,
            kind: ObligationKind::Gray,
            src_domain: b.src_domain.clone(),
            dst_domain: b.dst_domain.clone(),
            sink: b.dst_base_name.clone(),
            spec,
            equiv_key,
            full_equiv_key,
            depth_hint: b.min_depth + 22,
            src_loc: None,
        });
    }
}

fn local_domain_flops(
    nl: &Netlist,
    setup: &SetupResult,
    dom_id: DomainId,
    starts: &[BitId],
    max_seq_hops: usize,
) -> HashSet<CellId> {
    let mut flops = HashSet::new();
    let mut queue: VecDeque<(BitId, usize)> = starts.iter().map(|&b| (b, 0)).collect();
    let mut seen: HashSet<(BitId, usize)> = starts.iter().map(|&b| (b, 0)).collect();
    while let Some((cur, hop)) = queue.pop_front() {
        if cur.is_const() {
            continue;
        }
        let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(cur) else {
            continue;
        };
        let cell = nl.cell(cell_id);
        if cell.kind.is_combinational() && seen.len() < 4096 {
            for (_, ins) in &cell.inputs {
                for &ib in ins {
                    if !ib.is_const() && seen.insert((ib, hop)) {
                        queue.push_back((ib, hop));
                    }
                }
            }
        } else if cell.kind.is_flop()
            && single_flop_domain(setup, cell_id).is_some_and(|(d, _)| d == dom_id)
        {
            flops.insert(cell_id);
            if hop < max_seq_hops {
                if let Some(ref ff) = cell.ff_info {
                    for ib in ff
                        .d_bits
                        .iter()
                        .copied()
                        .chain(ff.en_bit)
                        .chain(ff.sync_rst_bit)
                    {
                        if !ib.is_const() && seen.insert((ib, hop + 1)) {
                            queue.push_back((ib, hop + 1));
                        }
                    }
                }
            }
        }
    }
    flops
}

fn collect_storage_w_inputs(
    nl: &Netlist,
    setup: &SetupResult,
    w_dom: DomainId,
    dst_cid: CellId,
) -> Vec<BitId> {
    let dst = nl.cell(dst_cid);
    if dst.kind.is_memory() {
        return dst
            .inputs
            .iter()
            .flat_map(|(_, bs)| bs.iter().copied())
            .filter(|b| !b.is_const())
            .collect();
    }
    let mut out = Vec::new();
    let mut queue: VecDeque<BitId> = dst
        .inputs
        .iter()
        .flat_map(|(_, bs)| bs.iter().copied())
        .filter(|b| !b.is_const())
        .collect();
    let mut seen: HashSet<BitId> = queue.iter().copied().collect();
    while let Some(cur) = queue.pop_front() {
        let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(cur) else {
            continue;
        };
        let c = nl.cell(cell_id);
        if c.kind.is_memory()
            || (c.kind.is_flop()
                && single_flop_domain(setup, cell_id).is_some_and(|(d, _)| d == w_dom))
        {
            out.extend(
                c.inputs
                    .iter()
                    .flat_map(|(_, bs)| bs.iter().copied())
                    .filter(|b| !b.is_const()),
            );
        } else if c.kind.is_combinational() && seen.len() < 2048 {
            for (_, ins) in &c.inputs {
                for &ib in ins {
                    if !ib.is_const() && seen.insert(ib) {
                        queue.push_back(ib);
                    }
                }
            }
        }
    }
    out
}

fn verify_memory_cell_words(
    nl: &Netlist,
    setup: &SetupResult,
    w_dom: DomainId,
    mcid: CellId,
    w_ptr_flops: &HashSet<CellId>,
) -> Option<u64> {
    let mc = nl.cell(mcid);
    let memid = mc
        .mem_info
        .as_ref()
        .map(|mi| mi.memid.trim_start_matches('\\'));
    let decl_words = memid
        .and_then(|id| nl.memory_decl(id))
        .map(|md| md.size as u64)
        .or_else(|| {
            mc.parameters
                .get("SIZE")
                .and_then(|v| crate::ir::netlist::parse_yosys_bitstring_u64(v))
        })
        .filter(|&w| w > 0)?;

    let mut matched_wr = false;
    let mut max_dyn_span = 0u64;
    let mut const_addrs: HashSet<u64> = HashSet::new();
    let mut wide_slots_per_word = 1u64;
    let detect_wide_packed_slots = |en_chunk: &[BitId], data_chunk: &[BitId]| -> u64 {
        if en_chunk.len() < 2 || en_chunk.len() != data_chunk.len() {
            return 1;
        }
        let mut groups: std::collections::BTreeMap<BitId, Vec<usize>> =
            std::collections::BTreeMap::new();
        for (i, &eb) in en_chunk.iter().enumerate() {
            let pe = peel_buf_only(nl, eb);
            if pe.const_bool() == Some(false) {
                continue;
            }
            let key = match nl.driver_of(pe) {
                Some(BitDriver::CellOut {
                    cell_id, bit_pos, ..
                }) => {
                    let c = nl.cell(cell_id);
                    if c.kind == CellKind::Mux {
                        let pos = bit_pos as usize;
                        let a_zero = c
                            .input_bits("A")
                            .and_then(|v| v.get(pos))
                            .is_some_and(|b| b.const_bool() == Some(false));
                        let b_one = c
                            .input_bits("B")
                            .and_then(|v| v.get(pos))
                            .is_some_and(|b| b.const_bool() == Some(true));
                        if a_zero && b_one {
                            c.input_bits("S")
                                .and_then(|s| s.first())
                                .map(|&s| peel_buf_only(nl, s))
                                .unwrap_or(pe)
                        } else {
                            pe
                        }
                    } else {
                        pe
                    }
                }
                _ => pe,
            };
            groups.entry(key).or_default().push(i);
        }
        if groups.len() < 2 {
            return 1;
        }
        let mut iter = groups.values();
        let first = iter.next().unwrap();
        let slot_w = first.len();
        if slot_w == 0 {
            return 1;
        }
        let peel_wr_data = |mut b: BitId| -> BitId {
            for _ in 0..4 {
                b = peel_buf_only(nl, b);
                let Some(BitDriver::CellOut {
                    cell_id, bit_pos, ..
                }) = nl.driver_of(b)
                else {
                    break;
                };
                let c = nl.cell(cell_id);
                if c.kind == CellKind::Mux {
                    let pos = bit_pos as usize;
                    let a = c.input_bits("A").and_then(|v| v.get(pos)).copied();
                    let bb = c.input_bits("B").and_then(|v| v.get(pos)).copied();
                    match (a, bb) {
                        (Some(av), Some(bv)) if av == BitId::CONST_X && bv != BitId::CONST_X => {
                            b = bv;
                            continue;
                        }
                        (Some(av), Some(bv)) if bv == BitId::CONST_X && av != BitId::CONST_X => {
                            b = av;
                            continue;
                        }
                        _ => break,
                    }
                }
                break;
            }
            peel_buf_only(nl, b)
        };
        let first_data: Vec<BitId> = first
            .iter()
            .map(|&idx| peel_wr_data(data_chunk[idx]))
            .collect();
        for idxs in iter {
            if idxs.len() != slot_w {
                return 1;
            }
            let same_data = idxs
                .iter()
                .zip(first_data.iter())
                .all(|(&idx, &d0)| peel_wr_data(data_chunk[idx]) == d0);
            if !same_data {
                return 1;
            }
        }
        groups.len() as u64
    };
    let record_addr_chunk = |chunk: &[BitId],
                             en_chunk: Option<&[BitId]>,
                             max_dyn: &mut u64,
                             consts: &mut HashSet<u64>| {
        if let Some(en) = en_chunk {
            if !en.is_empty() && en.iter().all(|b| b.const_bool() == Some(false)) {
                return;
            }
        }
        let active = chunk.iter().filter(|b| !b.is_const()).count();
        if active == 0 && !chunk.is_empty() && chunk.len() <= 64 {
            let mut val = 0u64;
            let mut all_01 = true;
            for (i, &b) in chunk.iter().enumerate() {
                match b.const_bool() {
                    Some(true) => val |= 1u64 << i,
                    Some(false) => {}
                    None => all_01 = false,
                }
            }
            if all_01 {
                consts.insert(val);
                return;
            }
        }
        let span = if active < 64 {
            1u64 << active
        } else {
            u64::MAX
        };
        *max_dyn = (*max_dyn).max(span);
    };
    for &peer_cid in &nl.mem_cells {
        let pc = nl.cell(peer_cid);
        let Some(ref pmi) = pc.mem_info else {
            continue;
        };
        if Some(pmi.memid.trim_start_matches('\\')) != memid {
            continue;
        }
        let abits = pc
            .parameters
            .get("ABITS")
            .and_then(|v| crate::ir::netlist::parse_yosys_bitstring_u64(v))
            .unwrap_or(0) as usize;
        match pc.kind {
            CellKind::MemWrV2 => {
                let wr_in: Vec<BitId> = pc
                    .inputs
                    .iter()
                    .flat_map(|(_, bs)| bs.iter().copied())
                    .filter(|b| !b.is_const())
                    .collect();
                if local_domain_flops(nl, setup, w_dom, &wr_in, 1).is_disjoint(w_ptr_flops) {
                    continue;
                }
                matched_wr = true;
                if let Some(addr) = pc.input_bits("ADDR") {
                    record_addr_chunk(
                        addr,
                        pc.input_bits("EN"),
                        &mut max_dyn_span,
                        &mut const_addrs,
                    );
                } else {
                    max_dyn_span = u64::MAX;
                }
                if let (Some(en), Some(data)) = (pc.input_bits("EN"), pc.input_bits("DATA")) {
                    wide_slots_per_word =
                        wide_slots_per_word.max(detect_wide_packed_slots(en, data));
                }
            }
            CellKind::MemV2 => {
                let wr_in: Vec<BitId> = pc
                    .inputs
                    .iter()
                    .filter(|(k, _)| k.starts_with("WR_"))
                    .flat_map(|(_, bs)| bs.iter().copied())
                    .filter(|b| !b.is_const())
                    .collect();
                if local_domain_flops(nl, setup, w_dom, &wr_in, 1).is_disjoint(w_ptr_flops) {
                    continue;
                }
                matched_wr = true;
                if let (Some(wr_addr), true) = (pc.input_bits("WR_ADDR"), abits > 0) {
                    let wr_en = pc.input_bits("WR_EN");
                    let wr_data = pc.input_bits("WR_DATA");
                    let width = pc
                        .parameters
                        .get("WIDTH")
                        .and_then(|v| crate::ir::netlist::parse_yosys_bitstring_u64(v))
                        .unwrap_or(0) as usize;
                    for (port_i, chunk) in wr_addr.chunks(abits).enumerate() {
                        let en_chunk = wr_en.and_then(|bits| {
                            if width > 0 {
                                bits.get(port_i * width..(port_i + 1) * width)
                            } else {
                                None
                            }
                        });
                        let data_chunk = wr_data.and_then(|bits| {
                            if width > 0 {
                                bits.get(port_i * width..(port_i + 1) * width)
                            } else {
                                None
                            }
                        });
                        record_addr_chunk(chunk, en_chunk, &mut max_dyn_span, &mut const_addrs);
                        if let (Some(ec), Some(dc)) = (en_chunk, data_chunk) {
                            wide_slots_per_word =
                                wide_slots_per_word.max(detect_wide_packed_slots(ec, dc));
                        }
                    }
                } else {
                    max_dyn_span = u64::MAX;
                }
            }
            _ => {}
        }
    }
    if !matched_wr {
        return None;
    }
    let max_addr_span = max_dyn_span.max(const_addrs.len() as u64);
    let phys_words = if max_addr_span > 0 {
        decl_words.min(max_addr_span)
    } else {
        decl_words
    };
    Some(phys_words.saturating_mul(wide_slots_per_word))
}

fn scan_fifo_storage_from_seeds(
    nl: &Netlist,
    setup: &SetupResult,
    w_dom: DomainId,
    seeds: &[BitId],
    w_ptr_flops: &HashSet<CellId>,
) -> Option<u64> {
    let mut queue: VecDeque<BitId> = seeds.iter().copied().filter(|b| !b.is_const()).collect();
    let mut seen: HashSet<BitId> = queue.iter().copied().collect();
    let mut mem_caps: Vec<u64> = Vec::new();
    let mut coupled_flops: HashSet<CellId> = HashSet::new();
    let mut coupled_qbits: HashSet<BitId> = HashSet::new();

    while let Some(cur) = queue.pop_front() {
        let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(cur) else {
            continue;
        };
        let c = nl.cell(cell_id);
        if c.kind.is_memory() {
            if let Some(cap) = verify_memory_cell_words(nl, setup, w_dom, cell_id, w_ptr_flops) {
                mem_caps.push(cap);
            }
        } else if c.kind.is_flop() {
            if !w_ptr_flops.contains(&cell_id)
                && single_flop_domain(setup, cell_id).is_some_and(|(d, _)| d == w_dom)
            {
                let fin: Vec<BitId> = c
                    .inputs
                    .iter()
                    .flat_map(|(_, bs)| bs.iter().copied())
                    .filter(|b| !b.is_const())
                    .collect();
                if !local_domain_flops(nl, setup, w_dom, &fin, 0).is_disjoint(w_ptr_flops) {
                    coupled_flops.insert(cell_id);
                    coupled_qbits.insert(cur);
                }
            }
        } else if c.kind.is_combinational() && seen.len() < 8192 {
            for (_, ins) in &c.inputs {
                for &ib in ins {
                    if !ib.is_const() && seen.insert(ib) {
                        queue.push_back(ib);
                    }
                }
            }
        }
    }
    if let Some(min_mem) = mem_caps.into_iter().min() {
        return Some(min_mem);
    }
    if coupled_flops.len() >= 2 {
        return Some(coupled_flops.len() as u64);
    }
    if coupled_flops.len() == 1 && coupled_qbits.len() >= 2 {
        return Some(coupled_qbits.len() as u64);
    }
    None
}

fn verify_fifo_storage_words_for_crossing(
    nl: &Netlist,
    setup: &SetupResult,
    w_dom: DomainId,
    dst_cid: CellId,
    w_ptr_flops: &HashSet<CellId>,
) -> Option<u64> {
    let dst = nl.cell(dst_cid);
    if dst.kind.is_memory() {
        return verify_memory_cell_words(nl, setup, w_dom, dst_cid, w_ptr_flops);
    }
    let ff = dst.ff_info.as_ref()?;
    let width = ff.d_bits.len().min(ff.q_bits.len());
    let mut ctrl_seeds: Vec<BitId> = Vec::new();
    if let Some(en) = ff.en_bit {
        ctrl_seeds.push(en);
    }
    if let Some(srst) = ff.sync_rst_bit {
        ctrl_seeds.push(srst);
    }
    for bit_pos in 0..width {
        let hold = peel_hold_mux(nl, dst_cid, bit_pos);
        if let Some(cap) =
            scan_fifo_storage_from_seeds(nl, setup, w_dom, &hold.data_bits, w_ptr_flops)
        {
            return Some(cap);
        }
        ctrl_seeds.extend(hold.enable_bits.iter().copied());
    }
    // 1-bit / narrow event FIFOs often feed the destination counter/FSM enable or select
    // cone (`if (rd_data) cnt <= cnt + 1`) rather than its data cone.
    if !ctrl_seeds.is_empty() {
        if let Some(cap) = scan_fifo_storage_from_seeds(nl, setup, w_dom, &ctrl_seeds, w_ptr_flops)
        {
            return Some(cap);
        }
    }
    None
}

/// Collect the local domain flops that determine the *value* of a pointer bus (`ptr_gray` and its
/// direct binary shadow `ptr_bin`), deliberately excluding enable/reset control cones so unrelated
/// counters (e.g. a record-credit counter gating a batch counter) are not conflated.
fn local_ptr_value_flops(
    nl: &Netlist,
    setup: &SetupResult,
    dom_id: DomainId,
    ptr_bits: &[BitId],
) -> HashSet<CellId> {
    let mut flops: HashSet<CellId> = HashSet::new();
    let mut queue: VecDeque<BitId> = VecDeque::new();
    let mut seen: HashSet<BitId> = HashSet::new();
    for &raw_b in ptr_bits {
        let p = peel_buf_only(nl, raw_b);
        if let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(p)
        {
            if nl.cell(cell_id).kind.is_flop()
                && single_flop_domain(setup, cell_id).is_some_and(|(d, _)| d == dom_id)
            {
                flops.insert(cell_id);
                let hold = peel_hold_mux(nl, cell_id, bit_pos as usize);
                for db in hold.data_bits {
                    if !db.is_const() && seen.insert(db) {
                        queue.push_back(db);
                    }
                }
            }
        }
    }
    while let Some(cur) = queue.pop_front() {
        let p = peel_buf_only(nl, cur);
        if p.is_const() {
            continue;
        }
        let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(p) else {
            continue;
        };
        let c = nl.cell(cell_id);
        if c.kind.is_flop() {
            if single_flop_domain(setup, cell_id).is_some_and(|(d, _)| d == dom_id) {
                flops.insert(cell_id);
            }
        } else if c.kind.is_combinational() && seen.len() < 1024 {
            let is_mux = matches!(
                c.kind,
                CellKind::Mux | CellKind::Pmux | CellKind::Bmux | CellKind::Bwmux
            );
            for (pin, ins) in &c.inputs {
                if is_mux && pin == "S" {
                    continue;
                }
                for &ib in ins {
                    if !ib.is_const() && seen.insert(ib) {
                        queue.push_back(ib);
                    }
                }
            }
        }
    }
    flops
}

fn is_ptr_compare_cell(type_name: &str) -> bool {
    matches!(
        type_name,
        "$eq"
            | "$ne"
            | "$eqx"
            | "$nex"
            | "$lt"
            | "$le"
            | "$gt"
            | "$ge"
            | "$sub"
            | "$add"
            | "$xor"
            | "$xnor"
            | "$_XOR_"
            | "$_XNOR_"
    )
}

/// Verify that `remote_tails` (the synchronized opposite-end Gray pointer) is directly compared or
/// subtracted against `local_srcs` (or its direct binary shadow counter) in `dom_id`.
///
/// Prevents `OBL-FIFO` from pairing two Gray pointers that live in incompatible coordinate spaces
/// (e.g. a batch pointer in `EV_CLK -> RD_CLK` paired with a record credit pointer in `RD_CLK -> EV_CLK`)
/// where each domain compares against a different local counter.
fn pointers_directly_compared(
    nl: &Netlist,
    setup: &SetupResult,
    dom_id: DomainId,
    remote_tails: &HashSet<BitId>,
    local_srcs: &[BitId],
) -> bool {
    // 1. Propagate pure self-closed value transforms of `remote_tails` (e.g. `gray_to_bin`,
    //    MSB inversion `~rgray[W-1:W-2]`, optional 1-stage pure pipeline register).
    let mut remote_val: HashSet<BitId> = remote_tails
        .iter()
        .map(|&b| peel_buf_only(nl, b))
        .filter(|b| !b.is_const())
        .collect();
    let mut r_queue: VecDeque<(BitId, usize)> = remote_val.iter().map(|&b| (b, 0)).collect();
    let mut r_visited_cells: HashSet<CellId> = HashSet::new();
    while let Some((cur, flop_hops)) = r_queue.pop_front() {
        for sink in nl.sinks_of(cur) {
            let cid = sink.cell_id;
            let c = nl.cell(cid);
            if c.kind.is_flop() {
                if flop_hops == 0
                    && single_flop_domain(setup, cid).is_some_and(|(d, _)| d == dom_id)
                {
                    if let Some(ref ff) = c.ff_info {
                        if let Some(&db) = ff.d_bits.get(sink.bit_pos as usize) {
                            let pd = peel_buf_only(nl, db);
                            if remote_val.contains(&pd) {
                                if let Some(&qb) = ff.q_bits.get(sink.bit_pos as usize) {
                                    let pq = peel_buf_only(nl, qb);
                                    if !pq.is_const() && remote_val.insert(pq) {
                                        r_queue.push_back((pq, 1));
                                    }
                                }
                            }
                        }
                    }
                }
                continue;
            }
            if !c.kind.is_combinational() || remote_val.len() >= 1024 {
                continue;
            }
            let pure_transform = matches!(
                c.type_name.as_str(),
                "$buf"
                    | "$pos"
                    | "$not"
                    | "$_NOT_"
                    | "$neg"
                    | "$xor"
                    | "$xnor"
                    | "$_XOR_"
                    | "$_XNOR_"
                    | "$shr"
                    | "$sshr"
                    | "$shl"
                    | "$add"
                    | "$sub"
            );
            if !pure_transform {
                continue;
            }
            // Only expand through binary cells when ALL non-constant inputs are already in `remote_val`
            // (so `gray_to_bin` XOR trees expand, while `wptr - rptr_sync` stops at the comparison).
            let all_inputs_remote = c.inputs.iter().all(|(_, ins)| {
                ins.iter()
                    .all(|&ib| ib.is_const() || remote_val.contains(&peel_buf_only(nl, ib)))
            });
            if all_inputs_remote && r_visited_cells.insert(cid) {
                for (_, outs) in &c.outputs {
                    for &ob in outs {
                        let po = peel_buf_only(nl, ob);
                        if !po.is_const() && remote_val.insert(po) {
                            r_queue.push_back((po, flop_hops));
                        }
                    }
                }
            }
        }
    }

    // 2. Propagate local pointer value bits (`ptr_gray`, `ptr_bin`, `ptr_bin + 1`, `bin2gray(ptr_next)`).
    let local_flops = local_ptr_value_flops(nl, setup, dom_id, local_srcs);
    let mut local_val: HashSet<BitId> = HashSet::new();
    for &fcid in &local_flops {
        if let Some(ref ff) = nl.cell(fcid).ff_info {
            for &qb in &ff.q_bits {
                let pq = peel_buf_only(nl, qb);
                if !pq.is_const() && !remote_val.contains(&pq) {
                    local_val.insert(pq);
                }
            }
        }
    }
    let mut l_queue: VecDeque<BitId> = local_val.iter().copied().collect();
    let mut l_visited_cells: HashSet<CellId> = HashSet::new();
    while let Some(cur) = l_queue.pop_front() {
        for sink in nl.sinks_of(cur) {
            let cid = sink.cell_id;
            let c = nl.cell(cid);
            if !c.kind.is_combinational() || local_val.len() >= 1024 {
                continue;
            }
            // Never cross through a cell that already takes a `remote_val` input.
            let touches_remote = c.inputs.iter().any(|(_, ins)| {
                ins.iter()
                    .any(|&ib| !ib.is_const() && remote_val.contains(&peel_buf_only(nl, ib)))
            });
            if touches_remote {
                continue;
            }
            let ok_local = match c.type_name.as_str() {
                "$buf" | "$pos" | "$not" | "$_NOT_" | "$neg" | "$shr" | "$sshr" | "$shl" => true,
                "$xor" | "$xnor" | "$_XOR_" | "$_XNOR_" => c.inputs.iter().all(|(_, ins)| {
                    ins.iter()
                        .all(|&ib| ib.is_const() || local_val.contains(&peel_buf_only(nl, ib)))
                }),
                "$add" | "$sub" => c.inputs.iter().any(|(_, ins)| {
                    let non_const: Vec<BitId> = ins
                        .iter()
                        .map(|&ib| peel_buf_only(nl, ib))
                        .filter(|b| !b.is_const())
                        .collect();
                    non_const.len() >= 2 && non_const.iter().all(|b| local_val.contains(b))
                }),
                "$mux" | "$pmux" => c
                    .inputs
                    .iter()
                    .filter(|(p, _)| p != "S")
                    .any(|(_, ins)| {
                        ins.iter()
                            .any(|&ib| !ib.is_const() && local_val.contains(&peel_buf_only(nl, ib)))
                    }),
                _ => false,
            };
            if ok_local && l_visited_cells.insert(cid) {
                for (_, outs) in &c.outputs {
                    for &ob in outs {
                        let po = peel_buf_only(nl, ob);
                        if !po.is_const() && !remote_val.contains(&po) && local_val.insert(po) {
                            l_queue.push_back(po);
                        }
                    }
                }
            }
        }
    }

    // 3. Check whether any comparator / subtractor / XOR directly combines `remote_val` & `local_val`.
    let mut candidate_cells: HashSet<CellId> = HashSet::new();
    for &rb in &remote_val {
        for sink in nl.sinks_of(rb) {
            candidate_cells.insert(sink.cell_id);
        }
    }
    for cid in candidate_cells {
        let c = nl.cell(cid);
        if !is_ptr_compare_cell(c.type_name.as_str()) {
            continue;
        }
        let has_remote = c.inputs.iter().any(|(_, ins)| {
            ins.iter()
                .any(|&ib| !ib.is_const() && remote_val.contains(&peel_buf_only(nl, ib)))
        });
        let has_local = c.inputs.iter().any(|(_, ins)| {
            ins.iter()
                .any(|&ib| !ib.is_const() && local_val.contains(&peel_buf_only(nl, ib)))
        });
        if has_remote && has_local {
            return true;
        }
    }
    false
}

fn gen_fifo(
    nl: &Netlist,
    setup: &SetupResult,
    plan: &CdcPlan,
    deadline: Option<Instant>,
    budget_exhausted: &mut bool,
    out: &mut Vec<FormalObligation>,
) -> HashSet<String> {
    let mut idx = 0usize;
    let mut emitted_pairs: HashSet<(String, String)> = HashSet::new();
    let mut fifo_w_buses: HashSet<String> = HashSet::new();
    // Covers both `$mem_v2` AsyncFifoMem and flip-flop-array FIFOs (`slot0..slotN`) whose
    // read/write payload crossing is qualified by a closed-loop Gray pointer `SyncBus` pair.
    for p in &plan.payload_crossings {
        if *budget_exhausted || deadline.is_some_and(|dl| Instant::now() >= dl) {
            *budget_exhausted = true;
            break;
        }
        let (Some(&w_dom), Some(&r_dom)) = (
            setup.domain_map.domain_by_name.get(&p.src_domain),
            setup.domain_map.domain_by_name.get(&p.dst_domain),
        ) else {
            continue;
        };
        let storage_in_bits = collect_storage_w_inputs(nl, setup, w_dom, CellId(p.dst_cell_id));
        let storage_w_flops = local_domain_flops(nl, setup, w_dom, &storage_in_bits, 1);

        let Some(w_bus) = plan
            .sync_buses
            .iter()
            .filter(|b| {
                b.structural_gray_hint
                    && b.src_domain == p.src_domain
                    && b.dst_domain == p.dst_domain
                    && p.qualifier_sources.contains(&b.bus_id)
            })
            .max_by_key(|b| {
                let b_srcs: Vec<BitId> = b.src_bit_ids.iter().map(|&x| BitId(x)).collect();
                let b_flops = local_domain_flops(nl, setup, w_dom, &b_srcs, 1);
                let couples = !storage_w_flops.is_disjoint(&b_flops);
                let pref = common_prefix_len(&b.src_base_name, &p.src_name)
                    + common_prefix_len(&b.dst_base_name, &p.dst_name);
                (couples, pref)
            })
        else {
            continue;
        };
        let w_tails: HashSet<BitId> = w_bus.tail_q_bit_ids.iter().map(|&b| BitId(b)).collect();
        let w_srcs: Vec<BitId> = w_bus.src_bit_ids.iter().map(|&b| BitId(b)).collect();

        // Pair `w_bus` with the unique reverse Gray pointer `r_bus` that forms the tightest
        // closed-loop full/empty pointer pair (`wptr_sync -> rgray` in `r_dom` AND
        // `rptr_sync -> wgray` in `w_dom`), breaking ties by hierarchical instance prefix.
        let r_bus_opt = plan
            .sync_buses
            .iter()
            .filter_map(|rb| {
                if !rb.structural_gray_hint
                    || rb.width != w_bus.width
                    || rb.src_domain != p.dst_domain
                    || rb.dst_domain != p.src_domain
                {
                    return None;
                }
                let r_srcs: Vec<BitId> = rb.src_bit_ids.iter().map(|&b| BitId(b)).collect();
                let r_tails: HashSet<BitId> = rb.tail_q_bit_ids.iter().map(|&b| BitId(b)).collect();
                let d1 = min_same_domain_hops(nl, setup, r_dom, &w_tails, &r_srcs, 2)?;
                let d2 = min_same_domain_hops(nl, setup, w_dom, &r_tails, &w_srcs, 2)?;
                if !pointers_directly_compared(nl, setup, r_dom, &w_tails, &r_srcs)
                    || !pointers_directly_compared(nl, setup, w_dom, &r_tails, &w_srcs)
                {
                    return None;
                }
                let pref = common_prefix_len(&w_bus.src_base_name, &rb.src_base_name);
                Some(((d1 + d2, std::cmp::Reverse(pref)), rb))
            })
            .min_by_key(|(k, _)| *k)
            .map(|(_, rb)| rb);
        let Some(r_bus) = r_bus_opt else {
            continue;
        };
        if !emitted_pairs.insert((w_bus.bus_id.clone(), r_bus.bus_id.clone())) {
            continue;
        }

        let wgray_bits = ordered_bus_bits(nl, plan, w_bus);
        let rgray_bits = ordered_bus_bits(nl, plan, r_bus);
        if wgray_bits.len() < 2 || wgray_bits.len() != rgray_bits.len() {
            continue;
        }
        let ptr_w = wgray_bits.len();
        let w_ptr_flops = local_domain_flops(nl, setup, w_dom, &w_srcs, 1);
        let storage_words = plan
            .payload_crossings
            .iter()
            .filter(|cand| {
                cand.src_domain == p.src_domain
                    && cand.dst_domain == p.dst_domain
                    && cand.qualifier_sources.contains(&w_bus.bus_id)
            })
            .filter_map(|cand| {
                verify_fifo_storage_words_for_crossing(
                    nl,
                    setup,
                    w_dom,
                    CellId(cand.dst_cell_id),
                    &w_ptr_flops,
                )
            })
            .min();
        // If `w_bus` has no backing storage of its own in `w_dom -> r_dom`, check whether
        // `(r_bus, w_bus)` is a verified FIFO in the reverse direction `r_dom -> w_dom`.
        // That occurs when a reverse FIFO's read pointer (`resp_rgray`) also appears in the
        // enable cone of an unrelated forward crossing (e.g. `exec_fire = !cmd_empty && !resp_full`):
        // `w_bus` is purely the reverse FIFO's read pointer, not a separate FIFO write pointer.
        if storage_words.is_none() {
            let r_srcs: Vec<BitId> = r_bus.src_bit_ids.iter().map(|&x| BitId(x)).collect();
            let r_ptr_flops = local_domain_flops(nl, setup, r_dom, &r_srcs, 1);
            let rev_has_storage = plan
                .payload_crossings
                .iter()
                .filter(|cand| {
                    cand.src_domain == r_bus.src_domain
                        && cand.dst_domain == r_bus.dst_domain
                        && cand.qualifier_sources.contains(&r_bus.bus_id)
                })
                .any(|cand| {
                    verify_fifo_storage_words_for_crossing(
                        nl,
                        setup,
                        r_dom,
                        CellId(cand.dst_cell_id),
                        &r_ptr_flops,
                    )
                    .is_some()
                });
            if rev_has_storage {
                continue;
            }
        }
        if storage_words.is_some() {
            fifo_w_buses.insert(w_bus.bus_id.clone());
        }
        let (wgray_bits, rgray_bits, johnson) = match (
            crate::structural::sync_detect::canonical_johnson_order(nl, &wgray_bits),
            crate::structural::sync_detect::canonical_johnson_order(nl, &rgray_bits),
        ) {
            (Some(wj), Some(rj)) => (wj, rj, true),
            _ => (wgray_bits, rgray_bits, false),
        };
        let max_occupancy = storage_words.map(|words| {
            if johnson {
                words.min(ptr_w as u64)
            } else if ptr_w > 64 {
                words
            } else {
                words.min(1u64 << (ptr_w - 1))
            }
        });
        let hint_cap = max_occupancy.unwrap_or(16).min(32) as usize;
        let spec = ObligationSpec::Fifo {
            wgray_bits,
            rgray_bits,
            max_occupancy,
            johnson,
        };
        let (equiv_key, full_equiv_key) = unkeyed_pair(out.len());

        idx += 1;
        let id = format!("{}:{idx}", ObligationKind::Fifo.id());
        out.push(FormalObligation {
            id,
            kind: ObligationKind::Fifo,
            src_domain: p.src_domain.clone(),
            dst_domain: p.dst_domain.clone(),
            sink: p.src_name.clone(),
            spec,
            equiv_key,
            full_equiv_key,
            depth_hint: (2 * hint_cap + 14).clamp(24, 36),
            src_loc: p.src_loc.clone(),
        });
    }
    fifo_w_buses
}

fn branch_reaches_self_q(nl: &Netlist, bit: BitId, q_bit: BitId, depth: usize) -> bool {
    let peeled = peel_buf_only(nl, bit);
    if peeled == q_bit {
        return true;
    }
    if depth == 0 || peeled.is_const() {
        return false;
    }
    if let Some(BitDriver::CellOut {
        cell_id, bit_pos, ..
    }) = nl.driver_of(peeled)
    {
        let c = nl.cell(cell_id);
        if c.kind == CellKind::Mux {
            for pin in ["A", "B"] {
                if let Some(&arm) = c.input_bits(pin).and_then(|v| v.get(bit_pos as usize)) {
                    if branch_reaches_self_q(nl, arm, q_bit, depth - 1) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn collect_foreign_payload_bits(
    nl: &Netlist,
    setup: &SetupResult,
    src_dom_id: DomainId,
    dst_dom_id: DomainId,
    starts: &[BitId],
) -> Vec<u32> {
    let mut found = BTreeSet::new();
    let mut queue: VecDeque<BitId> = starts.iter().copied().collect();
    let mut seen: HashSet<BitId> = starts.iter().copied().collect();
    while let Some(cur) = queue.pop_front() {
        if cur.is_const() {
            continue;
        }
        if let Some((dom, _, _, is_static)) = direct_source_domain(nl, setup, cur) {
            if dom == src_dom_id {
                if !is_static {
                    found.insert(peel_buf_only(nl, cur).0);
                }
                continue;
            }
            if dom == dst_dom_id {
                continue;
            }
        }
        if let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(cur) {
            let c = nl.cell(cell_id);
            if c.kind.is_combinational() && seen.len() < 2048 {
                for (_, ins) in &c.inputs {
                    for &ib in ins {
                        if !ib.is_const() && seen.insert(ib) {
                            queue.push_back(ib);
                        }
                    }
                }
            }
        }
    }
    found.into_iter().take(32).collect()
}

type CaptureExtraction = (Vec<(u32, bool)>, Vec<u32>);

fn extract_capture_enable_and_payload(
    nl: &Netlist,
    setup: &SetupResult,
    dst_cid: CellId,
    src_dom_id: DomainId,
    dst_dom_id: DomainId,
) -> Option<CaptureExtraction> {
    let cell = nl.cell(dst_cid);
    let ff = cell.ff_info.as_ref()?;
    let width = ff.d_bits.len().min(ff.q_bits.len());
    if width == 0 {
        return None;
    }

    let mut lits: Vec<(u32, bool)> = Vec::new();
    if let Some(eb) = ff.en_bit.filter(|b| !b.is_const()) {
        lits.push((eb.0, ff.en_active_high));
    }
    if let Some(sr) = ff.sync_rst_bit.filter(|b| !b.is_const()) {
        lits.push((sr.0, !ff.sync_rst_active_high));
    }

    let mut cur = ff.d_bits[0];
    let q0 = ff.q_bits[0];
    for _ in 0..6 {
        let peeled = peel_buf_only(nl, cur);
        if peeled == q0 || peeled.is_const() {
            break;
        }
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(peeled)
        else {
            break;
        };
        let mc = nl.cell(cell_id);
        if mc.kind != CellKind::Mux {
            break;
        }
        let (Some(&ab), Some(&bb), Some(&sb)) = (
            mc.input_bits("A").and_then(|v| v.get(bit_pos as usize)),
            mc.input_bits("B").and_then(|v| v.get(bit_pos as usize)),
            mc.input_bits("S").and_then(|v| v.first()),
        ) else {
            break;
        };
        if sb.is_const() {
            break;
        }
        let a_holds = branch_reaches_self_q(nl, ab, q0, 2);
        let b_holds = branch_reaches_self_q(nl, bb, q0, 2);
        if a_holds && !b_holds {
            lits.push((sb.0, true));
            cur = bb;
            continue;
        }
        if b_holds && !a_holds {
            lits.push((sb.0, false));
            cur = ab;
            continue;
        }
        let a_const = peel_buf_only(nl, ab).is_const();
        let b_const = peel_buf_only(nl, bb).is_const();
        if a_const != b_const {
            lits.push((sb.0, a_const));
            cur = if a_const { bb } else { ab };
            continue;
        }
        let a_has_src =
            !collect_foreign_payload_bits(nl, setup, src_dom_id, dst_dom_id, &[ab]).is_empty();
        let b_has_src =
            !collect_foreign_payload_bits(nl, setup, src_dom_id, dst_dom_id, &[bb]).is_empty();
        if a_has_src != b_has_src {
            lits.push((sb.0, b_has_src));
            cur = if b_has_src { bb } else { ab };
            continue;
        }
        break;
    }

    if lits.is_empty() {
        return None;
    }

    let mut data_roots = Vec::new();
    for bp in 0..width {
        let hold = peel_hold_mux(nl, dst_cid, bp);
        data_roots.extend(hold.data_bits);
    }
    let payload_bits = collect_foreign_payload_bits(nl, setup, src_dom_id, dst_dom_id, &data_roots);
    if payload_bits.is_empty() {
        return None;
    }
    Some((lits, payload_bits))
}

fn has_structural_fifo_storage(
    nl: &Netlist,
    setup: &SetupResult,
    plan: &CdcPlan,
    p: &crate::model::PayloadCrossing,
    fifo_w_buses: &HashSet<String>,
) -> bool {
    if p.src_kind == "mem"
        || p.qualifier_sources
            .iter()
            .any(|q| fifo_w_buses.contains(q.as_str()))
    {
        return true;
    }
    let Some(&w_dom) = setup.domain_map.domain_by_name.get(&p.src_domain) else {
        return false;
    };
    plan.sync_buses.iter().any(|b| {
        if !b.structural_gray_hint
            || b.src_domain != p.src_domain
            || b.dst_domain != p.dst_domain
            || !p.qualifier_sources.contains(&b.bus_id)
        {
            return false;
        }
        let b_srcs: Vec<BitId> = b.src_bit_ids.iter().map(|&x| BitId(x)).collect();
        let w_ptr_flops = local_domain_flops(nl, setup, w_dom, &b_srcs, 1);
        verify_fifo_storage_words_for_crossing(
            nl,
            setup,
            w_dom,
            CellId(p.dst_cell_id),
            &w_ptr_flops,
        )
        .is_some()
    })
}

#[allow(clippy::too_many_arguments)]
fn gen_payload_stability_and_handshake(
    nl: &Netlist,
    setup: &SetupResult,
    plan: &CdcPlan,
    enable_stability: bool,
    fifo_w_buses: &HashSet<String>,
    deadline: Option<Instant>,
    budget_exhausted: &mut bool,
    out: &mut Vec<FormalObligation>,
) {
    let mut stab_idx = 0usize;
    let mut hs_idx = 0usize;

    for p in &plan.payload_crossings {
        if *budget_exhausted || deadline.is_some_and(|dl| Instant::now() >= dl) {
            *budget_exhausted = true;
            break;
        }
        // Skip single-word hold checks only when structural evidence confirms multi-slot FIFO/RAM storage.
        if has_structural_fifo_storage(nl, setup, plan, p, fifo_w_buses) {
            continue;
        }
        let (Some(&src_dom), Some(&dst_dom)) = (
            setup.domain_map.domain_by_name.get(&p.src_domain),
            setup.domain_map.domain_by_name.get(&p.dst_domain),
        ) else {
            continue;
        };
        let dst_cid = CellId(p.dst_cell_id);
        let Some(dst_clk) = domain_clock_probe(nl, setup, &p.dst_domain, Some(dst_cid)) else {
            continue;
        };
        let Some((cap_en_lits, payload_bits)) =
            extract_capture_enable_and_payload(nl, setup, dst_cid, src_dom, dst_dom)
        else {
            continue;
        };

        // Closed-loop Handshake (`OBL-HANDSHAKE`) iff the qualifier's source control register in
        // `src_domain` is gated by a synchronized return ack landing in `src_domain`; otherwise
        // it is an open-loop / functional data-hold crossing (`OBL-STABILITY`).
        let qual_srcs: Vec<BitId> = plan
            .sync_chains
            .iter()
            .filter(|c| {
                c.src_domain == p.src_domain
                    && c.dst_domain == p.dst_domain
                    && p.qualifier_sources.contains(&c.chain_id)
            })
            .map(|c| BitId(c.src_bit_id))
            .collect();
        let return_ack_tails: HashSet<BitId> = plan
            .sync_chains
            .iter()
            .filter(|c| c.src_domain == p.dst_domain && c.dst_domain == p.src_domain)
            .map(|c| BitId(c.tail_q_bit_id))
            .collect();
        let is_closed_loop_handshake =
            same_domain_cone_reaches(nl, setup, src_dom, &return_ack_tails, &qual_srcs, 2);

        let kind = if is_closed_loop_handshake {
            ObligationKind::Handshake
        } else {
            if !enable_stability {
                continue;
            }
            ObligationKind::Stability
        };

        let clock_ratio = if kind == ObligationKind::Stability {
            let bound = |num: f64, den: f64| -> Option<u32> {
                let r = (num / den).ceil() + 1.0;
                if r.is_finite() && r <= 16.0 {
                    Some((r as u32).max(2))
                } else {
                    None
                }
            };
            let ts = setup.domain_map.domains[src_dom.0 as usize].period_ns;
            let td = setup.domain_map.domains[dst_dom.0 as usize].period_ns;
            let src_probe = domain_clock_probe_for_bits(nl, setup, &p.src_domain, &payload_bits)
                .or_else(|| {
                    let qbits: Vec<u32> = qual_srcs.iter().map(|b| b.0).collect();
                    domain_clock_probe_for_bits(nl, setup, &p.src_domain, &qbits)
                });
            match (src_probe, ts, td) {
                (Some(sclk), Some(s), Some(d)) if s > 0.0 && d > 0.0 => {
                    let (ms, md) = (bound(d, s), bound(s, d));
                    if ms.is_some() || md.is_some() {
                        Some((sclk, ms, md))
                    } else {
                        None
                    }
                }
                _ => None,
            }
        } else {
            None
        };

        let spec = ObligationSpec::PayloadStability {
            payload_bits,
            cap_en_lits,
            dst_clk,
            clock_ratio,
        };
        let (equiv_key, full_equiv_key) = unkeyed_pair(out.len());

        let seq_n = if kind == ObligationKind::Handshake {
            hs_idx += 1;
            hs_idx
        } else {
            stab_idx += 1;
            stab_idx
        };
        let id = format!("{}:{seq_n}", kind.id());
        out.push(FormalObligation {
            id,
            kind,
            src_domain: p.src_domain.clone(),
            dst_domain: p.dst_domain.clone(),
            sink: p.dst_name.clone(),
            spec,
            equiv_key,
            full_equiv_key,
            depth_hint: 18,
            src_loc: p.src_loc.clone(),
        });
    }
}

fn find_driving_data_inputs(
    nl: &Netlist,
    setup: &SetupResult,
    src_dom_id: DomainId,
    start: BitId,
) -> Vec<(String, usize)> {
    let dm = &setup.domain_map;
    let mut hits = BTreeSet::new();
    let mut queue: VecDeque<(BitId, usize)> = VecDeque::from([(start, 0)]);
    let mut seen: HashSet<(BitId, usize)> = HashSet::from([(start, 0)]);
    while let Some((cur, hop)) = queue.pop_front() {
        if cur.is_const()
            || dm.clock_port_bits.contains(&cur)
            || dm.reset_port_bits.contains(&cur)
            || dm.case_analysis.contains_key(&cur)
        {
            continue;
        }
        match nl.driver_of(cur) {
            Some(BitDriver::Port { port_idx, bit_pos }) => {
                let port = &nl.ports[port_idx as usize];
                if port.direction == PortDir::Input {
                    let dom_ok = dm
                        .input_port_bit_domain
                        .get(&cur)
                        .map(|&d| d == src_dom_id)
                        .unwrap_or(true);
                    if dom_ok {
                        hits.insert((port.name.clone(), bit_pos as usize));
                    }
                }
            }
            Some(BitDriver::CellOut { cell_id, .. }) => {
                let c = nl.cell(cell_id);
                if c.kind.is_combinational() && seen.len() < 1024 {
                    for (_, ins) in &c.inputs {
                        for &ib in ins {
                            if !ib.is_const() && seen.insert((ib, hop)) {
                                queue.push_back((ib, hop));
                            }
                        }
                    }
                } else if c.kind.is_flop() && hop < 3 {
                    if let Some((fdom, _)) = single_flop_domain(setup, cell_id) {
                        if fdom == src_dom_id {
                            if let Some(ref ff) = c.ff_info {
                                for ib in ff.d_bits.iter().copied().chain(ff.en_bit) {
                                    if !ib.is_const() && seen.insert((ib, hop + 1)) {
                                        queue.push_back((ib, hop + 1));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            None => {}
        }
    }
    hits.into_iter().collect()
}

fn find_forward_dst_output_bit(
    nl: &Netlist,
    setup: &SetupResult,
    dst_dom_id: DomainId,
    tail_q: BitId,
) -> Option<(String, u32)> {
    let mut queue: VecDeque<(BitId, usize)> = VecDeque::from([(tail_q, 0)]);
    let mut seen: HashSet<(BitId, usize)> = HashSet::from([(tail_q, 0)]);
    while let Some((cur, hop)) = queue.pop_front() {
        if let Some(out_sinks) = nl.output_port_sinks.get(&cur) {
            for &(pidx, bpos) in out_sinks {
                let p = &nl.ports[pidx as usize];
                if p.bits.len() == 1 {
                    return Some((p.name.clone(), p.bits[bpos as usize].0));
                }
            }
        }
        for sink in nl.sinks_of(cur) {
            let c = nl.cell(sink.cell_id);
            let pin = c
                .inputs
                .get(sink.pin_idx as usize)
                .map(|(n, _)| n.as_str())
                .unwrap_or("");
            if c.kind.is_combinational() && seen.len() < 1024 {
                for (_, outs) in &c.outputs {
                    for &ob in outs {
                        if !ob.is_const() && seen.insert((ob, hop)) {
                            queue.push_back((ob, hop));
                        }
                    }
                }
            } else if c.kind.is_flop()
                && hop < 2
                && !matches!(pin, "CLK" | "C" | "ARST" | "CLR" | "SET")
            {
                if let Some((fdom, _)) = single_flop_domain(setup, sink.cell_id) {
                    if fdom == dst_dom_id {
                        if let Some(ref ff) = c.ff_info {
                            for &qb in &ff.q_bits {
                                if !qb.is_const() && seen.insert((qb, hop + 1)) {
                                    queue.push_back((qb, hop + 1));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

fn gen_pulse(
    nl: &Netlist,
    setup: &SetupResult,
    plan: &CdcPlan,
    deadline: Option<Instant>,
    budget_exhausted: &mut bool,
    out: &mut Vec<FormalObligation>,
) {
    let mut idx = 0usize;
    let bus_src_bits: HashSet<u32> = plan
        .sync_buses
        .iter()
        .flat_map(|b| b.src_bit_ids.iter().copied())
        .collect();
    let qual_ids: HashSet<&str> = plan
        .payload_crossings
        .iter()
        .flat_map(|p| p.qualifier_sources.iter().map(String::as_str))
        .collect();

    for c in &plan.sync_chains {
        if *budget_exhausted || deadline.is_some_and(|dl| Instant::now() >= dl) {
            *budget_exhausted = true;
            break;
        }
        if c.scheme == SyncScheme::ResetSync
            || bus_src_bits.contains(&c.src_bit_id)
            || qual_ids.contains(c.chain_id.as_str())
        {
            continue;
        }
        let (Some(&src_dom), Some(&dst_dom)) = (
            setup.domain_map.domain_by_name.get(&c.src_domain),
            setup.domain_map.domain_by_name.get(&c.dst_domain),
        ) else {
            continue;
        };
        let return_tails: HashSet<BitId> = plan
            .sync_chains
            .iter()
            .filter(|r| r.dst_domain == c.src_domain)
            .map(|r| BitId(r.tail_q_bit_id))
            .collect();
        if same_domain_cone_reaches(nl, setup, src_dom, &return_tails, &[BitId(c.src_bit_id)], 2) {
            continue;
        }

        let inputs = find_driving_data_inputs(nl, setup, src_dom, BitId(c.src_bit_id));
        if inputs.len() != 1 {
            continue;
        }
        let (src_input_port, src_input_bit) = inputs.into_iter().next().unwrap();
        let Some((sink_name, dst_bit)) =
            find_forward_dst_output_bit(nl, setup, dst_dom, BitId(c.tail_q_bit_id))
        else {
            continue;
        };

        let hint_s1 = c.stage_cell_ids.first().copied().map(CellId);
        let (Some(src_clk), Some(dst_clk)) = (
            domain_clock_probe_for_bits(nl, setup, &c.src_domain, &[c.src_bit_id]),
            domain_clock_probe(nl, setup, &c.dst_domain, hint_s1),
        ) else {
            continue;
        };

        let ts = setup.domain_map.domains[src_dom.0 as usize].period_ns;
        let td = setup.domain_map.domains[dst_dom.0 as usize].period_ns;
        let ratio_bound = |num: f64, den: f64| -> Option<u32> {
            let r = (num / den).ceil();
            if r.is_finite() && r <= 16.0 {
                Some((r as u32).max(1))
            } else {
                None
            }
        };
        let (max_src_per_dst, max_dst_per_src) = match (ts, td) {
            (Some(s), Some(d)) if s > 0.0 && d > 0.0 => (ratio_bound(d, s), ratio_bound(s, d)),
            _ => (None, None),
        };
        let max_dst_latency = (c.depth as u32) + 3;

        let spec = ObligationSpec::Pulse {
            src_input_port,
            src_input_bit,
            dst_bit,
            src_clk,
            dst_clk,
            max_src_per_dst,
            max_dst_per_src,
            max_dst_latency,
        };
        let (equiv_key, full_equiv_key) = unkeyed_pair(out.len());
        idx += 1;
        let id = format!("{}:{idx}", ObligationKind::Pulse.id());
        out.push(FormalObligation {
            id,
            kind: ObligationKind::Pulse,
            src_domain: c.src_domain.clone(),
            dst_domain: c.dst_domain.clone(),
            sink: sink_name.clone(),
            spec,
            equiv_key,
            full_equiv_key,
            depth_hint: 24 + 2 * (max_src_per_dst.unwrap_or(16) as usize + 2 * c.depth + 6),
            src_loc: c.src_loc.clone(),
        });
    }
}
