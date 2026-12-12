//! Parallel cross-domain path enumerator and CDC rule engine (`CDC-001..011`, `CDC-SDC`, `CDC-BBX`).

use crate::ir::netlist::{BitDriver, BitId, CellId, CellKind, Netlist, PortDir};
use crate::model::{
    ClockRelation, Finding, PayloadCrossing, ReconvergencePoint, RunProfile, Severity, SyncScheme,
    UnclassifiedCrossing,
};
use crate::setup::census::{reaches_only_async_reset_controls, SetupResult};
use crate::setup::clock_tree::ClockAssignStatus;
use crate::setup::domain_map::DomainId;
use crate::structural::sync_detect::{
    bit_has_attr_ci, canonical_equivalence_key, cell_or_q_has_attr_ci, is_quasi_static_bit,
    peel_buf_only, peel_hold_mux, single_flop_domain, sinks_through_srst,
    strip_trailing_bit_index, StructuralOptions, SyncDetectionResult,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

#[derive(Debug, Default)]
pub struct RulesOutput {
    pub hard_violations: Vec<Finding>,
    pub payload_crossings: Vec<PayloadCrossing>,
    pub reconvergences: Vec<ReconvergencePoint>,
    pub unclassified_crossings: Vec<UnclassifiedCrossing>,
    pub truncated_cones: usize,
}

/// Evaluate `CDC-001..011`, `CDC-SDC`, & `CDC-BBX` across all sequential sinks, latches,
/// clock networks, top-level I/O boundaries, and blackbox boundaries (parallelized across
/// destination FFs with `std::thread::scope`).
pub fn evaluate_cdc_rules(
    nl: &Netlist,
    setup: &SetupResult,
    syncs: &SyncDetectionResult,
    opts: &StructuralOptions,
) -> RulesOutput {
    let dm = &setup.domain_map;

    // Over-approximate unsync source-domain bitmasks in one O(E) forward pass
    // so same-domain FF/enable bits skip backward BFS in a single bitwise AND.
    let fast_masks = compute_unsync_domain_masks(nl, setup, syncs);
    let fast_masks_ref = &fast_masks;

    // Parallel scan across destination FF cells (capped at <= 3 workers).
    let n_threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 3))
        .unwrap_or(1);
    let chunk_size = nl.flop_cells.len().div_ceil(n_threads).max(64);

    let chunk_results: Vec<ChunkAcc> = std::thread::scope(|s| {
        let mut handles = Vec::new();
        for chunk in nl.flop_cells.chunks(chunk_size) {
            handles.push(
                s.spawn(move || analyze_flop_chunk(nl, setup, syncs, opts, fast_masks_ref, chunk)),
            );
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    let mut out = RulesOutput::default();
    let mut payload_map: BTreeMap<(String, String, String, String, u32), PayloadAgg> =
        BTreeMap::new();
    let mut reconv_seen: BTreeSet<(String, String, String, Vec<String>)> = BTreeSet::new();
    let mut violation_seen: HashSet<String> = HashSet::new();
    let mut unclass_seen: BTreeSet<(String, String, String, String, bool)> = BTreeSet::new();

    for acc in chunk_results {
        out.truncated_cones += acc.truncated_cones;
        for f in acc.findings {
            if violation_seen.insert(f.fingerprint()) {
                out.hard_violations.push(f);
            }
        }
        for p in acc.raw_payloads {
            let key = (
                p.src_domain.clone(),
                p.dst_domain.clone(),
                p.src_base.clone(),
                p.dst_base.clone(),
                p.dst_cell_id,
            );
            let entry = payload_map.entry(key).or_insert_with(|| PayloadAgg {
                src_kind: p.src_kind,
                scheme: p.scheme,
                width: 0,
                qualifiers: BTreeSet::new(),
                src_loc: p.src_loc,
            });
            entry.width += 1;
            for q in p.qualifiers {
                entry.qualifiers.insert(q);
            }
        }
        for r in acc.reconvergences {
            let key = (
                r.src_domain.clone(),
                r.dst_domain.clone(),
                r.sink.clone(),
                r.sync_groups.clone(),
            );
            if reconv_seen.insert(key) {
                out.reconvergences.push(r);
            }
        }
        for u in acc.unclassified {
            let key = (
                u.src_domain.clone(),
                u.dst_domain.clone(),
                u.src_name.clone(),
                u.dst_name.clone(),
                u.via_control_cone,
            );
            if unclass_seen.insert(key) {
                out.unclassified_crossings.push(u);
            }
        }
    }

    for (idx, ((src_d, dst_d, src_base, dst_base, dst_cid), agg)) in
        payload_map.into_iter().enumerate()
    {
        out.payload_crossings.push(PayloadCrossing {
            crossing_id: format!("pay_{}", idx + 1),
            src_kind: agg.src_kind,
            src_name: src_base.clone(),
            src_domain: src_d,
            dst_domain: dst_d,
            dst_name: dst_base,
            dst_cell_id: dst_cid,
            width: agg.width,
            scheme: agg.scheme,
            qualifier_sources: agg.qualifiers.into_iter().collect(),
            equivalence_key: canonical_equivalence_key(&src_base),
            src_loc: agg.src_loc,
        });
    }

    check_memory_ports(
        nl,
        setup,
        syncs,
        opts,
        fast_masks_ref,
        &mut out,
        &mut violation_seen,
    );
    check_clock_network_rules(nl, setup, opts, &mut out, &mut violation_seen);
    check_latch_crossings(nl, setup, opts, &mut out, &mut violation_seen);

    for &cid in &nl.blackbox_cells {
        if syncs.recognized_primitive_cells.contains(&cid) {
            continue;
        }
        let cell = nl.cell(cid);
        let is_retained = nl.retained_hierarchy_cells.contains(&cid);
        let mut input_clk_doms = BTreeSet::new();
        for (_, bits) in &cell.inputs {
            for &b in bits {
                if let Some(doms) = dm.bit_to_clock_domains.get(&peel_buf_only(nl, b)) {
                    for &d in doms {
                        input_clk_doms.insert(d);
                    }
                }
            }
        }
        if opts.profile == RunProfile::Benchmark || input_clk_doms.len() > 1 {
            let names: Vec<&str> = input_clk_doms.iter().map(|&d| dm.domain_name(d)).collect();
            let detail = if is_retained && opts.profile == RunProfile::Benchmark {
                format!(
                    "unflattened submodule instance `{}` (`{}`) retained in netlist; benchmark mode requires flat analysis",
                    cell.name, cell.type_name
                )
            } else if input_clk_doms.len() > 1 {
                format!(
                    "blackbox instance `{}` (`{}`) receives multiple clocks [{}]; flatten, register via --sync-primitive, or waive CDC-BBX",
                    cell.name,
                    cell.type_name,
                    names.join(", ")
                )
            } else {
                format!(
                    "unrecognized blackbox instance `{}` (`{}`) forbidden in benchmark mode",
                    cell.name, cell.type_name
                )
            };
            let f = Finding::structural(
                Severity::Error,
                "CDC-BBX",
                None,
                None,
                Some(cell.type_name.clone()),
                cell.name.clone(),
                detail,
                cell.src.clone(),
            );
            if violation_seen.insert(f.fingerprint()) {
                out.hard_violations.push(f);
            }
        }
    }

    check_output_reconvergence(nl, setup, syncs, opts, &mut out, &mut reconv_seen);
    check_unconstrained_inputs(nl, setup, opts, &mut out, &mut violation_seen);
    check_output_port_contracts(nl, setup, syncs, opts, &mut out, &mut violation_seen);

    out.reconvergences.sort_by(|a, b| {
        (&a.src_domain, &a.dst_domain, &a.sink).cmp(&(&b.src_domain, &b.dst_domain, &b.sink))
    });
    for (idx, r) in out.reconvergences.iter_mut().enumerate() {
        r.reconv_id = format!("reconv_{}", idx + 1);
    }

    out.unclassified_crossings.sort_by(|a, b| {
        (
            &a.src_domain,
            &a.dst_domain,
            &a.src_name,
            &a.dst_name,
            a.dst_cell_id,
            a.via_control_cone,
        )
            .cmp(&(
                &b.src_domain,
                &b.dst_domain,
                &b.src_name,
                &b.dst_name,
                b.dst_cell_id,
                b.via_control_cone,
            ))
    });
    for (idx, u) in out.unclassified_crossings.iter_mut().enumerate() {
        u.crossing_id = format!("unclass_{}", idx + 1);
    }

    out
}

#[derive(Default)]
struct ChunkAcc {
    findings: Vec<Finding>,
    raw_payloads: Vec<RawPayload>,
    reconvergences: Vec<ReconvergencePoint>,
    unclassified: Vec<UnclassifiedCrossing>,
    truncated_cones: usize,
}

struct RawPayload {
    src_kind: String,
    src_base: String,
    src_domain: String,
    dst_domain: String,
    dst_base: String,
    dst_cell_id: u32,
    scheme: SyncScheme,
    qualifiers: Vec<String>,
    src_loc: Option<String>,
}

struct PayloadAgg {
    src_kind: String,
    scheme: SyncScheme,
    width: usize,
    qualifiers: BTreeSet<String>,
    src_loc: Option<String>,
}

pub(crate) struct UnsyncDomainMasks {
    words: usize,
    bit_mask: Vec<u64>,
    async_peers: Vec<u64>,
}

impl UnsyncDomainMasks {
    #[inline]
    pub(crate) fn may_reach_async(&self, bit: BitId, dst_dom: DomainId) -> bool {
        if bit.is_const() {
            return false;
        }
        let b_off = bit.index().saturating_mul(self.words);
        let p_off = (dst_dom.0 as usize).saturating_mul(self.words);
        let (Some(bs), Some(ps)) = (
            self.bit_mask.get(b_off..b_off + self.words),
            self.async_peers.get(p_off..p_off + self.words),
        ) else {
            return true;
        };
        bs.iter().zip(ps.iter()).any(|(&b, &p)| (b & p) != 0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
struct DomSet {
    lo: u64,
    hi: Vec<u64>,
}

impl DomSet {
    #[inline]
    fn empty() -> Self {
        Self::default()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.lo == 0 && self.hi.iter().all(|&w| w == 0)
    }

    #[inline]
    fn insert(&mut self, d: DomainId) {
        let i = d.0 as usize;
        if i < 64 {
            self.lo |= 1u64 << i;
        } else {
            let w = i / 64 - 1;
            if self.hi.len() <= w {
                self.hi.resize(w + 1, 0);
            }
            self.hi[w] |= 1u64 << (i % 64);
        }
    }

    #[inline]
    fn contains(&self, d: DomainId) -> bool {
        let i = d.0 as usize;
        if i < 64 {
            (self.lo & (1u64 << i)) != 0
        } else {
            self.hi
                .get(i / 64 - 1)
                .is_some_and(|&w| (w & (1u64 << (i % 64))) != 0)
        }
    }

    #[inline]
    fn union_with(&self, rhs: &Self) -> Self {
        let lo = self.lo | rhs.lo;
        if self.hi.is_empty() && rhs.hi.is_empty() {
            return Self { lo, hi: Vec::new() };
        }
        let n = self.hi.len().max(rhs.hi.len());
        let mut hi = Vec::with_capacity(n);
        for i in 0..n {
            let a = self.hi.get(i).copied().unwrap_or(0);
            let b = rhs.hi.get(i).copied().unwrap_or(0);
            hi.push(a | b);
        }
        Self { lo, hi }
    }

    #[inline]
    fn intersect_with(&self, rhs: &Self) -> Self {
        let lo = self.lo & rhs.lo;
        let n = self.hi.len().min(rhs.hi.len());
        if n == 0 {
            return Self { lo, hi: Vec::new() };
        }
        let mut hi = Vec::with_capacity(n);
        for i in 0..n {
            hi.push(self.hi[i] & rhs.hi[i]);
        }
        while hi.last() == Some(&0) {
            hi.pop();
        }
        Self { lo, hi }
    }
}

fn compute_unsync_domain_masks(
    nl: &Netlist,
    setup: &SetupResult,
    syncs: &SyncDetectionResult,
) -> UnsyncDomainMasks {
    let dm = &setup.domain_map;
    let words = dm.domains.len().div_ceil(64).max(1);
    let set_dom = |slice: &mut [u64], d: DomainId| {
        let i = d.0 as usize;
        if let Some(slot) = slice.get_mut(i / 64) {
            *slot |= 1u64 << (i % 64);
        }
    };

    let mut async_peers = vec![0u64; dm.domains.len() * words];
    for a in &dm.domains {
        let off = (a.id.0 as usize) * words;
        for b in &dm.domains {
            if dm.relation(a.id, b.id) == ClockRelation::Asynchronous {
                set_dom(&mut async_peers[off..off + words], b.id);
            }
        }
    }

    let mut bit_mask = vec![0u64; nl.num_bits * words];
    let mut queue = VecDeque::new();
    let record_domains =
        |bit: BitId, mask: &[u64], bit_mask: &mut [u64], queue: &mut VecDeque<BitId>| {
            if bit.is_const() || mask.iter().all(|&w| w == 0) {
                return;
            }
            let off = bit.index() * words;
            let dst = &mut bit_mask[off..off + words];
            let mut changed = false;
            for (slot, &m) in dst.iter_mut().zip(mask.iter()) {
                let next = *slot | m;
                if next != *slot {
                    *slot = next;
                    changed = true;
                }
            }
            if changed {
                queue.push_back(bit);
            }
        };
    let mut single_buf = vec![0u64; words];
    let record_single = |bit: BitId,
                         dom: DomainId,
                         single_buf: &mut [u64],
                         bit_mask: &mut [u64],
                         queue: &mut VecDeque<BitId>| {
        single_buf.fill(0);
        set_dom(single_buf, dom);
        record_domains(bit, single_buf, bit_mask, queue);
    };

    for &cid in &nl.flop_cells {
        let Some((dom, _)) = single_flop_domain(setup, cid) else {
            continue;
        };
        if let Some(ref ff) = nl.cell(cid).ff_info {
            for &qb in &ff.q_bits {
                if !syncs.sync_tail_sources.contains_key(&qb) {
                    record_single(qb, dom, &mut single_buf, &mut bit_mask, &mut queue);
                }
            }
        }
    }

    // A synchronizer tail belongs to its destination domain, not the foreign launch domain.
    for (&tb, &(_, tail_dom, _)) in &syncs.sync_tail_sources {
        record_single(tb, tail_dom, &mut single_buf, &mut bit_mask, &mut queue);
    }

    for (&bit, &dom) in &dm.input_port_bit_domain {
        if !syncs.sync_tail_sources.contains_key(&bit) {
            record_single(bit, dom, &mut single_buf, &mut bit_mask, &mut queue);
        }
    }

    // Memory read data carries every write domain of `MEMID` plus any synchronous read port's clock domain.
    let wr_doms_by_memid = collect_mem_write_domains(nl, setup);
    let mut wr_mask = vec![0u64; words];
    let mut slice_mask = vec![0u64; words];
    for &cid in &nl.mem_cells {
        let cell = nl.cell(cid);
        if !matches!(cell.kind, CellKind::MemV2 | CellKind::MemRdV2) {
            continue;
        }
        let Some(ref mem) = cell.mem_info else {
            continue;
        };
        wr_mask.fill(0);
        if let Some(wdoms) = wr_doms_by_memid.get(mem.memid.trim_start_matches('\\')) {
            for &d in wdoms {
                set_dom(&mut wr_mask, d);
            }
        }
        let w = mem_param_usize(cell, "WIDTH", 1).max(1);
        for (_, out_bits) in &cell.outputs {
            for (bpos, &ob) in out_bits.iter().enumerate() {
                let rport = if cell.kind == CellKind::MemRdV2 {
                    0
                } else {
                    bpos / w
                };
                let clocked = mem
                    .port_clocks
                    .iter()
                    .find(|p| !p.is_write && p.port_index == rport)
                    .is_some_and(|p| p.clocked);
                slice_mask.copy_from_slice(&wr_mask);
                if clocked {
                    if let Some(ClockAssignStatus::Assigned { domains, .. }) = setup
                        .clock_tree
                        .mem_port_assignments
                        .get(&(cid, false, rport))
                    {
                        for &rd in domains {
                            set_dom(&mut slice_mask, rd);
                        }
                    }
                }
                record_domains(ob, &slice_mask, &mut bit_mask, &mut queue);
            }
        }
    }

    let mut cur_mask = vec![0u64; words];
    while let Some(bit) = queue.pop_front() {
        let off = bit.index() * words;
        cur_mask.copy_from_slice(&bit_mask[off..off + words]);
        for sink in nl.sinks_of(bit) {
            let cell = nl.cell(sink.cell_id);
            let unclocked_memrd = cell.kind == CellKind::MemRdV2
                && cell
                    .mem_info
                    .as_ref()
                    .and_then(|mi| mi.port_clocks.first())
                    .is_some_and(|pc| !pc.clocked);
            if cell.kind.is_combinational() || unclocked_memrd {
                for (_, out_bits) in &cell.outputs {
                    for &ob in out_bits {
                        record_domains(ob, &cur_mask, &mut bit_mask, &mut queue);
                    }
                }
            } else if cell.kind == CellKind::MemV2 {
                let Some(ref mi) = cell.mem_info else {
                    continue;
                };
                let w = mem_param_usize(cell, "WIDTH", 1).max(1);
                for (_, out_bits) in &cell.outputs {
                    for (bpos, &ob) in out_bits.iter().enumerate() {
                        let rport = bpos / w;
                        let unclocked = mi
                            .port_clocks
                            .iter()
                            .find(|p| !p.is_write && p.port_index == rport)
                            .is_some_and(|p| !p.clocked);
                        if unclocked {
                            record_domains(ob, &cur_mask, &mut bit_mask, &mut queue);
                        }
                    }
                }
            }
        }
    }

    UnsyncDomainMasks {
        words,
        bit_mask,
        async_peers,
    }
}

#[derive(Debug, Clone)]
struct ForeignSource {
    leaf_bit: BitId,
    src_bit: Option<BitId>,
    src_domain: DomainId,
    src_name: String,
    src_kind: &'static str,
    comb_hops: usize,
    is_static: bool,
    via_qualified_mux: bool,
    mux_qualifiers: Vec<String>,
    /// Synchronized qualifiers from `src_domain` that strictly mask this foreign source
    /// on EVERY combinational path from the traced cone root to the source leaf
    /// (via clean `$logic_and` / `$and` / constant-branch `$mux` gating).
    masked_by_qualifiers: Vec<String>,
}

fn analyze_flop_chunk(
    nl: &Netlist,
    setup: &SetupResult,
    syncs: &SyncDetectionResult,
    opts: &StructuralOptions,
    fast_masks: &UnsyncDomainMasks,
    flop_chunk: &[CellId],
) -> ChunkAcc {
    let dm = &setup.domain_map;
    let mut acc = ChunkAcc::default();
    // Chunk-level cache for bounded SAT control-cone masking queries:
    // `(ctrl_bit, outer_guards, src_dom, leaf_bit) -> Some(qualifiers)` if masked, else `None`.
    let mut sat_mask_cache: HashMap<(BitId, Vec<(BitId, bool)>, DomainId, BitId), Option<Vec<String>>> =
        HashMap::new();
    let mut sat_queries_left: usize = 512;

    for &dst_cid in flop_chunk {
        let Some((dst_dom, dst_edge)) = single_flop_domain(setup, dst_cid) else {
            continue;
        };
        let dst_cell = nl.cell(dst_cid);
        let Some(ref ff) = dst_cell.ff_info else {
            continue;
        };
        let width = ff.d_bits.len().min(ff.q_bits.len());

        // Cache shared enable-bit traces across bits of the same wide FF cell.
        let mut cell_en_cache: HashMap<BitId, Vec<ForeignSource>> = HashMap::new();

        for bit_pos in 0..width {
            if syncs.handled_ff_bits.contains(&(dst_cid, bit_pos as u32)) {
                continue;
            }
            let q_bit = ff.q_bits[bit_pos];
            let dst_label = nl.bit_label(q_bit);
            let dst_base = strip_trailing_bit_index(&dst_label).to_string();
            let hold = peel_hold_mux(nl, dst_cid, bit_pos);

            let mut enable_qualifiers: BTreeMap<DomainId, BTreeSet<String>> = BTreeMap::new();
            let mut enable_foreign_sources: Vec<(
                BitId,
                ForeignSource,
                Option<BTreeSet<String>>,
                Vec<(BitId, bool)>,
            )> = Vec::new();
            let mut srst_qualified = false;
            let eval_path_guards =
                |guards: &[(BitId, bool)]| -> BTreeMap<DomainId, BTreeSet<String>> {
                    let mut gmap: BTreeMap<DomainId, BTreeSet<String>> = BTreeMap::new();
                    for &(gb, active_when_one) in guards {
                        // If `active_when_one == true`, forcing `gb == 0` (`force_one = false`) disables the branch.
                        // If `active_when_one == false`, forcing `gb == 1` (`force_one = true`) disables the branch.
                        let _ = conj_clean_mask_bit(
                            nl,
                            gb,
                            dst_dom,
                            syncs,
                            fast_masks,
                            &mut gmap,
                            !active_when_one,
                            16,
                        );
                    }
                    gmap
                };
            for (idx, &en_bit) in hold.enable_bits.iter().enumerate() {
                syncs.collect_qualifiers_for(en_bit, &mut enable_qualifiers);
                if fast_masks.may_reach_async(en_bit, dst_dom) {
                    let cached = cell_en_cache.entry(en_bit).or_insert_with(|| {
                        let (srcs, trunc) = trace_foreign_sources(
                            nl, setup, syncs, dst_dom, en_bit, opts, fast_masks,
                        );
                        if trunc {
                            acc.truncated_cones += 1;
                        }
                        srcs
                    });
                    let raw_guards = hold.enable_guards.get(idx).cloned().unwrap_or_default();
                    let gmap = eval_path_guards(&raw_guards);
                    for fs in cached.iter() {
                        let outer_q = gmap.get(&fs.src_domain).cloned();
                        enable_foreign_sources.push((
                            en_bit,
                            fs.clone(),
                            outer_q,
                            raw_guards.clone(),
                        ));
                    }
                }
            }
            let en_gates_srst = ff.en_bit.is_some()
                && (dst_cell.kind != CellKind::Sdffe
                    || mem_param_usize(dst_cell, "SRST_OVER_CE", 0) == 0);
            for (idx, &sr_bit) in hold.srst_bits.iter().enumerate() {
                let before = enable_qualifiers.len();
                syncs.collect_qualifiers_for(sr_bit, &mut enable_qualifiers);
                srst_qualified |= enable_qualifiers.len() > before;
                if fast_masks.may_reach_async(sr_bit, dst_dom) {
                    let cached = cell_en_cache.entry(sr_bit).or_insert_with(|| {
                        let (srcs, trunc) = trace_foreign_sources(
                            nl, setup, syncs, dst_dom, sr_bit, opts, fast_masks,
                        );
                        if trunc {
                            acc.truncated_cones += 1;
                        }
                        srcs
                    });
                    let mut raw_guards = hold.srst_guards.get(idx).cloned().unwrap_or_default();
                    let mut gmap = eval_path_guards(&raw_guards);
                    if en_gates_srst {
                        if let Some(en_b) = ff.en_bit.filter(|b| !b.is_const()) {
                            raw_guards.push((en_b, ff.en_active_high));
                            let _ = conj_clean_mask_bit(
                                nl,
                                en_b,
                                dst_dom,
                                syncs,
                                fast_masks,
                                &mut gmap,
                                !ff.en_active_high,
                                16,
                            );
                        }
                    }
                    for fs in cached.iter() {
                        let outer_q = gmap.get(&fs.src_domain).cloned();
                        enable_foreign_sources.push((
                            sr_bit,
                            fs.clone(),
                            outer_q,
                            raw_guards.clone(),
                        ));
                    }
                }
            }

            // Batch SAT non-interference fallback for any syntactically unmasked control-cone
            // foreign sources (e.g. multi-domain crosspoint FIFO muxed by a round-robin arbiter,
            // or 2-way merge mux `pick0 ? s0 : s1` conjoined with `pop = pick0 | pick1`).
            {
                let mut unmasked_groups: HashMap<(BitId, Vec<(BitId, bool)>, DomainId), Vec<BitId>> =
                    HashMap::new();
                for (ctrl_bit, fs, outer_quals, raw_guards) in &enable_foreign_sources {
                    if fs.is_static {
                        continue;
                    }
                    let syntactically_masked = !fs.masked_by_qualifiers.is_empty()
                        || outer_quals.as_ref().is_some_and(|s| !s.is_empty());
                    if syntactically_masked {
                        continue;
                    }
                    let key = (*ctrl_bit, raw_guards.clone(), fs.src_domain, fs.leaf_bit);
                    if sat_mask_cache.contains_key(&key) {
                        continue;
                    }
                    unmasked_groups
                        .entry((*ctrl_bit, raw_guards.clone(), fs.src_domain))
                        .or_default()
                        .push(fs.leaf_bit);
                }
                for ((ctrl_bit, raw_guards, src_dom), mut leaves) in unmasked_groups {
                    if sat_queries_left == 0 {
                        break;
                    }
                    leaves.sort_by_key(|b| b.0);
                    leaves.dedup();
                    let leaf_set: HashSet<BitId> = leaves.iter().copied().collect();
                    sat_queries_left = sat_queries_left.saturating_sub(1);
                    let batch_res = crate::structural::sat_mask::sat_prove_control_masked(
                        nl,
                        dst_dom,
                        src_dom,
                        ctrl_bit,
                        &raw_guards,
                        &leaf_set,
                        syncs,
                        fast_masks,
                    );
                    if batch_res.is_some() || leaves.len() == 1 || leaves.len() > 16 {
                        for lb in leaves {
                            sat_mask_cache.insert(
                                (ctrl_bit, raw_guards.clone(), src_dom, lb),
                                batch_res.clone(),
                            );
                        }
                    } else {
                        // Batch was SAT/Unknown with a small set of leaves: check each leaf
                        // individually so masked FIFOs are not blamed when a sibling FIFO leaks.
                        for lb in leaves {
                            if sat_queries_left == 0 {
                                sat_mask_cache.insert(
                                    (ctrl_bit, raw_guards.clone(), src_dom, lb),
                                    None,
                                );
                                continue;
                            }
                            sat_queries_left = sat_queries_left.saturating_sub(1);
                            let single: HashSet<BitId> = std::iter::once(lb).collect();
                            let res = crate::structural::sat_mask::sat_prove_control_masked(
                                nl,
                                dst_dom,
                                src_dom,
                                ctrl_bit,
                                &raw_guards,
                                &single,
                                syncs,
                                fast_masks,
                            );
                            sat_mask_cache.insert((ctrl_bit, raw_guards.clone(), src_dom, lb), res);
                        }
                    }
                }
            }

            // Unsynchronized foreign signal entering enable/control cone -> CDC-001 + Unclassified(via_control_cone=true),
            // UNLESS it is strictly masked on all paths by a clean synchronized qualifier from its own source domain
            // (e.g. `if (fifo_pop && fifo_rdata[0]) cnt <= cnt + 1;` or nested `if (fifo_pop) if (fifo_rdata[0]) ...`),
            // in which case it is recorded as a qualified payload crossing (`CDC-007`).
            let fp = &setup.path_exceptions;
            let exempt_line =
                |fs: &ForeignSource, dst_lane: Option<usize>, is_data: bool, entry_bit: BitId| {
                    if fp.is_empty() {
                        None
                    } else {
                        fp.exempt_line(
                            nl,
                            fs.src_bit,
                            fs.src_domain,
                            dst_cid,
                            dst_lane,
                            is_data,
                            Some(entry_bit),
                            dst_dom,
                        )
                    }
                };
            for (ctrl_bit, fs, outer_quals, raw_guards) in &enable_foreign_sources {
                if fs.is_static {
                    continue;
                }
                let src_base = strip_trailing_bit_index(&fs.src_name).to_string();
                if let Some(sdc_line) = exempt_line(fs, Some(bit_pos), false, *ctrl_bit) {
                    acc.findings.push(Finding::structural(
                        Severity::Info,
                        "CDC-SDC",
                        Some(dm.domain_name(fs.src_domain).to_string()),
                        Some(dm.domain_name(dst_dom).to_string()),
                        Some(src_base),
                        dst_base.clone(),
                        format!("crossing exempted by object-level set_false_path (SDC line {sdc_line})"),
                        dst_cell.src.clone(),
                    ));
                    continue;
                }
                let mut masked_quals: Vec<String> = fs.masked_by_qualifiers.clone();
                if let Some(oq) = outer_quals {
                    for q in oq {
                        if !masked_quals.contains(q) {
                            masked_quals.push(q.clone());
                        }
                    }
                }
                if masked_quals.is_empty() {
                    if let Some(Some(sat_qs)) = sat_mask_cache.get(&(
                        *ctrl_bit,
                        raw_guards.clone(),
                        fs.src_domain,
                        fs.leaf_bit,
                    )) {
                        masked_quals.extend(sat_qs.iter().cloned());
                    }
                }
                if !masked_quals.is_empty() {
                    let scheme = classify_payload_scheme(
                        syncs,
                        fs.src_domain,
                        dst_dom,
                        fs.src_kind,
                        &masked_quals,
                    );
                    acc.raw_payloads.push(RawPayload {
                        src_kind: fs.src_kind.to_string(),
                        src_base,
                        src_domain: dm.domain_name(fs.src_domain).to_string(),
                        dst_domain: dm.domain_name(dst_dom).to_string(),
                        dst_base: dst_base.clone(),
                        dst_cell_id: dst_cid.0,
                        scheme,
                        qualifiers: masked_quals,
                        src_loc: dst_cell.src.clone(),
                    });
                    continue;
                }
                acc.unclassified.push(UnclassifiedCrossing {
                    crossing_id: String::new(),
                    src_kind: fs.src_kind.to_string(),
                    src_name: src_base.clone(),
                    src_domain: dm.domain_name(fs.src_domain).to_string(),
                    dst_domain: dm.domain_name(dst_dom).to_string(),
                    dst_name: dst_base.clone(),
                    dst_cell_id: dst_cid.0,
                    via_control_cone: true,
                    equivalence_key: canonical_equivalence_key(&src_base),
                    src_loc: dst_cell.src.clone(),
                });
                acc.findings.push(Finding::structural(
                    Severity::Error,
                    "CDC-001",
                    Some(dm.domain_name(fs.src_domain).to_string()),
                    Some(dm.domain_name(dst_dom).to_string()),
                    Some(src_base),
                    dst_base.clone(),
                    format!(
                        "unsynchronized cross-domain signal `{}` ({} -> {}) enters control/enable cone of `{}`",
                        fs.src_name,
                        dm.domain_name(fs.src_domain),
                        dm.domain_name(dst_dom),
                        dst_label
                    ),
                    dst_cell.src.clone(),
                ));
            }

            // Reconvergence check on this FF's purely combinational D/SRST/EN cone (Ac_conv01 semantics)
            check_reconvergence_for_flop(
                nl,
                dm,
                syncs,
                dst_dom,
                &dst_base,
                dst_cell.src.clone(),
                ff.d_bits[bit_pos],
                ff.sync_rst_bit,
                &hold.enable_bits,
                &mut acc,
            );

            if !hold
                .data_bits
                .iter()
                .any(|&db| fast_masks.may_reach_async(db, dst_dom))
            {
                continue;
            }

            // Stage-1 of a 2-FF sync chain preceded by combinational logic triggers CDC-003.
            let feeds_clean_sync_stage2 = !hold.is_enabled
                && is_stage1_feeding_clean_stage2(
                    nl, setup, dst_dom, dst_edge, dst_cid, bit_pos, q_bit,
                );
            let gated = hold.is_enabled || srst_qualified;

            for &d_branch in &hold.data_bits {
                if !fast_masks.may_reach_async(d_branch, dst_dom) {
                    continue;
                }
                let (data_foreign, trunc) =
                    trace_foreign_sources(nl, setup, syncs, dst_dom, d_branch, opts, fast_masks);
                if trunc {
                    acc.truncated_cones += 1;
                }

                for fs in data_foreign {
                    if fs.is_static {
                        continue;
                    }
                    let src_dom_name = dm.domain_name(fs.src_domain).to_string();
                    let dst_dom_name = dm.domain_name(dst_dom).to_string();
                    let src_base = strip_trailing_bit_index(&fs.src_name).to_string();
                    if let Some(sdc_line) = exempt_line(&fs, Some(bit_pos), true, d_branch) {
                        acc.findings.push(Finding::structural(
                            Severity::Info,
                            "CDC-SDC",
                            Some(src_dom_name),
                            Some(dst_dom_name),
                            Some(src_base),
                            dst_base.clone(),
                            format!("crossing exempted by object-level set_false_path (SDC line {sdc_line})"),
                            dst_cell.src.clone(),
                        ));
                        continue;
                    }

                    let mut quals: Vec<String> = enable_qualifiers
                        .get(&fs.src_domain)
                        .map(|s| s.iter().cloned().collect())
                        .unwrap_or_default();
                    for mq in &fs.mux_qualifiers {
                        if !quals.contains(mq) {
                            quals.push(mq.clone());
                        }
                    }
                    for mq in &fs.masked_by_qualifiers {
                        if !quals.contains(mq) {
                            quals.push(mq.clone());
                        }
                    }

                    // Combinational logic directly before a 2-FF synchronizer -> CDC-003.
                    if feeds_clean_sync_stage2 && fs.comb_hops > 0 && quals.is_empty() {
                        acc.findings.push(Finding::structural(
                            Severity::Error,
                            "CDC-003",
                            Some(src_dom_name),
                            Some(dst_dom_name),
                            Some(src_base),
                            dst_base.clone(),
                            format!(
                                "combinational logic ({} gate hop(s)) on CDC path `{}` -> `{}` before synchronizer stage-1 (glitch hazard)",
                                fs.comb_hops, fs.src_name, dst_label
                            ),
                            dst_cell.src.clone(),
                        ));
                        continue;
                    }

                    // Qualified payload crossing (Async FIFO mem/array, MCP, Handshake) -> CDC-007.
                    if !quals.is_empty()
                        && (gated || fs.via_qualified_mux || !fs.masked_by_qualifiers.is_empty())
                    {
                        let scheme = classify_payload_scheme(
                            syncs,
                            fs.src_domain,
                            dst_dom,
                            fs.src_kind,
                            &quals,
                        );
                        acc.raw_payloads.push(RawPayload {
                            src_kind: fs.src_kind.to_string(),
                            src_base,
                            src_domain: src_dom_name,
                            dst_domain: dst_dom_name,
                            dst_base: dst_base.clone(),
                            dst_cell_id: dst_cid.0,
                            scheme,
                            qualifiers: quals,
                            src_loc: dst_cell.src.clone(),
                        });
                        continue;
                    }

                    // Unsynchronized crossing without valid synchronizer or qualifier -> CDC-001.
                    acc.findings.push(Finding::structural(
                        Severity::Error,
                        "CDC-001",
                        Some(src_dom_name),
                        Some(dst_dom_name),
                        Some(src_base),
                        dst_base.clone(),
                        format!(
                            "missing synchronizer on {} -> {} crossing: `{}` -> `{}` (comb hops: {})",
                            dm.domain_name(fs.src_domain),
                            dm.domain_name(dst_dom),
                            fs.src_name,
                            dst_label,
                            fs.comb_hops
                        ),
                        dst_cell.src.clone(),
                    ));
                }
            }
        }
    }

    acc
}

fn classify_payload_scheme(
    syncs: &SyncDetectionResult,
    src_dom: DomainId,
    dst_dom: DomainId,
    src_kind: &str,
    qualifiers: &[String],
) -> SyncScheme {
    let qualified_by_gray_bus = qualifiers.iter().any(|q| {
        syncs
            .sync_buses
            .iter()
            .any(|b| b.structural_gray_hint && b.bus_id == *q)
    });
    if src_kind == "mem" || qualified_by_gray_bus {
        SyncScheme::AsyncFifoMem
    } else if syncs.bidirectional_sync_pairs.contains(&(src_dom, dst_dom)) {
        SyncScheme::Handshake
    } else {
        SyncScheme::McpEnable
    }
}

/// Check if `q_bit` of `(stage1_cid, stage1_pos)` has single fanout to a clean same-domain, same-edge, un-enabled stage2 FF lane.
fn is_stage1_feeding_clean_stage2(
    nl: &Netlist,
    setup: &SetupResult,
    dst_dom: DomainId,
    dst_edge: crate::model::ClockEdge,
    stage1_cid: CellId,
    stage1_pos: usize,
    q_bit: BitId,
) -> bool {
    let (sinks, out_port_loaded) = sinks_through_srst(nl, setup, dst_dom, q_bit);
    if out_port_loaded || sinks.len() != 1 {
        return false;
    }
    let (next_cid, pin_idx, bit_pos) = sinks[0];
    if next_cid == stage1_cid && (bit_pos as usize) == stage1_pos {
        return false;
    }
    let next_cell = nl.cell(next_cid);
    if !next_cell.kind.is_flop() {
        return false;
    }
    let pin_name = next_cell
        .inputs
        .get(pin_idx as usize)
        .map(|(n, _)| n.as_str())
        .unwrap_or("");
    if pin_name != "D" {
        return false;
    }
    match single_flop_domain(setup, next_cid) {
        Some((d, e)) if d == dst_dom && e == dst_edge => {
            !peel_hold_mux(nl, next_cid, bit_pos as usize).is_enabled
        }
        _ => false,
    }
}

fn collect_mem_write_domains(nl: &Netlist, setup: &SetupResult) -> HashMap<String, Vec<DomainId>> {
    let mut map: HashMap<String, Vec<DomainId>> = HashMap::new();
    for &cid in &nl.mem_cells {
        let cell = nl.cell(cid);
        if !matches!(cell.kind, CellKind::MemV2 | CellKind::MemWrV2) {
            continue;
        }
        let Some(ref mem) = cell.mem_info else {
            continue;
        };
        let key = mem.memid.trim_start_matches('\\');
        for pc in &mem.port_clocks {
            if pc.is_write && pc.clocked {
                if let Some(ClockAssignStatus::Assigned { domains, .. }) = setup
                    .clock_tree
                    .mem_port_assignments
                    .get(&(cid, true, pc.port_index))
                {
                    let entry = map.entry(key.to_string()).or_default();
                    for &d in domains {
                        if !entry.contains(&d) {
                            entry.push(d);
                        }
                    }
                }
            }
        }
    }
    map
}

/// Collect clean (zero async-foreign-reachable) synchronized qualifiers from `bits`,
/// returning a domain set and recording qualifier names into `mask_qual_names`.
fn collect_clean_mask_qualifiers(
    nl: &Netlist,
    bits: &[BitId],
    dst_dom: DomainId,
    syncs: &SyncDetectionResult,
    fast_masks: &UnsyncDomainMasks,
    mask_qual_names: &mut BTreeMap<DomainId, BTreeSet<String>>,
) -> DomSet {
    if bits.is_empty() {
        return DomSet::empty();
    }
    if bits
        .iter()
        .any(|&b| !b.is_const() && fast_masks.may_reach_async(b, dst_dom))
    {
        return DomSet::empty();
    }
    let mut local_quals: BTreeMap<DomainId, BTreeSet<String>> = BTreeMap::new();
    for &b in bits {
        if !b.is_const() {
            syncs.collect_mask_qualifiers_for(nl, b, &mut local_quals);
        }
    }
    let mut mask = DomSet::empty();
    for (dom, names) in local_quals {
        if !names.is_empty() {
            mask.insert(dom);
            mask_qual_names.entry(dom).or_default().extend(names);
        }
    }
    mask
}

/// If an `$eq` / `$ne` / `$eqx` / `$nex` cell compares one variable operand against an all-0/1
/// constant operand (with any extra high bits on the wider constant side equal to 0 for unsigned
/// comparison), return `(var_pin_name, var_bits, const_ones)` of equal length.
pub(crate) fn const_cmp_operands<'a>(
    nl: &Netlist,
    cell: &'a crate::ir::netlist::Cell,
) -> Option<(&'static str, &'a [BitId], Vec<bool>)> {
    let a = cell.input_bits("A")?;
    let b = cell.input_bits("B")?;
    if a.is_empty() || b.is_empty() {
        return None;
    }
    let a_signed = mem_param_usize(cell, "A_SIGNED", 0) != 0;
    let b_signed = mem_param_usize(cell, "B_SIGNED", 0) != 0;
    if (a_signed || b_signed) && a.len() != b.len() {
        return None;
    }
    let parse_const = |bits: &[BitId]| -> Option<Vec<bool>> {
        let mut out = Vec::with_capacity(bits.len());
        for &bit in bits {
            let p = peel_buf_only(nl, bit);
            if p == BitId::CONST_0 {
                out.push(false);
            } else if p == BitId::CONST_1 {
                out.push(true);
            } else {
                return None;
            }
        }
        Some(out)
    };
    let try_pair = |var_pin: &'static str, var_bits: &'a [BitId], cst_bits: &[BitId]| {
        let cst = parse_const(cst_bits)?;
        if cst.len() > var_bits.len() && cst[var_bits.len()..].iter().any(|&v| v) {
            return None;
        }
        let mut aligned = Vec::with_capacity(var_bits.len());
        for i in 0..var_bits.len() {
            aligned.push(cst.get(i).copied().unwrap_or(false));
        }
        Some((var_pin, var_bits, aligned))
    };
    try_pair("A", a, b).or_else(|| try_pair("B", b, a))
}

/// Evaluate a N-ary union (OR of masks) or intersection (AND of masks) over `(bit, force_one)` items.
#[allow(clippy::too_many_arguments)]
fn eval_nary_conj_mask(
    nl: &Netlist,
    items: &[(BitId, bool)],
    take_union: bool,
    dst_dom: DomainId,
    syncs: &SyncDetectionResult,
    fast_masks: &UnsyncDomainMasks,
    out: &mut BTreeMap<DomainId, BTreeSet<String>>,
    depth: usize,
) -> DomSet {
    eval_nary_conj_mask_budget(
        nl, items, take_union, dst_dom, syncs, fast_masks, out, depth, 1,
    )
}

#[allow(clippy::too_many_arguments)]
fn eval_nary_conj_mask_budget(
    nl: &Netlist,
    items: &[(BitId, bool)],
    take_union: bool,
    dst_dom: DomainId,
    syncs: &SyncDetectionResult,
    fast_masks: &UnsyncDomainMasks,
    out: &mut BTreeMap<DomainId, BTreeSet<String>>,
    depth: usize,
    flop_budget: usize,
) -> DomSet {
    if items.is_empty() {
        return DomSet::empty();
    }
    if take_union {
        let mut acc = DomSet::empty();
        for &(ib, f1) in items {
            let m = conj_clean_mask_bit_budget(
                nl,
                ib,
                dst_dom,
                syncs,
                fast_masks,
                out,
                f1,
                depth,
                flop_budget,
            );
            acc = acc.union_with(&m);
        }
        return acc;
    }
    let mut acc_quals: BTreeMap<DomainId, BTreeSet<String>> = BTreeMap::new();
    let mut acc_mask = conj_clean_mask_bit_budget(
        nl,
        items[0].0,
        dst_dom,
        syncs,
        fast_masks,
        &mut acc_quals,
        items[0].1,
        depth,
        flop_budget,
    );
    if acc_mask.is_empty() {
        return DomSet::empty();
    }
    for &(ib, f1) in &items[1..] {
        let mut q = BTreeMap::new();
        let m = conj_clean_mask_bit_budget(
            nl,
            ib,
            dst_dom,
            syncs,
            fast_masks,
            &mut q,
            f1,
            depth,
            flop_budget,
        );
        acc_mask = acc_mask.intersect_with(&m);
        if acc_mask.is_empty() {
            return DomSet::empty();
        }
        for (dom, names) in q {
            if acc_mask.contains(dom) {
                acc_quals.entry(dom).or_default().extend(names);
            }
        }
    }
    for (dom, names) in acc_quals {
        if acc_mask.contains(dom) {
            out.entry(dom).or_default().extend(names);
        }
    }
    acc_mask
}

/// Evaluate `bit` to a constant under partial bit substitution `subst` (used to specialize an FSM
/// register's `EN`/`D` cone at its constant reset state `Q == R`).
fn eval_const_under_subst(
    nl: &Netlist,
    bit: BitId,
    subst: &HashMap<BitId, bool>,
    depth: usize,
) -> Option<bool> {
    let p = peel_buf_only(nl, bit);
    if p == BitId::CONST_0 {
        return Some(false);
    }
    if p == BitId::CONST_1 {
        return Some(true);
    }
    if let Some(&v) = subst.get(&p) {
        return Some(v);
    }
    if p.is_const() || depth == 0 {
        return None;
    }
    let BitDriver::CellOut {
        cell_id, bit_pos, ..
    } = nl.driver_of(p)?
    else {
        return None;
    };
    let c = nl.cell(cell_id);
    let pos = bit_pos as usize;
    match c.type_name.as_str() {
        "$not" | "$_NOT_" => {
            let b = *c.input_bits("A")?.get(pos)?;
            Some(!eval_const_under_subst(nl, b, subst, depth - 1)?)
        }
        "$logic_not" => {
            let bits = c.input_bits("A")?;
            let mut all_zero = true;
            for &b in bits {
                match eval_const_under_subst(nl, b, subst, depth - 1) {
                    Some(true) => return Some(false),
                    Some(false) => {}
                    None => all_zero = false,
                }
            }
            all_zero.then_some(true)
        }
        "$reduce_and" => {
            let bits = c.input_bits("A")?;
            let mut all_one = true;
            for &b in bits {
                match eval_const_under_subst(nl, b, subst, depth - 1) {
                    Some(false) => return Some(false),
                    Some(true) => {}
                    None => all_one = false,
                }
            }
            all_one.then_some(true)
        }
        "$reduce_or" | "$reduce_bool" => {
            let bits = c.input_bits("A")?;
            let mut all_zero = true;
            for &b in bits {
                match eval_const_under_subst(nl, b, subst, depth - 1) {
                    Some(true) => return Some(true),
                    Some(false) => {}
                    None => all_zero = false,
                }
            }
            all_zero.then_some(false)
        }
        "$eq" | "$eqx" | "$ne" | "$nex" => {
            let a = c.input_bits("A")?;
            let b = c.input_bits("B")?;
            let w = a.len().max(b.len());
            let mut all_eq = true;
            for i in 0..w {
                let av = a
                    .get(i)
                    .map(|&x| eval_const_under_subst(nl, x, subst, depth - 1))
                    .unwrap_or(Some(false));
                let bv = b
                    .get(i)
                    .map(|&x| eval_const_under_subst(nl, x, subst, depth - 1))
                    .unwrap_or(Some(false));
                match (av, bv) {
                    (Some(x), Some(y)) if x != y => {
                        return Some(matches!(c.type_name.as_str(), "$ne" | "$nex"));
                    }
                    (Some(_), Some(_)) => {}
                    _ => all_eq = false,
                }
            }
            all_eq.then_some(matches!(c.type_name.as_str(), "$eq" | "$eqx"))
        }
        _ => None,
    }
}

/// Extract clean synchronized qualifiers forcing `bit == force_one` under partial substitution `subst`
/// (soundly specializing `EN`/`D` of a clean local FSM flop at its reset state `Q == R`).
#[allow(clippy::too_many_arguments)]
fn conj_clean_mask_under_subst(
    nl: &Netlist,
    bit: BitId,
    subst: &HashMap<BitId, bool>,
    dst_dom: DomainId,
    syncs: &SyncDetectionResult,
    fast_masks: &UnsyncDomainMasks,
    out: &mut BTreeMap<DomainId, BTreeSet<String>>,
    force_one: bool,
    depth: usize,
) -> DomSet {
    if depth == 0 {
        return DomSet::empty();
    }
    if let Some(cv) = eval_const_under_subst(nl, bit, subst, 6) {
        let _ = cv;
        return DomSet::empty();
    }
    let p = peel_buf_only(nl, bit);
    let Some(BitDriver::CellOut {
        cell_id, bit_pos, ..
    }) = nl.driver_of(p)
    else {
        return conj_clean_mask_bit_budget(
            nl, p, dst_dom, syncs, fast_masks, out, force_one, depth, 0,
        );
    };
    let c = nl.cell(cell_id);
    let pos = bit_pos as usize;
    let out_w = c.output_bits("Y").map(|y| y.len()).unwrap_or(1);
    match c.type_name.as_str() {
        "$not" | "$_NOT_" => {
            if let Some(&ab) = c.input_bits("A").and_then(|v| v.get(pos)) {
                return conj_clean_mask_under_subst(
                    nl, ab, subst, dst_dom, syncs, fast_masks, out, !force_one, depth - 1,
                );
            }
            DomSet::empty()
        }
        "$logic_not" => {
            if let Some(a) = c.input_bits("A") {
                if a.len() == 1 {
                    return conj_clean_mask_under_subst(
                        nl, a[0], subst, dst_dom, syncs, fast_masks, out, !force_one, depth - 1,
                    );
                }
            }
            DomSet::empty()
        }
        "$reduce_and" => {
            let Some(a) = c.input_bits("A") else {
                return DomSet::empty();
            };
            if !force_one {
                let mut acc = DomSet::empty();
                for &ib in a {
                    if eval_const_under_subst(nl, ib, subst, 6) == Some(true) {
                        continue;
                    }
                    let m = conj_clean_mask_under_subst(
                        nl, ib, subst, dst_dom, syncs, fast_masks, out, false, depth - 1,
                    );
                    acc = acc.union_with(&m);
                }
                return acc;
            }
            DomSet::empty()
        }
        "$and" | "$_AND_" | "$logic_and" if !force_one => {
            let (Some(a), Some(b)) = (c.input_bits("A"), c.input_bits("B")) else {
                return DomSet::empty();
            };
            let mut acc = DomSet::empty();
            for side in [a, b] {
                if side.len() == 1 || (c.type_name != "$logic_and" && side.len() == out_w) {
                    let ib = if c.type_name == "$logic_and" {
                        side[0]
                    } else {
                        side[pos]
                    };
                    if eval_const_under_subst(nl, ib, subst, 6) != Some(true) {
                        let m = conj_clean_mask_under_subst(
                            nl, ib, subst, dst_dom, syncs, fast_masks, out, false, depth - 1,
                        );
                        acc = acc.union_with(&m);
                    }
                }
            }
            acc
        }
        "$ne" | "$nex" if !force_one => {
            // `var != C` forced to 0 (i.e. `var == C`) under `subst`:
            // if every bit `i` of `var` either matches `C[i]` already under `subst` or can be
            // forced to `C[i]` by a clean qualifier, then `var != C` is forced to 0!
            let Some((_, var_bits, const_ones)) = const_cmp_operands(nl, c) else {
                return conj_clean_mask_bit_budget(
                    nl, p, dst_dom, syncs, fast_masks, out, false, depth, 0,
                );
            };
            let mut acc: Option<(DomSet, BTreeMap<DomainId, BTreeSet<String>>)> = None;
            for (&vb, &c1) in var_bits.iter().zip(const_ones.iter()) {
                if let Some(cv) = eval_const_under_subst(nl, vb, subst, 6) {
                    if cv != c1 {
                        return DomSet::empty();
                    }
                    continue;
                }
                let mut q = BTreeMap::new();
                let m = conj_clean_mask_under_subst(
                    nl, vb, subst, dst_dom, syncs, fast_masks, &mut q, c1, depth - 1,
                );
                if m.is_empty() {
                    return DomSet::empty();
                }
                acc = match acc {
                    None => Some((m, q)),
                    Some((am, aq)) => {
                        let mut mq = BTreeMap::new();
                        let inter = intersect_mask_qualifiers(am, aq, m, q, &mut mq);
                        if inter.is_empty() {
                            return DomSet::empty();
                        }
                        Some((inter, mq))
                    }
                };
            }
            if let Some((m, q)) = acc {
                for (d, names) in q {
                    if m.contains(d) {
                        out.entry(d).or_default().extend(names);
                    }
                }
                m
            } else {
                DomSet::empty()
            }
        }
        _ if c.kind == CellKind::Mux => {
            let (Some(s), Some(a), Some(b)) =
                (c.input_bits("S"), c.input_bits("A"), c.input_bits("B"))
            else {
                return DomSet::empty();
            };
            if s.len() != 1 || pos >= a.len() || pos >= b.len() {
                return DomSet::empty();
            }
            if let Some(sv) = eval_const_under_subst(nl, s[0], subst, 6) {
                return conj_clean_mask_under_subst(
                    nl,
                    if sv { b[pos] } else { a[pos] },
                    subst,
                    dst_dom,
                    syncs,
                    fast_masks,
                    out,
                    force_one,
                    depth - 1,
                );
            }
            let pa = peel_buf_only(nl, a[pos]);
            let pb = peel_buf_only(nl, b[pos]);
            let a_matches = pa == BitId::CONST_X
                || eval_const_under_subst(nl, a[pos], subst, 6) == Some(force_one);
            let b_matches = pb == BitId::CONST_X
                || eval_const_under_subst(nl, b[pos], subst, 6) == Some(force_one);
            if a_matches {
                let ms = conj_clean_mask_under_subst(
                    nl, s[0], subst, dst_dom, syncs, fast_masks, out, false, depth - 1,
                );
                let mb = conj_clean_mask_under_subst(
                    nl, b[pos], subst, dst_dom, syncs, fast_masks, out, force_one, depth - 1,
                );
                return ms.union_with(&mb);
            }
            if b_matches {
                let ms = conj_clean_mask_under_subst(
                    nl, s[0], subst, dst_dom, syncs, fast_masks, out, true, depth - 1,
                );
                let ma = conj_clean_mask_under_subst(
                    nl, a[pos], subst, dst_dom, syncs, fast_masks, out, force_one, depth - 1,
                );
                return ms.union_with(&ma);
            }
            DomSet::empty()
        }
        _ if c.kind == CellKind::Pmux => {
            let (Some(s), Some(a), Some(b)) =
                (c.input_bits("S"), c.input_bits("A"), c.input_bits("B"))
            else {
                return DomSet::empty();
            };
            let lanes = s.len();
            if lanes == 0 || b.len() != lanes * out_w || pos >= a.len() {
                return DomSet::empty();
            }
            // If exactly one lane select evaluates to `true` under `subst`, descend directly into it.
            let mut active_lane: Option<usize> = None;
            let mut any_unknown = false;
            for (lane, &sb) in s.iter().enumerate() {
                match eval_const_under_subst(nl, sb, subst, 6) {
                    Some(true) => {
                        if active_lane.is_some() {
                            return DomSet::empty();
                        }
                        active_lane = Some(lane);
                    }
                    Some(false) => {}
                    None => any_unknown = true,
                }
            }
            if let Some(lane) = active_lane {
                if !any_unknown {
                    return conj_clean_mask_under_subst(
                        nl,
                        b[lane * out_w + pos],
                        subst,
                        dst_dom,
                        syncs,
                        fast_masks,
                        out,
                        force_one,
                        depth - 1,
                    );
                }
            } else if !any_unknown {
                return conj_clean_mask_under_subst(
                    nl, a[pos], subst, dst_dom, syncs, fast_masks, out, force_one, depth - 1,
                );
            }
            DomSet::empty()
        }
        _ => conj_clean_mask_bit_budget(
            nl, p, dst_dom, syncs, fast_masks, out, force_one, depth, 0,
        ),
    }
}

/// Sound 1-step inductive FSM entry-guard check:
/// Given a clean local state register `var_bits` (width 1..=4, single FF cell, constant async reset
/// state `R`) compared via `var == C` (`C != R`) or `var != R` under `!force_one`, prove that `Q`
/// cannot transition out of its reset state `R` while `src_dom`'s clean synchronized qualifiers
/// are inactive (either `EN(Q=R)` is forced inactive, or every bit of `D(Q=R)` is forced to `R`).
#[allow(clippy::too_many_arguments)]
fn eval_fsm_leave_reset_mask(
    nl: &Netlist,
    var_bits: &[BitId],
    const_ones: &[bool],
    is_ne: bool,
    dst_dom: DomainId,
    syncs: &SyncDetectionResult,
    fast_masks: &UnsyncDomainMasks,
    out: &mut BTreeMap<DomainId, BTreeSet<String>>,
) -> DomSet {
    let n = var_bits.len();
    if !(1..=4).contains(&n) || const_ones.len() != n {
        return DomSet::empty();
    }
    let mut ff_cid: Option<CellId> = None;
    for &vb in var_bits {
        let p = peel_buf_only(nl, vb);
        if fast_masks.may_reach_async(p, dst_dom) {
            return DomSet::empty();
        }
        let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(p) else {
            return DomSet::empty();
        };
        if !nl.cell(cell_id).kind.is_flop() {
            return DomSet::empty();
        }
        match ff_cid {
            None => ff_cid = Some(cell_id),
            Some(prev) if prev == cell_id => {}
            Some(_) => return DomSet::empty(),
        }
    }
    let cid = ff_cid.unwrap();
    let Some(ff) = nl.cell(cid).ff_info.as_ref() else {
        return DomSet::empty();
    };
    if ff.q_bits.len() != n || ff.d_bits.len() != n || ff.arst_values.len() != n {
        return DomSet::empty();
    }
    let mut subst: HashMap<BitId, bool> = HashMap::with_capacity(n);
    let mut rst_vals: Vec<bool> = Vec::with_capacity(n);
    for (i, &qb) in ff.q_bits.iter().enumerate() {
        let Some(rv) = ff.arst_values[i] else {
            return DomSet::empty();
        };
        subst.insert(peel_buf_only(nl, qb), rv);
        rst_vals.push(rv);
    }
    // Verify that staying in `R` forces `var == C` (if `!is_ne`) or `var != C` (if `is_ne`) to 0.
    let eq_rst = var_bits.iter().zip(const_ones.iter()).all(|(&vb, &c1)| {
        subst.get(&peel_buf_only(nl, vb)).copied() == Some(c1)
    });
    if is_ne && !eq_rst {
        return DomSet::empty();
    }
    if !is_ne && eq_rst {
        return DomSet::empty();
    }

    // Check 1: `EN(Q = R)` forced inactive by a clean synchronized qualifier.
    let mut res = DomSet::empty();
    if let Some(en_b) = ff.en_bit.filter(|b| !b.is_const()) {
        let m_en = conj_clean_mask_under_subst(
            nl,
            en_b,
            &subst,
            dst_dom,
            syncs,
            fast_masks,
            out,
            !ff.en_active_high,
            12,
        );
        res = res.union_with(&m_en);
    }

    // Check 2: every non-reset bit of `D(Q = R)` forced back to `R[i]` by clean qualifiers.
    let mut d_acc: Option<(DomSet, BTreeMap<DomainId, BTreeSet<String>>)> = None;
    let mut d_ok = true;
    for i in 0..n {
        let db = ff.d_bits[i];
        let rv = rst_vals[i];
        if let Some(cv) = eval_const_under_subst(nl, db, &subst, 6) {
            if cv != rv {
                d_ok = false;
                break;
            }
            continue;
        }
        let mut q = BTreeMap::new();
        let m = conj_clean_mask_under_subst(
            nl, db, &subst, dst_dom, syncs, fast_masks, &mut q, rv, 12,
        );
        if m.is_empty() {
            d_ok = false;
            break;
        }
        d_acc = match d_acc.take() {
            None => Some((m, q)),
            Some((am, aq)) => {
                let mut mq = BTreeMap::new();
                let inter = intersect_mask_qualifiers(am, aq, m, q, &mut mq);
                if inter.is_empty() {
                    d_ok = false;
                    break;
                }
                Some((inter, mq))
            }
        };
    }
    if d_ok {
        if let Some((m, q)) = d_acc {
            for (d, names) in q {
                if m.contains(d) {
                    out.entry(d).or_default().extend(names);
                }
            }
            res = res.union_with(&m);
        }
    }
    res
}

/// Helper to intersect two domain qualifier masks and merge only surviving domain names.
fn intersect_mask_qualifiers(
    m_a: DomSet,
    q_a: BTreeMap<DomainId, BTreeSet<String>>,
    m_b: DomSet,
    q_b: BTreeMap<DomainId, BTreeSet<String>>,
    out: &mut BTreeMap<DomainId, BTreeSet<String>>,
) -> DomSet {
    let both = m_a.intersect_with(&m_b);
    if both.is_empty() {
        return DomSet::empty();
    }
    for (dom, names) in q_a {
        if both.contains(dom) {
            out.entry(dom).or_default().extend(names);
        }
    }
    for (dom, names) in q_b {
        if both.contains(dom) {
            out.entry(dom).or_default().extend(names);
        }
    }
    both
}

/// Recursively extract clean synchronized qualifiers that **conjunctively dominate** `bit`
/// under exact De Morgan duality:
/// - `force_one == false`: prove `∃ clean qualifier Q_d : (Q_d inactive) ==> (bit == 0)`
/// - `force_one == true`:  prove `∃ clean qualifier Q_d : (Q_d inactive) ==> (bit == 1)`
///
/// Flattens arbitrary-arity associative AND/OR/NOT/NAND/NOR/ANDNOT/ORNOT trees and constant-branch
/// `$mux`es (`S ? B : 0`, `S ? 0 : A`, `S ? B : 1`, `S ? 1 : A`). Disjunctive nodes (`A || B` when
/// `force_one == false`, or `A && B` when `force_one == true`) take the **intersection** of child
/// domain masks, so an unqualified local signal in `pop || slot_free` strictly cancels masking.
#[allow(clippy::too_many_arguments)]
fn conj_clean_mask_bit(
    nl: &Netlist,
    bit: BitId,
    dst_dom: DomainId,
    syncs: &SyncDetectionResult,
    fast_masks: &UnsyncDomainMasks,
    mask_qual_names: &mut BTreeMap<DomainId, BTreeSet<String>>,
    force_one: bool,
    depth: usize,
) -> DomSet {
    conj_clean_mask_bit_budget(
        nl,
        bit,
        dst_dom,
        syncs,
        fast_masks,
        mask_qual_names,
        force_one,
        depth,
        1,
    )
}

#[allow(clippy::too_many_arguments)]
fn conj_clean_mask_bit_budget(
    nl: &Netlist,
    bit: BitId,
    dst_dom: DomainId,
    syncs: &SyncDetectionResult,
    fast_masks: &UnsyncDomainMasks,
    mask_qual_names: &mut BTreeMap<DomainId, BTreeSet<String>>,
    force_one: bool,
    depth: usize,
    flop_budget: usize,
) -> DomSet {
    let p = peel_buf_only(nl, bit);
    if p.is_const() {
        return DomSet::empty();
    }
    if depth == 0 {
        return if !fast_masks.may_reach_async(p, dst_dom) {
            collect_clean_mask_qualifiers(nl, &[p], dst_dom, syncs, fast_masks, mask_qual_names)
        } else {
            DomSet::empty()
        };
    }
    let Some(BitDriver::CellOut {
        cell_id, bit_pos, ..
    }) = nl.driver_of(p)
    else {
        return if !fast_masks.may_reach_async(p, dst_dom) {
            collect_clean_mask_qualifiers(nl, &[p], dst_dom, syncs, fast_masks, mask_qual_names)
        } else {
            DomSet::empty()
        };
    };
    let cell = nl.cell(cell_id);
    let out_width = cell.output_bits("Y").map(|y| y.len()).unwrap_or(1);

    // Helper for binary gate with per-input polarity and union (disjunctive dominance) vs intersection:
    let eval_bin = |a_bits: &[BitId],
                    b_bits: &[BitId],
                    slice_mode: bool,
                    a_force_one: bool,
                    b_force_one: bool,
                    take_union: bool,
                    out: &mut BTreeMap<DomainId, BTreeSet<String>>|
     -> DomSet {
        let eval_side = |bits: &[BitId], f1: bool, q: &mut BTreeMap<DomainId, BTreeSet<String>>| {
            if slice_mode {
                if bits.len() == out_width {
                    bits.get(bit_pos as usize)
                        .map(|&ib| {
                            conj_clean_mask_bit_budget(
                                nl,
                                ib,
                                dst_dom,
                                syncs,
                                fast_masks,
                                q,
                                f1,
                                depth - 1,
                                flop_budget,
                            )
                        })
                        .unwrap_or_default()
                } else {
                    DomSet::empty()
                }
            } else {
                conj_clean_mask_slice_budget(
                    nl,
                    bits,
                    dst_dom,
                    syncs,
                    fast_masks,
                    q,
                    f1,
                    depth - 1,
                    flop_budget,
                )
            }
        };
        if take_union {
            let ma = eval_side(a_bits, a_force_one, out);
            let mb = eval_side(b_bits, b_force_one, out);
            ma.union_with(&mb)
        } else {
            let mut qa = BTreeMap::new();
            let mut qb = BTreeMap::new();
            let ma = eval_side(a_bits, a_force_one, &mut qa);
            if ma.is_empty() {
                return DomSet::empty();
            }
            let mb = eval_side(b_bits, b_force_one, &mut qb);
            intersect_mask_qualifiers(ma, qa, mb, qb, out)
        }
    };

    match cell.type_name.as_str() {
        "$not" | "$_NOT_" => {
            if let Some(a_bits) = cell.input_bits("A") {
                if a_bits.len() == out_width {
                    if let Some(&ab) = a_bits.get(bit_pos as usize) {
                        return conj_clean_mask_bit_budget(
                            nl,
                            ab,
                            dst_dom,
                            syncs,
                            fast_masks,
                            mask_qual_names,
                            !force_one,
                            depth - 1,
                            flop_budget,
                        );
                    }
                }
            }
            DomSet::empty()
        }
        "$logic_not" => {
            if let Some(a_bits) = cell.input_bits("A") {
                if a_bits.len() == 1 {
                    return conj_clean_mask_bit_budget(
                        nl,
                        a_bits[0],
                        dst_dom,
                        syncs,
                        fast_masks,
                        mask_qual_names,
                        !force_one,
                        depth - 1,
                        flop_budget,
                    );
                }
            }
            if !fast_masks.may_reach_async(p, dst_dom) {
                collect_clean_mask_qualifiers(nl, &[p], dst_dom, syncs, fast_masks, mask_qual_names)
            } else {
                DomSet::empty()
            }
        }
        "$logic_and" => {
            let (Some(a), Some(b)) = (cell.input_bits("A"), cell.input_bits("B")) else {
                return DomSet::empty();
            };
            // `!force_one`: force `A && B == 0` -> union of forcing A==0 or B==0.
            // `force_one`:  force `A && B == 1` -> intersection of forcing A==1 and B==1.
            eval_bin(
                a,
                b,
                false,
                force_one,
                force_one,
                !force_one,
                mask_qual_names,
            )
        }
        "$and" | "$_AND_" => {
            let (Some(a), Some(b)) = (cell.input_bits("A"), cell.input_bits("B")) else {
                return DomSet::empty();
            };
            eval_bin(
                a,
                b,
                true,
                force_one,
                force_one,
                !force_one,
                mask_qual_names,
            )
        }
        "$_NAND_" => {
            let (Some(a), Some(b)) = (cell.input_bits("A"), cell.input_bits("B")) else {
                return DomSet::empty();
            };
            // `!(A & B)`: exact negation of `$and`
            let nf = !force_one;
            eval_bin(a, b, true, nf, nf, !nf, mask_qual_names)
        }
        "$_ANDNOT_" => {
            let (Some(a), Some(b)) = (cell.input_bits("A"), cell.input_bits("B")) else {
                return DomSet::empty();
            };
            // `A & !B`: force 0 => force A==0 OR B==1; force 1 => force A==1 AND B==0
            eval_bin(
                a,
                b,
                true,
                force_one,
                !force_one,
                !force_one,
                mask_qual_names,
            )
        }
        "$logic_or" => {
            let (Some(a), Some(b)) = (cell.input_bits("A"), cell.input_bits("B")) else {
                return DomSet::empty();
            };
            // `!force_one`: force `A || B == 0` -> intersection of forcing A==0 and B==0.
            // `force_one`:  force `A || B == 1` -> union of forcing A==1 or B==1.
            eval_bin(
                a,
                b,
                false,
                force_one,
                force_one,
                force_one,
                mask_qual_names,
            )
        }
        "$or" | "$_OR_" => {
            let (Some(a), Some(b)) = (cell.input_bits("A"), cell.input_bits("B")) else {
                return DomSet::empty();
            };
            eval_bin(a, b, true, force_one, force_one, force_one, mask_qual_names)
        }
        "$_NOR_" => {
            let (Some(a), Some(b)) = (cell.input_bits("A"), cell.input_bits("B")) else {
                return DomSet::empty();
            };
            let nf = !force_one;
            eval_bin(a, b, true, nf, nf, nf, mask_qual_names)
        }
        "$_ORNOT_" => {
            let (Some(a), Some(b)) = (cell.input_bits("A"), cell.input_bits("B")) else {
                return DomSet::empty();
            };
            // `A | !B`: force 0 => force A==0 AND B==1; force 1 => force A==1 OR B==0
            eval_bin(
                a,
                b,
                true,
                force_one,
                !force_one,
                force_one,
                mask_qual_names,
            )
        }
        _ if cell.kind == CellKind::Mux => {
            let (Some(s_bits), Some(a_bits), Some(b_bits)) = (
                cell.input_bits("S"),
                cell.input_bits("A"),
                cell.input_bits("B"),
            ) else {
                return DomSet::empty();
            };
            if s_bits.len() != 1 {
                return DomSet::empty();
            }
            let sb = s_bits[0];
            let Some(&ab) = a_bits.get(bit_pos as usize) else {
                return DomSet::empty();
            };
            let Some(&bb) = b_bits.get(bit_pos as usize) else {
                return DomSet::empty();
            };
            if let Some(sv) = crate::setup::reset_tree::eval_const_bit(nl, sb) {
                return conj_clean_mask_bit_budget(
                    nl,
                    if sv { bb } else { ab },
                    dst_dom,
                    syncs,
                    fast_masks,
                    mask_qual_names,
                    force_one,
                    depth - 1,
                    flop_budget,
                );
            }
            let pa = peel_buf_only(nl, ab);
            let pb = peel_buf_only(nl, bb);
            // Yosys `proc_mux` leaves synthesis don't-care (`1'bx`) on unreachable `case`/`if`
            // arms under an outer mux; treat `mux(1'bx, B, S)` transparently as `B` (and
            // symmetrically `mux(A, 1'bx, S)` as `A`).
            if pa == BitId::CONST_X && pb != BitId::CONST_X && pb != BitId::CONST_Z {
                return conj_clean_mask_bit_budget(
                    nl,
                    bb,
                    dst_dom,
                    syncs,
                    fast_masks,
                    mask_qual_names,
                    force_one,
                    depth - 1,
                    flop_budget,
                );
            }
            if pb == BitId::CONST_X && pa != BitId::CONST_X && pa != BitId::CONST_Z {
                return conj_clean_mask_bit_budget(
                    nl,
                    ab,
                    dst_dom,
                    syncs,
                    fast_masks,
                    mask_qual_names,
                    force_one,
                    depth - 1,
                    flop_budget,
                );
            }
            let target_const = if force_one {
                BitId::CONST_1
            } else {
                BitId::CONST_0
            };
            if pa == target_const && pb != target_const {
                // `S ? B : target` -> forcing `S == 0` OR forcing `B == target` achieves `target`
                let ms = conj_clean_mask_bit_budget(
                    nl,
                    sb,
                    dst_dom,
                    syncs,
                    fast_masks,
                    mask_qual_names,
                    false,
                    depth - 1,
                    flop_budget,
                );
                let mb = conj_clean_mask_bit_budget(
                    nl,
                    bb,
                    dst_dom,
                    syncs,
                    fast_masks,
                    mask_qual_names,
                    force_one,
                    depth - 1,
                    flop_budget,
                );
                return ms.union_with(&mb);
            }
            if pb == target_const && pa != target_const {
                // `S ? target : A` -> forcing `S == 1` OR forcing `A == target` achieves `target`
                let ms = conj_clean_mask_bit_budget(
                    nl,
                    sb,
                    dst_dom,
                    syncs,
                    fast_masks,
                    mask_qual_names,
                    true,
                    depth - 1,
                    flop_budget,
                );
                let ma = conj_clean_mask_bit_budget(
                    nl,
                    ab,
                    dst_dom,
                    syncs,
                    fast_masks,
                    mask_qual_names,
                    force_one,
                    depth - 1,
                    flop_budget,
                );
                return ms.union_with(&ma);
            }
            // Non-constant branches: both A and B must be forced to `target`
            let mut qa = BTreeMap::new();
            let mut qb = BTreeMap::new();
            let ma = conj_clean_mask_bit_budget(
                nl,
                ab,
                dst_dom,
                syncs,
                fast_masks,
                &mut qa,
                force_one,
                depth - 1,
                flop_budget,
            );
            if ma.is_empty() {
                return DomSet::empty();
            }
            let mb = conj_clean_mask_bit_budget(
                nl,
                bb,
                dst_dom,
                syncs,
                fast_masks,
                &mut qb,
                force_one,
                depth - 1,
                flop_budget,
            );
            intersect_mask_qualifiers(ma, qa, mb, qb, mask_qual_names)
        }
        _ if cell.kind == CellKind::Pmux => {
            let (Some(s_bits), Some(a_bits), Some(b_bits)) = (
                cell.input_bits("S"),
                cell.input_bits("A"),
                cell.input_bits("B"),
            ) else {
                return DomSet::empty();
            };
            let lanes = s_bits.len();
            if lanes == 0 || b_bits.len() != lanes * out_width {
                return DomSet::empty();
            }
            let Some(&ab) = a_bits.get(bit_pos as usize) else {
                return DomSet::empty();
            };
            let target_const = if force_one {
                BitId::CONST_1
            } else {
                BitId::CONST_0
            };
            let mut acc: Option<(DomSet, BTreeMap<DomainId, BTreeSet<String>>)> = None;
            let pa = peel_buf_only(nl, ab);
            if pa != target_const && pa != BitId::CONST_X {
                let mut qa = BTreeMap::new();
                let ma = conj_clean_mask_bit_budget(
                    nl,
                    ab,
                    dst_dom,
                    syncs,
                    fast_masks,
                    &mut qa,
                    force_one,
                    depth - 1,
                    flop_budget,
                );
                if ma.is_empty() {
                    return DomSet::empty();
                }
                acc = Some((ma, qa));
            }
            for (lane, &sb) in s_bits.iter().enumerate() {
                let bb = b_bits[lane * out_width + bit_pos as usize];
                let pb = peel_buf_only(nl, bb);
                if pb == target_const || pb == BitId::CONST_X {
                    continue;
                }
                let mut ql = BTreeMap::new();
                let ms = conj_clean_mask_bit_budget(
                    nl,
                    sb,
                    dst_dom,
                    syncs,
                    fast_masks,
                    &mut ql,
                    false,
                    depth - 1,
                    flop_budget,
                );
                let mb = conj_clean_mask_bit_budget(
                    nl,
                    bb,
                    dst_dom,
                    syncs,
                    fast_masks,
                    &mut ql,
                    force_one,
                    depth - 1,
                    flop_budget,
                );
                let ml = ms.union_with(&mb);
                if ml.is_empty() {
                    return DomSet::empty();
                }
                acc = match acc {
                    None => Some((ml, ql)),
                    Some((am, aq)) => {
                        let mut merged_q = BTreeMap::new();
                        let inter = intersect_mask_qualifiers(am, aq, ml, ql, &mut merged_q);
                        if inter.is_empty() {
                            return DomSet::empty();
                        }
                        Some((inter, merged_q))
                    }
                };
            }
            match acc {
                Some((m, q)) => {
                    for (d, names) in q {
                        if m.contains(d) {
                            mask_qual_names.entry(d).or_default().extend(names);
                        }
                    }
                    m
                }
                None => DomSet::empty(),
            }
        }
        "$reduce_and" => {
            let Some(a_bits) = cell.input_bits("A") else {
                return DomSet::empty();
            };
            let items: Vec<(BitId, bool)> = a_bits.iter().map(|&b| (b, force_one)).collect();
            // `!force_one`: force `&A == 0` -> any bit forced to 0 (union).
            // `force_one`:  force `&A == 1` -> all bits forced to 1 (intersection).
            eval_nary_conj_mask_budget(
                nl,
                &items,
                !force_one,
                dst_dom,
                syncs,
                fast_masks,
                mask_qual_names,
                depth - 1,
                flop_budget,
            )
        }
        "$reduce_or" | "$reduce_bool" => {
            let Some(a_bits) = cell.input_bits("A") else {
                return DomSet::empty();
            };
            let items: Vec<(BitId, bool)> = a_bits.iter().map(|&b| (b, force_one)).collect();
            // `!force_one`: force `|A == 0` -> all bits forced to 0 (intersection).
            // `force_one`:  force `|A == 1` -> any bit forced to 1 (union).
            eval_nary_conj_mask_budget(
                nl,
                &items,
                force_one,
                dst_dom,
                syncs,
                fast_masks,
                mask_qual_names,
                depth - 1,
                flop_budget,
            )
        }
        "$eq" | "$eqx" => {
            if let Some((_, var_bits, const_ones)) = const_cmp_operands(nl, cell) {
                // `var == C`:
                // `!force_one` (force 0): ANY bit `i` forced to `!C[i]` (union).
                // `force_one`  (force 1): ALL bits `i` forced to `C[i]` (intersection).
                let items: Vec<(BitId, bool)> = var_bits
                    .iter()
                    .zip(const_ones.iter())
                    .map(|(&b, &c1)| (b, if force_one { c1 } else { !c1 }))
                    .collect();
                let m = eval_nary_conj_mask_budget(
                    nl,
                    &items,
                    !force_one,
                    dst_dom,
                    syncs,
                    fast_masks,
                    mask_qual_names,
                    depth - 1,
                    flop_budget,
                );
                if !m.is_empty() || force_one || flop_budget == 0 {
                    return m;
                }
                return eval_fsm_leave_reset_mask(
                    nl,
                    &var_bits,
                    &const_ones,
                    false,
                    dst_dom,
                    syncs,
                    fast_masks,
                    mask_qual_names,
                );
            }
            if force_one && !fast_masks.may_reach_async(p, dst_dom) {
                collect_clean_mask_qualifiers(nl, &[p], dst_dom, syncs, fast_masks, mask_qual_names)
            } else {
                DomSet::empty()
            }
        }
        "$ne" | "$nex" => {
            if let Some((_, var_bits, const_ones)) = const_cmp_operands(nl, cell) {
                // `var != C` (e.g. Yosys `opt_dff` `make_patterns_logic` CNF clause):
                // `!force_one` (force 0): ALL bits `i` forced to `C[i]` (intersection).
                // `force_one`  (force 1): ANY bit `i` forced to `!C[i]` (union).
                let items: Vec<(BitId, bool)> = var_bits
                    .iter()
                    .zip(const_ones.iter())
                    .map(|(&b, &c1)| (b, if force_one { !c1 } else { c1 }))
                    .collect();
                let m = eval_nary_conj_mask_budget(
                    nl,
                    &items,
                    force_one,
                    dst_dom,
                    syncs,
                    fast_masks,
                    mask_qual_names,
                    depth - 1,
                    flop_budget,
                );
                if !m.is_empty() || force_one || flop_budget == 0 {
                    return m;
                }
                return eval_fsm_leave_reset_mask(
                    nl,
                    &var_bits,
                    &const_ones,
                    true,
                    dst_dom,
                    syncs,
                    fast_masks,
                    mask_qual_names,
                );
            }
            if !force_one && !fast_masks.may_reach_async(p, dst_dom) {
                collect_clean_mask_qualifiers(nl, &[p], dst_dom, syncs, fast_masks, mask_qual_names)
            } else {
                DomSet::empty()
            }
        }
        _ => {
            let polarity_ok = if cell.kind.is_flop() {
                let rst_val = cell
                    .ff_info
                    .as_ref()
                    .and_then(|ff| ff.arst_values.get(bit_pos as usize).copied().flatten());
                match rst_val {
                    Some(v) => v == force_one,
                    None => !force_one,
                }
            } else if matches!(cell.type_name.as_str(), "$le" | "$lt" | "$xnor" | "$_XNOR_") {
                force_one
            } else {
                !force_one
            };
            if polarity_ok && !fast_masks.may_reach_async(p, dst_dom) {
                let direct = collect_clean_mask_qualifiers(
                    nl,
                    &[p],
                    dst_dom,
                    syncs,
                    fast_masks,
                    mask_qual_names,
                );
                if !direct.is_empty() {
                    return direct;
                }
                // Registered multi-bit one-hot enable/mask flop (e.g. `active <= pop ? (1 << slot) : '0`):
                // step at most one cycle (`flop_budget > 0`) into its un-peeled D-input bit when there is
                // no self-hold feedback (`!hold.is_enabled`), ensuring multi-bit counters cannot pass.
                if flop_budget > 0 && cell.kind.is_flop() && depth > 1 {
                    if let Some(ref ff) = cell.ff_info {
                        if ff.q_bits.len() == 1 {
                            if let Some(rv) = ff.arst_values.first().copied().flatten() {
                                if rv == force_one {
                                    let fsm_m = eval_fsm_leave_reset_mask(
                                        nl,
                                        &[p],
                                        &[rv],
                                        true,
                                        dst_dom,
                                        syncs,
                                        fast_masks,
                                        mask_qual_names,
                                    );
                                    if !fsm_m.is_empty() {
                                        return fsm_m;
                                    }
                                }
                            }
                        } else if ff.q_bits.len() > 1 {
                            let hold = crate::structural::sync_detect::peel_hold_mux(
                                nl,
                                cell_id,
                                bit_pos as usize,
                            );
                            if !hold.is_enabled {
                                if let Some(&d_bit) = ff.d_bits.get(bit_pos as usize) {
                                    let stepped = conj_clean_mask_bit_budget(
                                        nl,
                                        d_bit,
                                        dst_dom,
                                        syncs,
                                        fast_masks,
                                        mask_qual_names,
                                        force_one,
                                        (depth - 1).min(8),
                                        flop_budget - 1,
                                    );
                                    if !stepped.is_empty() {
                                        return stepped;
                                    }
                                }
                                if !force_one && !hold.srst_bits.is_empty() {
                                    let via_srst = collect_clean_mask_qualifiers(
                                        nl,
                                        &hold.srst_bits,
                                        dst_dom,
                                        syncs,
                                        fast_masks,
                                        mask_qual_names,
                                    );
                                    if !via_srst.is_empty() {
                                        return via_srst;
                                    }
                                }
                            }
                        }
                    }
                }
                DomSet::empty()
            } else {
                DomSet::empty()
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn conj_clean_mask_slice(
    nl: &Netlist,
    bits: &[BitId],
    dst_dom: DomainId,
    syncs: &SyncDetectionResult,
    fast_masks: &UnsyncDomainMasks,
    mask_qual_names: &mut BTreeMap<DomainId, BTreeSet<String>>,
    force_one: bool,
    depth: usize,
) -> DomSet {
    conj_clean_mask_slice_budget(
        nl,
        bits,
        dst_dom,
        syncs,
        fast_masks,
        mask_qual_names,
        force_one,
        depth,
        1,
    )
}

#[allow(clippy::too_many_arguments)]
fn conj_clean_mask_slice_budget(
    nl: &Netlist,
    bits: &[BitId],
    dst_dom: DomainId,
    syncs: &SyncDetectionResult,
    fast_masks: &UnsyncDomainMasks,
    mask_qual_names: &mut BTreeMap<DomainId, BTreeSet<String>>,
    force_one: bool,
    depth: usize,
    flop_budget: usize,
) -> DomSet {
    if bits.len() == 1 {
        conj_clean_mask_bit_budget(
            nl,
            bits[0],
            dst_dom,
            syncs,
            fast_masks,
            mask_qual_names,
            force_one,
            depth,
            flop_budget,
        )
    } else {
        collect_clean_mask_qualifiers(nl, bits, dst_dom, syncs, fast_masks, mask_qual_names)
    }
}

/// Walk backwards from `start_bit` to find any **unsynchronized** foreign-domain sources
/// (pruned in O(1) per node via `fast_masks` and monotone per-bit dominator mask tracking).
fn trace_foreign_sources(
    nl: &Netlist,
    setup: &SetupResult,
    syncs: &SyncDetectionResult,
    dst_dom: DomainId,
    start_bit: BitId,
    opts: &StructuralOptions,
    fast_masks: &UnsyncDomainMasks,
) -> (Vec<ForeignSource>, bool) {
    let dm = &setup.domain_map;
    let mut raw_out: Vec<(BitId, ForeignSource)> = Vec::new();
    let mut emitted_leaves: HashSet<(BitId, DomainId, String)> = HashSet::new();
    let mut seen_mask: HashMap<BitId, DomSet> = HashMap::new();
    let mut mask_qual_names: BTreeMap<DomainId, BTreeSet<String>> = BTreeMap::new();
    let mut queue: VecDeque<(BitId, usize, bool, DomSet)> = VecDeque::new();
    let mut cone_mux_quals: Vec<String> = Vec::new();
    let mut visited_count = 0usize;
    let mut truncated = false;

    if !start_bit.is_const() && fast_masks.may_reach_async(start_bit, dst_dom) {
        seen_mask.insert(start_bit, DomSet::empty());
        visited_count = 1;
        queue.push_back((start_bit, 0, false, DomSet::empty()));
    }

    let mut push_leaf = |leaf_bit: BitId, fs: ForeignSource| {
        if emitted_leaves.insert((leaf_bit, fs.src_domain, fs.src_name.clone())) {
            raw_out.push((leaf_bit, fs));
        }
    };

    while let Some((bit, comb_hops, via_qmux, path_mask)) = queue.pop_front() {
        // Stop at valid synchronized tail bits: they are already synchronized into their
        // destination domain — unless that domain is itself asynchronous to this consumer.
        if let Some(&(_, tail_dom, _)) = syncs.sync_tail_sources.get(&bit) {
            if dm.relation(tail_dom, dst_dom) == ClockRelation::Asynchronous {
                push_leaf(
                    bit,
                    ForeignSource {
                        leaf_bit: bit,
                        src_bit: Some(bit),
                        src_domain: tail_dom,
                        src_name: nl.bit_label(bit),
                        src_kind: "sync_tail",
                        comb_hops,
                        is_static: false,
                        via_qualified_mux: via_qmux,
                        mux_qualifiers: if via_qmux {
                            cone_mux_quals.clone()
                        } else {
                            Vec::new()
                        },
                        masked_by_qualifiers: Vec::new(),
                    },
                );
            }
            continue;
        }
        let Some(driver) = nl.driver_of(bit) else {
            continue;
        };

        match driver {
            BitDriver::Port { port_idx, bit_pos } => {
                if let Some(&src_dom) = dm.input_port_bit_domain.get(&bit) {
                    if dm.relation(src_dom, dst_dom) == ClockRelation::Asynchronous {
                        let port = &nl.ports[port_idx as usize];
                        let name = port.display_bit(bit_pos as usize);
                        push_leaf(
                            bit,
                            ForeignSource {
                                leaf_bit: bit,
                                src_bit: Some(bit),
                                src_domain: src_dom,
                                src_name: name,
                                src_kind: "port",
                                comb_hops,
                                is_static: dm.quasi_static_port_bits.contains(&bit)
                                    || (opts.profile != RunProfile::Benchmark
                                        && bit_has_attr_ci(nl, bit, "cdc_static")),
                                via_qualified_mux: via_qmux,
                                mux_qualifiers: if via_qmux {
                                    cone_mux_quals.clone()
                                } else {
                                    Vec::new()
                                },
                                masked_by_qualifiers: Vec::new(),
                            },
                        );
                    }
                }
            }
            BitDriver::CellOut {
                cell_id, bit_pos, ..
            } => {
                let cell = nl.cell(cell_id);
                if cell.kind.is_flop() {
                    if let Some((src_dom, _)) = single_flop_domain(setup, cell_id) {
                        if dm.relation(src_dom, dst_dom) == ClockRelation::Asynchronous {
                            let name = nl.bit_label(bit);
                            let is_static = is_quasi_static_bit(nl, setup, bit)
                                || (opts.profile != RunProfile::Benchmark
                                    && cell_or_q_has_attr_ci(
                                        nl,
                                        cell_id,
                                        bit_pos as usize,
                                        "cdc_static",
                                    ));
                            let kind = if name.to_ascii_lowercase().contains("mem") {
                                "ff_array"
                            } else {
                                "ff_holding"
                            };
                            push_leaf(
                                bit,
                                ForeignSource {
                                    leaf_bit: bit,
                                    src_bit: Some(bit),
                                    src_domain: src_dom,
                                    src_name: name,
                                    src_kind: kind,
                                    comb_hops,
                                    is_static,
                                    via_qualified_mux: via_qmux,
                                    mux_qualifiers: if via_qmux {
                                        cone_mux_quals.clone()
                                    } else {
                                        Vec::new()
                                    },
                                    masked_by_qualifiers: Vec::new(),
                                },
                            );
                        }
                    }
                    // Always stop at FF boundary
                    continue;
                }

                if cell.kind.is_memory() {
                    if let Some(ref mem) = cell.mem_info {
                        let w = mem_param_usize(cell, "WIDTH", 1).max(1);
                        let rport = if cell.kind == CellKind::MemRdV2 {
                            0
                        } else {
                            (bit_pos as usize) / w
                        };
                        let rd_clocked = mem
                            .port_clocks
                            .iter()
                            .find(|p| !p.is_write && p.port_index == rport)
                            .is_some_and(|p| p.clocked);

                        // Synchronous read port launches data on its own read clock (`rd_dom`).
                        if rd_clocked {
                            if let Some(ClockAssignStatus::Assigned { domains, .. }) = setup
                                .clock_tree
                                .mem_port_assignments
                                .get(&(cell_id, false, rport))
                            {
                                for &rd_dom in domains {
                                    if dm.relation(rd_dom, dst_dom) == ClockRelation::Asynchronous {
                                        push_leaf(
                                            bit,
                                            ForeignSource {
                                                leaf_bit: bit,
                                                src_bit: Some(bit),
                                                src_domain: rd_dom,
                                                src_name: nl.bit_label(bit),
                                                src_kind: "mem_rd",
                                                comb_hops,
                                                is_static: false,
                                                via_qualified_mux: via_qmux,
                                                mux_qualifiers: if via_qmux {
                                                    cone_mux_quals.clone()
                                                } else {
                                                    Vec::new()
                                                },
                                                masked_by_qualifiers: Vec::new(),
                                            },
                                        );
                                    }
                                }
                            }
                        }

                        let norm_id = mem.memid.trim_start_matches('\\');
                        for &wcid in &nl.mem_cells {
                            let wcell = nl.cell(wcid);
                            if !matches!(wcell.kind, CellKind::MemV2 | CellKind::MemWrV2) {
                                continue;
                            }
                            let Some(ref wmem) = wcell.mem_info else {
                                continue;
                            };
                            if wmem.memid.trim_start_matches('\\') != norm_id {
                                continue;
                            }
                            for pc in &wmem.port_clocks {
                                if !pc.is_write || !pc.clocked {
                                    continue;
                                }
                                if let Some(ClockAssignStatus::Assigned { domains, .. }) = setup
                                    .clock_tree
                                    .mem_port_assignments
                                    .get(&(wcid, true, pc.port_index))
                                {
                                    for &src_dom in domains {
                                        if dm.relation(src_dom, dst_dom)
                                            == ClockRelation::Asynchronous
                                        {
                                            push_leaf(
                                                bit,
                                                ForeignSource {
                                                    leaf_bit: bit,
                                                    src_bit: None,
                                                    src_domain: src_dom,
                                                    src_name: mem.memid.clone(),
                                                    src_kind: "mem",
                                                    comb_hops,
                                                    is_static: false,
                                                    via_qualified_mux: via_qmux,
                                                    mux_qualifiers: if via_qmux {
                                                        cone_mux_quals.clone()
                                                    } else {
                                                        Vec::new()
                                                    },
                                                    masked_by_qualifiers: Vec::new(),
                                                },
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        // For unclocked asynchronous read ports (`$memrd` / `$mem_v2` with `CLK_ENABLE=0`),
                        // also trace `ADDR` / `EN` combinational drivers so foreign read addresses are caught.
                        let mut enqueue_mem_ctrl = |ib: BitId| {
                            if !ib.is_const() && fast_masks.may_reach_async(ib, dst_dom) {
                                let next_mask = match seen_mask.get(&ib) {
                                    None => Some(path_mask.clone()),
                                    Some(old) => {
                                        let next_m = old.intersect_with(&path_mask);
                                        (&next_m != old).then_some(next_m)
                                    }
                                };
                                if let Some(nm) = next_mask {
                                    seen_mask.insert(ib, nm.clone());
                                    visited_count += 1;
                                    queue.push_back((ib, comb_hops + 1, via_qmux, nm));
                                }
                            }
                        };
                        if cell.kind == CellKind::MemRdV2
                            && mem.port_clocks.first().is_some_and(|pc| !pc.clocked)
                        {
                            for pin in ["ADDR", "EN"] {
                                if let Some(in_bits) = cell.input_bits(pin) {
                                    for &ib in in_bits {
                                        enqueue_mem_ctrl(ib);
                                    }
                                }
                            }
                        } else if cell.kind == CellKind::MemV2 {
                            let w = mem_param_usize(cell, "WIDTH", 1).max(1);
                            let abits = mem_param_usize(cell, "ABITS", 0);
                            let rport = (bit_pos as usize) / w;
                            let unclocked = mem
                                .port_clocks
                                .iter()
                                .find(|p| !p.is_write && p.port_index == rport)
                                .is_some_and(|p| !p.clocked);
                            if unclocked {
                                if let Some(rd_addr) = cell.input_bits("RD_ADDR") {
                                    for &ib in rd_addr.iter().skip(rport * abits).take(abits) {
                                        enqueue_mem_ctrl(ib);
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }

                if !cell.kind.is_combinational() {
                    continue;
                }

                if comb_hops >= opts.max_cone_depth || visited_count >= opts.max_cone_bits {
                    truncated = true;
                    continue;
                }

                let const_mux_sel = if cell.kind == CellKind::Mux {
                    cell.input_bits("S")
                        .and_then(|v| v.first())
                        .and_then(|&s| crate::setup::reset_tree::eval_const_bit(nl, s))
                } else {
                    None
                };
                let next_hops = if cell.kind == CellKind::Buf || const_mux_sel.is_some() {
                    comb_hops
                } else {
                    comb_hops + 1
                };

                let mut next_qmux = via_qmux;
                if matches!(
                    cell.kind,
                    CellKind::Mux | CellKind::Pmux | CellKind::Bmux | CellKind::Bwmux
                ) {
                    if let Some(s_bits) = cell.input_bits("S") {
                        for &sb in s_bits {
                            if syncs.collect_all_qualifier_names(sb, &mut cone_mux_quals) {
                                next_qmux = true;
                            }
                        }
                    }
                }

                // Compute per-input clean qualifier masks for conjunctive AND-trees,
                // Yosys `opt_dff` CNF `$reduce_and` / const-`$eq`, and Mux/Pmux gating.
                let out_width = cell.output_bits("Y").map(|y| y.len()).unwrap_or(1);
                let mut mask_for_a = DomSet::empty();
                let mut mask_for_b = DomSet::empty();
                let mut pmux_lane_masks: Vec<DomSet> = Vec::new();
                // Optional per-bit sibling masks for a single pin (used by `$reduce_and` and const-`$eq`).
                let mut per_bit_pin_masks: Option<(&'static str, Vec<DomSet>)> = None;
                if cell.type_name == "$logic_and" {
                    if let (Some(a_bits), Some(b_bits)) =
                        (cell.input_bits("A"), cell.input_bits("B"))
                    {
                        mask_for_b = conj_clean_mask_slice(
                            nl,
                            a_bits,
                            dst_dom,
                            syncs,
                            fast_masks,
                            &mut mask_qual_names,
                            false,
                            16,
                        );
                        mask_for_a = conj_clean_mask_slice(
                            nl,
                            b_bits,
                            dst_dom,
                            syncs,
                            fast_masks,
                            &mut mask_qual_names,
                            false,
                            16,
                        );
                    }
                } else if cell.kind == CellKind::And {
                    if let (Some(a_bits), Some(b_bits)) =
                        (cell.input_bits("A"), cell.input_bits("B"))
                    {
                        if a_bits.len() == out_width && b_bits.len() == out_width {
                            if let (Some(&ab), Some(&bb)) =
                                (a_bits.get(bit_pos as usize), b_bits.get(bit_pos as usize))
                            {
                                mask_for_b = conj_clean_mask_bit(
                                    nl,
                                    ab,
                                    dst_dom,
                                    syncs,
                                    fast_masks,
                                    &mut mask_qual_names,
                                    false,
                                    16,
                                );
                                mask_for_a = conj_clean_mask_bit(
                                    nl,
                                    bb,
                                    dst_dom,
                                    syncs,
                                    fast_masks,
                                    &mut mask_qual_names,
                                    cell.type_name == "$_ANDNOT_",
                                    16,
                                );
                            }
                        }
                    }
                } else if cell.type_name == "$logic_or" {
                    // `(|A) || (|B)`: if any bit of `A` is forced to 1 by a clean qualifier,
                    // the output is forced to 1 regardless of `B` (and symmetrically for `B`).
                    if let (Some(a_bits), Some(b_bits)) =
                        (cell.input_bits("A"), cell.input_bits("B"))
                    {
                        for &ab in a_bits {
                            let m = conj_clean_mask_bit(
                                nl,
                                ab,
                                dst_dom,
                                syncs,
                                fast_masks,
                                &mut mask_qual_names,
                                true,
                                16,
                            );
                            mask_for_b = mask_for_b.union_with(&m);
                        }
                        for &bb in b_bits {
                            let m = conj_clean_mask_bit(
                                nl,
                                bb,
                                dst_dom,
                                syncs,
                                fast_masks,
                                &mut mask_qual_names,
                                true,
                                16,
                            );
                            mask_for_a = mask_for_a.union_with(&m);
                        }
                    }
                } else if cell.kind == CellKind::Or {
                    if let (Some(a_bits), Some(b_bits)) =
                        (cell.input_bits("A"), cell.input_bits("B"))
                    {
                        if a_bits.len() == out_width && b_bits.len() == out_width {
                            if let (Some(&ab), Some(&bb)) =
                                (a_bits.get(bit_pos as usize), b_bits.get(bit_pos as usize))
                            {
                                mask_for_b = conj_clean_mask_bit(
                                    nl,
                                    ab,
                                    dst_dom,
                                    syncs,
                                    fast_masks,
                                    &mut mask_qual_names,
                                    true,
                                    16,
                                );
                                mask_for_a = conj_clean_mask_bit(
                                    nl,
                                    bb,
                                    dst_dom,
                                    syncs,
                                    fast_masks,
                                    &mut mask_qual_names,
                                    cell.type_name != "$_ORNOT_",
                                    16,
                                );
                            }
                        }
                    }
                } else if cell.kind == CellKind::Mux {
                    if let (Some(s_bits), Some(b_bits)) =
                        (cell.input_bits("S"), cell.input_bits("B"))
                    {
                        if s_bits.len() == 1 {
                            // `B` is ONLY selected when `S == 1`, so any clean conjunctive qualifier
                            // forcing `S == 0` strictly masks `B` (regardless of `A`).
                            mask_for_b = conj_clean_mask_bit(
                                nl,
                                s_bits[0],
                                dst_dom,
                                syncs,
                                fast_masks,
                                &mut mask_qual_names,
                                false,
                                16,
                            );
                            // `A` (`S == 0` branch) is masked when a clean conjunctive qualifier
                            // forces `S == 1` and `B` is constant (e.g. `empty ? 1'b0 : rdata[0]`).
                            if b_bits
                                .get(bit_pos as usize)
                                .is_some_and(|&bb| peel_buf_only(nl, bb).is_const())
                            {
                                mask_for_a = conj_clean_mask_bit(
                                    nl,
                                    s_bits[0],
                                    dst_dom,
                                    syncs,
                                    fast_masks,
                                    &mut mask_qual_names,
                                    true,
                                    16,
                                );
                            }
                        }
                    }
                } else if cell.kind == CellKind::Pmux {
                    if let Some(s_bits) = cell.input_bits("S") {
                        pmux_lane_masks = s_bits
                            .iter()
                            .map(|&sb| {
                                conj_clean_mask_bit(
                                    nl,
                                    sb,
                                    dst_dom,
                                    syncs,
                                    fast_masks,
                                    &mut mask_qual_names,
                                    false,
                                    16,
                                )
                            })
                            .collect();
                    }
                } else if cell.type_name == "$reduce_and" {
                    // N-input conjunction (`A[0] & A[1] & ...`): each bit `i` is masked by
                    // the union of clean zero-forcing qualifiers on all sibling bits `j != i`,
                    // plus CNF shared-clean-disjunct factoring `(S | Q) & (S | X) == S | (Q & X)`
                    // produced by Yosys `opt_dff::make_patterns_logic` for nested `if` blocks.
                    if let Some(a_bits) = cell.input_bits("A") {
                        let own: Vec<DomSet> = a_bits
                            .iter()
                            .map(|&ab| {
                                conj_clean_mask_bit(
                                    nl,
                                    ab,
                                    dst_dom,
                                    syncs,
                                    fast_masks,
                                    &mut mask_qual_names,
                                    false,
                                    16,
                                )
                            })
                            .collect();
                        let n = own.len();
                        let mut pref = vec![DomSet::empty(); n];
                        let mut suff = vec![DomSet::empty(); n];
                        for i in 1..n {
                            pref[i] = pref[i - 1].union_with(&own[i - 1]);
                        }
                        for i in (0..n.saturating_sub(1)).rev() {
                            suff[i] = suff[i + 1].union_with(&own[i + 1]);
                        }
                        let mut sib: Vec<DomSet> =
                            (0..n).map(|i| pref[i].union_with(&suff[i])).collect();

                        // Extract disjunctive clause literals `(bit, active_val)` for `$ne(var, C)` / `$or` / `$logic_or`.
                        let disj_lits: Vec<Option<Vec<(BitId, bool)>>> = a_bits
                            .iter()
                            .map(|&ab| {
                                let p = peel_buf_only(nl, ab);
                                let BitDriver::CellOut { cell_id: cc, .. } = nl.driver_of(p)?
                                else {
                                    return None;
                                };
                                let c = nl.cell(cc);
                                if matches!(c.type_name.as_str(), "$ne" | "$nex") {
                                    let (_, vbits, cones) = const_cmp_operands(nl, c)?;
                                    Some(
                                        vbits
                                            .iter()
                                            .zip(cones.iter())
                                            .map(|(&vb, &c1)| (peel_buf_only(nl, vb), !c1))
                                            .collect(),
                                    )
                                } else if c.type_name == "$logic_or" || c.kind == CellKind::Or {
                                    let (Some(la), Some(lb)) = (c.input_bits("A"), c.input_bits("B"))
                                    else {
                                        return None;
                                    };
                                    if la.len() == 1 && lb.len() == 1 {
                                        Some(vec![
                                            (peel_buf_only(nl, la[0]), true),
                                            (peel_buf_only(nl, lb[0]), true),
                                        ])
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            })
                            .collect();

                        for i in 0..n {
                            let Some(ref li) = disj_lits[i] else {
                                continue;
                            };
                            for (j, lj_opt) in disj_lits.iter().enumerate() {
                                if i == j {
                                    continue;
                                }
                                let Some(ref lj) = lj_opt else {
                                    continue;
                                };
                                let shared_clean = li
                                    .iter()
                                    .filter(|lit| lj.contains(lit))
                                    .collect::<Vec<_>>();
                                if shared_clean.is_empty()
                                    || !shared_clean
                                        .iter()
                                        .all(|&&(sb, _)| !fast_masks.may_reach_async(sb, dst_dom))
                                {
                                    continue;
                                }
                                let rem_j: Vec<(BitId, bool)> = lj
                                    .iter()
                                    .filter(|lit| !li.contains(lit))
                                    .map(|&(rb, active_val)| (rb, !active_val))
                                    .collect();
                                if !rem_j.is_empty() {
                                    let m = eval_nary_conj_mask(
                                        nl,
                                        &rem_j,
                                        false,
                                        dst_dom,
                                        syncs,
                                        fast_masks,
                                        &mut mask_qual_names,
                                        16,
                                    );
                                    sib[i] = sib[i].union_with(&m);
                                }
                            }
                        }

                        per_bit_pin_masks = Some(("A", sib));
                    }
                } else if cell.type_name == "$reduce_or" {
                    // N-input disjunction (`|A`): any sibling bit `j != i` forced to 1
                    // forces the entire reduction to 1 and strictly masks bit `i`.
                    if let Some(a_bits) = cell.input_bits("A") {
                        let own: Vec<DomSet> = a_bits
                            .iter()
                            .map(|&ab| {
                                conj_clean_mask_bit(
                                    nl,
                                    ab,
                                    dst_dom,
                                    syncs,
                                    fast_masks,
                                    &mut mask_qual_names,
                                    true,
                                    16,
                                )
                            })
                            .collect();
                        let n = own.len();
                        let mut pref = vec![DomSet::empty(); n];
                        let mut suff = vec![DomSet::empty(); n];
                        for i in 1..n {
                            pref[i] = pref[i - 1].union_with(&own[i - 1]);
                        }
                        for i in (0..n.saturating_sub(1)).rev() {
                            suff[i] = suff[i + 1].union_with(&own[i + 1]);
                        }
                        let sib: Vec<DomSet> =
                            (0..n).map(|i| pref[i].union_with(&suff[i])).collect();
                        per_bit_pin_masks = Some(("A", sib));
                    }
                } else if matches!(cell.type_name.as_str(), "$eq" | "$eqx" | "$ne" | "$nex") {
                    // `var == C` (conjunctive) / `var != C` (disjunctive): any sibling bit `j != i`
                    // forced to `!C[j]` forces the comparator to constant `0` / `1`, masking bit `i`.
                    if let Some((var_pin, var_bits, const_ones)) = const_cmp_operands(nl, cell) {
                        let own: Vec<DomSet> = var_bits
                            .iter()
                            .zip(const_ones.iter())
                            .map(|(&vb, &c1)| {
                                conj_clean_mask_bit(
                                    nl,
                                    vb,
                                    dst_dom,
                                    syncs,
                                    fast_masks,
                                    &mut mask_qual_names,
                                    !c1,
                                    16,
                                )
                            })
                            .collect();
                        let n = own.len();
                        let mut pref = vec![DomSet::empty(); n];
                        let mut suff = vec![DomSet::empty(); n];
                        for i in 1..n {
                            pref[i] = pref[i - 1].union_with(&own[i - 1]);
                        }
                        for i in (0..n.saturating_sub(1)).rev() {
                            suff[i] = suff[i + 1].union_with(&own[i + 1]);
                        }
                        let sib: Vec<DomSet> =
                            (0..n).map(|i| pref[i].union_with(&suff[i])).collect();
                        per_bit_pin_masks = Some((var_pin, sib));
                    }
                }

                for (pin_name, in_bits) in &cell.inputs {
                    if let Some(sv) = const_mux_sel {
                        let keep_pin = if sv { "B" } else { "A" };
                        if pin_name.as_str() != keep_pin {
                            continue;
                        }
                    }
                    let child_mask = match pin_name.as_str() {
                        "A" => path_mask.union_with(&mask_for_a),
                        "B" => path_mask.union_with(&mask_for_b),
                        _ => path_mask.clone(),
                    };

                    let slice_match = matches!(
                        cell.kind,
                        CellKind::Buf
                            | CellKind::Not
                            | CellKind::And
                            | CellKind::Or
                            | CellKind::Xor
                            | CellKind::Mux
                    ) && pin_name != "S"
                        && in_bits.len() == out_width;

                    let mut enqueue = |ib: BitId, emask: &DomSet| {
                        if !ib.is_const() && fast_masks.may_reach_async(ib, dst_dom) {
                            let next_mask = match seen_mask.get(&ib) {
                                None => Some(emask.clone()),
                                Some(old) => {
                                    let next_m = old.intersect_with(emask);
                                    (&next_m != old).then_some(next_m)
                                }
                            };
                            if let Some(nm) = next_mask {
                                seen_mask.insert(ib, nm.clone());
                                visited_count += 1;
                                queue.push_back((ib, next_hops, next_qmux, nm));
                            }
                        }
                    };

                    if slice_match {
                        if let Some(&ib) = in_bits.get(bit_pos as usize) {
                            enqueue(ib, &child_mask);
                        }
                    } else if cell.kind == CellKind::Bmux && pin_name == "A" {
                        let lanes = in_bits.len() / out_width.max(1);
                        for lane in 0..lanes {
                            if let Some(&ib) = in_bits.get(lane * out_width + bit_pos as usize) {
                                enqueue(ib, &child_mask);
                            }
                        }
                    } else if cell.kind == CellKind::Pmux && pin_name == "B" {
                        let lanes = in_bits.len() / out_width.max(1);
                        for lane in 0..lanes {
                            let lane_mask = match pmux_lane_masks.get(lane) {
                                Some(lm) => path_mask.union_with(lm),
                                None => path_mask.clone(),
                            };
                            if let Some(&ib) = in_bits.get(lane * out_width + bit_pos as usize) {
                                enqueue(ib, &lane_mask);
                            }
                        }
                    } else if let Some((_, ref bit_masks)) = per_bit_pin_masks
                        .as_ref()
                        .filter(|(p, _)| *p == pin_name.as_str())
                    {
                        for (idx, &ib) in in_bits.iter().enumerate() {
                            let emask = match bit_masks.get(idx) {
                                Some(bm) => path_mask.union_with(bm),
                                None => path_mask.clone(),
                            };
                            enqueue(ib, &emask);
                        }
                    } else {
                        for &ib in in_bits {
                            enqueue(ib, &child_mask);
                        }
                    }
                }
            }
        }
    }

    let mut out = Vec::with_capacity(raw_out.len());
    for (leaf_bit, mut fs) in raw_out {
        if seen_mask
            .get(&leaf_bit)
            .is_some_and(|m| m.contains(fs.src_domain))
        {
            if let Some(names) = mask_qual_names.get(&fs.src_domain) {
                fs.masked_by_qualifiers = names.iter().cloned().collect();
            }
        }
        out.push(fs);
    }

    (out, truncated)
}

fn bit_groups_meet_via_mux_only(
    nl: &Netlist,
    syncs: &SyncDetectionResult,
    src_d: DomainId,
    bit: BitId,
    depth: usize,
) -> bool {
    let p = peel_buf_only(nl, bit);
    if p.is_const() || syncs.comb_group_count_for_domain(p, src_d) <= 1 {
        return true;
    }
    if depth == 0 {
        return false;
    }
    let Some(BitDriver::CellOut {
        cell_id, bit_pos, ..
    }) = nl.driver_of(p)
    else {
        return false;
    };
    let cell = nl.cell(cell_id);
    let bp = bit_pos as usize;
    let out_w = cell.output_bits("Y").map(|y| y.len()).unwrap_or(1).max(1);
    match cell.kind {
        CellKind::Not => cell
            .input_bits("A")
            .filter(|a| a.len() == out_w)
            .and_then(|a| a.get(bp))
            .is_some_and(|&ab| bit_groups_meet_via_mux_only(nl, syncs, src_d, ab, depth - 1)),
        CellKind::Mux => {
            let (Some(s), Some(a), Some(b)) = (
                cell.input_bits("S"),
                cell.input_bits("A"),
                cell.input_bits("B"),
            ) else {
                return false;
            };
            if s.iter()
                .any(|&sb| !sb.is_const() && syncs.comb_group_count_for_domain(sb, src_d) > 0)
            {
                return false;
            }
            let (Some(&ab), Some(&bb)) = (a.get(bp), b.get(bp)) else {
                return false;
            };
            bit_groups_meet_via_mux_only(nl, syncs, src_d, ab, depth - 1)
                && bit_groups_meet_via_mux_only(nl, syncs, src_d, bb, depth - 1)
        }
        CellKind::Pmux => {
            let (Some(s), Some(a), Some(b)) = (
                cell.input_bits("S"),
                cell.input_bits("A"),
                cell.input_bits("B"),
            ) else {
                return false;
            };
            if s.iter()
                .any(|&sb| !sb.is_const() && syncs.comb_group_count_for_domain(sb, src_d) > 0)
            {
                return false;
            }
            let Some(&ab) = a.get(bp) else {
                return false;
            };
            if !bit_groups_meet_via_mux_only(nl, syncs, src_d, ab, depth - 1) {
                return false;
            }
            let lanes = b.len() / out_w;
            (0..lanes).all(|lane| {
                b.get(lane * out_w + bp).is_some_and(|&lb| {
                    bit_groups_meet_via_mux_only(nl, syncs, src_d, lb, depth - 1)
                })
            })
        }
        CellKind::Bmux => {
            let (Some(s), Some(a)) = (cell.input_bits("S"), cell.input_bits("A")) else {
                return false;
            };
            if s.iter()
                .any(|&sb| !sb.is_const() && syncs.comb_group_count_for_domain(sb, src_d) > 0)
            {
                return false;
            }
            let lanes = a.len() / out_w;
            (0..lanes).all(|lane| {
                a.get(lane * out_w + bp).is_some_and(|&lb| {
                    bit_groups_meet_via_mux_only(nl, syncs, src_d, lb, depth - 1)
                })
            })
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn check_reconvergence_for_flop(
    nl: &Netlist,
    dm: &crate::setup::domain_map::DomainMap,
    syncs: &SyncDetectionResult,
    dst_dom: DomainId,
    dst_base: &str,
    src_loc: Option<String>,
    d_bit: BitId,
    sync_rst_bit: Option<BitId>,
    enable_bits: &[BitId],
    acc: &mut ChunkAcc,
) {
    let mut combined: BTreeMap<DomainId, BTreeSet<String>> = BTreeMap::new();
    if let Some(sr) = sync_rst_bit {
        syncs.collect_comb_sync_groups_for(sr, &mut combined);
    }
    for &eb in enable_bits {
        syncs.collect_comb_sync_groups_for(eb, &mut combined);
    }
    syncs.collect_comb_sync_groups_for(d_bit, &mut combined);

    for (src_d, gset) in combined {
        if gset.len() >= 2 && dm.relation(src_d, dst_dom) == ClockRelation::Asynchronous {
            let via_mux_only = sync_rst_bit.is_none_or(|sr| {
                sr.is_const() || syncs.comb_group_count_for_domain(sr, src_d) == 0
            }) && enable_bits
                .iter()
                .all(|&eb| eb.is_const() || syncs.comb_group_count_for_domain(eb, src_d) == 0)
                && bit_groups_meet_via_mux_only(nl, syncs, src_d, d_bit, 16);
            let groups: Vec<String> = gset.into_iter().collect();
            acc.reconvergences.push(ReconvergencePoint {
                reconv_id: String::new(),
                src_domain: dm.domain_name(src_d).to_string(),
                dst_domain: dm.domain_name(dst_dom).to_string(),
                sink: dst_base.to_string(),
                sync_groups: groups,
                via_mux_only,
                src_loc: src_loc.clone(),
            });
        }
    }
}

fn mem_param_usize(cell: &crate::ir::netlist::Cell, key: &str, default: usize) -> usize {
    cell.parameters
        .get(key)
        .and_then(|v| crate::ir::netlist::parse_yosys_bitstring_u64(v))
        .map(|v| v as usize)
        .unwrap_or(default)
}

fn check_memory_ports(
    nl: &Netlist,
    setup: &SetupResult,
    syncs: &SyncDetectionResult,
    opts: &StructuralOptions,
    fast_masks: &UnsyncDomainMasks,
    out: &mut RulesOutput,
    violation_seen: &mut HashSet<String>,
) {
    let dm = &setup.domain_map;
    for &mcid in &nl.mem_cells {
        let cell = nl.cell(mcid);
        let Some(ref mem) = cell.mem_info else {
            continue;
        };
        if !matches!(
            cell.kind,
            CellKind::MemV2 | CellKind::MemWrV2 | CellKind::MemRdV2
        ) {
            continue;
        }
        let abits = mem_param_usize(cell, "ABITS", 0);
        let width = mem_param_usize(cell, "WIDTH", 0);
        for pc in &mem.port_clocks {
            if !pc.clocked {
                continue;
            }
            let Some(ClockAssignStatus::Assigned { domains, .. }) = setup
                .clock_tree
                .mem_port_assignments
                .get(&(mcid, pc.is_write, pc.port_index))
            else {
                continue;
            };
            for &pdom in domains {
                let i = pc.port_index;
                let disp_i = if cell.kind == CellKind::MemWrV2 {
                    mem_param_usize(cell, "PORTID", 0)
                } else {
                    i
                };
                let slice = |pin: &str, w: usize| -> Vec<BitId> {
                    cell.input_bits(pin)
                        .map(|v| v.iter().skip(i * w).take(w).copied().collect())
                        .unwrap_or_default()
                };
                let (ctrl, data, en): (Vec<BitId>, Vec<BitId>, Vec<BitId>) = match cell.kind {
                    CellKind::MemV2 if pc.is_write => (
                        slice("WR_ADDR", abits),
                        slice("WR_DATA", width),
                        slice("WR_EN", width),
                    ),
                    CellKind::MemV2 => {
                        let mut c = slice("RD_ADDR", abits);
                        c.extend(slice("RD_EN", 1));
                        (c, Vec::new(), Vec::new())
                    }
                    CellKind::MemWrV2 => (
                        cell.input_bits("ADDR")
                            .map(|v| v.to_vec())
                            .unwrap_or_default(),
                        cell.input_bits("DATA")
                            .map(|v| v.to_vec())
                            .unwrap_or_default(),
                        cell.input_bits("EN")
                            .map(|v| v.to_vec())
                            .unwrap_or_default(),
                    ),
                    CellKind::MemRdV2 => {
                        let mut c = cell
                            .input_bits("ADDR")
                            .map(|v| v.to_vec())
                            .unwrap_or_default();
                        if let Some(eb) = cell.input_bits("EN") {
                            c.extend(eb.iter().copied());
                        }
                        (c, Vec::new(), Vec::new())
                    }
                    _ => continue,
                };
                let mut en_qual_cache: HashMap<BitId, BTreeMap<DomainId, BTreeSet<String>>> =
                    HashMap::new();
                let data_en_quals: Vec<Option<BitId>> = (0..data.len())
                    .map(|d_idx| {
                        let eb = if en.len() == data.len() {
                            en.get(d_idx).copied()
                        } else if en.len() == 1 {
                            en.first().copied()
                        } else {
                            None
                        };
                        if let Some(b) = eb {
                            en_qual_cache.entry(b).or_insert_with(|| {
                                let mut q = BTreeMap::new();
                                syncs.collect_qualifiers_for(b, &mut q);
                                q
                            });
                        }
                        eb
                    })
                    .collect();
                let port_name = format!(
                    "{}.{}{}",
                    mem.memid.trim_start_matches('\\'),
                    if pc.is_write { "wr" } else { "rd" },
                    disp_i
                );
                let control_bits: Vec<BitId> = ctrl.iter().chain(en.iter()).copied().collect();
                for (is_data, bits) in [(false, control_bits), (true, data)] {
                    for (bit_idx, b) in bits.into_iter().enumerate() {
                        if b.is_const() || !fast_masks.may_reach_async(b, pdom) {
                            continue;
                        }
                        let (srcs, trunc) =
                            trace_foreign_sources(nl, setup, syncs, pdom, b, opts, fast_masks);
                        if trunc {
                            out.truncated_cones += 1;
                        }
                        for fs in srcs {
                            if fs.is_static {
                                continue;
                            }
                            if let Some(sdc_line) = setup.path_exceptions.exempt_line(
                                nl,
                                fs.src_bit,
                                fs.src_domain,
                                mcid,
                                None,
                                false,
                                Some(b),
                                pdom,
                            ) {
                                let f = Finding::structural(
                                    Severity::Info,
                                    "CDC-SDC",
                                    Some(dm.domain_name(fs.src_domain).to_string()),
                                    Some(dm.domain_name(pdom).to_string()),
                                    Some(strip_trailing_bit_index(&fs.src_name).to_string()),
                                    port_name.clone(),
                                    format!("crossing exempted by object-level set_false_path (SDC line {sdc_line})"),
                                    cell.src.clone(),
                                );
                                if violation_seen.insert(f.fingerprint()) {
                                    out.hard_violations.push(f);
                                }
                                continue;
                            }
                            let lane_en_qualified = is_data
                                && data_en_quals
                                    .get(bit_idx)
                                    .copied()
                                    .flatten()
                                    .and_then(|eb| en_qual_cache.get(&eb))
                                    .is_some_and(|q| q.contains_key(&fs.src_domain));
                            let qualified = fs.via_qualified_mux || lane_en_qualified;
                            if qualified {
                                continue;
                            }
                            let src_base = strip_trailing_bit_index(&fs.src_name).to_string();
                            let f = Finding::structural(
                                Severity::Error,
                                "CDC-001",
                                Some(dm.domain_name(fs.src_domain).to_string()),
                                Some(dm.domain_name(pdom).to_string()),
                                Some(src_base),
                                port_name.clone(),
                                format!(
                                    "unsynchronized {} -> {} signal `{}` drives memory {} port {} {} of `{}`",
                                    dm.domain_name(fs.src_domain),
                                    dm.domain_name(pdom),
                                    fs.src_name,
                                    if pc.is_write { "write" } else { "read" },
                                    disp_i,
                                    if is_data { "data" } else { "address/enable" },
                                    mem.memid.trim_start_matches('\\')
                                ),
                                cell.src.clone(),
                            );
                            if violation_seen.insert(f.fingerprint()) {
                                out.hard_violations.push(f);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Support of a sync group's source: the source bits themselves plus the endpoints (ports / flop
/// outputs) of the combinational data cone feeding each source flop bit.
fn group_source_support(
    nl: &Netlist,
    syncs: &SyncDetectionResult,
    gid: u32,
    opts: &StructuralOptions,
) -> (BTreeSet<u32>, BTreeSet<u32>, bool) {
    let mut cells = BTreeSet::new();
    let mut support = BTreeSet::new();
    let mut truncated = false;
    for &sb in syncs
        .group_src_bits
        .get(gid as usize)
        .map(|v| v.as_slice())
        .unwrap_or(&[])
    {
        support.insert(sb.0);
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(sb)
        else {
            continue;
        };
        let cell = nl.cell(cell_id);
        if !cell.kind.is_flop() {
            continue;
        }
        cells.insert(cell_id.0);
        let view = peel_hold_mux(nl, cell_id, bit_pos as usize);
        let mut stack: Vec<(BitId, usize)> = view
            .data_bits
            .iter()
            .copied()
            .map(|b| (b, 0usize))
            .collect();
        let mut seen: HashSet<BitId> = HashSet::new();
        while let Some((b, depth)) = stack.pop() {
            if b.is_const() || !seen.insert(b) {
                continue;
            }
            match nl.driver_of(b) {
                Some(BitDriver::CellOut { cell_id: c, .. })
                    if nl.cell(c).kind.is_combinational() =>
                {
                    if depth >= opts.max_cone_depth || seen.len() >= opts.max_cone_bits {
                        truncated = true;
                        continue;
                    }
                    let next_depth = if nl.cell(c).kind == CellKind::Buf {
                        depth
                    } else {
                        depth + 1
                    };
                    for (_, ins) in &nl.cell(c).inputs {
                        stack.extend(ins.iter().copied().map(|ib| (ib, next_depth)));
                    }
                }
                Some(_) => {
                    support.insert(b.0);
                }
                None => {}
            }
        }
    }
    (cells, support, truncated)
}

fn check_output_reconvergence(
    nl: &Netlist,
    setup: &SetupResult,
    syncs: &SyncDetectionResult,
    opts: &StructuralOptions,
    out: &mut RulesOutput,
    seen: &mut BTreeSet<(String, String, String, Vec<String>)>,
) {
    let dm = &setup.domain_map;
    let mut push = |out: &mut RulesOutput, src_d: DomainId, gids: &BTreeSet<u32>, sink: String| {
        let Some(dst_d) = gids
            .iter()
            .find_map(|&g| syncs.group_dst_dom.get(g as usize).copied().flatten())
        else {
            return;
        };
        if dm.relation(src_d, dst_d) != ClockRelation::Asynchronous {
            return;
        }
        let groups: Vec<String> = gids
            .iter()
            .map(|&g| syncs.group_names[g as usize].clone())
            .collect();
        let key = (
            dm.domain_name(src_d).to_string(),
            dm.domain_name(dst_d).to_string(),
            sink.clone(),
            groups.clone(),
        );
        if seen.insert(key) {
            out.reconvergences.push(ReconvergencePoint {
                reconv_id: String::new(),
                src_domain: dm.domain_name(src_d).to_string(),
                dst_domain: dm.domain_name(dst_d).to_string(),
                sink,
                sync_groups: groups,
                via_mux_only: false,
                src_loc: None,
            });
        }
    };
    for port in &nl.ports {
        if port.direction == crate::ir::netlist::PortDir::Input {
            continue;
        }
        // Group output-port reconvergence per `(src_domain, dst_domain)` so a packed multi-node
        // output vector (e.g. `rx_valid[3:0]` spanning `NODE_CLK0..3`) never merges unrelated
        // destination clock domains into one bogus reconvergence point.
        let mut union: BTreeMap<(DomainId, DomainId), BTreeSet<u32>> = BTreeMap::new();
        let mut per_bit_hit: BTreeSet<(DomainId, DomainId)> = BTreeSet::new();
        for (pos, &bit) in port.bits.iter().enumerate() {
            if bit.is_const() {
                continue;
            }
            let mut m: BTreeMap<DomainId, BTreeSet<u32>> = BTreeMap::new();
            syncs.comb_group_ids_for(bit, &mut m);
            for (sd, gids) in m {
                let mut by_dst: BTreeMap<DomainId, BTreeSet<u32>> = BTreeMap::new();
                for g in gids {
                    if let Some(dd) = syncs.group_dst_dom.get(g as usize).copied().flatten() {
                        by_dst.entry(dd).or_default().insert(g);
                    }
                }
                for (dd, dgids) in by_dst {
                    if dgids.len() >= 2 {
                        let sink = port.display_bit(pos);
                        push(out, sd, &dgids, sink);
                        per_bit_hit.insert((sd, dd));
                    }
                    union.entry((sd, dd)).or_default().extend(dgids);
                }
            }
        }
        for ((sd, dd), gids) in union {
            if per_bit_hit.contains(&(sd, dd)) || gids.len() < 2 {
                continue;
            }
            let mut cell_owner: HashMap<u32, u32> = HashMap::new();
            let mut bit_owner: HashMap<u32, u32> = HashMap::new();
            let mut corr: BTreeSet<u32> = BTreeSet::new();
            for &g in &gids {
                let (cells, support, trunc) = group_source_support(nl, syncs, g, opts);
                if trunc {
                    out.truncated_cones += 1;
                }
                for c in cells {
                    if let Some(&prev_g) = cell_owner.get(&c) {
                        if prev_g != g {
                            corr.insert(prev_g);
                            corr.insert(g);
                        }
                    } else {
                        cell_owner.insert(c, g);
                    }
                }
                for s in support {
                    if let Some(&prev_g) = bit_owner.get(&s) {
                        if prev_g != g {
                            corr.insert(prev_g);
                            corr.insert(g);
                        }
                    } else {
                        bit_owner.insert(s, g);
                    }
                }
            }
            if corr.len() >= 2 {
                push(out, sd, &corr, port.name.clone());
            }
        }
    }
}

/// CDC-008: Clock-as-Data and Glitchy Clock Network checks.
fn check_clock_network_rules(
    nl: &Netlist,
    setup: &SetupResult,
    opts: &StructuralOptions,
    out: &mut RulesOutput,
    violation_seen: &mut HashSet<String>,
) {
    let dm = &setup.domain_map;

    // Clock-as-Data: declared clock port bit feeding FF data/control pins directly or through combo
    if !dm.clock_port_bits.is_empty() {
        let mut tracker = crate::ir::cone::VisitTracker::new(nl.num_bits);
        let mut queue: VecDeque<(BitId, usize)> = VecDeque::new();
        for &clk_bit in &dm.clock_port_bits {
            if clk_bit.is_const() || dm.case_analysis.contains_key(&clk_bit) {
                continue;
            }
            let clk_dom_name = dm
                .bit_to_clock_domains
                .get(&clk_bit)
                .and_then(|v| v.first())
                .map(|&d| dm.domain_name(d).to_string());
            let clk_label = nl.bit_label(clk_bit);

            tracker.reset();
            tracker.mark(clk_bit);
            queue.clear();
            queue.push_back((clk_bit, 0));
            let mut visited_count = 1usize;
            let mut truncated = false;

            while let Some((bit, depth)) = queue.pop_front() {
                for sink in nl.sinks_of(bit) {
                    let cell = nl.cell(sink.cell_id);
                    let pin_name = cell
                        .inputs
                        .get(sink.pin_idx as usize)
                        .map(|(n, _)| n.as_str())
                        .unwrap_or("");
                    if cell.kind.is_flop()
                        && matches!(
                            pin_name,
                            "D" | "EN" | "SRST" | "ARST" | "ALOAD" | "AD" | "SET" | "CLR"
                        )
                    {
                        let disp = nl.flop_display_name(cell.id);
                        let f = Finding::structural(
                            Severity::Error,
                            "CDC-008",
                            clk_dom_name.clone(),
                            single_flop_domain(setup, cell.id)
                                .map(|(d, _)| dm.domain_name(d).to_string()),
                            Some(clk_label.clone()),
                            disp.clone(),
                            format!(
                                "clock signal `{clk_label}` is used as data/control on pin `{pin_name}` of `{disp}`"
                            ),
                            cell.src.clone(),
                        );
                        if violation_seen.insert(f.fingerprint()) {
                            out.hard_violations.push(f);
                        }
                    } else if cell.kind.is_combinational() {
                        if cell.kind == CellKind::Mux {
                            if let Some(sel) = cell
                                .input_bits("S")
                                .and_then(|s| s.first())
                                .and_then(|sb| dm.case_analysis.get(sb).copied())
                            {
                                if (pin_name == "A" && sel)
                                    || (pin_name == "B" && !sel)
                                    || pin_name == "S"
                                {
                                    continue;
                                }
                            }
                        }
                        if depth >= opts.max_cone_depth {
                            truncated = true;
                            continue;
                        }
                        let in_len = cell
                            .inputs
                            .get(sink.pin_idx as usize)
                            .map(|(_, v)| v.len())
                            .unwrap_or(0);
                        let out_w = cell.output_bits("Y").map(|y| y.len()).unwrap_or(0);
                        let lane_wise = matches!(
                            cell.kind,
                            CellKind::Buf
                                | CellKind::Not
                                | CellKind::And
                                | CellKind::Or
                                | CellKind::Xor
                                | CellKind::Mux
                        ) && pin_name != "S"
                            && in_len == out_w
                            && (sink.bit_pos as usize) < out_w;
                        for (_, out_bits) in &cell.outputs {
                            let slice: &[BitId] = if lane_wise && out_bits.len() == out_w {
                                &out_bits[sink.bit_pos as usize..=sink.bit_pos as usize]
                            } else {
                                out_bits.as_slice()
                            };
                            for &ob in slice {
                                if ob.is_const() || dm.case_analysis.contains_key(&ob) {
                                    continue;
                                }
                                if tracker.mark(ob) {
                                    if visited_count >= opts.max_cone_bits {
                                        truncated = true;
                                        break;
                                    }
                                    visited_count += 1;
                                    queue.push_back((ob, depth + 1));
                                }
                            }
                        }
                    }
                }
            }
            if truncated {
                out.truncated_cones += 1;
            }
        }
    }

    // Glitchy clock mux or combinational clock driving FF CLK pin
    for &cid in &nl.flop_cells {
        let cell = nl.cell(cid);
        let Some(ref ff) = cell.ff_info else {
            continue;
        };
        let Some(clk_bit) = ff.clk_bit else {
            continue;
        };
        let Some(BitDriver::CellOut {
            cell_id: drv_cid,
            bit_pos: drv_bpos,
            ..
        }) = nl.driver_of(peel_buf_only(nl, clk_bit))
        else {
            continue;
        };
        let drv_cell = nl.cell(drv_cid);
        let ff_domains: Vec<DomainId> = match setup.clock_tree.flop_assignments.get(&cid) {
            Some(ClockAssignStatus::Assigned { domains, .. }) => domains.clone(),
            _ => Vec::new(),
        };
        if drv_cell.kind.is_latch() {
            // A latch passing one clock on D and gated by another clock on EN combines clocks.
            if ff_domains.len() > 1 && !dm.all_exclusive(&ff_domains) {
                let names: Vec<&str> = ff_domains.iter().map(|&d| dm.domain_name(d)).collect();
                let f = Finding::structural(
                    Severity::Error,
                    "CDC-008",
                    None,
                    None,
                    Some(drv_cell.name.clone()),
                    nl.flop_display_name(cid),
                    format!(
                        "latch `{}` combines clocks [{}] onto the clock pin of `{}`",
                        drv_cell.name,
                        names.join(", "),
                        nl.flop_display_name(cid)
                    ),
                    cell.src.clone(),
                );
                if violation_seen.insert(f.fingerprint()) {
                    out.hard_violations.push(f);
                }
            }
            continue;
        }
        if !drv_cell.kind.is_combinational()
            || matches!(drv_cell.kind, CellKind::Buf | CellKind::Not)
        {
            continue;
        }
        // Allow `(* glitchless_clock_mux *)` attribute only outside untrusted benchmark grading
        if setup.profile != RunProfile::Benchmark
            && (drv_cell.has_attr_ci("glitchless_clock_mux")
                || bit_has_attr_ci(nl, clk_bit, "glitchless_clock_mux")
                || mux_select_marked_glitchless(nl, drv_cid))
        {
            continue;
        }
        // Allow static `$mux` pinned via `set_case_analysis` (already resolved to 1 domain without via_mux)
        if let Some(ClockAssignStatus::Assigned {
            via_mux: false,
            via_icg: false,
            ..
        }) = setup.clock_tree.flop_assignments.get(&cid)
        {
            continue;
        }
        // Allow degenerate mux whose data arms resolve to the exact same clock net and polarity
        if matches!(drv_cell.kind, CellKind::Mux | CellKind::Pmux)
            && mux_legs_equivalent(nl, drv_cid, drv_bpos as usize)
        {
            continue;
        }
        // Integrated clock gate: clock AND/OR an enable held stable by a latch / opposite-edge flop
        if ff_domains.len() == 1
            && is_icg_gate(nl, setup, drv_cid, drv_bpos as usize, ff_domains[0])
        {
            continue;
        }
        // Allow standard glitch-free clock mux pattern: OR of two interlocked AND gates clocked on opposite edges
        if is_glitch_free_clock_mux(nl, setup, drv_cid, drv_bpos as usize) {
            continue;
        }
        // Flag raw combinational gate / unpinned mux driving clock
        let f = Finding::structural(
            Severity::Error,
            "CDC-008",
            None,
            single_flop_domain(setup, cid).map(|(d, _)| dm.domain_name(d).to_string()),
            Some(drv_cell.name.clone()),
            nl.flop_display_name(cid),
            format!(
                "combinational cell `{}` (`{}`) drives clock pin of `{}` (clock glitch hazard)",
                drv_cell.name,
                drv_cell.type_name,
                nl.flop_display_name(cid)
            ),
            cell.src.clone(),
        );
        if violation_seen.insert(f.fingerprint()) {
            out.hard_violations.push(f);
        }
    }
}

/// `(* glitchless_clock_mux *)` on the register driving a clock-mux select.
fn mux_select_marked_glitchless(nl: &Netlist, mux_cid: CellId) -> bool {
    let cell = nl.cell(mux_cid);
    let Some(sel) = cell.input_bits("S") else {
        return false;
    };
    sel.iter().any(|&b| {
        let p = peel_buf_only(nl, b);
        if bit_has_attr_ci(nl, p, "glitchless_clock_mux") {
            return true;
        }
        match nl.driver_of(p) {
            Some(BitDriver::CellOut {
                cell_id, bit_pos, ..
            }) if nl.cell(cell_id).kind.is_flop() => {
                cell_or_q_has_attr_ci(nl, cell_id, bit_pos as usize, "glitchless_clock_mux")
            }
            _ => false,
        }
    })
}

fn peel_buf_not_with_parity(nl: &Netlist, mut bit: BitId) -> (BitId, bool) {
    let mut inv = false;
    for _ in 0..16 {
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(bit)
        else {
            break;
        };
        let c = nl.cell(cell_id);
        match c.kind {
            CellKind::Buf | CellKind::Not => {
                let Some(&a) = c.input_bits("A").and_then(|v| v.get(bit_pos as usize)) else {
                    break;
                };
                inv ^= c.kind == CellKind::Not;
                bit = a;
            }
            CellKind::Mux => {
                let Some(&a) = c.input_bits("A").and_then(|v| v.get(bit_pos as usize)) else {
                    break;
                };
                let Some(&b) = c.input_bits("B").and_then(|v| v.get(bit_pos as usize)) else {
                    break;
                };
                let Some(&s) = c.input_bits("S").and_then(|v| v.first()) else {
                    break;
                };
                if a == BitId(0) && b == BitId(1) {
                    bit = s;
                } else if a == BitId(1) && b == BitId(0) {
                    inv = !inv;
                    bit = s;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    (bit, inv)
}

fn mux_legs_equivalent(nl: &Netlist, mux_cid: CellId, lane: usize) -> bool {
    let cell = nl.cell(mux_cid);
    let out_w = cell.output_bits("Y").map(|y| y.len()).unwrap_or(1);
    if lane >= out_w {
        return false;
    }
    let Some(&a) = cell
        .input_bits("A")
        .filter(|v| v.len() == out_w)
        .and_then(|v| v.get(lane))
    else {
        return false;
    };
    let Some(b_bits) = cell.input_bits("B") else {
        return false;
    };
    let target = peel_buf_not_with_parity(nl, a);
    if target.0.is_const() {
        return false;
    }
    match cell.kind {
        CellKind::Mux => {
            b_bits.len() == out_w
                && b_bits
                    .get(lane)
                    .is_some_and(|&b| peel_buf_not_with_parity(nl, b) == target)
        }
        CellKind::Pmux => {
            let chunks = b_bits.len() / out_w;
            chunks >= 1
                && b_bits.len() == chunks * out_w
                && (0..chunks)
                    .all(|k| peel_buf_not_with_parity(nl, b_bits[k * out_w + lane]) == target)
        }
        _ => false,
    }
}

/// Recognize an integrated clock gate: `clk & en` (or `clk | en`) where `en` is held opaque during
/// the gate's non-controlling clock phase by a latch or opposite-edge flop on the same clock.
fn is_icg_gate(
    nl: &Netlist,
    setup: &SetupResult,
    gate_cid: CellId,
    lane: usize,
    dom: DomainId,
) -> bool {
    let gate = nl.cell(gate_cid);
    if !matches!(gate.kind, CellKind::And | CellKind::Or) {
        return false;
    }
    let out_w = gate.output_bits("Y").map(|y| y.len()).unwrap_or(1);
    if lane >= out_w {
        return false;
    }
    let clock_root_with_inv = |b: BitId| -> Option<(BitId, bool)> {
        let mut x = b;
        let mut inv = false;
        for _ in 0..8 {
            if setup
                .domain_map
                .bit_to_clock_domains
                .get(&x)
                .is_some_and(|v| v.contains(&dom))
            {
                return Some((x, inv));
            }
            match nl.driver_of(x) {
                Some(BitDriver::CellOut {
                    cell_id, bit_pos, ..
                }) => {
                    let c = nl.cell(cell_id);
                    match c.kind {
                        CellKind::Buf | CellKind::Not => {
                            inv ^= c.kind == CellKind::Not;
                            x = *c.input_bits("A")?.get(bit_pos as usize)?;
                        }
                        CellKind::Mux => {
                            let a = *c.input_bits("A")?.get(bit_pos as usize)?;
                            let b_in = *c.input_bits("B")?.get(bit_pos as usize)?;
                            let s = *c.input_bits("S")?.first()?;
                            if a == BitId(0) && b_in == BitId(1) {
                                x = s;
                            } else if a == BitId(1) && b_in == BitId(0) {
                                inv = !inv;
                                x = s;
                            } else {
                                return None;
                            }
                        }
                        _ => return None,
                    }
                }
                _ => return None,
            }
        }
        None
    };
    let legs: Vec<BitId> = ["A", "B"]
        .iter()
        .filter_map(|p| {
            gate.input_bits(p)
                .filter(|v| v.len() == out_w)
                .and_then(|v| v.get(lane).copied())
        })
        .collect();
    if legs.len() != 2 {
        return false;
    }
    let (clk_legs, en_legs): (Vec<BitId>, Vec<BitId>) = legs
        .into_iter()
        .partition(|&b| clock_root_with_inv(b).is_some());
    if clk_legs.len() != 1 || en_legs.len() != 1 {
        return false;
    }
    let Some((clk_root, gate_clk_inv)) = clock_root_with_inv(clk_legs[0]) else {
        return false;
    };
    let sensitive_root_high = match gate.kind {
        CellKind::And => !gate_clk_inv,
        CellKind::Or => gate_clk_inv,
        _ => return false,
    };
    let en = crate::setup::reset_tree::peel_buf_not(nl, en_legs[0]);
    match nl.driver_of(en) {
        Some(BitDriver::CellOut { cell_id, .. }) => {
            let c = nl.cell(cell_id);
            if c.kind.is_latch() {
                if let Some(ref l) = c.latch_info {
                    if let Some((lat_root, lat_clk_inv)) = l.en_bit.and_then(clock_root_with_inv) {
                        let transparent_root_high = l.en_active_high ^ lat_clk_inv;
                        return lat_root == clk_root
                            && transparent_root_high != sensitive_root_high;
                    }
                }
                return false;
            }
            if c.kind.is_flop() {
                if let Some((d, ff_edge)) = single_flop_domain(setup, cell_id) {
                    let safe_edge = if sensitive_root_high {
                        crate::model::ClockEdge::Negedge
                    } else {
                        crate::model::ClockEdge::Posedge
                    };
                    return d == dom && ff_edge == safe_edge;
                }
            }
            false
        }
        _ => false,
    }
}

/// Recognize textbook interlocked glitch-free clock mux:
/// `OR(AND(clk_a, en_a), AND(clk_b, en_b))` where each `en_i` comes from a non-controlling-phase
/// FF on `clk_i` and asserting `en_j` forces `en_i`'s next-state input to the disabled level.
fn is_glitch_free_clock_mux(
    nl: &Netlist,
    setup: &SetupResult,
    or_cid: CellId,
    lane: usize,
) -> bool {
    let or_cell = nl.cell(or_cid);
    if or_cell.kind != CellKind::Or {
        return false;
    }
    let out_w = or_cell.output_bits("Y").map(|y| y.len()).unwrap_or(1);
    let (Some(a), Some(b)) = (
        or_cell
            .input_bits("A")
            .filter(|v| v.len() == out_w)
            .and_then(|v| v.get(lane).copied()),
        or_cell
            .input_bits("B")
            .filter(|v| v.len() == out_w)
            .and_then(|v| v.get(lane).copied()),
    ) else {
        return false;
    };
    let (Some(leg_a), Some(leg_b)) = (
        parse_glitch_free_mux_leg(nl, setup, a),
        parse_glitch_free_mux_leg(nl, setup, b),
    ) else {
        return false;
    };
    leg_a.dom != leg_b.dom
        && leg_a.q_bit != leg_b.q_bit
        && mux_leg_disables_peer(nl, &leg_a, &leg_b)
        && mux_leg_disables_peer(nl, &leg_b, &leg_a)
}

struct GlitchFreeMuxLeg {
    dom: DomainId,
    q_bit: BitId,
    d_bit: BitId,
    active_q_val: bool,
}

fn parse_glitch_free_mux_leg(
    nl: &Netlist,
    setup: &SetupResult,
    bit: BitId,
) -> Option<GlitchFreeMuxLeg> {
    let Some(BitDriver::CellOut {
        cell_id,
        bit_pos: and_bpos,
        ..
    }) = nl.driver_of(peel_buf_only(nl, bit))
    else {
        return None;
    };
    let cell = nl.cell(cell_id);
    if cell.kind != CellKind::And {
        return None;
    }
    let and_w = cell.output_bits("Y").map(|y| y.len()).unwrap_or(1);
    let and_lane = and_bpos as usize;
    let trace_decl_clock = |mut x: BitId| -> Option<(DomainId, bool)> {
        let mut inv = false;
        for _ in 0..8 {
            if let Some(doms) = setup.domain_map.bit_to_clock_domains.get(&x) {
                if doms.len() == 1 {
                    return Some((doms[0], inv));
                }
            }
            match nl.driver_of(x) {
                Some(BitDriver::CellOut {
                    cell_id: cid,
                    bit_pos,
                    ..
                }) if matches!(nl.cell(cid).kind, CellKind::Buf | CellKind::Not) => {
                    inv ^= nl.cell(cid).kind == CellKind::Not;
                    x = *nl.cell(cid).input_bits("A")?.get(bit_pos as usize)?;
                }
                _ => return None,
            }
        }
        None
    };
    let in_a = *cell
        .input_bits("A")
        .filter(|v| v.len() == and_w)?
        .get(and_lane)?;
    let in_b = *cell
        .input_bits("B")
        .filter(|v| v.len() == and_w)?
        .get(and_lane)?;
    for (clk_in, en_in) in [(in_a, in_b), (in_b, in_a)] {
        let Some((clk_dom, clk_inv)) = trace_decl_clock(clk_in) else {
            continue;
        };
        let (en_src, en_inv, en_incomplete) = crate::setup::reset_tree::trace_buf_not(
            nl,
            en_in,
            crate::setup::reset_tree::DEFAULT_BUF_NOT_HOPS,
        );
        if en_incomplete {
            continue;
        }
        let Some(BitDriver::CellOut {
            cell_id: fcid,
            bit_pos,
            ..
        }) = nl.driver_of(en_src)
        else {
            continue;
        };
        let Some((ff_dom, ff_edge)) = single_flop_domain(setup, fcid) else {
            continue;
        };
        let safe_edge = if !clk_inv {
            crate::model::ClockEdge::Negedge
        } else {
            crate::model::ClockEdge::Posedge
        };
        if ff_dom != clk_dom || ff_edge != safe_edge {
            continue;
        }
        let ff = nl.cell(fcid).ff_info.as_ref()?;
        let q_bit = *ff.q_bits.get(bit_pos as usize)?;
        let d_bit = *ff.d_bits.get(bit_pos as usize)?;
        return Some(GlitchFreeMuxLeg {
            dom: clk_dom,
            q_bit,
            d_bit,
            active_q_val: !en_inv,
        });
    }
    None
}

fn mux_leg_disables_peer(
    nl: &Netlist,
    active_leg: &GlitchFreeMuxLeg,
    peer_leg: &GlitchFreeMuxLeg,
) -> bool {
    let mut forced: Vec<(BitId, bool)> = vec![(active_leg.q_bit, active_leg.active_q_val)];
    // Propagate through up to 4 pure shift-register synchronizer FFs on the feedback path.
    let mut frontier = vec![(active_leg.q_bit, active_leg.active_q_val)];
    for _ in 0..4 {
        let mut next_frontier = Vec::new();
        for (src_b, val) in frontier {
            for sink in nl.sinks_of(src_b) {
                let sc = nl.cell(sink.cell_id);
                if let Some(ref ff) = sc.ff_info {
                    if ff.en_bit.is_none() {
                        if let (Some(&db), Some(&qb)) = (
                            ff.d_bits.get(sink.bit_pos as usize),
                            ff.q_bits.get(sink.bit_pos as usize),
                        ) {
                            if db == src_b && !forced.iter().any(|&(b, _)| b == qb) {
                                forced.push((qb, val));
                                next_frontier.push((qb, val));
                            }
                        }
                    }
                } else if matches!(sc.kind, CellKind::Buf | CellKind::Not) {
                    if let Some(&yb) = sc
                        .outputs
                        .first()
                        .and_then(|(_, v)| v.get(sink.bit_pos as usize))
                    {
                        let next_val = val ^ (sc.kind == CellKind::Not);
                        if !forced.iter().any(|&(b, _)| b == yb) {
                            forced.push((yb, next_val));
                            next_frontier.push((yb, next_val));
                        }
                    }
                }
            }
        }
        if next_frontier.is_empty() {
            break;
        }
        frontier = next_frontier;
    }
    eval_bit_under_forced(nl, peer_leg.d_bit, &forced, 0) == Some(!peer_leg.active_q_val)
}

fn eval_bit_under_forced(
    nl: &Netlist,
    bit: BitId,
    forced: &[(BitId, bool)],
    depth: usize,
) -> Option<bool> {
    if bit == BitId(0) {
        return Some(false);
    }
    if bit == BitId(1) {
        return Some(true);
    }
    if let Some(&(_, v)) = forced.iter().find(|&&(b, _)| b == bit) {
        return Some(v);
    }
    if depth >= 12 || bit.is_const() {
        return None;
    }
    let Some(BitDriver::CellOut {
        cell_id, bit_pos, ..
    }) = nl.driver_of(bit)
    else {
        return None;
    };
    let c = nl.cell(cell_id);
    let bp = bit_pos as usize;
    match c.kind {
        CellKind::Buf => eval_bit_under_forced(nl, *c.input_bits("A")?.get(bp)?, forced, depth + 1),
        CellKind::Not => {
            eval_bit_under_forced(nl, *c.input_bits("A")?.get(bp)?, forced, depth + 1).map(|v| !v)
        }
        CellKind::And => {
            let a = eval_bit_under_forced(nl, *c.input_bits("A")?.get(bp)?, forced, depth + 1);
            let b = eval_bit_under_forced(nl, *c.input_bits("B")?.get(bp)?, forced, depth + 1);
            if a == Some(false) || b == Some(false) {
                Some(false)
            } else if a == Some(true) && b == Some(true) {
                Some(true)
            } else {
                None
            }
        }
        CellKind::Or => {
            let a = eval_bit_under_forced(nl, *c.input_bits("A")?.get(bp)?, forced, depth + 1);
            let b = eval_bit_under_forced(nl, *c.input_bits("B")?.get(bp)?, forced, depth + 1);
            if a == Some(true) || b == Some(true) {
                Some(true)
            } else if a == Some(false) && b == Some(false) {
                Some(false)
            } else {
                None
            }
        }
        CellKind::Mux => {
            let s = eval_bit_under_forced(nl, *c.input_bits("S")?.first()?, forced, depth + 1);
            let a = eval_bit_under_forced(nl, *c.input_bits("A")?.get(bp)?, forced, depth + 1);
            let b = eval_bit_under_forced(nl, *c.input_bits("B")?.get(bp)?, forced, depth + 1);
            match s {
                Some(false) => a,
                Some(true) => b,
                None if a.is_some() && a == b => a,
                None => None,
            }
        }
        _ => None,
    }
}

/// CDC-009: Cross-domain signal landing on level-sensitive latch (`$dlatch*`).
fn check_latch_crossings(
    nl: &Netlist,
    setup: &SetupResult,
    opts: &StructuralOptions,
    out: &mut RulesOutput,
    violation_seen: &mut HashSet<String>,
) {
    let dm = &setup.domain_map;
    let wr_doms_by_memid = collect_mem_write_domains(nl, setup);
    for &lcid in &nl.latch_cells {
        let cell = nl.cell(lcid);
        let Some(ref latch) = cell.latch_info else {
            continue;
        };
        // Clock-path latches (driving flop CLK pins) are handled by clock-tree / CDC-008.
        let drives_clock_pin = latch.q_bits.iter().any(|&qb| {
            nl.sinks_of(qb).iter().any(|s| {
                let sc = nl.cell(s.cell_id);
                sc.kind.is_flop()
                    && sc
                        .inputs
                        .get(s.pin_idx as usize)
                        .map(|(n, _)| matches!(n.as_str(), "CLK" | "C"))
                        .unwrap_or(false)
            })
        });
        if drives_clock_pin {
            continue;
        }
        let mut seen_domains = BTreeSet::new();
        let mut seed_q: VecDeque<BitId> = latch
            .d_bits
            .iter()
            .chain(latch.en_bit.iter())
            .copied()
            .filter(|b| !b.is_const())
            .collect();
        let mut seen_seeds: HashSet<BitId> = seed_q.iter().copied().collect();
        let mut latch_truncated = false;
        while let Some(b) = seed_q.pop_front() {
            let trace = crate::ir::cone::trace_backward_cone(
                nl,
                b,
                crate::ir::cone::ConeLimits {
                    max_depth: opts.max_cone_depth,
                    max_visited_bits: opts.max_cone_bits,
                },
            );
            if trace.truncated {
                latch_truncated = true;
            }
            for ep in trace.endpoints {
                match ep.kind {
                    crate::ir::cone::EndpointKind::SequentialCell { cell_id } => {
                        if let Some(ClockAssignStatus::Assigned { domains, .. }) =
                            setup.clock_tree.flop_assignments.get(&cell_id)
                        {
                            for &d in domains {
                                seen_domains.insert(d);
                            }
                        }
                        let mcell = nl.cell(cell_id);
                        if mcell.kind.is_memory() {
                            if let Some(ref mem) = mcell.mem_info {
                                let bit_pos = match nl.driver_of(ep.bit) {
                                    Some(BitDriver::CellOut { bit_pos, .. }) => bit_pos as usize,
                                    _ => 0,
                                };
                                let w = mem_param_usize(mcell, "WIDTH", 1).max(1);
                                let rport = if mcell.kind == CellKind::MemRdV2 {
                                    0
                                } else {
                                    bit_pos / w
                                };
                                let rd_clocked = mem
                                    .port_clocks
                                    .iter()
                                    .find(|p| !p.is_write && p.port_index == rport)
                                    .is_some_and(|p| p.clocked);
                                if rd_clocked {
                                    if let Some(ClockAssignStatus::Assigned { domains, .. }) = setup
                                        .clock_tree
                                        .mem_port_assignments
                                        .get(&(cell_id, false, rport))
                                    {
                                        for &rd_dom in domains {
                                            seen_domains.insert(rd_dom);
                                        }
                                    }
                                }
                                let norm_id = mem.memid.trim_start_matches('\\');
                                if let Some(wdoms) = wr_doms_by_memid.get(norm_id) {
                                    for &wd in wdoms {
                                        seen_domains.insert(wd);
                                    }
                                }
                                if !rd_clocked {
                                    if seen_seeds.len() >= opts.max_cone_bits {
                                        latch_truncated = true;
                                    } else if mcell.kind == CellKind::MemRdV2 {
                                        for pin in ["ADDR", "EN"] {
                                            if let Some(in_bits) = mcell.input_bits(pin) {
                                                for &ib in in_bits {
                                                    if !ib.is_const() {
                                                        if seen_seeds.len() >= opts.max_cone_bits {
                                                            latch_truncated = true;
                                                            break;
                                                        }
                                                        if seen_seeds.insert(ib) {
                                                            seed_q.push_back(ib);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    } else if mcell.kind == CellKind::MemV2 {
                                        let abits = mem_param_usize(mcell, "ABITS", 0);
                                        if let Some(rd_addr) = mcell.input_bits("RD_ADDR") {
                                            for &ib in
                                                rd_addr.iter().skip(rport * abits).take(abits)
                                            {
                                                if !ib.is_const() {
                                                    if seen_seeds.len() >= opts.max_cone_bits {
                                                        latch_truncated = true;
                                                        break;
                                                    }
                                                    if seen_seeds.insert(ib) {
                                                        seed_q.push_back(ib);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    crate::ir::cone::EndpointKind::TopInputPort { .. } => {
                        if let Some(&d) = dm.input_port_bit_domain.get(&ep.bit) {
                            seen_domains.insert(d);
                        } else if let Some(doms) = dm.bit_to_clock_domains.get(&ep.bit) {
                            for &d in doms {
                                seen_domains.insert(d);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if latch_truncated {
            out.truncated_cones += 1;
        }
        // If two asynchronous domains converge into a latch (D vs EN or multiple D sources) -> CDC-009
        let doms: Vec<DomainId> = seen_domains.into_iter().collect();
        let mut async_pair = None;
        for i in 0..doms.len() {
            for j in (i + 1)..doms.len() {
                if dm.relation(doms[i], doms[j]) == ClockRelation::Asynchronous {
                    async_pair = Some((doms[i], doms[j]));
                    break;
                }
            }
        }
        if let Some((d1, d2)) = async_pair {
            let latch_sink = latch
                .q_bits
                .first()
                .and_then(|q0| nl.bit_names.get(q0.index()).and_then(|n| n.as_deref()))
                .map(|n| strip_trailing_bit_index(n).to_string())
                .unwrap_or_else(|| cell.name.clone());
            let f = Finding::structural(
                Severity::Error,
                "CDC-009",
                Some(dm.domain_name(d1).to_string()),
                Some(dm.domain_name(d2).to_string()),
                None,
                latch_sink.clone(),
                format!(
                    "asynchronous domains `{}` and `{}` converge on level-sensitive latch `{}` (`{}`)",
                    dm.domain_name(d1),
                    dm.domain_name(d2),
                    latch_sink,
                    cell.type_name
                ),
                cell.src.clone(),
            );
            if violation_seen.insert(f.fingerprint()) {
                out.hard_violations.push(f);
            }
        }
    }
}

/// CDC-010: Unconstrained primary inputs captured by sequential logic (`D`/`EN`/`SRST` or memory ports).
fn check_unconstrained_inputs(
    nl: &Netlist,
    setup: &SetupResult,
    opts: &StructuralOptions,
    out: &mut RulesOutput,
    violation_seen: &mut HashSet<String>,
) {
    let dm = &setup.domain_map;
    let warn_sev = if opts.profile == RunProfile::Benchmark {
        Severity::Error
    } else {
        Severity::Warning
    };

    for port in &nl.ports {
        if !matches!(port.direction, PortDir::Input | PortDir::Inout) {
            continue;
        }
        let mut all_doms: BTreeSet<DomainId> = BTreeSet::new();
        let mut async_pair: Option<(DomainId, DomainId)> = None;
        let mut first_sink: Option<(String, Option<String>)> = None;

        for &start in &port.bits {
            if start.is_const()
                || dm.clock_port_bits.contains(&start)
                || dm.reset_port_bits.contains(&start)
                || dm.case_analysis.contains_key(&start)
                || dm.input_port_bit_domain.contains_key(&start)
                || (setup.profile != RunProfile::Benchmark
                    && bit_has_attr_ci(nl, start, "cdc_static"))
                || reaches_only_async_reset_controls(nl, start)
            {
                continue;
            }
            let mut b_doms: BTreeSet<DomainId> = BTreeSet::new();
            let mut queue = VecDeque::from([(start, 0usize)]);
            let mut seen = HashSet::from([start]);
            let mut truncated = false;
            while let Some((cur, depth)) = queue.pop_front() {
                for sink in nl.sinks_of(cur) {
                    let cell = nl.cell(sink.cell_id);
                    let (pin, in_len) = cell
                        .inputs
                        .get(sink.pin_idx as usize)
                        .map(|(n, v)| (n.as_str(), v.len()))
                        .unwrap_or(("", 0));
                    if cell.kind.is_flop() {
                        if matches!(
                            pin,
                            "CLK" | "C" | "ARST" | "ALOAD" | "SET" | "CLR" | "R" | "S" | "L"
                        ) {
                            continue;
                        }
                        if first_sink.is_none() {
                            first_sink =
                                Some((nl.flop_display_name(sink.cell_id), cell.src.clone()));
                        }
                        if let Some(ClockAssignStatus::Assigned { domains, .. }) =
                            setup.clock_tree.flop_assignments.get(&sink.cell_id)
                        {
                            if domains.len() == 1 {
                                let d = domains[0];
                                let is_d_pin = pin == "D";
                                let dst_lane = is_d_pin.then_some(sink.bit_pos as usize);
                                if !setup.path_exceptions.exempt(
                                    nl,
                                    Some(start),
                                    d,
                                    sink.cell_id,
                                    dst_lane,
                                    is_d_pin,
                                    Some(cur),
                                    d,
                                ) {
                                    b_doms.insert(d);
                                    all_doms.insert(d);
                                }
                            }
                        }
                    } else if (cell.kind == CellKind::MemV2
                        && (pin.starts_with("WR_") || pin.starts_with("RD_"))
                        && !pin.ends_with("CLK"))
                        || (matches!(cell.kind, CellKind::MemWrV2 | CellKind::MemRdV2)
                            && pin != "CLK"
                            && pin != "ARST"
                            && pin != "SRST")
                    {
                        let is_wr = if cell.kind == CellKind::MemV2 {
                            pin.starts_with("WR_")
                        } else {
                            cell.kind == CellKind::MemWrV2
                        };
                        let mut any_clocked = false;
                        if let Some(ref mem) = cell.mem_info {
                            for pc in &mem.port_clocks {
                                if pc.is_write == is_wr && pc.clocked {
                                    any_clocked = true;
                                    if first_sink.is_none() {
                                        first_sink = Some((cell.name.clone(), cell.src.clone()));
                                    }
                                    if let Some(ClockAssignStatus::Assigned { domains, .. }) = setup
                                        .clock_tree
                                        .mem_port_assignments
                                        .get(&(sink.cell_id, is_wr, pc.port_index))
                                    {
                                        if domains.len() == 1 {
                                            b_doms.insert(domains[0]);
                                            all_doms.insert(domains[0]);
                                        }
                                    }
                                }
                            }
                        }
                        if !any_clocked && cell.kind == CellKind::MemRdV2 {
                            if depth >= opts.max_cone_depth || seen.len() >= opts.max_cone_bits {
                                truncated = true;
                            } else {
                                for (_, outs) in &cell.outputs {
                                    for &ob in outs {
                                        if !ob.is_const() {
                                            if seen.len() >= opts.max_cone_bits {
                                                truncated = true;
                                                break;
                                            }
                                            if seen.insert(ob) {
                                                queue.push_back((ob, depth + 1));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } else if cell.kind.is_combinational() {
                        if depth >= opts.max_cone_depth || seen.len() >= opts.max_cone_bits {
                            truncated = true;
                        } else {
                            for (_, outs) in &cell.outputs {
                                let slice_ok = matches!(
                                    cell.kind,
                                    CellKind::Buf
                                        | CellKind::Not
                                        | CellKind::And
                                        | CellKind::Or
                                        | CellKind::Xor
                                        | CellKind::Mux
                                ) && pin != "S"
                                    && in_len == outs.len();
                                if slice_ok {
                                    if let Some(&ob) = outs.get(sink.bit_pos as usize) {
                                        if !ob.is_const() {
                                            if seen.len() >= opts.max_cone_bits {
                                                truncated = true;
                                            } else if seen.insert(ob) {
                                                queue.push_back((ob, depth + 1));
                                            }
                                        }
                                    }
                                } else {
                                    for &ob in outs {
                                        if !ob.is_const() {
                                            if seen.len() >= opts.max_cone_bits {
                                                truncated = true;
                                                break;
                                            }
                                            if seen.insert(ob) {
                                                queue.push_back((ob, depth + 1));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if truncated {
                out.truncated_cones += 1;
            }
            if async_pair.is_none() && b_doms.len() >= 2 {
                let dv: Vec<DomainId> = b_doms.into_iter().collect();
                'pair: for i in 0..dv.len() {
                    for j in (i + 1)..dv.len() {
                        if dm.relation(dv[i], dv[j]) == ClockRelation::Asynchronous {
                            async_pair = Some((dv[i], dv[j]));
                            break 'pair;
                        }
                    }
                }
            }
        }

        if let Some((d1, d2)) = async_pair {
            let names: Vec<&str> = all_doms.iter().map(|&d| dm.domain_name(d)).collect();
            let f = Finding::structural(
                Severity::Error,
                "CDC-010",
                Some(dm.domain_name(d1).to_string()),
                Some(dm.domain_name(d2).to_string()),
                Some(port.name.clone()),
                port.name.clone(),
                format!(
                    "unconstrained input port `{}` is captured across asynchronous clock domains [{}]",
                    port.name,
                    names.join(", ")
                ),
                first_sink.and_then(|(_, loc)| loc),
            );
            if violation_seen.insert(f.fingerprint()) {
                out.hard_violations.push(f);
            }
        } else if let Some((sink_disp, src_loc)) = first_sink {
            let dst_d = all_doms
                .iter()
                .next()
                .map(|&d| dm.domain_name(d).to_string());
            let f = Finding::structural(
                warn_sev,
                "CDC-010",
                None,
                dst_d.clone(),
                Some(port.name.clone()),
                port.name.clone(),
                format!(
                    "unconstrained input port `{}` has no set_input_delay and is captured by `{sink_disp}`{}",
                    port.name,
                    dst_d.map(|d| format!(" in `{d}`")).unwrap_or_default()
                ),
                src_loc,
            );
            if violation_seen.insert(f.fingerprint()) {
                out.hard_violations.push(f);
            }
        }
    }
}

/// CDC-011: Top-level output port timing contract mismatch, async merge, and missing contract.
fn check_output_port_contracts(
    nl: &Netlist,
    setup: &SetupResult,
    syncs: &SyncDetectionResult,
    opts: &StructuralOptions,
    out: &mut RulesOutput,
    violation_seen: &mut HashSet<String>,
) {
    let dm = &setup.domain_map;
    let any_output_contract = !dm.output_port_bit_domain.is_empty();
    let warn_sev = if opts.profile == RunProfile::Benchmark {
        Severity::Error
    } else {
        Severity::Warning
    };

    let mut clk_driven_bits: HashSet<BitId> = dm.bit_to_clock_domains.keys().copied().collect();
    for &cid in &nl.flop_cells {
        if let Some(cb) = nl.cell(cid).ff_info.as_ref().and_then(|f| f.clk_bit) {
            clk_driven_bits.insert(cb);
            clk_driven_bits.insert(peel_buf_only(nl, cb));
        }
    }
    for &mcid in &nl.mem_cells {
        let cell = nl.cell(mcid);
        for pin in ["WR_CLK", "RD_CLK", "CLK"] {
            if let Some(bits) = cell.input_bits(pin) {
                for &cb in bits {
                    if !cb.is_const() {
                        clk_driven_bits.insert(cb);
                        clk_driven_bits.insert(peel_buf_only(nl, cb));
                    }
                }
            }
        }
    }
    for &bbid in &nl.blackbox_cells {
        for (pin_name, bits) in &nl.cell(bbid).inputs {
            if matches!(
                pin_name.to_ascii_lowercase().as_str(),
                "clk" | "clk_i" | "clkin" | "clk_in" | "i" | "cp" | "ck"
            ) {
                for &cb in bits {
                    if !cb.is_const() {
                        clk_driven_bits.insert(cb);
                        clk_driven_bits.insert(peel_buf_only(nl, cb));
                    }
                }
            }
        }
    }

    for port in &nl.ports {
        if !matches!(port.direction, PortDir::Output | PortDir::Inout) {
            continue;
        }
        let mut merge_pair: Option<(DomainId, DomainId)> = None;
        let mut contract_mismatch: Option<(DomainId, DomainId)> = None;
        let mut missing_doms: BTreeSet<DomainId> = BTreeSet::new();
        let mut has_missing_seq = false;

        for &start in &port.bits {
            if start.is_const() {
                continue;
            }
            let peeled = peel_buf_only(nl, start);
            let mut is_clock_like =
                clk_driven_bits.contains(&start) || clk_driven_bits.contains(&peeled);
            let mut bit_doms: BTreeSet<DomainId> = BTreeSet::new();
            let mut seq_launched = false;
            let mut queue: VecDeque<(BitId, DomSet, usize)> =
                VecDeque::from([(start, DomSet::empty(), 0usize)]);
            let mut seen: HashSet<(BitId, DomSet)> = HashSet::from([(start, DomSet::empty())]);
            let mut truncated = false;

            while let Some((bit, qmux_mask, depth)) = queue.pop_front() {
                if clk_driven_bits.contains(&bit) {
                    is_clock_like = true;
                }
                if let Some(&(_, tail_dom, _)) = syncs.sync_tail_sources.get(&bit) {
                    seq_launched = true;
                    bit_doms.insert(tail_dom);
                    continue;
                }
                let Some(drv) = nl.driver_of(bit) else {
                    continue;
                };
                match drv {
                    BitDriver::Port { .. } => {
                        if let Some(&d) = dm.input_port_bit_domain.get(&bit) {
                            if setup.profile == RunProfile::Benchmark
                                || !bit_has_attr_ci(nl, bit, "cdc_static")
                            {
                                bit_doms.insert(d);
                            }
                        }
                    }
                    BitDriver::CellOut {
                        cell_id, bit_pos, ..
                    } => {
                        let cell = nl.cell(cell_id);
                        if cell.kind.is_flop() {
                            seq_launched = true;
                            if setup.profile == RunProfile::Benchmark
                                || !cell_or_q_has_attr_ci(
                                    nl,
                                    cell_id,
                                    bit_pos as usize,
                                    "cdc_static",
                                )
                            {
                                if let Some((d, _)) = single_flop_domain(setup, cell_id) {
                                    if !qmux_mask.contains(d) {
                                        bit_doms.insert(d);
                                    }
                                }
                            }
                        } else if matches!(cell.kind, CellKind::MemV2 | CellKind::MemRdV2) {
                            seq_launched = true;
                            let w = mem_param_usize(cell, "WIDTH", 1).max(1);
                            let abits = mem_param_usize(cell, "ABITS", 0);
                            let rport = if cell.kind == CellKind::MemRdV2 {
                                0
                            } else {
                                (bit_pos as usize) / w
                            };
                            let clocked = cell
                                .mem_info
                                .as_ref()
                                .and_then(|m| {
                                    m.port_clocks
                                        .iter()
                                        .find(|p| !p.is_write && p.port_index == rport)
                                })
                                .map(|p| p.clocked)
                                .unwrap_or(false);
                            if clocked {
                                if let Some(ClockAssignStatus::Assigned { domains, .. }) = setup
                                    .clock_tree
                                    .mem_port_assignments
                                    .get(&(cell_id, false, rport))
                                {
                                    if domains.len() == 1 {
                                        bit_doms.insert(domains[0]);
                                    }
                                }
                            } else if depth >= opts.max_cone_depth
                                || seen.len() >= opts.max_cone_bits
                            {
                                truncated = true;
                            } else if cell.kind == CellKind::MemRdV2 {
                                if let Some(rd_addr) = cell.input_bits("ADDR") {
                                    for &ab in rd_addr {
                                        if !ab.is_const() {
                                            if seen.len() >= opts.max_cone_bits {
                                                truncated = true;
                                                break;
                                            }
                                            if seen.insert((ab, qmux_mask.clone())) {
                                                queue.push_back((ab, qmux_mask.clone(), depth + 1));
                                            }
                                        }
                                    }
                                }
                            } else if let Some(rd_addr) = cell.input_bits("RD_ADDR") {
                                for &ab in rd_addr.iter().skip(rport * abits).take(abits) {
                                    if !ab.is_const() {
                                        if seen.len() >= opts.max_cone_bits {
                                            truncated = true;
                                            break;
                                        }
                                        if seen.insert((ab, qmux_mask.clone())) {
                                            queue.push_back((ab, qmux_mask.clone(), depth + 1));
                                        }
                                    }
                                }
                            }
                        } else if cell.kind.is_combinational() {
                            if depth >= opts.max_cone_depth || seen.len() >= opts.max_cone_bits {
                                truncated = true;
                            } else {
                                let mut next_mask = qmux_mask.clone();
                                if matches!(
                                    cell.kind,
                                    CellKind::Mux
                                        | CellKind::Pmux
                                        | CellKind::Bmux
                                        | CellKind::Bwmux
                                ) {
                                    if let Some(s_bits) = cell.input_bits("S") {
                                        for &sb in s_bits {
                                            if let Some(entries) =
                                                syncs.bit_sync_groups.get(sb.index())
                                            {
                                                for &(sd, _, _) in entries {
                                                    next_mask.insert(sd);
                                                }
                                            }
                                        }
                                    }
                                }
                                let out_w = cell.output_bits("Y").map(|y| y.len()).unwrap_or(1);
                                for (pin_name, in_bits) in &cell.inputs {
                                    let m = if pin_name == "S" {
                                        &qmux_mask
                                    } else {
                                        &next_mask
                                    };
                                    let slice_match = matches!(
                                        cell.kind,
                                        CellKind::Buf
                                            | CellKind::Not
                                            | CellKind::And
                                            | CellKind::Or
                                            | CellKind::Xor
                                            | CellKind::Mux
                                    ) && pin_name != "S"
                                        && in_bits.len() == out_w;
                                    if slice_match {
                                        if let Some(&ib) = in_bits.get(bit_pos as usize) {
                                            if !ib.is_const() {
                                                if seen.len() >= opts.max_cone_bits {
                                                    truncated = true;
                                                } else if seen.insert((ib, m.clone())) {
                                                    queue.push_back((ib, m.clone(), depth + 1));
                                                }
                                            }
                                        }
                                    } else if (cell.kind == CellKind::Bmux && pin_name == "A")
                                        || (cell.kind == CellKind::Pmux && pin_name == "B")
                                    {
                                        let lanes = in_bits.len() / out_w.max(1);
                                        for lane in 0..lanes {
                                            if let Some(&ib) =
                                                in_bits.get(lane * out_w + bit_pos as usize)
                                            {
                                                if !ib.is_const() {
                                                    if seen.len() >= opts.max_cone_bits {
                                                        truncated = true;
                                                        break;
                                                    }
                                                    if seen.insert((ib, m.clone())) {
                                                        queue.push_back((ib, m.clone(), depth + 1));
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                        for &ib in in_bits {
                                            if !ib.is_const() {
                                                if seen.len() >= opts.max_cone_bits {
                                                    truncated = true;
                                                    break;
                                                }
                                                if seen.insert((ib, m.clone())) {
                                                    queue.push_back((ib, m.clone(), depth + 1));
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if truncated {
                out.truncated_cones += 1;
            }

            if let Some(&c_dom) = dm.output_port_bit_domain.get(&start) {
                if contract_mismatch.is_none() {
                    for &d in &bit_doms {
                        if dm.relation(d, c_dom) == ClockRelation::Asynchronous {
                            contract_mismatch = Some((d, c_dom));
                            break;
                        }
                    }
                }
            } else if any_output_contract && seq_launched && !is_clock_like {
                has_missing_seq = true;
                missing_doms.extend(bit_doms.iter().copied());
            }

            if merge_pair.is_none() && bit_doms.len() >= 2 {
                let dv: Vec<DomainId> = bit_doms.into_iter().collect();
                'mpair: for i in 0..dv.len() {
                    for j in (i + 1)..dv.len() {
                        if dm.relation(dv[i], dv[j]) == ClockRelation::Asynchronous {
                            merge_pair = Some((dv[i], dv[j]));
                            break 'mpair;
                        }
                    }
                }
            }
        }

        let f_opt = if let Some((ld, cd)) = contract_mismatch {
            Some(Finding::structural(
                Severity::Error,
                "CDC-011",
                Some(dm.domain_name(ld).to_string()),
                Some(dm.domain_name(cd).to_string()),
                Some(port.name.clone()),
                port.name.clone(),
                format!(
                    "output port `{}` launched in `{}` violates set_output_delay contract on asynchronous clock `{}`",
                    port.name,
                    dm.domain_name(ld),
                    dm.domain_name(cd)
                ),
                None,
            ))
        } else if let Some((d1, d2)) = merge_pair {
            Some(Finding::structural(
                Severity::Error,
                "CDC-011",
                Some(dm.domain_name(d1).to_string()),
                Some(dm.domain_name(d2).to_string()),
                Some(port.name.clone()),
                port.name.clone(),
                format!(
                    "output port `{}` combinationally merges asynchronous clock domains `{}` and `{}`",
                    port.name,
                    dm.domain_name(d1),
                    dm.domain_name(d2)
                ),
                None,
            ))
        } else if has_missing_seq {
            let dom_list: Vec<&str> = missing_doms.iter().map(|&d| dm.domain_name(d)).collect();
            let dom_summary = if dom_list.is_empty() {
                "<unassigned>".to_string()
            } else {
                format!("[{}]", dom_list.join(", "))
            };
            Some(Finding::structural(
                warn_sev,
                "CDC-011",
                missing_doms.iter().next().map(|&d| dm.domain_name(d).to_string()),
                None,
                Some(port.name.clone()),
                port.name.clone(),
                format!(
                    "output port `{}` (launched in {}) has no set_output_delay contract while other outputs are contracted",
                    port.name,
                    dom_summary
                ),
                None,
            ))
        } else {
            None
        };
        if let Some(f) = f_opt {
            if violation_seen.insert(f.fingerprint()) {
                out.hard_violations.push(f);
            }
        }
    }
}
