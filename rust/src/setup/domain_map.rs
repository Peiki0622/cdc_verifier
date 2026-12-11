//! Unified DomainMap merging `cdc_config.json` and SDC constraints down to per-bit precision.

use crate::config::CdcConfig;
use crate::ir::netlist::{BitId, Netlist, PortDir};
use crate::model::{ClockEdge, ClockRelation, Finding, RunProfile, Severity};
use crate::setup::sdc::{CaseValue, ClockGroupKind, SdcConstraints, TargetExpr};
use globset::Glob;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct DomainId(pub u16);

#[derive(Debug, Clone, Serialize)]
pub struct ClockDomainInfo {
    pub id: DomainId,
    pub name: String,
    pub edge: ClockEdge,
    pub period_ns: Option<f64>,
    pub master: Option<DomainId>,
    pub source_labels: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DeclaredReset {
    pub name: String,
    pub port_name: String,
    pub bit_pos: usize,
    pub active_low: bool,
    pub expected_domain: Option<DomainId>,
    pub sync_release: bool,
}

#[derive(Debug, Clone)]
pub struct DomainMap {
    pub domains: Vec<ClockDomainInfo>,
    pub domain_by_name: HashMap<String, DomainId>,
    /// Clock source bits mapped to 1+ declared clock domains (`create_clock -add` allows >1).
    pub bit_to_clock_domains: HashMap<BitId, Vec<DomainId>>,
    /// Symmetric relation table for `(min(a,b), max(a,b))`.
    pub relations: HashMap<(DomainId, DomainId), ClockRelation>,
    /// Static constant values from `set_case_analysis 0|1`.
    pub case_analysis: HashMap<BitId, bool>,
    /// Declared reset port bits.
    pub declared_resets: HashMap<BitId, DeclaredReset>,
    /// Per-bit top-level input/output port domain assignments.
    pub input_port_bit_domain: HashMap<BitId, DomainId>,
    pub input_port_bit_edge: HashMap<BitId, ClockEdge>,
    pub output_port_bit_domain: HashMap<BitId, DomainId>,
    /// Top-level input bits explicitly marked as clock or reset ports.
    pub clock_port_bits: BTreeSet<BitId>,
    pub reset_port_bits: BTreeSet<BitId>,
    /// Top-level input bits declared quasi-static in the sealed `cdc.json` config.
    pub quasi_static_port_bits: BTreeSet<BitId>,
    pub warnings: Vec<Finding>,
}

impl DomainMap {
    pub fn build(
        nl: &Netlist,
        config: Option<&CdcConfig>,
        sdc: Option<&SdcConstraints>,
        profile: RunProfile,
    ) -> Self {
        let mut map = Self {
            domains: Vec::new(),
            domain_by_name: HashMap::new(),
            bit_to_clock_domains: HashMap::new(),
            relations: HashMap::new(),
            case_analysis: HashMap::new(),
            declared_resets: HashMap::new(),
            input_port_bit_domain: HashMap::new(),
            input_port_bit_edge: HashMap::new(),
            output_port_bit_domain: HashMap::new(),
            clock_port_bits: BTreeSet::new(),
            reset_port_bits: BTreeSet::new(),
            quasi_static_port_bits: BTreeSet::new(),
            warnings: Vec::new(),
        };

        if let Some(cfg) = config {
            map.apply_config(nl, cfg, profile);
        }
        if let Some(sdc) = sdc {
            map.apply_sdc(nl, sdc, profile);
        } else if profile != RunProfile::Benchmark {
            map.apply_scan_mode_defaults(nl);
        }

        map.merge_exclusive_modes();
        if profile != RunProfile::Benchmark {
            map.apply_reset_polarity_attrs(nl);
        }

        let undeclared = map.undeclared_root_pairs();
        if !undeclared.is_empty() {
            let pairs: Vec<String> = undeclared
                .iter()
                .take(8)
                .map(|&(a, b)| format!("{}/{}", map.domain_name(a), map.domain_name(b)))
                .collect();
            map.warnings.push(Finding::setup(
                Severity::Info,
                "SETUP-002",
                "clock-relations",
                format!(
                    "{} clock pair(s) without set_clock_groups/false-path are timed as synchronous (STA default): {}{}",
                    undeclared.len(),
                    pairs.join(", "),
                    if undeclared.len() > 8 { ", ..." } else { "" }
                ),
                None,
            ));
        }

        map
    }

    pub fn domain_name(&self, id: DomainId) -> &str {
        &self.domains[id.0 as usize].name
    }

    pub fn relation(&self, a: DomainId, b: DomainId) -> ClockRelation {
        if a == b {
            return ClockRelation::Synchronous;
        }
        let key = if a < b { (a, b) } else { (b, a) };
        if let Some(&rel) = self.relations.get(&key) {
            return rel;
        }
        // Check shared root master (generated clock synchronous with its master by default)
        let (ra, rb) = (self.root_master(a), self.root_master(b));
        if ra == rb {
            return ClockRelation::Synchronous;
        }
        // Relation between the roots (a generated clock inherits its master's relation).
        let rkey = if ra < rb { (ra, rb) } else { (rb, ra) };
        if let Some(&rel) = self.relations.get(&rkey) {
            return rel;
        }
        // SDC/STA semantics: clocks without a clock-group or false-path exception are related and
        // timed synchronously (cdc_config domains are declared mutually asynchronous explicitly).
        ClockRelation::Synchronous
    }

