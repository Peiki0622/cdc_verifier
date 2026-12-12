//! Bounded pure-Rust SAT non-interference check for `CDC-001` control-cone masking.
//!
//! When fast syntactic masking (`conj_clean_mask_bit`) cannot prove that a foreign-domain payload
//! bit (e.g. a multi-port crosspoint async FIFO word muxed by a round-robin arbiter, or a 2-way
//! merge mux `pick0 ? s0_rdata : s1_rdata` conjoined with `pop = pick0 | pick1`) is strictly
//! masked in a control/enable cone, this module checks the exact combinational non-interference
//! obligation:
//!
//! > Under all clean atomic synchronized qualifiers of `src_dom` set to their inactive/empty
//! > value (cutting their upstream cones to guarantee non-vacuity) and all clean outer enable
//! > guards active, can ANY assignment to clean local variables allow the target foreign leaf
//! > bit(s) to alter `ctrl_bit` (`ctrl(local, x^0) != ctrl(local, x^1)`)?
//!
//! If UNSAT within a strict conflict budget, the foreign leaf is provably masked on every
//! combinational path and classified as a qualified payload (`CDC-007`). Any SAT model,
//! unsupported gate in the foreign-tainted spine, or budget exhaustion conservatively returns
//! `None` (retaining `CDC-001`).

use crate::ir::netlist::{BitDriver, BitId, Cell, CellId, CellKind, Netlist};
use crate::setup::domain_map::DomainId;
use crate::structural::rules::{const_cmp_operands, UnsyncDomainMasks};
use crate::structural::sync_detect::{peel_buf_only, SyncDetectionResult};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

const MAX_CONE_CELLS: usize = 2048;
const MAX_SAT_CONFLICTS: usize = 512;
const MAX_SAT_DECISIONS: usize = 2048;

/// Literal encoding: `(var_idx << 1) | sign`, where `var_idx >= 1`, `sign = 0` is positive,
/// `sign = 1` is negated. Variable `0` is reserved for constant FALSE (`LIT_FALSE = 0`, `LIT_TRUE = 1`).
type Lit = u32;
const LIT_FALSE: Lit = 0;
const LIT_TRUE: Lit = 1;

#[inline]
fn pos_lit(var: u32) -> Lit {
    var << 1
}

#[inline]
fn neg_lit(lit: Lit) -> Lit {
    lit ^ 1
}

#[inline]
fn lit_var(lit: Lit) -> usize {
    (lit >> 1) as usize
}

#[inline]
fn lit_sign(lit: Lit) -> bool {
    (lit & 1) != 0
}