    /// Ports tagged `(* scan_en *)` / `(* scan_mode *)` / `(* test_mode *)` default to functional
    /// mode (`set_case_analysis 0`) unless the SDC pins them explicitly.
    fn apply_scan_mode_defaults(&mut self, nl: &Netlist) {
        for port in &nl.ports {
            if port.direction != PortDir::Input {
                continue;
            }
            for &b in &port.bits {
                let tagged = ["scan_en", "scan_mode", "test_mode"]
                    .iter()
                    .any(|k| crate::structural::sync_detect::bit_has_attr_ci(nl, b, k));
                if tagged && !self.case_analysis.contains_key(&b) {
                    self.case_analysis.insert(b, false);
                    self.warnings.push(Finding::setup(
                        Severity::Info,
                        "SETUP-004",
                        &port.name,
                        format!(
                            "test-mode port `{}` assumed 0 (functional mode) for CDC analysis",
                            port.name
                        ),
                        None,
                    ));
                }
            }
        }
    }

    /// Register top-level input ports annotated with `(* reset_polarity = "low"|"high"|"0"|"1" *)`.
    fn apply_reset_polarity_attrs(&mut self, nl: &Netlist) {
        for port in &nl.ports {
            if port.direction != PortDir::Input {
                continue;
            }
            for (pos, &b) in port.bits.iter().enumerate() {
                if self.declared_resets.contains_key(&b) {
                    continue;
                }
                let pol = nl.bit_attrs.get(&b).and_then(|attrs| {
                    attrs.iter().find_map(|(k, v)| {
                        if !k.eq_ignore_ascii_case("reset_polarity") {
                            return None;
                        }
                        match v.trim().to_ascii_lowercase().as_str() {
                            "low" | "active_low" | "0" => Some(true),
                            "high" | "active_high" | "1" => Some(false),
                            other => match crate::ir::netlist::parse_yosys_bitstring_u64(other) {
                                Some(0) => Some(true),
                                Some(1) => Some(false),
                                _ => None,
                            },
                        }
                    })
                });
                if let Some(active_low) = pol {
                    let name = port.display_bit(pos);
                    self.reset_port_bits.insert(b);
                    self.declared_resets.insert(
                        b,
                        DeclaredReset {
                            name,
                            port_name: port.name.clone(),
                            bit_pos: pos,
                            active_low,
                            expected_domain: None,
                            sync_release: false,
                        },
                    );
                }
            }
        }
    }

    /// Pairs of independent clock roots without any declared relation (timed as synchronous).
    pub fn undeclared_root_pairs(&self) -> Vec<(DomainId, DomainId)> {
        let roots: Vec<DomainId> = self
            .domains
            .iter()
            .filter(|d| d.master.is_none())
            .map(|d| d.id)
            .collect();
        let mut out = Vec::new();
        for (i, &a) in roots.iter().enumerate() {
            for &b in &roots[i + 1..] {
                if !self.relations.contains_key(&(a.min(b), a.max(b))) {
                    out.push((a, b));
                }
            }
        }
        out
    }

    /// Does `bit` already carry a clock that is in the master chain of `dom`?
    fn bit_has_ancestor_of(&self, bit: BitId, dom: DomainId) -> bool {
        let Some(existing) = self.bit_to_clock_domains.get(&bit) else {
            return false;
        };
        let limit = self.domains.len();
        let mut steps = 0;
        let mut cur = self.domains[dom.0 as usize].master;
        while let Some(m) = cur {
            if existing.contains(&m) {
                return true;
            }
            if steps >= limit {
                break;
            }
            cur = self.domains[m.0 as usize].master;
            steps += 1;
        }
        false
    }

    /// Are all domains in the set mutually exclusive (e.g. `create_clock -add` modes on one port)?
    pub fn all_exclusive(&self, doms: &[DomainId]) -> bool {
        doms.len() > 1
            && doms.iter().enumerate().all(|(i, &a)| {
                doms[i + 1..]
                    .iter()
                    .all(|&b| self.relation(a, b) == ClockRelation::Exclusive)
            })
    }

    /// Merge relations of mutually exclusive clocks sharing a source bit: CDC must hold in every
    /// mode, so each mode inherits the most asynchronous relation of its siblings.
    fn merge_exclusive_modes(&mut self) {
        let groups: Vec<Vec<DomainId>> = self
            .bit_to_clock_domains
            .values()
            .filter(|v| self.all_exclusive(v))
            .cloned()
            .collect();
        let n = self.domains.len();
        for g in groups {
            for x in 0..n {
                let x = DomainId(x as u16);
                if g.contains(&x) {
                    continue;
                }
                if g.iter()
                    .any(|&m| self.relation(m, x) == ClockRelation::Asynchronous)
                {
                    for &m in &g {
                        self.set_relation(m, x, ClockRelation::Asynchronous);
                    }
                }
            }
        }
    }

    fn root_master(&self, mut id: DomainId) -> DomainId {
        let limit = self.domains.len();
        let mut steps = 0;
        while let Some(m) = self.domains[id.0 as usize].master {
            if steps >= limit {
                break;
            }
            id = m;
            steps += 1;
        }
        id
    }

    fn creates_master_cycle(&self, child_name: &str, mut master: DomainId) -> bool {
        if self.domain_name(master) == child_name {
            return true;
        }
        let limit = self.domains.len();
        let mut steps = 0;
        while let Some(next) = self.domains[master.0 as usize].master {
            if self.domain_name(next) == child_name || steps >= limit {
                return true;
            }
            master = next;
            steps += 1;
        }
        false
    }

    fn set_relation(&mut self, a: DomainId, b: DomainId, rel: ClockRelation) {
        if a == b {
            return;
        }
        let key = if a < b { (a, b) } else { (b, a) };
        self.relations.insert(key, rel);
    }

    fn ensure_domain(
        &mut self,
        name: &str,
        edge: ClockEdge,
        period_ns: Option<f64>,
        master: Option<DomainId>,
        source_label: Option<String>,
    ) -> DomainId {
        if let Some(&existing) = self.domain_by_name.get(name) {
            let info = &mut self.domains[existing.0 as usize];
            if info.period_ns.is_none() {
                info.period_ns = period_ns;
            }
            if info.master.is_none() {
                info.master = master;
            }
            if let Some(lbl) = source_label {
                if !info.source_labels.contains(&lbl) {
                    info.source_labels.push(lbl);
                }
            }
            return existing;
        }
        let id = DomainId(self.domains.len() as u16);
        let mut source_labels = Vec::new();
        if let Some(lbl) = source_label {
            source_labels.push(lbl);
        }
        self.domains.push(ClockDomainInfo {
            id,
            name: name.to_string(),
            edge,
            period_ns,
            master,
            source_labels,
        });
        self.domain_by_name.insert(name.to_string(), id);
        id
    }

    fn apply_config(&mut self, nl: &Netlist, cfg: &CdcConfig, profile: RunProfile) {
        let cfg_sev = match profile {
            RunProfile::Benchmark => Severity::Error,
            RunProfile::Engineer => Severity::Warning,
        };
        // Clocks: every declared domain in `cdc_config.json` is treated as mutually asynchronous
        // unless overridden by SDC.
        let mut cfg_domains = Vec::new();
        for clk in &cfg.clocks {
            let Some(port) = nl.port_by_name(&clk.port) else {
                self.warnings.push(Finding::setup(
                    Severity::Error,
                    "SETUP-002",
                    &clk.port,
                    format!(
                        "declared clock port `{}` not found in top module `{}`",
                        clk.port, nl.top_module
                    ),
                    None,
                ));
                continue;
            };
            if port.bits.len() != clk.width {
                self.warnings.push(Finding::setup(
                    cfg_sev,
                    "SETUP-002",
                    &clk.port,
                    format!(
                        "clock port `{}` width mismatch: config declares {}, RTL has {}",
                        clk.port,
                        clk.width,
                        port.bits.len()
                    ),
                    None,
                ));
            }
            let count = port.bits.len().min(clk.width);
            for bit_idx in 0..count {
                let dom_name = clk
                    .domain_for_bit(bit_idx)
                    .unwrap_or_else(|_| format!("{}{}", clk.domain_prefix, bit_idx));
                let bit = port.bits[bit_idx];
                let lbl = port.display_bit(bit_idx);
                let dom_id = self.ensure_domain(&dom_name, clk.edge, None, None, Some(lbl));
                cfg_domains.push(dom_id);
                self.clock_port_bits.insert(bit);
                let entry = self.bit_to_clock_domains.entry(bit).or_default();
                if !entry.contains(&dom_id) {
                    entry.push(dom_id);
                }
            }
        }

        // In declarative `multi_clock_cdc` configs, distinct declared domains are asynchronous.
        for i in 0..cfg_domains.len() {
            for j in (i + 1)..cfg_domains.len() {
                self.set_relation(cfg_domains[i], cfg_domains[j], ClockRelation::Asynchronous);
            }
        }

        // Resets
        for rst in &cfg.resets {
            let Some(port) = nl.port_by_name(&rst.port) else {
                self.warnings.push(Finding::setup(
                    cfg_sev,
                    "SETUP-002",
                    &rst.port,
                    format!(
                        "declared reset port `{}` not found in top module `{}`",
                        rst.port, nl.top_module
                    ),
                    None,
                ));
                continue;
            };
            if port.bits.len() != rst.width {
                self.warnings.push(Finding::setup(
                    cfg_sev,
                    "SETUP-002",
                    &rst.port,
                    format!(
                        "reset port `{}` width mismatch: config declares {}, RTL has {}",
                        rst.port,
                        rst.width,
                        port.bits.len()
                    ),
                    None,
                ));
            }
            let count = port.bits.len().min(rst.width);
            for bit_idx in 0..count {
                let bit = port.bits[bit_idx];
                self.reset_port_bits.insert(bit);
                let name = port.display_bit(bit_idx);
                let expected_dom = match rst.domain_for_bit(bit_idx) {
                    None => None,
                    Some(dn) => match self.domain_by_name.get(&dn).copied() {
                        Some(did) => Some(did),
                        None => {
                            self.warnings.push(Finding::setup(
                                cfg_sev,
                                "SETUP-002",
                                &name,
                                format!("reset `{name}` references unknown clock domain `{dn}`"),
                                None,
                            ));
                            None
                        }
                    },
                };
                self.declared_resets.insert(
                    bit,
                    DeclaredReset {
                        name,
                        port_name: port.name.clone(),
                        bit_pos: bit_idx,
                        active_low: rst.active_low,
                        expected_domain: expected_dom,
                        sync_release: rst.sync_release,
                    },
                );
            }
        }

        // Per-bit port domain rules
        for port in &nl.ports {
            let width = port.bits.len();
            for (bit_pos, &bit) in port.bits.iter().enumerate() {
                if self.clock_port_bits.contains(&bit) || self.reset_port_bits.contains(&bit) {
                    continue;
                }
                if let Some(dom_name) = cfg.port_domain(&port.name, bit_pos, width) {
                    if let Some(&dom_id) = self.domain_by_name.get(&dom_name) {
                        match port.direction {
                            PortDir::Input | PortDir::Inout => {
                                self.input_port_bit_domain.insert(bit, dom_id);
                                self.input_port_bit_edge
                                    .insert(bit, self.domains[dom_id.0 as usize].edge);
                            }
                            PortDir::Output => {
                                self.output_port_bit_domain.insert(bit, dom_id);
                            }
                        }
                    }
                }
            }
        }

        // Declared quasi-static input ports (stable during active operation per ENV contract).
        for qport_name in &cfg.quasi_static_ports {
            let Some(port) = nl.port_by_name(qport_name) else {
                self.warnings.push(Finding::setup(
                    cfg_sev,
                    "SETUP-002",
                    qport_name,
                    format!(
                        "declared quasi-static port `{qport_name}` not found in top module `{}`",
                        nl.top_module
                    ),
                    None,
                ));
                continue;
            };
            if port.direction != PortDir::Input {
                continue;
            }
            for &bit in &port.bits {
                if !self.clock_port_bits.contains(&bit) && !self.reset_port_bits.contains(&bit) {
                    self.quasi_static_port_bits.insert(bit);
                }
            }
        }
    }