#[inline]
fn lit_val_of(val: &[i8], lit: Lit) -> i8 {
    let v = val[lit_var(lit)];
    if lit_sign(lit) {
        -v
    } else {
        v
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SatOutcome {
    Sat,
    Unsat,
    Unknown,
}

/// Compact 2-watched-literal CDCL SAT solver (1-UIP learning, non-chronological backjumping,
/// VSIDS-lite bump heuristic) with a strict conflict budget.
struct MiniSat {
    num_vars: usize,
    clauses: Vec<Vec<Lit>>,
    watches: Vec<Vec<usize>>,
    /// `0` = unassigned, `1` = true, `-1` = false
    val: Vec<i8>,
    level: Vec<u32>,
    reason: Vec<Option<usize>>,
    trail: Vec<Lit>,
    trail_lim: Vec<usize>,
    qhead: usize,
    activity: Vec<f64>,
    var_inc: f64,
    unsat_root: bool,
}

impl MiniSat {
    fn new() -> Self {
        // Variable 0 is pinned FALSE (`LIT_FALSE = 0`, `LIT_TRUE = 1`).
        let mut s = Self {
            num_vars: 1,
            clauses: Vec::new(),
            watches: vec![Vec::new(); 2],
            val: vec![-1],
            level: vec![0],
            reason: vec![None],
            trail: Vec::new(),
            trail_lim: Vec::new(),
            qhead: 0,
            activity: vec![0.0],
            var_inc: 1.0,
            unsat_root: false,
        };
        s.trail.push(LIT_TRUE);
        s.qhead = 1;
        s
    }

    fn fresh_var(&mut self) -> Lit {
        let v = self.num_vars as u32;
        self.num_vars += 1;
        self.watches.push(Vec::new());
        self.watches.push(Vec::new());
        self.val.push(0);
        self.level.push(0);
        self.reason.push(None);
        self.activity.push(0.0);
        pos_lit(v)
    }

    #[inline]
    fn lit_val(&self, lit: Lit) -> i8 {
        let v = self.val[lit_var(lit)];
        if lit_sign(lit) {
            -v
        } else {
            v
        }
    }

    fn add_clause(&mut self, raw: &[Lit]) {
        if self.unsat_root {
            return;
        }
        let mut c: Vec<Lit> = Vec::with_capacity(raw.len());
        for &l in raw {
            let lv = self.lit_val(l);
            if lv > 0 {
                return; // Clause already satisfied at level 0
            }
            if lv < 0 {
                continue; // False at level 0
            }
            if c.contains(&neg_lit(l)) {
                return; // Tautology
            }
            if !c.contains(&l) {
                c.push(l);
            }
        }
        match c.len() {
            0 => self.unsat_root = true,
            1 => {
                if !self.enqueue(c[0], None) {
                    self.unsat_root = true;
                }
            }
            _ => {
                let cid = self.clauses.len();
                let w0 = neg_lit(c[0]) as usize;
                let w1 = neg_lit(c[1]) as usize;
                self.clauses.push(c);
                self.watches[w0].push(cid);
                self.watches[w1].push(cid);
            }
        }
    }

    fn enqueue(&mut self, lit: Lit, reason: Option<usize>) -> bool {
        let lv = self.lit_val(lit);
        if lv != 0 {
            return lv > 0;
        }
        let v = lit_var(lit);
        self.val[v] = if lit_sign(lit) { -1 } else { 1 };
        self.level[v] = self.trail_lim.len() as u32;
        self.reason[v] = reason;
        self.trail.push(lit);
        true
    }

    fn propagate(&mut self) -> Option<usize> {
        while self.qhead < self.trail.len() {
            let p = self.trail[self.qhead];
            self.qhead += 1;
            let mut ws = std::mem::take(&mut self.watches[p as usize]);
            let mut i = 0;
            let mut keep = 0;
            let mut confl = None;
            while i < ws.len() {
                let cid = ws[i];
                i += 1;
                let false_lit = neg_lit(p);
                let cl = &mut self.clauses[cid];
                if cl[0] == false_lit {
                    cl.swap(0, 1);
                }
                let first = cl[0];
                if lit_val_of(&self.val, first) > 0 {
                    ws[keep] = cid;
                    keep += 1;
                    continue;
                }
                let mut found_watch = false;
                for k in 2..cl.len() {
                    if lit_val_of(&self.val, cl[k]) >= 0 {
                        cl.swap(1, k);
                        let new_w = neg_lit(cl[1]) as usize;
                        self.watches[new_w].push(cid);
                        found_watch = true;
                        break;
                    }
                }
                if found_watch {
                    continue;
                }
                ws[keep] = cid;
                keep += 1;
                if lit_val_of(&self.val, first) < 0 {
                    confl = Some(cid);
                    // Keep remaining watches untouched
                    while i < ws.len() {
                        ws[keep] = ws[i];
                        keep += 1;
                        i += 1;
                    }
                    self.qhead = self.trail.len();
                    break;
                } else {
                    self.enqueue(first, Some(cid));
                }
            }
            ws.truncate(keep);
            self.watches[p as usize] = ws;
            if confl.is_some() {
                return confl;
            }
        }
        None
    }

    fn backtrack(&mut self, target_level: u32) {
        let tgt = target_level as usize;
        if self.trail_lim.len() <= tgt {
            return;
        }
        let lim = self.trail_lim[tgt];
        for i in (lim..self.trail.len()).rev() {
            let v = lit_var(self.trail[i]);
            self.val[v] = 0;
            self.reason[v] = None;
        }
        self.trail.truncate(lim);
        self.trail_lim.truncate(tgt);
        self.qhead = self.trail.len();
    }

    fn bump_var(&mut self, v: usize) {
        self.activity[v] += self.var_inc;
        if self.activity[v] > 1e100 {
            for a in &mut self.activity {
                *a *= 1e-100;
            }
            self.var_inc *= 1e-100;
        }
    }

    fn analyze(&mut self, mut confl: usize) -> (Vec<Lit>, u32) {
        let cur_lvl = self.trail_lim.len() as u32;
        let mut learnt = vec![0u32]; // slot 0 reserved for asserting literal
        let mut seen = vec![false; self.num_vars];
        let mut path_c = 0usize;
        let mut p_opt: Option<Lit> = None;
        let mut index = self.trail.len();

        loop {
            let cl_len = self.clauses[confl].len();
            let start = if p_opt.is_some() { 1 } else { 0 };
            for j in start..cl_len {
                let q = self.clauses[confl][j];
                let v = lit_var(q);
                if !seen[v] && self.level[v] > 0 {
                    seen[v] = true;
                    self.bump_var(v);
                    if self.level[v] >= cur_lvl {
                        path_c += 1;
                    } else {
                        learnt.push(q);
                    }
                }
            }
            loop {
                index -= 1;
                let t = self.trail[index];
                if seen[lit_var(t)] {
                    p_opt = Some(t);
                    break;
                }
            }
            let p = p_opt.unwrap();
            seen[lit_var(p)] = false;
            path_c -= 1;
            if path_c == 0 {
                learnt[0] = neg_lit(p);
                break;
            }
            confl = self.reason[lit_var(p)].unwrap();
        }

        let bt_level = if learnt.len() == 1 {
            0
        } else {
            let mut max_i = 1;
            for i in 2..learnt.len() {
                if self.level[lit_var(learnt[i])] > self.level[lit_var(learnt[max_i])] {
                    max_i = i;
                }
            }
            learnt.swap(1, max_i);
            self.level[lit_var(learnt[1])]
        };
        self.var_inc *= 1.05;
        (learnt, bt_level)
    }

    fn pick_branch_var(&self) -> Option<usize> {
        let mut best: Option<(usize, f64)> = None;
        for v in 1..self.num_vars {
            if self.val[v] == 0 {
                let act = self.activity[v];
                if best.is_none_or(|(_, ba)| act > ba) {
                    best = Some((v, act));
                }
            }
        }
        best.map(|(v, _)| v)
    }

    fn solve(&mut self, max_conflicts: usize) -> SatOutcome {
        if self.unsat_root {
            return SatOutcome::Unsat;
        }
        let mut conflicts = 0usize;
        let mut decisions = 0usize;
        loop {
            if let Some(confl) = self.propagate() {
                if self.trail_lim.is_empty() {
                    return SatOutcome::Unsat;
                }
                conflicts += 1;
                if conflicts > max_conflicts {
                    return SatOutcome::Unknown;
                }
                let (learnt, bt_level) = self.analyze(confl);
                self.backtrack(bt_level);
                if learnt.len() == 1 {
                    if !self.enqueue(learnt[0], None) {
                        return SatOutcome::Unsat;
                    }
                } else {
                    let cid = self.clauses.len();
                    let w0 = neg_lit(learnt[0]) as usize;
                    let w1 = neg_lit(learnt[1]) as usize;
                    let assert_lit = learnt[0];
                    self.clauses.push(learnt);
                    self.watches[w0].push(cid);
                    self.watches[w1].push(cid);
                    self.enqueue(assert_lit, Some(cid));
                }
            } else {
                decisions += 1;
                if decisions > MAX_SAT_DECISIONS {
                    return SatOutcome::Unknown;
                }
                let Some(v) = self.pick_branch_var() else {
                    return SatOutcome::Sat;
                };
                self.trail_lim.push(self.trail.len());
                self.enqueue(pos_lit(v as u32), None);
            }
        }
    }

    // ---- Tseitin gate helpers ----

    fn mk_and2(&mut self, a: Lit, b: Lit) -> Lit {
        if a == LIT_FALSE || b == LIT_FALSE || a == neg_lit(b) {
            return LIT_FALSE;
        }
        if a == LIT_TRUE {
            return b;
        }
        if b == LIT_TRUE || a == b {
            return a;
        }
        let y = self.fresh_var();
        self.add_clause(&[neg_lit(y), a]);
        self.add_clause(&[neg_lit(y), b]);
        self.add_clause(&[y, neg_lit(a), neg_lit(b)]);
        y
    }

    fn mk_or2(&mut self, a: Lit, b: Lit) -> Lit {
        neg_lit(self.mk_and2(neg_lit(a), neg_lit(b)))
    }

    fn mk_xor2(&mut self, a: Lit, b: Lit) -> Lit {
        if a == LIT_FALSE {
            return b;
        }
        if b == LIT_FALSE {
            return a;
        }
        if a == LIT_TRUE {
            return neg_lit(b);
        }
        if b == LIT_TRUE {
            return neg_lit(a);
        }
        if a == b {
            return LIT_FALSE;
        }
        if a == neg_lit(b) {
            return LIT_TRUE;
        }
        let y = self.fresh_var();
        self.add_clause(&[neg_lit(y), a, b]);
        self.add_clause(&[neg_lit(y), neg_lit(a), neg_lit(b)]);
        self.add_clause(&[y, neg_lit(a), b]);
        self.add_clause(&[y, a, neg_lit(b)]);
        y
    }

    fn mk_and_all(&mut self, lits: &[Lit]) -> Lit {
        let mut acc = LIT_TRUE;
        for &l in lits {
            acc = self.mk_and2(acc, l);
            if acc == LIT_FALSE {
                return LIT_FALSE;
            }
        }
        acc
    }

    fn mk_or_all(&mut self, lits: &[Lit]) -> Lit {
        let mut acc = LIT_FALSE;
        for &l in lits {
            acc = self.mk_or2(acc, l);
            if acc == LIT_TRUE {
                return LIT_TRUE;
            }
        }
        acc
    }

    fn mk_mux(&mut self, s: Lit, a: Lit, b: Lit) -> Lit {
        if s == LIT_FALSE {
            return a;
        }
        if s == LIT_TRUE {
            return b;
        }
        if a == b {
            return a;
        }
        let y = self.fresh_var();
        // s == 0 => y == a
        self.add_clause(&[s, neg_lit(y), a]);
        self.add_clause(&[s, y, neg_lit(a)]);
        // s == 1 => y == b
        self.add_clause(&[neg_lit(s), neg_lit(y), b]);
        self.add_clause(&[neg_lit(s), y, neg_lit(b)]);
        // redundant consensus clauses aid unit propagation
        self.add_clause(&[neg_lit(y), a, b]);
        self.add_clause(&[y, neg_lit(a), neg_lit(b)]);
        y
    }
}

/// Check if `bit` is a clean **atomic** synchronized qualifier for `src_dom` (a direct sync tail,
/// a 1-bit scalar synchronized control FF, a non-constant pointer comparator `$eq`/`$ne` driven
/// by `src_dom` sync chains, or a pulse-toggle `$xor`/`$xnor` on a `src_dom` sync tail) and
/// return its provable inactive/empty Boolean value together with its qualifier names.
///
/// Cutting strictly at atomic qualifiers (never at downstream `$eq(sel, const)` or arbitrary
/// combinational gates) prevents any contradiction between cut nodes and guarantees non-vacuity.
fn atomic_clean_qualifier_inactive(
    nl: &Netlist,
    bit: BitId,
    dst_dom: DomainId,
    src_dom: DomainId,
    syncs: &SyncDetectionResult,
    fast_masks: &UnsyncDomainMasks,
) -> Option<(bool, Vec<String>)> {
    let p = peel_buf_only(nl, bit);
    if p.is_const() || fast_masks.may_reach_async(p, dst_dom) {
        return None;
    }
    let BitDriver::CellOut {
        cell_id, bit_pos, ..
    } = nl.driver_of(p)?
    else {
        return None;
    };
    let cell = nl.cell(cell_id);

    let mut qmap: BTreeMap<DomainId, BTreeSet<String>> = BTreeMap::new();
    syncs.collect_mask_qualifiers_for(nl, p, &mut qmap);
    let qnames: Vec<String> = qmap.remove(&src_dom)?.into_iter().collect();
    if qnames.is_empty() {
        return None;
    }

    if cell.kind.is_flop() {
        let is_sync_tail = syncs.sync_tail_sources.contains_key(&p);
        let is_scalar = cell
            .ff_info
            .as_ref()
            .is_some_and(|ff| ff.q_bits.len() == 1);
        if is_sync_tail || is_scalar {
            let inactive = cell
                .ff_info
                .as_ref()
                .and_then(|ff| ff.arst_values.get(bit_pos as usize).copied().flatten())
                .unwrap_or(false);
            return Some((inactive, qnames));
        }
        return None;
    }

    match cell.type_name.as_str() {
        "$eq" | "$eqx" => {
            if const_cmp_operands(nl, cell).is_none() {
                Some((true, qnames))
            } else {
                None
            }
        }
        "$ne" | "$nex" => {
            if const_cmp_operands(nl, cell).is_none() {
                Some((false, qnames))
            } else {
                None
            }
        }
        "$xor" | "$_XOR_" => {
            let has_tail = cell.inputs.iter().any(|(_, bits)| {
                bits.iter()
                    .any(|&ib| syncs.sync_tail_sources.contains_key(&peel_buf_only(nl, ib)))
            });
            has_tail.then_some((false, qnames))
        }
        "$xnor" | "$_XNOR_" => {
            let has_tail = cell.inputs.iter().any(|(_, bits)| {
                bits.iter()
                    .any(|&ib| syncs.sync_tail_sources.contains_key(&peel_buf_only(nl, ib)))
            });
            has_tail.then_some((true, qnames))
        }
        _ => None,
    }
}

/// Whether `cell` can be bit-accurately encoded into CNF for `bit_pos`.
fn is_supported_sat_cell(cell: &Cell) -> bool {
    match cell.type_name.as_str() {
        "$buf" | "$_BUF_" | "$not" | "$_NOT_" | "$and" | "$_AND_" | "$_ANDNOT_" | "$_NAND_"
        | "$or" | "$_OR_" | "$_ORNOT_" | "$_NOR_" | "$xor" | "$_XOR_" | "$xnor" | "$_XNOR_"
        | "$logic_not" | "$logic_and" | "$logic_or" | "$reduce_and" | "$reduce_or"
        | "$reduce_bool" | "$reduce_xor" | "$reduce_xnor" | "$eq" | "$eqx" | "$ne" | "$nex" => true,
        "$shiftx" => {
            let a_len = cell.input_bits("A").map(|v| v.len()).unwrap_or(0);
            let b_len = cell.input_bits("B").map(|v| v.len()).unwrap_or(0);
            a_len > 0 && a_len <= 64 && b_len > 0 && b_len <= 6
        }
        "$add" => {
            let a_len = cell.input_bits("A").map(|v| v.len()).unwrap_or(0);
            let b_len = cell.input_bits("B").map(|v| v.len()).unwrap_or(0);
            let y_len = cell.output_bits("Y").map(|v| v.len()).unwrap_or(0);
            a_len > 0 && a_len <= 32 && b_len > 0 && b_len <= 32 && y_len > 0
        }
        _ => matches!(
            cell.kind,
            CellKind::Buf | CellKind::Not | CellKind::Mux | CellKind::Pmux | CellKind::Bmux | CellKind::Bwmux
        ),
    }
}

/// Collect the input bits actually used by `cell` to compute output `bit_pos`.
fn cell_used_inputs(cell: &Cell, bit_pos: usize) -> Vec<BitId> {
    let out_w = cell.output_bits("Y").map(|y| y.len()).unwrap_or(1);
    let mut out = Vec::new();
    match cell.kind {
        CellKind::Buf | CellKind::Not => {
            if let Some(&b) = cell.input_bits("A").and_then(|v| v.get(bit_pos)) {
                out.push(b);
            }
        }
        CellKind::And | CellKind::Or | CellKind::Xor
            if matches!(
                cell.type_name.as_str(),
                "$and"
                    | "$_AND_"
                    | "$_ANDNOT_"
                    | "$_NAND_"
                    | "$or"
                    | "$_OR_"
                    | "$_ORNOT_"
                    | "$_NOR_"
                    | "$xor"
                    | "$_XOR_"
                    | "$xnor"
                    | "$_XNOR_"
            ) =>
        {
            if let Some(&a) = cell
                .input_bits("A")
                .filter(|v| v.len() == out_w)
                .and_then(|v| v.get(bit_pos))
            {
                out.push(a);
            }
            if let Some(&b) = cell
                .input_bits("B")
                .filter(|v| v.len() == out_w)
                .and_then(|v| v.get(bit_pos))
            {
                out.push(b);
            }
        }
        CellKind::Mux => {
            if let Some(&s) = cell.input_bits("S").and_then(|v| v.first()) {
                out.push(s);
            }
            if let Some(&a) = cell.input_bits("A").and_then(|v| v.get(bit_pos)) {
                out.push(a);
            }
            if let Some(&b) = cell.input_bits("B").and_then(|v| v.get(bit_pos)) {
                out.push(b);
            }
        }
        CellKind::Pmux => {
            if let Some(s_bits) = cell.input_bits("S") {
                out.extend_from_slice(s_bits);
                if let Some(&a) = cell.input_bits("A").and_then(|v| v.get(bit_pos)) {
                    out.push(a);
                }
                if let Some(b_bits) = cell.input_bits("B") {
                    for lane in 0..s_bits.len() {
                        if let Some(&b) = b_bits.get(lane * out_w + bit_pos) {
                            out.push(b);
                        }
                    }
                }
            }
        }
        CellKind::Bmux => {
            if let Some(s_bits) = cell.input_bits("S") {
                out.extend_from_slice(s_bits);
            }
            if let Some(a_bits) = cell.input_bits("A") {
                let lanes = a_bits.len() / out_w.max(1);
                for lane in 0..lanes {
                    if let Some(&a) = a_bits.get(lane * out_w + bit_pos) {
                        out.push(a);
                    }
                }
            }
        }
        CellKind::Bwmux => {
            for pin in ["S", "A", "B"] {
                if let Some(&b) = cell.input_bits(pin).and_then(|v| v.get(bit_pos)) {
                    out.push(b);
                }
            }
        }
        _ if cell.type_name == "$add" => {
            for pin in ["A", "B"] {
                if let Some(bits) = cell.input_bits(pin) {
                    if !bits.is_empty() {
                        let take = (bit_pos + 1).min(bits.len());
                        out.extend_from_slice(&bits[..take]);
                    }
                }
            }
        }
        _ => {
            for (_, bits) in &cell.inputs {
                out.extend_from_slice(bits);
            }
        }
    }
    out
}

/// Encode `cell` output bit `bit_pos` into `sat` using `get_lit` to resolve each input `BitId`.
fn encode_cell_bit(
    sat: &mut MiniSat,
    cell: &Cell,
    bit_pos: usize,
    get_lit: &mut dyn FnMut(&mut MiniSat, BitId) -> Lit,
) -> Option<Lit> {
    let out_w = cell.output_bits("Y").map(|y| y.len()).unwrap_or(1);
    match cell.type_name.as_str() {
        "$buf" | "$_BUF_" => {
            let a = *cell.input_bits("A")?.get(bit_pos)?;
            Some(get_lit(sat, a))
        }
        "$not" | "$_NOT_" => {
            let a = *cell.input_bits("A")?.get(bit_pos)?;
            Some(neg_lit(get_lit(sat, a)))
        }
        "$and" | "$_AND_" | "$_ANDNOT_" | "$_NAND_" => {
            let a = *cell
                .input_bits("A")
                .filter(|v| v.len() == out_w)?
                .get(bit_pos)?;
            let b = *cell
                .input_bits("B")
                .filter(|v| v.len() == out_w)?
                .get(bit_pos)?;
            let la = get_lit(sat, a);
            let mut lb = get_lit(sat, b);
            if cell.type_name == "$_ANDNOT_" {
                lb = neg_lit(lb);
            }
            let y = sat.mk_and2(la, lb);
            Some(if cell.type_name == "$_NAND_" {
                neg_lit(y)
            } else {
                y
            })
        }
        "$or" | "$_OR_" | "$_ORNOT_" | "$_NOR_" => {
            let a = *cell
                .input_bits("A")
                .filter(|v| v.len() == out_w)?
                .get(bit_pos)?;
            let b = *cell
                .input_bits("B")
                .filter(|v| v.len() == out_w)?
                .get(bit_pos)?;
            let la = get_lit(sat, a);
            let mut lb = get_lit(sat, b);
            if cell.type_name == "$_ORNOT_" {
                lb = neg_lit(lb);
            }
            let y = sat.mk_or2(la, lb);
            Some(if cell.type_name == "$_NOR_" {
                neg_lit(y)
            } else {
                y
            })
        }
        "$xor" | "$_XOR_" | "$xnor" | "$_XNOR_" => {
            let a = *cell
                .input_bits("A")
                .filter(|v| v.len() == out_w)?
                .get(bit_pos)?;
            let b = *cell
                .input_bits("B")
                .filter(|v| v.len() == out_w)?
                .get(bit_pos)?;
            let la = get_lit(sat, a);
            let lb = get_lit(sat, b);
            let y = sat.mk_xor2(la, lb);
            Some(if matches!(cell.type_name.as_str(), "$xnor" | "$_XNOR_") {
                neg_lit(y)
            } else {
                y
            })
        }
        "$logic_not" => {
            let a_lits: Vec<Lit> = cell
                .input_bits("A")?
                .iter()
                .map(|&b| get_lit(sat, b))
                .collect();
            Some(neg_lit(sat.mk_or_all(&a_lits)))
        }
        "$logic_and" => {
            let a_lits: Vec<Lit> = cell
                .input_bits("A")?
                .iter()
                .map(|&b| get_lit(sat, b))
                .collect();
            let b_lits: Vec<Lit> = cell
                .input_bits("B")?
                .iter()
                .map(|&b| get_lit(sat, b))
                .collect();
            let ra = sat.mk_or_all(&a_lits);
            let rb = sat.mk_or_all(&b_lits);
            Some(sat.mk_and2(ra, rb))
        }
        "$logic_or" => {
            let a_lits: Vec<Lit> = cell
                .input_bits("A")?
                .iter()
                .map(|&b| get_lit(sat, b))
                .collect();
            let b_lits: Vec<Lit> = cell
                .input_bits("B")?
                .iter()
                .map(|&b| get_lit(sat, b))
                .collect();
            let ra = sat.mk_or_all(&a_lits);
            let rb = sat.mk_or_all(&b_lits);
            Some(sat.mk_or2(ra, rb))
        }
        "$reduce_and" => {
            let a_lits: Vec<Lit> = cell
                .input_bits("A")?
                .iter()
                .map(|&b| get_lit(sat, b))
                .collect();
            Some(sat.mk_and_all(&a_lits))
        }
        "$reduce_or" | "$reduce_bool" => {
            let a_lits: Vec<Lit> = cell
                .input_bits("A")?
                .iter()
                .map(|&b| get_lit(sat, b))
                .collect();
            Some(sat.mk_or_all(&a_lits))
        }
        "$reduce_xor" | "$reduce_xnor" => {
            let mut acc = LIT_FALSE;
            for &b in cell.input_bits("A")? {
                let lb = get_lit(sat, b);
                acc = sat.mk_xor2(acc, lb);
            }
            Some(if cell.type_name == "$reduce_xnor" {
                neg_lit(acc)
            } else {
                acc
            })
        }
        "$eq" | "$eqx" | "$ne" | "$nex" => {
            let a = cell.input_bits("A")?;
            let b = cell.input_bits("B")?;
            let max_len = a.len().max(b.len());
            let mut eqs = Vec::with_capacity(max_len);
            for i in 0..max_len {
                let la = a
                    .get(i)
                    .map(|&ab| get_lit(sat, ab))
                    .unwrap_or(LIT_FALSE);
                let lb = b
                    .get(i)
                    .map(|&bb| get_lit(sat, bb))
                    .unwrap_or(LIT_FALSE);
                eqs.push(neg_lit(sat.mk_xor2(la, lb)));
            }
            let eq_all = sat.mk_and_all(&eqs);
            Some(if matches!(cell.type_name.as_str(), "$ne" | "$nex") {
                neg_lit(eq_all)
            } else {
                eq_all
            })
        }
        "$add" => {
            let a = cell.input_bits("A")?;
            let b = cell.input_bits("B")?;
            if a.is_empty() || a.len() > 32 || b.is_empty() || b.len() > 32 || bit_pos >= 32 {
                return None;
            }
            let a_signed = cell
                .parameters
                .get("A_SIGNED")
                .and_then(|s| crate::ir::netlist::parse_yosys_bitstring_u64(s))
                .unwrap_or(0)
                != 0;
            let b_signed = cell
                .parameters
                .get("B_SIGNED")
                .and_then(|s| crate::ir::netlist::parse_yosys_bitstring_u64(s))
                .unwrap_or(0)
                != 0;
            let mut carry = LIT_FALSE;
            let mut sum = LIT_FALSE;
            for i in 0..=bit_pos {
                let la = if let Some(&ab) = a.get(i) {
                    get_lit(sat, ab)
                } else if a_signed {
                    get_lit(sat, *a.last()?)
                } else {
                    LIT_FALSE
                };
                let lb = if let Some(&bb) = b.get(i) {
                    get_lit(sat, bb)
                } else if b_signed {
                    get_lit(sat, *b.last()?)
                } else {
                    LIT_FALSE
                };
                let axorb = sat.mk_xor2(la, lb);
                sum = sat.mk_xor2(axorb, carry);
                if i < bit_pos {
                    let ab_and = sat.mk_and2(la, lb);
                    let c_and = sat.mk_and2(carry, axorb);
                    carry = sat.mk_or2(ab_and, c_and);
                }
            }
            Some(sum)
        }
        "$shiftx" => {
            let a = cell.input_bits("A")?;
            let b = cell.input_bits("B")?;
            if a.is_empty() || a.len() > 64 || b.is_empty() || b.len() > 6 {
                return None;
            }
            let b_lits: Vec<Lit> = b.iter().map(|&bb| get_lit(sat, bb)).collect();
            let a_lits: Vec<Lit> = a.iter().map(|&ab| get_lit(sat, ab)).collect();
            let max_idx = 1usize << b_lits.len();
            let mut acc = sat.fresh_var(); // out-of-range produces X
            for idx in (0..max_idx).rev() {
                let src_idx = idx + bit_pos;
                if src_idx >= a_lits.len() {
                    continue;
                }
                let mut match_lits = Vec::with_capacity(b_lits.len());
                for (bi, &bl) in b_lits.iter().enumerate() {
                    match_lits.push(if ((idx >> bi) & 1) != 0 {
                        bl
                    } else {
                        neg_lit(bl)
                    });
                }
                let sel = sat.mk_and_all(&match_lits);
                acc = sat.mk_mux(sel, acc, a_lits[src_idx]);
            }
            Some(acc)
        }
        _ if cell.kind == CellKind::Mux => {
            let s = *cell.input_bits("S")?.first()?;
            let a = *cell.input_bits("A")?.get(bit_pos)?;
            let b = *cell.input_bits("B")?.get(bit_pos)?;
            let ls = get_lit(sat, s);
            let la = get_lit(sat, a);
            let lb = get_lit(sat, b);
            Some(sat.mk_mux(ls, la, lb))
        }
        _ if cell.kind == CellKind::Bwmux => {
            let s = *cell.input_bits("S")?.get(bit_pos)?;
            let a = *cell.input_bits("A")?.get(bit_pos)?;
            let b = *cell.input_bits("B")?.get(bit_pos)?;
            let ls = get_lit(sat, s);
            let la = get_lit(sat, a);
            let lb = get_lit(sat, b);
            Some(sat.mk_mux(ls, la, lb))
        }
        _ if cell.kind == CellKind::Pmux => {
            let s_bits = cell.input_bits("S")?;
            let a_bits = cell.input_bits("A")?;
            let b_bits = cell.input_bits("B")?;
            let lanes = s_bits.len();
            if lanes == 0 || b_bits.len() != lanes * out_w {
                return None;
            }
            let mut acc = get_lit(sat, *a_bits.get(bit_pos)?);
            // Yosys `$pmux` assumes one-hot `S`; nested mux from last to first matches exact semantics.
            for lane in (0..lanes).rev() {
                let ls = get_lit(sat, s_bits[lane]);
                let lb = get_lit(sat, b_bits[lane * out_w + bit_pos]);
                acc = sat.mk_mux(ls, acc, lb);
            }
            Some(acc)
        }
        _ if cell.kind == CellKind::Bmux => {
            let s_bits = cell.input_bits("S")?;
            let a_bits = cell.input_bits("A")?;
            let lanes = a_bits.len() / out_w.max(1);
            if lanes == 0 || s_bits.len() > 6 {
                return None;
            }
            let s_lits: Vec<Lit> = s_bits.iter().map(|&sb| get_lit(sat, sb)).collect();
            let mut cur: Vec<Lit> = (0..lanes)
                .map(|l| get_lit(sat, a_bits[l * out_w + bit_pos]))
                .collect();
            for &sl in &s_lits {
                let mut next = Vec::with_capacity(cur.len().div_ceil(2));
                for pair in cur.chunks(2) {
                    let lo = pair[0];
                    let hi = pair.get(1).copied().unwrap_or(LIT_FALSE);
                    next.push(sat.mk_mux(sl, lo, hi));
                }
                cur = next;
            }
            cur.first().copied()
        }
        _ => None,
    }
}

/// Prove by bounded combinational SAT non-interference that ALL bits in `target_leaves`
/// (from `src_dom`) cannot influence `ctrl_bit` when clean atomic qualifiers of `src_dom`
/// are inactive and clean `outer_guards` hold.
///
/// Returns `Some(qualifier_names)` iff proven UNSAT with at least one cut qualifier; returns
/// `None` conservatively on SAT, unsupported tainted gate, cone limit, or conflict budget.
#[allow(clippy::too_many_arguments)]
pub(crate) fn sat_prove_control_masked(
    nl: &Netlist,
    dst_dom: DomainId,
    src_dom: DomainId,
    ctrl_bit: BitId,
    outer_guards: &[(BitId, bool)],
    target_leaves: &HashSet<BitId>,
    syncs: &SyncDetectionResult,
    fast_masks: &UnsyncDomainMasks,
) -> Option<Vec<String>> {
    if target_leaves.is_empty() || ctrl_bit.is_const() {
        return None;
    }

    // Phase 1: Backward BFS collecting the combinational cone of `ctrl_bit` + clean `outer_guards`,
    // cutting at target leaves and at clean atomic qualifiers of `src_dom`.
    let mut cut_quals: HashMap<BitId, bool> = HashMap::new();
    let mut used_qual_names: BTreeSet<String> = BTreeSet::new();
    let mut cone_bits: HashMap<BitId, Option<(CellId, usize)>> = HashMap::new();
    let mut queue: VecDeque<BitId> = VecDeque::new();
    let mut comb_cells_seen = 0usize;

    let enqueue_bit = |b: BitId,
                       cone_bits: &mut HashMap<BitId, Option<(CellId, usize)>>,
                       queue: &mut VecDeque<BitId>| {
        if !b.is_const() && !cone_bits.contains_key(&b) {
            cone_bits.insert(b, None);
            queue.push_back(b);
        }
    };

    // Soundly extract clean implied guards from `outer_guards`: if an outer guard itself
    // touches async logic (e.g. `EN = grant_vc_oh & (vc_type != BODY)`), flatten its implied
    // AND/OR conjuncts so clean local qualifiers like `grant_vc_oh` are still enforced.
    let mut clean_outer_guards: Vec<(BitId, bool)> = Vec::new();
    {
        let mut gstack: Vec<(BitId, bool, usize)> = outer_guards
            .iter()
            .map(|&(gb, act)| (gb, act, 0))
            .collect();
        let mut gseen: HashSet<(BitId, bool)> = HashSet::new();
        while let Some((gb, act, d)) = gstack.pop() {
            let p = peel_buf_only(nl, gb);
            if p.is_const() || !gseen.insert((p, act)) {
                continue;
            }
            if !fast_masks.may_reach_async(p, dst_dom) {
                clean_outer_guards.push((p, act));
                continue;
            }
            if d >= 6 {
                continue;
            }
            if let Some(BitDriver::CellOut {
                cell_id, bit_pos, ..
            }) = nl.driver_of(p)
            {
                let c = nl.cell(cell_id);
                let pos = bit_pos as usize;
                match (c.type_name.as_str(), act) {
                    ("$reduce_and", true) | ("$reduce_or" | "$reduce_bool", false) => {
                        if let Some(a) = c.input_bits("A") {
                            for &ib in a {
                                gstack.push((ib, act, d + 1));
                            }
                        }
                    }
                    ("$and" | "$_AND_", true) | ("$or" | "$_OR_", false) => {
                        for pin in ["A", "B"] {
                            if let Some(&ib) = c.input_bits(pin).and_then(|v| v.get(pos)) {
                                gstack.push((ib, act, d + 1));
                            }
                        }
                    }
                    ("$logic_and", true) | ("$logic_or", false) => {
                        for pin in ["A", "B"] {
                            if let Some(bits) = c.input_bits(pin) {
                                if bits.len() == 1 {
                                    gstack.push((bits[0], act, d + 1));
                                }
                            }
                        }
                    }
                    ("$not" | "$_NOT_", _) => {
                        if let Some(&ib) = c.input_bits("A").and_then(|v| v.get(pos)) {
                            gstack.push((ib, !act, d + 1));
                        }
                    }
                    ("$logic_not", _) => {
                        if let Some(bits) = c.input_bits("A") {
                            if bits.len() == 1 {
                                gstack.push((bits[0], !act, d + 1));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    enqueue_bit(ctrl_bit, &mut cone_bits, &mut queue);
    for &(gb, _) in &clean_outer_guards {
        enqueue_bit(gb, &mut cone_bits, &mut queue);
    }

    while let Some(bit) = queue.pop_front() {
        if target_leaves.contains(&bit) {
            continue;
        }
        if let Some((inactive_val, qnames)) =
            atomic_clean_qualifier_inactive(nl, bit, dst_dom, src_dom, syncs, fast_masks)
        {
            cut_quals.insert(bit, inactive_val);
            used_qual_names.extend(qnames);
            continue;
        }
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(bit)
        else {
            continue;
        };
        let cell = nl.cell(cell_id);
        if !cell.kind.is_combinational() {
            continue;
        }
        comb_cells_seen += 1;
        if comb_cells_seen > MAX_CONE_CELLS {
            return None;
        }
        let pos = bit_pos as usize;
        cone_bits.insert(bit, Some((cell_id, pos)));
        for ib in cell_used_inputs(cell, pos) {
            enqueue_bit(ib, &mut cone_bits, &mut queue);
        }
    }

    if used_qual_names.is_empty() {
        return None;
    }

    // Topological sort of `cone_bits` (Kahn / iterative DFS) and forward taint propagation.
    let mut topo: Vec<BitId> = Vec::with_capacity(cone_bits.len());
    let mut state: HashMap<BitId, u8> = HashMap::with_capacity(cone_bits.len());
    let roots: Vec<BitId> = std::iter::once(ctrl_bit)
        .chain(clean_outer_guards.iter().map(|&(gb, _)| gb))
        .collect();

    for root in roots {
        if root.is_const() || state.get(&root) == Some(&2) {
            continue;
        }
        let mut stack: Vec<(BitId, bool)> = vec![(root, false)];
        while let Some((b, post)) = stack.pop() {
            if post {
                if state.get(&b) != Some(&2) {
                    state.insert(b, 2);
                    topo.push(b);
                }
                continue;
            }
            match state.get(&b).copied() {
                Some(2) => continue,
                Some(1) => return None, // Combinational cycle: bail out conservatively
                _ => {}
            }
            state.insert(b, 1);
            stack.push((b, true));
            if let Some(Some((cid, pos))) = cone_bits.get(&b) {
                let cell = nl.cell(*cid);
                for ib in cell_used_inputs(cell, *pos) {
                    if !ib.is_const() && cone_bits.contains_key(&ib) && state.get(&ib) != Some(&2) {
                        stack.push((ib, false));
                    }
                }
            }
        }
    }

    // Forward taint propagation from `target_leaves`.
    // Unsupported combinational cells (e.g. `$sub`/`$add`/`$lt`) stay tainted and are encoded
    // in Phase 2 via sound uninterpreted-function Ackermann congruence: equal inputs imply equal
    // outputs, while any differing input leaves copy 0 and copy 1 completely unconstrained.
    let mut tainted: HashSet<BitId> = target_leaves.iter().copied().collect();
    for &b in &topo {
        if tainted.contains(&b) {
            continue;
        }
        if let Some(Some((cid, pos))) = cone_bits.get(&b) {
            let cell = nl.cell(*cid);
            if cell_used_inputs(cell, *pos)
                .iter()
                .any(|ib| tainted.contains(ib))
            {
                tainted.insert(b);
            }
        }
    }

    if !tainted.contains(&ctrl_bit) {
        // Target leaves cannot even structurally reach `ctrl_bit` after cutting atomic qualifiers.
        return Some(used_qual_names.into_iter().collect());
    }

    // Phase 2: Build dual-copy Tseitin CNF (shared untainted subgraph + duplicated tainted spine).
    let mut sat = MiniSat::new();
    let mut lit0: HashMap<BitId, Lit> = HashMap::with_capacity(topo.len());
    let mut lit1: HashMap<BitId, Lit> = HashMap::with_capacity(tainted.len());
    let mut const_x_lit: Option<Lit> = None;

    let mut resolve_bit = |sat: &mut MiniSat, b: BitId, copy: u8, lit0: &HashMap<BitId, Lit>, lit1: &HashMap<BitId, Lit>| -> Lit {
        if b == BitId::CONST_0 {
            return LIT_FALSE;
        }
        if b == BitId::CONST_1 {
            return LIT_TRUE;
        }
        if b.is_const() {
            return *const_x_lit.get_or_insert_with(|| sat.fresh_var());
        }
        if copy == 1 {
            if let Some(&l) = lit1.get(&b) {
                return l;
            }
        }
        lit0.get(&b).copied().unwrap_or_else(|| sat.fresh_var())
    };

    for &b in &topo {
        if target_leaves.contains(&b) {
            let l0 = sat.fresh_var();
            let l1 = sat.fresh_var();
            lit0.insert(b, l0);
            lit1.insert(b, l1);
            continue;
        }
        if let Some(&inactive_val) = cut_quals.get(&b) {
            lit0.insert(b, if inactive_val { LIT_TRUE } else { LIT_FALSE });
            continue;
        }
        let Some(Some((cid, pos))) = cone_bits.get(&b) else {
            // Free clean leaf (local FF, primary port, or other-domain wire): shared across copies.
            let lv = sat.fresh_var();
            lit0.insert(b, lv);
            continue;
        };
        let cell = nl.cell(*cid);
        if !is_supported_sat_cell(cell) {
            if tainted.contains(&b) {
                // Sound uninterpreted-function congruence (Ackermann):
                // if all tainted inputs agree between copy 0 and copy 1, outputs agree;
                // if any tainted input differs, copy 0 and copy 1 are unconstrained.
                let mut diffs = Vec::new();
                for ib in cell_used_inputs(cell, *pos) {
                    if tainted.contains(&ib) {
                        let d0 = resolve_bit(&mut sat, ib, 0, &lit0, &lit1);
                        let d1 = resolve_bit(&mut sat, ib, 1, &lit0, &lit1);
                        diffs.push(sat.mk_xor2(d0, d1));
                    }
                }
                let any_diff = sat.mk_or_all(&diffs);
                let l0 = sat.fresh_var();
                let l1 = sat.fresh_var();
                sat.add_clause(&[any_diff, neg_lit(l0), l1]);
                sat.add_clause(&[any_diff, l0, neg_lit(l1)]);
                lit0.insert(b, l0);
                lit1.insert(b, l1);
            } else {
                // Untainted unsupported cell (e.g. `$ge` on clean local counters): sound over-approx.
                let lv = sat.fresh_var();
                lit0.insert(b, lv);
            }
            continue;
        }
        if tainted.contains(&b) {
            let l0 = encode_cell_bit(&mut sat, cell, *pos, &mut |s, ib| {
                resolve_bit(s, ib, 0, &lit0, &lit1)
            })?;
            let l1 = encode_cell_bit(&mut sat, cell, *pos, &mut |s, ib| {
                resolve_bit(s, ib, 1, &lit0, &lit1)
            })?;
            lit0.insert(b, l0);
            lit1.insert(b, l1);
        } else {
            let l0 = encode_cell_bit(&mut sat, cell, *pos, &mut |s, ib| {
                resolve_bit(s, ib, 0, &lit0, &lit1)
            })?;
            lit0.insert(b, l0);
        }
    }

    // Assert clean outer guards active.
    for &(gb, active_when_one) in &clean_outer_guards {
        if let Some(&lg) = lit0.get(&gb) {
            sat.add_clause(&[if active_when_one { lg } else { neg_lit(lg) }]);
        }
    }

    // Assert miter: `ctrl_bit` differs between copy 0 and copy 1.
    let c0 = *lit0.get(&ctrl_bit)?;
    let c1 = *lit1.get(&ctrl_bit)?;
    let diff = sat.mk_xor2(c0, c1);
    sat.add_clause(&[diff]);

    match sat.solve(MAX_SAT_CONFLICTS) {
        SatOutcome::Unsat => Some(used_qual_names.into_iter().collect()),
        SatOutcome::Sat | SatOutcome::Unknown => None,
    }
}