    fn apply_sdc(&mut self, nl: &Netlist, sdc: &SdcConstraints, profile: RunProfile) {
        let sdc_sev = match profile {
            RunProfile::Benchmark => Severity::Error,
            RunProfile::Engineer => Severity::Warning,
        };
        for w in &sdc.warnings {
            self.warnings.push(Finding::setup(
                sdc_sev,
                "SETUP-002",
                "<sdc>",
                w.clone(),
                None,
            ));
        }

        for clk in &sdc.clocks {
            let bits = clk
                .targets
                .as_ref()
                .map(|t| resolve_port_target(nl, t, None, &self.clock_port_bits))
                .unwrap_or_default();

            let label = bits.first().map(|&(b, _)| nl.bit_label(b));
            let dom_id =
                self.ensure_domain(&clk.name, ClockEdge::Posedge, clk.period_ns, None, label);

            if clk.targets.is_some() && bits.is_empty() {
                self.warnings.push(Finding::setup(
                    sdc_sev,
                    "SETUP-002",
                    &clk.name,
                    format!(
                        "SDC line {}: create_clock target matched no ports in `{}`",
                        clk.line, nl.top_module
                    ),
                    None,
                ));
            }

            for (bit, _) in bits {
                self.clock_port_bits.insert(bit);
                let entry = self.bit_to_clock_domains.entry(bit).or_default();
                if clk.add {
                    if !entry.contains(&dom_id) {
                        entry.push(dom_id);
                    }
                } else {
                    if !entry.is_empty() && entry.as_slice() != [dom_id] {
                        self.warnings.push(Finding::setup(
                            sdc_sev,
                            "SETUP-002",
                            nl.bit_label(bit),
                            format!(
                                "SDC line {}: create_clock `{}` replaces previous clock on `{}` without -add",
                                clk.line,
                                clk.name,
                                nl.bit_label(bit)
                            ),
                            None,
                        ));
                    }
                    entry.clear();
                    entry.push(dom_id);
                }
            }
        }

        for ca in &sdc.case_analyses {
            let val = match ca.value {
                CaseValue::Zero => false,
                CaseValue::One => true,
            };
            let bits = resolve_port_target(nl, &ca.targets, Some(PortDir::Input), &BTreeSet::new());
            for (bit, _) in bits {
                self.case_analysis.insert(bit, val);
            }
        }
        if profile != RunProfile::Benchmark {
            self.apply_scan_mode_defaults(nl);
        }

        for gclk in &sdc.generated_clocks {
            let master_id = match gclk.master_clock.as_deref() {
                Some(m) => match self.domain_by_name.get(m).copied() {
                    Some(id) => Some(id),
                    None => {
                        self.warnings.push(Finding::setup(
                            sdc_sev,
                            "SETUP-002",
                            &gclk.name,
                            format!(
                                "SDC line {}: create_generated_clock `{}` references unknown -master_clock `{m}`",
                                gclk.line, gclk.name
                            ),
                            None,
                        ));
                        None
                    }
                },
                None => match gclk.source.as_ref() {
                    Some(src_expr) => {
                        let cands = self.resolve_source_clock_domains(nl, src_expr);
                        match cands.as_slice() {
                            [only] => Some(*only),
                            [] => {
                                self.warnings.push(Finding::setup(
                                    sdc_sev,
                                    "SETUP-002",
                                    &gclk.name,
                                    format!(
                                        "SDC line {}: create_generated_clock `{}` -source did not resolve to any declared clock",
                                        gclk.line, gclk.name
                                    ),
                                    None,
                                ));
                                None
                            }
                            many => {
                                let names: Vec<&str> =
                                    many.iter().map(|&d| self.domain_name(d)).collect();
                                self.warnings.push(Finding::setup(
                                    sdc_sev,
                                    "SETUP-002",
                                    &gclk.name,
                                    format!(
                                        "SDC line {}: create_generated_clock `{}` -source resolves to multiple clocks ({}); specify -master_clock",
                                        gclk.line,
                                        gclk.name,
                                        names.join(", ")
                                    ),
                                    None,
                                ));
                                None
                            }
                        }
                    }
                    None => {
                        self.warnings.push(Finding::setup(
                            sdc_sev,
                            "SETUP-002",
                            &gclk.name,
                            format!(
                                "SDC line {}: create_generated_clock `{}` missing -source and -master_clock",
                                gclk.line, gclk.name
                            ),
                            None,
                        ));
                        None
                    }
                },
            };

            let master_id = match master_id {
                Some(mid) if self.creates_master_cycle(&gclk.name, mid) => {
                    let master_name = self.domain_name(mid).to_string();
                    self.warnings.push(Finding::setup(
                        sdc_sev,
                        "SETUP-002",
                        &gclk.name,
                        format!(
                            "SDC line {}: create_generated_clock `{}` forms a master-clock cycle via `{master_name}`",
                            gclk.line, gclk.name
                        ),
                        None,
                    ));
                    None
                }
                other => other,
            };

            let period_ns = if gclk.invalid_ratio {
                None
            } else {
                master_id
                    .and_then(|mid| self.domains[mid.0 as usize].period_ns)
                    .map(|mp| {
                        let mut p = mp;
                        if let Some(div) = gclk.divide_by {
                            p *= div;
                        }
                        if let Some(mul) = gclk.multiply_by {
                            p /= mul;
                        }
                        p
                    })
            };

            let (port_bits, target_bits) = match gclk.targets.as_ref() {
                Some(tgt) => {
                    let pbits: BTreeSet<BitId> =
                        resolve_port_target(nl, tgt, None, &self.clock_port_bits)
                            .into_iter()
                            .map(|(b, _)| b)
                            .collect();
                    let tbits = resolve_clock_source_bits(nl, tgt, &self.clock_port_bits);
                    (pbits, tbits)
                }
                None => (BTreeSet::new(), Vec::new()),
            };
            if target_bits.is_empty() {
                self.warnings.push(Finding::setup(
                    sdc_sev,
                    "SETUP-002",
                    &gclk.name,
                    format!(
                        "SDC line {}: create_generated_clock `{}` target matched no objects in `{}`",
                        gclk.line, gclk.name, nl.top_module
                    ),
                    None,
                ));
                continue;
            }

            let dom_id =
                self.ensure_domain(&gclk.name, ClockEdge::Posedge, period_ns, master_id, None);

            for bit in target_bits {
                if self.bit_has_ancestor_of(bit, dom_id) {
                    continue;
                }
                if port_bits.contains(&bit) {
                    self.clock_port_bits.insert(bit);
                }
                let entry = self.bit_to_clock_domains.entry(bit).or_default();
                if !entry.contains(&dom_id) {
                    entry.push(dom_id);
                }
            }
        }

        for cg in &sdc.clock_groups {
            if cg.groups.len() < 2 {
                self.warnings.push(Finding::setup(
                    sdc_sev,
                    "SETUP-002",
                    "<sdc>",
                    format!(
                        "SDC line {}: set_clock_groups requires at least two -group clauses",
                        cg.line
                    ),
                    None,
                ));
            }
            let rel = match cg.kind {
                ClockGroupKind::Asynchronous => ClockRelation::Asynchronous,
                ClockGroupKind::LogicallyExclusive | ClockGroupKind::PhysicallyExclusive => {
                    ClockRelation::Exclusive
                }
            };
            let mut resolved_groups: Vec<Vec<DomainId>> = Vec::with_capacity(cg.groups.len());
            for (idx, g) in cg.groups.iter().enumerate() {
                let ctx = format!("set_clock_groups -group #{}", idx + 1);
                resolved_groups.push(self.resolve_clock_expr_checked(g, cg.line, &ctx, sdc_sev));
            }
            for i in 0..resolved_groups.len() {
                for j in (i + 1)..resolved_groups.len() {
                    for &a in &resolved_groups[i] {
                        for &b in &resolved_groups[j] {
                            self.set_relation(a, b, rel);
                        }
                    }
                }
            }
        }

        // Clock-to-clock `set_false_path` and `set_max_delay -datapath_only` mark pairs asynchronous.
        for fp in &sdc.false_paths {
            if fp.from.is_none() && fp.to.is_none() && fp.through.is_empty() {
                self.warnings.push(Finding::setup(
                    sdc_sev,
                    "SETUP-002",
                    "<sdc>",
                    format!(
                        "SDC line {}: set_false_path specifies no -from, -to, or -through endpoints",
                        fp.line
                    ),
                    None,
                ));
                continue;
            }
            if let (Some(from_e), Some(to_e)) = (&fp.from, &fp.to) {
                if is_clock_only_expr(from_e) && is_clock_only_expr(to_e) {
                    let from_d = self.resolve_clock_expr_checked(
                        from_e,
                        fp.line,
                        "set_false_path -from",
                        sdc_sev,
                    );
                    let to_d = self.resolve_clock_expr_checked(
                        to_e,
                        fp.line,
                        "set_false_path -to",
                        sdc_sev,
                    );
                    if fp.through.is_empty() {
                        for &a in &from_d {
                            for &b in &to_d {
                                self.set_relation(a, b, ClockRelation::Asynchronous);
                            }
                        }
                    }
                    continue;
                }
            }
            if let Some(from_e) = &fp.from {
                if is_clock_only_expr(from_e) {
                    let _ = self.resolve_clock_expr_checked(
                        from_e,
                        fp.line,
                        "set_false_path -from",
                        sdc_sev,
                    );
                }
            }
            if let Some(to_e) = &fp.to {
                if is_clock_only_expr(to_e) {
                    let _ = self.resolve_clock_expr_checked(
                        to_e,
                        fp.line,
                        "set_false_path -to",
                        sdc_sev,
                    );
                }
            }
        }
        for md in &sdc.max_delays {
            if !md.datapath_only {
                continue;
            }
            let (Some(from_e), Some(to_e)) = (&md.from, &md.to) else {
                self.warnings.push(Finding::setup(
                    sdc_sev,
                    "SETUP-002",
                    "<sdc>",
                    format!(
                        "SDC line {}: set_max_delay -datapath_only requires both -from and -to endpoints",
                        md.line
                    ),
                    None,
                ));
                continue;
            };
            if is_clock_only_expr(from_e) && is_clock_only_expr(to_e) {
                let from_d = self.resolve_clock_expr_checked(
                    from_e,
                    md.line,
                    "set_max_delay -from",
                    sdc_sev,
                );
                let to_d =
                    self.resolve_clock_expr_checked(to_e, md.line, "set_max_delay -to", sdc_sev);
                for &a in &from_d {
                    for &b in &to_d {
                        self.set_relation(a, b, ClockRelation::Asynchronous);
                    }
                }
            } else {
                if is_clock_only_expr(from_e) {
                    let _ = self.resolve_clock_expr_checked(
                        from_e,
                        md.line,
                        "set_max_delay -from",
                        sdc_sev,
                    );
                }
                if is_clock_only_expr(to_e) {
                    let _ = self.resolve_clock_expr_checked(
                        to_e,
                        md.line,
                        "set_max_delay -to",
                        sdc_sev,
                    );
                }
            }
        }

        let mut conflicting_in: HashMap<BitId, DomainId> = HashMap::new();
        let mut conflicting_out: HashMap<BitId, DomainId> = HashMap::new();
        for iod in &sdc.io_delays {
            let Some(&dom_id) = self.domain_by_name.get(&iod.clock) else {
                self.warnings.push(Finding::setup(
                    sdc_sev,
                    "SETUP-002",
                    &iod.clock,
                    format!(
                        "SDC line {}: set_{}_delay references unknown clock `{}`",
                        iod.line,
                        if iod.is_input { "input" } else { "output" },
                        iod.clock
                    ),
                    None,
                ));
                continue;
            };
            let dir_filter = Some(if iod.is_input {
                PortDir::Input
            } else {
                PortDir::Output
            });
            let bits = resolve_port_target(nl, &iod.targets, dir_filter, &self.clock_port_bits);
            for (bit, _) in bits {
                if self.clock_port_bits.contains(&bit) {
                    continue;
                }
                let (map, conflicts, kind) = if iod.is_input {
                    (
                        &mut self.input_port_bit_domain,
                        &mut conflicting_in,
                        "input",
                    )
                } else {
                    (
                        &mut self.output_port_bit_domain,
                        &mut conflicting_out,
                        "output",
                    )
                };
                if let Some(&first_dom) = conflicts.get(&bit) {
                    if first_dom != dom_id {
                        let first_name = self.domains[first_dom.0 as usize].name.clone();
                        let cur_name = self.domains[dom_id.0 as usize].name.clone();
                        let label = nl.bit_label(bit);
                        let flag = if iod.add_delay { " -add_delay" } else { "" };
                        self.warnings.push(Finding::setup(
                            sdc_sev,
                            "SETUP-002",
                            label.clone(),
                            format!(
                                "SDC line {}: set_{kind}_delay{flag} binds `{label}` to multiple clocks (`{first_name}` and `{cur_name}`), which is not supported",
                                iod.line
                            ),
                            None,
                        ));
                    }
                    continue;
                }
                if let Some(&prev_dom) = map.get(&bit) {
                    if prev_dom != dom_id {
                        map.remove(&bit);
                        if iod.is_input {
                            self.input_port_bit_edge.remove(&bit);
                        }
                        conflicts.insert(bit, prev_dom);
                        let prev_name = self.domains[prev_dom.0 as usize].name.clone();
                        let cur_name = self.domains[dom_id.0 as usize].name.clone();
                        let label = nl.bit_label(bit);
                        let flag = if iod.add_delay { " -add_delay" } else { "" };
                        self.warnings.push(Finding::setup(
                            sdc_sev,
                            "SETUP-002",
                            label.clone(),
                            format!(
                                "SDC line {}: set_{kind}_delay{flag} binds `{label}` to multiple clocks (`{prev_name}` and `{cur_name}`), which is not supported",
                                iod.line
                            ),
                            None,
                        ));
                    }
                } else {
                    map.insert(bit, dom_id);
                    if iod.is_input {
                        let edge = if iod.clock_fall {
                            ClockEdge::Negedge
                        } else {
                            self.domains[dom_id.0 as usize].edge
                        };
                        self.input_port_bit_edge.insert(bit, edge);
                    }
                }
            }
        }
    }

    fn resolve_source_clock_domains(&self, nl: &Netlist, expr: &TargetExpr) -> Vec<DomainId> {
        let mut out = Vec::new();
        for bit in resolve_clock_source_bits(nl, expr, &self.clock_port_bits) {
            if let crate::setup::clock_tree::ClockAssignStatus::Assigned { domains, .. } =
                crate::setup::clock_tree::trace_clock_bit(
                    nl,
                    self,
                    bit,
                    ClockEdge::Posedge,
                    16,
                    &mut BTreeSet::new(),
                )
            {
                for d in domains {
                    if !out.contains(&d) {
                        out.push(d);
                    }
                }
            }
        }
        out
    }

    fn resolve_clock_expr_checked(
        &mut self,
        expr: &TargetExpr,
        line: usize,
        ctx: &str,
        sev: Severity,
    ) -> Vec<DomainId> {
        let mut unmatched = Vec::new();
        let doms = self.resolve_clock_expr(expr, &mut unmatched);
        for pat in &unmatched {
            self.warnings.push(Finding::setup(
                sev,
                "SETUP-002",
                pat,
                format!("SDC line {line}: {ctx} clock `{pat}` matched no declared clocks"),
                None,
            ));
        }
        if doms.is_empty() && unmatched.is_empty() {
            self.warnings.push(Finding::setup(
                sev,
                "SETUP-002",
                "<sdc>",
                format!("SDC line {line}: {ctx} matched no declared clocks"),
                None,
            ));
        }
        doms
    }

    fn resolve_clock_expr(&self, expr: &TargetExpr, unmatched: &mut Vec<String>) -> Vec<DomainId> {
        match expr {
            TargetExpr::AllClocks => self.domains.iter().map(|d| d.id).collect(),
            TargetExpr::Clocks(pats) | TargetExpr::Raw(pats) => {
                let mut out = Vec::new();
                for pat in pats {
                    let mut hit = false;
                    if let Ok(g) = Glob::new(pat) {
                        let matcher = g.compile_matcher();
                        for d in &self.domains {
                            if matcher.is_match(&d.name) {
                                hit = true;
                                if !out.contains(&d.id) {
                                    out.push(d.id);
                                }
                            }
                        }
                    } else if let Some(&id) = self.domain_by_name.get(pat) {
                        hit = true;
                        if !out.contains(&id) {
                            out.push(id);
                        }
                    }
                    if !hit {
                        unmatched.push(pat.clone());
                    }
                }
                out
            }
            TargetExpr::AddCollection(a, b) => {
                let mut out = self.resolve_clock_expr(a, unmatched);
                for id in self.resolve_clock_expr(b, unmatched) {
                    if !out.contains(&id) {
                        out.push(id);
                    }
                }
                out
            }
            TargetExpr::RemoveCollection(a, b) => {
                let rem: BTreeSet<DomainId> =
                    self.resolve_clock_expr(b, unmatched).into_iter().collect();
                self.resolve_clock_expr(a, unmatched)
                    .into_iter()
                    .filter(|id| !rem.contains(id))
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    pub fn relation_matrix_json(&self) -> BTreeMap<String, BTreeMap<String, ClockRelation>> {
        let mut out = BTreeMap::new();
        for a in &self.domains {
            let mut row = BTreeMap::new();
            for b in &self.domains {
                row.insert(b.name.clone(), self.relation(a.id, b.id));
            }
            out.insert(a.name.clone(), row);
        }
        out
    }
}

fn is_clock_only_expr(expr: &TargetExpr) -> bool {
    match expr {
        TargetExpr::Clocks(_) | TargetExpr::AllClocks => true,
        TargetExpr::AddCollection(a, b) | TargetExpr::RemoveCollection(a, b) => {
            is_clock_only_expr(a) && is_clock_only_expr(b)
        }
        _ => false,
    }
}

fn extract_raw_patterns(expr: &TargetExpr) -> Vec<String> {
    match expr {
        TargetExpr::Pins(v)
        | TargetExpr::Cells(v)
        | TargetExpr::Nets(v)
        | TargetExpr::Ports(v)
        | TargetExpr::Raw(v) => v.clone(),
        _ => Vec::new(),
    }
}

fn resolve_named_net_bit(nl: &Netlist, name: &str) -> Option<BitId> {
    let find_exact = |cand: &str| -> Option<BitId> {
        let (base, sel) = split_bit_selector(cand);
        let norm = base.replace('/', ".");
        if matches!(sel, BitSelector::All) {
            for (idx, opt_name) in nl.bit_names.iter().enumerate() {
                if let Some(n) = opt_name {
                    if n == cand || n == &norm || n.replace('/', ".") == norm {
                        return Some(BitId(idx as u32));
                    }
                }
            }
        }
        for ((n, bits), &(off, upto)) in nl.netnames.iter().zip(&nl.netname_ranges) {
            if n == base || n == &norm || n.replace('/', ".") == norm {
                let bit = match sel {
                    BitSelector::All if bits.len() == 1 => Some(bits[0]),
                    BitSelector::Single(i) => {
                        crate::ir::netlist::hdl_index_to_lane(off, upto, bits.len(), i)
                            .and_then(|lane| bits.get(lane).copied())
                    }
                    _ => None,
                };
                if let Some(b) = bit.filter(|b| !b.is_const()) {
                    return Some(b);
                }
            }
        }
        None
    };

    if let Some(b) = find_exact(name) {
        return Some(b);
    }
    if let Some((inst, leaf)) = name.rsplit_once('/') {
        if leaf.eq_ignore_ascii_case("q") {
            if let Some(b) = find_exact(inst) {
                return Some(b);
            }
            if let Some(stripped) = inst.strip_suffix("_reg") {
                if let Some(b) = find_exact(stripped) {
                    return Some(b);
                }
            }
        }
    }
    None
}

fn resolve_clock_source_bits(
    nl: &Netlist,
    expr: &TargetExpr,
    clock_bits: &BTreeSet<BitId>,
) -> Vec<BitId> {
    let mut out = Vec::new();
    let mut push = |b: BitId| {
        if !b.is_const() && !out.contains(&b) {
            out.push(b);
        }
    };
    match expr {
        TargetExpr::AddCollection(a, b) => {
            for bit in resolve_clock_source_bits(nl, a, clock_bits) {
                push(bit);
            }
            for bit in resolve_clock_source_bits(nl, b, clock_bits) {
                push(bit);
            }
            return out;
        }
        TargetExpr::RemoveCollection(a, b) => {
            let rem: BTreeSet<BitId> = resolve_clock_source_bits(nl, b, clock_bits)
                .into_iter()
                .collect();
            return resolve_clock_source_bits(nl, a, clock_bits)
                .into_iter()
                .filter(|bit| !rem.contains(bit))
                .collect();
        }
        _ => {}
    }

    for (bit, _) in resolve_port_target(nl, expr, None, clock_bits) {
        push(bit);
    }
    for pat in extract_raw_patterns(expr) {
        if let Some(bit) = resolve_named_net_bit(nl, &pat) {
            push(bit);
            continue;
        }
        let Some((inst, pin)) = pat.rsplit_once('/') else {
            continue;
        };
        let inst_norm = inst.replace('/', ".");
        let inst_base = inst_norm.strip_suffix("_reg").unwrap_or(&inst_norm);
        for cell in &nl.cells {
            let cname = cell.name.trim_start_matches('\\').replace('/', ".");
            let q_matches = cell.ff_info.as_ref().is_some_and(|ff| {
                ff.q_bits.iter().any(|&qb| {
                    nl.bit_names
                        .get(qb.0 as usize)
                        .and_then(|o| o.as_deref())
                        .is_some_and(|qn| {
                            let qn = qn.replace('/', ".");
                            qn == inst_norm || qn == inst_base
                        })
                })
            });
            if cname != inst_norm && cname != inst_base && !q_matches {
                continue;
            }
            for (pname, pbits) in cell.inputs.iter().chain(cell.outputs.iter()) {
                if pname.eq_ignore_ascii_case(pin) {
                    for &b in pbits {
                        push(b);
                    }
                }
            }
            if let Some(ref ff) = cell.ff_info {
                if matches!(pin.to_ascii_uppercase().as_str(), "C" | "CK" | "CP" | "CLK") {
                    if let Some(cb) = ff.clk_bit {
                        push(cb);
                    }
                } else if pin.eq_ignore_ascii_case("Q") {
                    for &qb in &ff.q_bits {
                        push(qb);
                    }
                }
            }
        }
    }
    out
}

/// Resolve an SDC port collection expression into `(BitId, port_name)` pairs.
fn resolve_port_target(
    nl: &Netlist,
    expr: &TargetExpr,
    dir_filter: Option<PortDir>,
    clock_bits: &BTreeSet<BitId>,
) -> Vec<(BitId, String)> {
    match expr {
        TargetExpr::AllInputs => {
            let mut out = Vec::new();
            for port in &nl.ports {
                if matches!(port.direction, PortDir::Input | PortDir::Inout) {
                    for &bit in &port.bits {
                        if !clock_bits.contains(&bit) {
                            out.push((bit, port.name.clone()));
                        }
                    }
                }
            }
            out
        }
        TargetExpr::AllOutputs => {
            let mut out = Vec::new();
            for port in &nl.ports {
                if port.direction == PortDir::Output {
                    for &bit in &port.bits {
                        out.push((bit, port.name.clone()));
                    }
                }
            }
            out
        }
        TargetExpr::Ports(pats) | TargetExpr::Raw(pats) => {
            let mut out = Vec::new();
            let mut seen = BTreeSet::new();
            for pat in pats {
                for (bit, name) in match_port_pattern(nl, pat, dir_filter) {
                    if seen.insert(bit) {
                        out.push((bit, name));
                    }
                }
            }
            out
        }
        TargetExpr::AddCollection(a, b) => {
            let mut out = resolve_port_target(nl, a, dir_filter, clock_bits);
            let mut seen: BTreeSet<BitId> = out.iter().map(|(b, _)| *b).collect();
            for pair in resolve_port_target(nl, b, dir_filter, clock_bits) {
                if seen.insert(pair.0) {
                    out.push(pair);
                }
            }
            out
        }
        TargetExpr::RemoveCollection(a, b) => {
            let rem: BTreeSet<BitId> = resolve_port_target(nl, b, None, &BTreeSet::new())
                .into_iter()
                .map(|(b, _)| b)
                .collect();
            resolve_port_target(nl, a, dir_filter, clock_bits)
                .into_iter()
                .filter(|(b, _)| !rem.contains(b))
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Match a single port pattern supporting exact name, globs (`d*`), single index (`clk[0]`),
/// slice (`d[7:4]` or `d[4:7]`), and wildcard index (`d[*]`).
pub(crate) fn match_port_pattern(
    nl: &Netlist,
    pattern: &str,
    dir_filter: Option<PortDir>,
) -> Vec<(BitId, String)> {
    let mut out = Vec::new();
    let (base_pat, bit_sel) = split_bit_selector(pattern);
    let matcher = Glob::new(base_pat).ok().map(|g| g.compile_matcher());

    for port in &nl.ports {
        if let Some(req_dir) = dir_filter {
            let dir_ok = match req_dir {
                PortDir::Input => matches!(port.direction, PortDir::Input | PortDir::Inout),
                other => port.direction == other,
            };
            if !dir_ok {
                continue;
            }
        }
        let matched = matcher
            .as_ref()
            .map(|m| m.is_match(&port.name))
            .unwrap_or_else(|| port.name == base_pat);
        if !matched {
            continue;
        }
        for bit in select_hdl_bits(&port.bits, port.offset, port.upto, &bit_sel) {
            out.push((bit, port.name.clone()));
        }
    }
    out
}

pub(crate) enum BitSelector {
    All,
    Single(isize),
    Range(isize, isize),
}

pub(crate) fn select_hdl_bits(
    bits: &[BitId],
    offset: isize,
    upto: bool,
    sel: &BitSelector,
) -> Vec<BitId> {
    match *sel {
        BitSelector::All => bits.to_vec(),
        BitSelector::Single(idx) => {
            crate::ir::netlist::hdl_index_to_lane(offset, upto, bits.len(), idx)
                .and_then(|lane| bits.get(lane).copied())
                .into_iter()
                .collect()
        }
        BitSelector::Range(a, b) => {
            if bits.is_empty() {
                return Vec::new();
            }
            let min_hdl = offset;
            let max_hdl = offset + (bits.len() as isize) - 1;
            let lo = a.min(b).max(min_hdl);
            let hi = a.max(b).min(max_hdl);
            if lo > hi {
                return Vec::new();
            }
            (lo..=hi)
                .filter_map(|idx| {
                    crate::ir::netlist::hdl_index_to_lane(offset, upto, bits.len(), idx)
                        .and_then(|lane| bits.get(lane).copied())
                })
                .collect()
        }
    }
}

pub(crate) fn split_bit_selector(pat: &str) -> (&str, BitSelector) {
    if let Some(open) = pat.rfind('[') {
        if pat.ends_with(']') {
            let inside = &pat[open + 1..pat.len() - 1];
            let base = &pat[..open];
            if inside == "*" {
                return (base, BitSelector::All);
            }
            if let Some((a, b)) = inside.split_once(':') {
                if let (Ok(x), Ok(y)) = (a.trim().parse::<isize>(), b.trim().parse::<isize>()) {
                    return (base, BitSelector::Range(x, y));
                }
            } else if let Ok(idx) = inside.trim().parse::<isize>() {
                return (base, BitSelector::Single(idx));
            }
        }
    }
    (pat, BitSelector::All)
}
