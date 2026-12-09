//! Data-oriented bit-level netlist IR loaded from Yosys JSON (`write_json`).

use crate::model::ClockEdge;
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use thiserror::Error;

/// Compact bit identifier.
///
/// Reserved constants:
/// - `0`: logic `0`
/// - `1`: logic `1`
/// - `2`: logic `x`
/// - `3`: logic `z`
/// - `>= 4`: signal bit in the netlist
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BitId(pub u32);

impl BitId {
    pub const CONST_0: BitId = BitId(0);
    pub const CONST_1: BitId = BitId(1);
    pub const CONST_X: BitId = BitId(2);
    pub const CONST_Z: BitId = BitId(3);

    #[inline]
    pub fn is_const(self) -> bool {
        self.0 < 4
    }

    #[inline]
    pub fn const_bool(self) -> Option<bool> {
        match self.0 {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CellId(pub u32);

impl CellId {
    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PortDir {
    Input,
    Output,
    Inout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CellKind {
    // Edge-triggered flip-flops
    Dff,
    Dffe,
    Adff,
    Adffe,
    Aldff,
    Aldffe,
    Sdff,
    Sdffe,
    Sdffce,
    Dffsr,
    Dffsre,
    GateDff,

    // Level-sensitive latches
    Dlatch,
    Adlatch,
    Dlatchsr,
    GateDlatch,

    // Memories
    MemV2,
    MemRdV2,
    MemWrV2,
    MemInit,

    // Key combinational cells relevant to clock/reset/sync analysis
    Buf,
    Not,
    And,
    Or,
    Xor,
    Mux,
    Pmux,
    Bmux,
    Bwmux,
    Demux,
    OtherComb,

    // Non-builtin module instance (primitive / blackbox / greybox)
    Blackbox,
}

impl CellKind {
    pub fn is_flop(self) -> bool {
        matches!(
            self,
            CellKind::Dff
                | CellKind::Dffe
                | CellKind::Adff
                | CellKind::Adffe
                | CellKind::Aldff
                | CellKind::Aldffe
                | CellKind::Sdff
                | CellKind::Sdffe
                | CellKind::Sdffce
                | CellKind::Dffsr
                | CellKind::Dffsre
                | CellKind::GateDff
        )
    }

    pub fn is_latch(self) -> bool {
        matches!(
            self,
            CellKind::Dlatch | CellKind::Adlatch | CellKind::Dlatchsr | CellKind::GateDlatch
        )
    }

    pub fn is_memory(self) -> bool {
        matches!(
            self,
            CellKind::MemV2 | CellKind::MemRdV2 | CellKind::MemWrV2 | CellKind::MemInit
        )
    }

    pub fn is_sequential(self) -> bool {
        self.is_flop() || self.is_latch() || self.is_memory()
    }

    pub fn is_combinational(self) -> bool {
        matches!(
            self,
            CellKind::Buf
                | CellKind::Not
                | CellKind::And
                | CellKind::Or
                | CellKind::Xor
                | CellKind::Mux
                | CellKind::Pmux
                | CellKind::Bmux
                | CellKind::Bwmux
                | CellKind::Demux
                | CellKind::OtherComb
        )
    }
}

#[derive(Debug, Clone)]
pub struct FfInfo {
    pub clk_bit: Option<BitId>,
    pub clk_edge: ClockEdge,
    pub d_bits: Vec<BitId>,
    pub q_bits: Vec<BitId>,
    pub en_bit: Option<BitId>,
    pub en_active_high: bool,
    /// Async reset (`$adff`/`$adffe` `ARST`) or async load (`$aldff`/`$aldffe` `ALOAD`)
    pub async_rst_bit: Option<BitId>,
    pub async_rst_active_high: bool,
    pub is_aload: bool,
    /// For `$aldff`/`$aldffe`, the `AD` load-value bits (non-constant `AD` indicates an async data load).
    pub aload_data_bits: Vec<BitId>,
    /// For `$sdff*`, synchronous reset pin
    pub sync_rst_bit: Option<BitId>,
    pub sync_rst_active_high: bool,
    /// Per-bit value loaded while the async reset/load is asserted (`None` = data-dependent).
    pub arst_values: Vec<Option<bool>>,
    /// For `$dffsr*`, async set/clr pins
    pub set_bits: Vec<BitId>,
    pub clr_bits: Vec<BitId>,
    pub set_active_high: bool,
    pub clr_active_high: bool,
}

#[derive(Debug, Clone)]
pub struct LatchInfo {
    pub en_bit: Option<BitId>,
    pub en_active_high: bool,
    pub d_bits: Vec<BitId>,
    pub q_bits: Vec<BitId>,
    pub arst_bit: Option<BitId>,
}

#[derive(Debug, Clone)]
pub struct MemPortClock {
    pub is_write: bool,
    pub port_index: usize,
    pub clk_bit: Option<BitId>,
    pub clk_edge: ClockEdge,
    pub clocked: bool,
}

#[derive(Debug, Clone)]
pub struct MemInfo {
    pub memid: String,
    pub port_clocks: Vec<MemPortClock>,
}

pub fn hdl_index_to_lane(offset: isize, upto: bool, width: usize, hdl_idx: isize) -> Option<usize> {
    let rel = hdl_idx.checked_sub(offset)?;
    if rel < 0 || (rel as usize) >= width {
        return None;
    }
    let rel = rel as usize;
    Some(if upto { width - 1 - rel } else { rel })
}

pub fn lane_to_hdl_index(offset: isize, upto: bool, width: usize, lane: usize) -> isize {
    let rel = if upto && width > lane {
        width - 1 - lane
    } else {
        lane
    };
    offset + rel as isize
}

#[derive(Debug, Clone)]
pub struct TopPort {
    pub name: String,
    pub direction: PortDir,
    pub bits: Vec<BitId>,
    pub offset: isize,
    pub upto: bool,
}

impl TopPort {
    pub fn hdl_bit(&self, hdl_idx: isize) -> Option<BitId> {
        hdl_index_to_lane(self.offset, self.upto, self.bits.len(), hdl_idx)
            .and_then(|lane| self.bits.get(lane).copied())
    }

    pub fn display_bit(&self, lane: usize) -> String {
        let width = self.bits.len();
        if width <= 1 {
            self.name.clone()
        } else {
            let hdl_idx = lane_to_hdl_index(self.offset, self.upto, width, lane);
            format!("{}[{hdl_idx}]", self.name)
        }
    }
}

#[derive(Debug, Clone)]
pub struct Cell {
    pub id: CellId,
    pub name: String,
    pub type_name: String,
    pub kind: CellKind,
    pub src: Option<String>,
    pub attributes: IndexMap<String, String>,
    pub parameters: IndexMap<String, String>,
    pub inputs: Vec<(String, Vec<BitId>)>,
    pub outputs: Vec<(String, Vec<BitId>)>,
    pub ff_info: Option<FfInfo>,
    pub latch_info: Option<LatchInfo>,
    pub mem_info: Option<MemInfo>,
}

impl Cell {
    pub fn input_bits(&self, pin: &str) -> Option<&[BitId]> {
        self.inputs
            .iter()
            .find(|(k, _)| k == pin)
            .map(|(_, v)| v.as_slice())
    }

    pub fn output_bits(&self, pin: &str) -> Option<&[BitId]> {
        self.outputs
            .iter()
            .find(|(k, _)| k == pin)
            .map(|(_, v)| v.as_slice())
    }

    pub fn has_attr_ci(&self, key: &str) -> bool {
        self.attributes
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case(key) && attr_value_is_enabled(v))
    }
}

pub fn attr_value_is_enabled(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return false;
    }
    if s.chars().all(|c| c == '0' || c == '1') {
        return s.contains('1');
    }
    if let Ok(v) = s.parse::<u128>() {
        return v != 0;
    }
    !matches!(s.to_ascii_lowercase().as_str(), "false" | "no" | "off")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitDriver {
    Port {
        port_idx: u32,
        bit_pos: u32,
    },
    CellOut {
        cell_id: CellId,
        pin_idx: u16,
        bit_pos: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitSink {
    pub cell_id: CellId,
    pub pin_idx: u16,
    pub bit_pos: u32,
}

#[derive(Debug, Error)]
pub enum NetlistError {
    #[error("failed to read netlist JSON `{path}`: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse Yosys JSON `{path}`: {source}")]
    Json {
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("top module `{0}` not found in netlist (available: {1})")]
    TopModuleNotFound(String, String),
    #[error("netlist JSON contains no modules")]
    EmptyDesign,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryDecl {
    pub width: usize,
    pub size: usize,
    pub start_offset: isize,
}

/// Compact bit-level netlist IR with O(1) driver lookup and CSR sink lists.
#[derive(Debug)]
pub struct Netlist {
    pub top_module: String,
    pub creator: Option<String>,
    pub num_bits: usize,
    pub total_wires: usize,
    pub ports: Vec<TopPort>,
    pub port_by_name: HashMap<String, usize>,
    pub cells: Vec<Cell>,
    pub flop_cells: Vec<CellId>,
    pub latch_cells: Vec<CellId>,
    pub mem_cells: Vec<CellId>,
    pub blackbox_cells: Vec<CellId>,
    /// Cell IDs in `blackbox_cells` that actually instantiate a non-blackbox module retained in `modules`.
    pub retained_hierarchy_cells: std::collections::HashSet<CellId>,
    /// Module-level split memory declarations (`modules.<top>.memories`), keyed by normalized `MEMID` (without leading `\`).
    pub memories: IndexMap<String, MemoryDecl>,
    /// Driver for each `BitId` (`0..num_bits`).
    pub bit_driver: Vec<Option<BitDriver>>,
    /// CSR offsets (`len == num_bits + 1`) into `bit_sinks_data`.
    pub bit_sinks_offset: Vec<u32>,
    pub bit_sinks_data: Vec<BitSink>,
    /// Best human-readable signal name for each `BitId`.
    pub bit_names: Vec<Option<String>>,
    /// Wire-level CDC/reset attributes copied from `netnames` onto their `BitId`s.
    pub bit_attrs: HashMap<BitId, Vec<(String, String)>>,
    /// Effective per-bit initial state extracted from Yosys `netnames[*].attributes.init`.
    pub bit_init: HashMap<BitId, String>,
    /// Every (display) net name with its bits, including aliases (for SDC object resolution).
    pub netnames: Vec<(String, Vec<BitId>)>,
    /// 1:1 with `netnames`: `(offset, upto)` HDL index metadata from Yosys JSON.
    pub netname_ranges: Vec<(isize, bool)>,
    /// Output port bit sinks (`BitId -> Vec<(port_idx, bit_pos)>`).
    pub output_port_sinks: HashMap<BitId, Vec<(u32, u32)>>,
    /// Original Yosys JSON bit index for each `BitId >= 4` (`0..4` hold `0..3`).
    pub bit_raw_yosys: Vec<u32>,
    /// Original Yosys JSON document text (used for formal probe/cone emission and dynamic injection).
    pub raw_yosys_json: String,
}

impl Netlist {
    pub fn from_yosys_json_file(
        path: &Path,
        top_override: Option<&str>,
    ) -> Result<Self, NetlistError> {
        let raw = fs::read_to_string(path).map_err(|source| NetlistError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Self::from_yosys_json_str(&raw, &path.display().to_string(), top_override)
    }

    pub fn from_yosys_json_str(
        raw: &str,
        source_label: &str,
        top_override: Option<&str>,
    ) -> Result<Self, NetlistError> {
        let doc: YosysDesignJson =
            serde_json::from_str(raw).map_err(|source| NetlistError::Json {
                path: source_label.to_string(),
                source,
            })?;

        if doc.modules.is_empty() {
            return Err(NetlistError::EmptyDesign);
        }

        let top_name = select_top_module(&doc.modules, top_override)?;
        let all_submodules: std::collections::HashSet<String> = doc
            .modules
            .keys()
            .filter(|mname| *mname != &top_name)
            .map(|mname| mname.trim_start_matches('\\').to_string())
            .collect();
        let non_bb_submodules: std::collections::HashSet<String> = doc
            .modules
            .iter()
            .filter(|(mname, mj)| {
                *mname != &top_name
                    && !mj
                        .attributes
                        .get("blackbox")
                        .and_then(decode_yosys_bool)
                        .unwrap_or(false)
            })
            .map(|(mname, _)| mname.trim_start_matches('\\').to_string())
            .collect();
        let module = doc
            .modules
            .get(&top_name)
            .expect("selected module must exist");

        let mut bit_alloc = BitAllocator::new();

        let mut ports = Vec::with_capacity(module.ports.len());
        let mut port_by_name = HashMap::with_capacity(module.ports.len());
        for (port_idx, (name, pj)) in module.ports.iter().enumerate() {
            let direction = match pj.direction.as_str() {
                "input" => PortDir::Input,
                "output" => PortDir::Output,
                _ => PortDir::Inout,
            };
            let bits: Vec<BitId> = pj.bits.iter().map(|b| bit_alloc.intern(b)).collect();
            port_by_name.insert(name.clone(), port_idx);
            ports.push(TopPort {
                name: name.clone(),
                direction,
                bits,
                offset: pj.offset,
                upto: pj.upto != 0,
            });
        }

        let mut cells = Vec::with_capacity(module.cells.len());
        let mut flop_cells = Vec::new();
        let mut latch_cells = Vec::new();
        let mut mem_cells = Vec::new();
        let mut blackbox_cells = Vec::new();
        let mut retained_hierarchy_cells = std::collections::HashSet::new();

        for (idx, (cell_name, cj)) in module.cells.iter().enumerate() {
            let cell_id = CellId(idx as u32);
            let norm_type = cj.cell_type.trim_start_matches('\\');
            let attributes = decode_string_map(&cj.attributes);
            let parameters = decode_string_map(&cj.parameters);
            let src = attributes.get("src").cloned();

            let mut inputs = Vec::new();
            let mut outputs = Vec::new();
            for (pin_name, raw_bits) in &cj.connections {
                let bits: Vec<BitId> = raw_bits.iter().map(|b| bit_alloc.intern(b)).collect();
                let dir = cj
                    .port_directions
                    .get(pin_name)
                    .map(String::as_str)
                    .unwrap_or_else(|| infer_pin_direction(&cj.cell_type, pin_name));
                if dir == "output" {
                    outputs.push((pin_name.clone(), bits));
                } else {
                    inputs.push((pin_name.clone(), bits));
                }
            }

            let kind = if all_submodules.contains(norm_type) {
                CellKind::Blackbox
            } else {
                classify_cell_type(&cj.cell_type, &inputs, &outputs)
            };

            let ff_info = if kind.is_flop() {
                flop_cells.push(cell_id);
                Some(extract_ff_info(
                    &cj.cell_type,
                    kind,
                    &parameters,
                    &inputs,
                    &outputs,
                ))
            } else {
                None
            };

            let latch_info = if kind.is_latch() {
                latch_cells.push(cell_id);
                Some(extract_latch_info(
                    &cj.cell_type,
                    &parameters,
                    &inputs,
                    &outputs,
                ))
            } else {
                None
            };

            let mem_info = if kind.is_memory() {
                mem_cells.push(cell_id);
                Some(extract_mem_info(kind, cell_name, &parameters, &inputs))
            } else {
                None
            };

            if kind == CellKind::Blackbox {
                blackbox_cells.push(cell_id);
                if non_bb_submodules.contains(norm_type)
                    || (!all_submodules.contains(norm_type) && norm_type.starts_with("$paramod"))
                {
                    retained_hierarchy_cells.insert(cell_id);
                }
            }

            cells.push(Cell {
                id: cell_id,
                name: cell_name.clone(),
                type_name: cj.cell_type.clone(),
                kind,
                src,
                attributes,
                parameters,
                inputs,
                outputs,
                ff_info,
                latch_info,
                mem_info,
            });
        }

        struct NetBitEntry {
            bits: Vec<BitId>,
            display_name: String,
            hidden: bool,
            offset: isize,
            upto: bool,
            relevant_attrs: Vec<(String, String)>,
        }
        let total_wires = module.netnames.len();
        let mut net_bit_info: Vec<NetBitEntry> = Vec::with_capacity(module.netnames.len());
        let mut bit_init: HashMap<BitId, String> = HashMap::new();
        for (wire_name, nj) in &module.netnames {
            let bits: Vec<BitId> = nj.bits.iter().map(|b| bit_alloc.intern(b)).collect();
            if let Some(init_val) = nj.attributes.get("init") {
                for (pos, &bit) in bits.iter().enumerate() {
                    if bit.is_const() {
                        continue;
                    }
                    let tok = match init_val {
                        Value::Number(n) => {
                            if let Some(u) = n.as_u64() {
                                // Yosys JSON encodes 32-bit `RTLIL::Const` values without x/z as JSON numbers;
                                // bits beyond width 32 are uninitialized (`Sx`), never implicit zero.
                                if pos >= 32 {
                                    continue;
                                }
                                if ((u >> pos) & 1) != 0 {
                                    "1".to_string()
                                } else {
                                    "0".to_string()
                                }
                            } else {
                                format!("{n}@{pos}")
                            }
                        }
                        Value::Bool(b) => {
                            if pos > 0 {
                                continue;
                            }
                            (if *b { "1" } else { "0" }).to_string()
                        }
                        Value::String(raw_s) => {
                            let s = raw_s.trim();
                            let is_bitstr = !s.is_empty()
                                && s.chars()
                                    .all(|c| matches!(c, '0' | '1' | 'x' | 'X' | 'z' | 'Z'));
                            if is_bitstr {
                                if pos < s.len() {
                                    let ch = (s.as_bytes()[s.len() - 1 - pos] as char)
                                        .to_ascii_lowercase();
                                    if ch == 'x' {
                                        continue;
                                    }
                                    ch.to_string()
                                } else {
                                    // Yosys pads missing high bits of short `init` attributes with `Sx` (uninitialized).
                                    continue;
                                }
                            } else {
                                format!("s:{s}@{pos}")
                            }
                        }
                        other => format!("{other}@{pos}"),
                    };
                    bit_init
                        .entry(bit)
                        .and_modify(|prev| {
                            if prev != &tok {
                                let mut parts: Vec<&str> = prev.split('&').collect();
                                if !parts.contains(&tok.as_str()) {
                                    parts.push(tok.as_str());
                                    parts.sort_unstable();
                                    *prev = parts.join("&");
                                }
                            }
                        })
                        .or_insert(tok);
                }
            }
            let attrs = decode_string_map(&nj.attributes);
            let display_name = attrs
                .get("hdlname")
                .map(|h| h.replace(' ', "."))
                .unwrap_or_else(|| wire_name.clone());
            let hidden = nj.hide_name != 0 || wire_name.starts_with('$');
            let relevant_attrs: Vec<(String, String)> = attrs
                .into_iter()
                .filter(|(k, _)| is_cdc_relevant_attr(k))
                .collect();
            net_bit_info.push(NetBitEntry {
                bits,
                display_name,
                hidden,
                offset: nj.offset,
                upto: nj.upto != 0,
                relevant_attrs,
            });
        }

        let num_bits = bit_alloc.num_bits();

        // Build O(1) driver table and CSR sink lists before netname scoring so true
        // register/port vectors take precedence over partial combinational wire aliases.
        let mut bit_driver: Vec<Option<BitDriver>> = vec![None; num_bits];
        let mut output_port_sinks: HashMap<BitId, Vec<(u32, u32)>> = HashMap::new();

        for (pidx, port) in ports.iter().enumerate() {
            for (bpos, &bit) in port.bits.iter().enumerate() {
                if bit.is_const() {
                    continue;
                }
                match port.direction {
                    PortDir::Input | PortDir::Inout => {
                        bit_driver[bit.index()] = Some(BitDriver::Port {
                            port_idx: pidx as u32,
                            bit_pos: bpos as u32,
                        });
                    }
                    PortDir::Output => {
                        output_port_sinks
                            .entry(bit)
                            .or_default()
                            .push((pidx as u32, bpos as u32));
                    }
                }
            }
        }

        let mut sink_counts: Vec<u32> = vec![0; num_bits];
        for cell in &cells {
            for (pin_idx, (_, out_bits)) in cell.outputs.iter().enumerate() {
                for (bpos, &bit) in out_bits.iter().enumerate() {
                    if !bit.is_const() {
                        bit_driver[bit.index()] = Some(BitDriver::CellOut {
                            cell_id: cell.id,
                            pin_idx: pin_idx as u16,
                            bit_pos: bpos as u32,
                        });
                    }
                }
            }
            for (_, in_bits) in &cell.inputs {
                for &bit in in_bits {
                    if !bit.is_const() {
                        sink_counts[bit.index()] += 1;
                    }
                }
            }
        }

        let mut bit_names: Vec<Option<String>> = vec![None; num_bits];
        let mut bit_name_score: Vec<u8> = vec![0; num_bits];
        let mut bit_attrs: HashMap<BitId, Vec<(String, String)>> = HashMap::new();
        let netnames: Vec<(String, Vec<BitId>)> = net_bit_info
            .iter()
            .map(|e| (e.display_name.clone(), e.bits.clone()))
            .collect();
        let netname_ranges: Vec<(isize, bool)> =
            net_bit_info.iter().map(|e| (e.offset, e.upto)).collect();

        for entry in net_bit_info {
            let width = entry.bits.len();
            let all_seq = !entry.hidden
                && width > 1
                && entry.bits.iter().all(|b| {
                    !b.is_const()
                        && matches!(
                            bit_driver[b.index()],
                            Some(BitDriver::CellOut { cell_id, .. })
                                if cells[cell_id.0 as usize].kind.is_sequential()
                        )
                });
            for (pos, &bit) in entry.bits.iter().enumerate() {
                if bit.is_const() {
                    continue;
                }
                let idx = bit.index();
                let score: u8 = if entry.hidden {
                    1
                } else {
                    let exact_seq_out = match bit_driver[idx] {
                        Some(BitDriver::CellOut {
                            cell_id, pin_idx, ..
                        }) => {
                            let c = &cells[cell_id.0 as usize];
                            c.kind.is_sequential()
                                && c.outputs
                                    .get(pin_idx as usize)
                                    .is_some_and(|(_, ob)| ob == &entry.bits)
                        }
                        _ => false,
                    };
                    if exact_seq_out {
                        4
                    } else if all_seq {
                        3
                    } else {
                        2
                    }
                };
                if score > bit_name_score[idx] {
                    let formatted = if width == 1 {
                        entry.display_name.clone()
                    } else {
                        let hdl_i = lane_to_hdl_index(entry.offset, entry.upto, width, pos);
                        format!("{}[{hdl_i}]", entry.display_name)
                    };
                    bit_names[idx] = Some(formatted);
                    bit_name_score[idx] = score;
                }
                if !entry.relevant_attrs.is_empty() {
                    let attr_list = bit_attrs.entry(bit).or_default();
                    for pair in &entry.relevant_attrs {
                        if !attr_list.contains(pair) {
                            attr_list.push(pair.clone());
                        }
                    }
                }
            }
        }

        let mut bit_sinks_offset: Vec<u32> = Vec::with_capacity(num_bits + 1);
        let mut running = 0u32;
        for &c in &sink_counts {
            bit_sinks_offset.push(running);
            running += c;
        }
        bit_sinks_offset.push(running);

        let mut cursor = bit_sinks_offset[..num_bits].to_vec();
        let mut bit_sinks_data = vec![
            BitSink {
                cell_id: CellId(0),
                pin_idx: 0,
                bit_pos: 0,
            };
            running as usize
        ];

        for cell in &cells {
            for (pin_idx, (_, in_bits)) in cell.inputs.iter().enumerate() {
                for (bpos, &bit) in in_bits.iter().enumerate() {
                    if !bit.is_const() {
                        let dst = cursor[bit.index()] as usize;
                        bit_sinks_data[dst] = BitSink {
                            cell_id: cell.id,
                            pin_idx: pin_idx as u16,
                            bit_pos: bpos as u32,
                        };
                        cursor[bit.index()] += 1;
                    }
                }
            }
        }

        let mut memories = IndexMap::with_capacity(module.memories.len());
        for (mname, mdecl) in &module.memories {
            memories.insert(
                mname.trim_start_matches('\\').to_string(),
                MemoryDecl {
                    width: mdecl.width,
                    size: mdecl.size,
                    start_offset: mdecl.start_offset,
                },
            );
        }

        Ok(Netlist {
            top_module: top_name,
            creator: doc.creator,
            num_bits,
            total_wires,
            ports,
            port_by_name,
            cells,
            flop_cells,
            latch_cells,
            mem_cells,
            blackbox_cells,
            retained_hierarchy_cells,
            memories,
            bit_driver,
            bit_sinks_offset,
            bit_sinks_data,
            bit_names,
            bit_attrs,
            bit_init,
            netnames,
            netname_ranges,
            output_port_sinks,
            bit_raw_yosys: bit_alloc.raw_bits,
            raw_yosys_json: raw.to_string(),
        })
    }

    pub fn memory_decl(&self, memid: &str) -> Option<&MemoryDecl> {
        self.memories.get(memid.trim_start_matches('\\'))
    }

    pub fn yosys_bit_json(&self, bit: BitId) -> Value {
        match bit.0 {
            0 => Value::String("0".into()),
            1 => Value::String("1".into()),
            2 => Value::String("x".into()),
            3 => Value::String("z".into()),
            _ => Value::Number(serde_json::Number::from(self.bit_raw_yosys[bit.index()])),
        }
    }

    #[inline]
    pub fn cell(&self, id: CellId) -> &Cell {
        &self.cells[id.index()]
    }

    #[inline]
    pub fn driver_of(&self, bit: BitId) -> Option<BitDriver> {
        if bit.is_const() || bit.index() >= self.bit_driver.len() {
            None
        } else {
            self.bit_driver[bit.index()]
        }
    }

    #[inline]
    pub fn sinks_of(&self, bit: BitId) -> &[BitSink] {
        if bit.is_const() || bit.index() + 1 >= self.bit_sinks_offset.len() {
            return &[];
        }
        let s = self.bit_sinks_offset[bit.index()] as usize;
        let e = self.bit_sinks_offset[bit.index() + 1] as usize;
        &self.bit_sinks_data[s..e]
    }

    pub fn bit_label(&self, bit: BitId) -> String {
        match bit.0 {
            0 => "1'b0".into(),
            1 => "1'b1".into(),
            2 => "1'bx".into(),
            3 => "1'bz".into(),
            _ => self
                .bit_names
                .get(bit.index())
                .and_then(|n| n.clone())
                .unwrap_or_else(|| format!("bit#{}", bit.0)),
        }
    }

    pub fn flop_display_name(&self, cell_id: CellId) -> String {
        let cell = self.cell(cell_id);
        if let Some(ref ff) = cell.ff_info {
            if let Some(&first_q) = ff.q_bits.first() {
                if let Some(Some(name)) = self.bit_names.get(first_q.index()) {
                    return name.clone();
                }
            }
        }
        cell.name.clone()
    }

    pub fn port_by_name(&self, name: &str) -> Option<&TopPort> {
        self.port_by_name.get(name).map(|&idx| &self.ports[idx])
    }
}

// ---------------------------------------------------------------------------
// Internal Yosys JSON deserialization & helpers
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct YosysDesignJson {
    #[serde(default)]
    creator: Option<String>,
    #[serde(default)]
    modules: IndexMap<String, YosysModuleJson>,
}

#[derive(Deserialize)]
struct YosysModuleJson {
    #[serde(default)]
    attributes: IndexMap<String, Value>,
    #[serde(default)]
    ports: IndexMap<String, YosysPortJson>,
    #[serde(default)]
    cells: IndexMap<String, YosysCellJson>,
    #[serde(default)]
    memories: IndexMap<String, YosysMemoryJson>,
    #[serde(default)]
    netnames: IndexMap<String, YosysNetnameJson>,
}

#[derive(Deserialize)]
struct YosysMemoryJson {
    #[serde(default)]
    width: usize,
    #[serde(default)]
    size: usize,
    #[serde(default)]
    start_offset: isize,
}

#[derive(Deserialize)]
struct YosysPortJson {
    direction: String,
    #[serde(default)]
    offset: isize,
    #[serde(default)]
    upto: u8,
    #[serde(default)]
    bits: Vec<YosysBitJson>,
}

#[derive(Deserialize)]
struct YosysCellJson {
    #[serde(rename = "type")]
    cell_type: String,
    #[serde(default)]
    parameters: IndexMap<String, Value>,
    #[serde(default)]
    attributes: IndexMap<String, Value>,
    #[serde(default)]
    port_directions: IndexMap<String, String>,
    #[serde(default)]
    connections: IndexMap<String, Vec<YosysBitJson>>,
}

#[derive(Deserialize)]
struct YosysNetnameJson {
    #[serde(default)]
    hide_name: u8,
    #[serde(default)]
    offset: isize,
    #[serde(default)]
    upto: u8,
    #[serde(default)]
    bits: Vec<YosysBitJson>,
    #[serde(default)]
    attributes: IndexMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum YosysBitJson {
    Net(u32),
    Const(String),
}

struct BitAllocator {
    dense_map: Vec<u32>,
    sparse_map: HashMap<u32, BitId>,
    raw_bits: Vec<u32>,
    next_id: u32,
}

impl BitAllocator {
    fn new() -> Self {
        Self {
            dense_map: Vec::new(),
            sparse_map: HashMap::new(),
            raw_bits: vec![0, 1, 2, 3],
            next_id: 4,
        }
    }

    fn intern(&mut self, raw: &YosysBitJson) -> BitId {
        match raw {
            YosysBitJson::Const(s) => match s.as_str() {
                "0" => BitId::CONST_0,
                "1" => BitId::CONST_1,
                "z" | "Z" => BitId::CONST_Z,
                _ => BitId::CONST_X,
            },
            YosysBitJson::Net(n) => {
                let key = *n as usize;
                if key < 2_000_000 {
                    if key >= self.dense_map.len() {
                        self.dense_map.resize(key + 1, 0);
                    }
                    let existing = self.dense_map[key];
                    if existing != 0 {
                        BitId(existing)
                    } else {
                        let id = self.next_id;
                        self.next_id += 1;
                        self.dense_map[key] = id;
                        self.raw_bits.push(*n);
                        BitId(id)
                    }
                } else {
                    *self.sparse_map.entry(*n).or_insert_with(|| {
                        let id = self.next_id;
                        self.next_id += 1;
                        self.raw_bits.push(*n);
                        BitId(id)
                    })
                }
            }
        }
    }

    fn num_bits(&self) -> usize {
        self.next_id as usize
    }
}

fn select_top_module(
    modules: &IndexMap<String, YosysModuleJson>,
    top_override: Option<&str>,
) -> Result<String, NetlistError> {
    if let Some(name) = top_override {
        if modules.contains_key(name) {
            return Ok(name.to_string());
        }
        let avail = modules.keys().cloned().collect::<Vec<_>>().join(", ");
        return Err(NetlistError::TopModuleNotFound(name.to_string(), avail));
    }
    for (name, m) in modules {
        if let Some(top_attr) = m.attributes.get("top") {
            if decode_yosys_bool(top_attr).unwrap_or(false) {
                return Ok(name.clone());
            }
        }
    }
    if modules.len() == 1 {
        return Ok(modules.keys().next().unwrap().clone());
    }
    let avail = modules.keys().cloned().collect::<Vec<_>>().join(", ");
    Err(NetlistError::TopModuleNotFound(
        "<unspecified>".into(),
        avail,
    ))
}

fn decode_string_map(raw: &IndexMap<String, Value>) -> IndexMap<String, String> {
    let mut out = IndexMap::with_capacity(raw.len());
    for (k, v) in raw {
        let s = match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => if *b { "1" } else { "0" }.to_string(),
            other => other.to_string(),
        };
        out.insert(k.clone(), s);
    }
    out
}

fn decode_yosys_bool(val: &Value) -> Option<bool> {
    match val {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_u64().map(|v| v != 0),
        Value::String(s) => parse_yosys_bitstring_u64(s).map(|v| v != 0),
        _ => None,
    }
}

pub fn parse_yosys_bitstring_u64(s: &str) -> Option<u64> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().all(|c| c == '0' || c == '1') {
        let mut acc = 0u64;
        for ch in trimmed.chars() {
            acc = acc.wrapping_shl(1) | u64::from(ch == '1');
        }
        Some(acc)
    } else {
        trimmed.parse::<u64>().ok()
    }
}

fn param_lsb_bool(params: &IndexMap<String, String>, key: &str, default: bool) -> bool {
    params
        .get(key)
        .and_then(|s| parse_yosys_bitstring_u64(s))
        .map(|v| (v & 1) != 0)
        .unwrap_or(default)
}

fn param_bit_at(
    params: &IndexMap<String, String>,
    key: &str,
    bit_idx: usize,
    default: bool,
) -> bool {
    let Some(s) = params.get(key) else {
        return default;
    };
    let trimmed = s.trim();
    if trimmed.chars().all(|c| c == '0' || c == '1') && !trimmed.is_empty() {
        let len = trimmed.len();
        if bit_idx < len {
            return trimmed.as_bytes()[len - 1 - bit_idx] == b'1';
        }
        return false;
    }
    parse_yosys_bitstring_u64(trimmed)
        .map(|v| ((v >> bit_idx) & 1) != 0)
        .unwrap_or(default)
}

fn is_cdc_relevant_attr(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "cdc_sync"
            | "cdc_sync_stage"
            | "synchronizer"
            | "async_reg"
            | "cdc_gray"
            | "cdc_static"
            | "cdc_handshake"
            | "reset_sync"
            | "rst_sync"
            | "reset_polarity"
            | "glitchless_clock_mux"
            | "scan_en"
            | "scan_mode"
            | "test_mode"
    )
}

fn classify_cell_type(
    t: &str,
    inputs: &[(String, Vec<BitId>)],
    outputs: &[(String, Vec<BitId>)],
) -> CellKind {
    match t {
        "$dff" => CellKind::Dff,
        "$dffe" => CellKind::Dffe,
        "$adff" => CellKind::Adff,
        "$adffe" => CellKind::Adffe,
        "$aldff" => CellKind::Aldff,
        "$aldffe" => CellKind::Aldffe,
        "$sdff" => CellKind::Sdff,
        "$sdffe" => CellKind::Sdffe,
        "$sdffce" => CellKind::Sdffce,
        "$dffsr" => CellKind::Dffsr,
        "$dffsre" => CellKind::Dffsre,
        "$dlatch" => CellKind::Dlatch,
        "$adlatch" => CellKind::Adlatch,
        "$dlatchsr" => CellKind::Dlatchsr,
        "$mem_v2" | "$mem" => CellKind::MemV2,
        "$memrd_v2" | "$memrd" => CellKind::MemRdV2,
        "$memwr_v2" | "$memwr" => CellKind::MemWrV2,
        "$meminit_v2" | "$meminit" => CellKind::MemInit,
        "$buf" | "$pos" | "$_BUF_" => CellKind::Buf,
        "$not" | "$_NOT_" => CellKind::Not,
        "$logic_not" if find_pin(inputs, "A").len() == 1 && find_pin(outputs, "Y").len() == 1 => {
            CellKind::Not
        }
        "$and" | "$_AND_" | "$_ANDNOT_" | "$_NAND_" => CellKind::And,
        "$logic_and"
            if find_pin(inputs, "A").len() == 1
                && find_pin(inputs, "B").len() == 1
                && find_pin(outputs, "Y").len() == 1 =>
        {
            CellKind::And
        }
        "$or" | "$_OR_" | "$_ORNOT_" | "$_NOR_" => CellKind::Or,
        "$logic_or"
            if find_pin(inputs, "A").len() == 1
                && find_pin(inputs, "B").len() == 1
                && find_pin(outputs, "Y").len() == 1 =>
        {
            CellKind::Or
        }
        "$xor" | "$xnor" | "$_XOR_" | "$_XNOR_" => CellKind::Xor,
        "$mux" | "$_MUX_" | "$_NMUX_" => CellKind::Mux,
        "$pmux" => CellKind::Pmux,
        "$bmux" => CellKind::Bmux,
        "$bwmux" => CellKind::Bwmux,
        "$demux" => CellKind::Demux,
        _ if t.starts_with("$_DFF") || t.starts_with("$_SDFF") || t.starts_with("$_ALDFF") => {
            CellKind::GateDff
        }
        _ if t.starts_with("$_DLATCH") => CellKind::GateDlatch,
        _ if t.starts_with("$paramod") || t.starts_with("$abstract") => CellKind::Blackbox,
        _ if t.starts_with('$') => CellKind::OtherComb,
        _ => CellKind::Blackbox,
    }
}

fn infer_pin_direction(cell_type: &str, pin: &str) -> &'static str {
    if (matches!(pin, "Y" | "Q" | "RD_DATA")
        || (pin == "DATA" && matches!(cell_type, "$memrd" | "$memrd_v2")))
        && cell_type.starts_with('$')
        && !cell_type.starts_with("$paramod")
        && !cell_type.starts_with("$abstract")
    {
        "output"
    } else {
        "input"
    }
}

fn find_pin<'a>(pins: &'a [(String, Vec<BitId>)], name: &str) -> &'a [BitId] {
    pins.iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_slice())
        .unwrap_or(&[])
}

fn extract_ff_info(
    cell_type: &str,
    kind: CellKind,
    params: &IndexMap<String, String>,
    inputs: &[(String, Vec<BitId>)],
    outputs: &[(String, Vec<BitId>)],
) -> FfInfo {
    let clk_pin = if kind == CellKind::GateDff {
        let c = find_pin(inputs, "C");
        if c.is_empty() {
            find_pin(inputs, "CLK")
        } else {
            c
        }
    } else {
        find_pin(inputs, "CLK")
    };

    let clk_edge = if kind == CellKind::GateDff {
        // e.g. $_DFF_P_, $_DFF_N_, $_DFF_PN0_, $_DFFE_PP_
        let suffix = cell_type
            .trim_start_matches("$_")
            .split('_')
            .nth(1)
            .unwrap_or("P");
        if suffix.starts_with('N') {
            ClockEdge::Negedge
        } else {
            ClockEdge::Posedge
        }
    } else if param_lsb_bool(params, "CLK_POLARITY", true) {
        ClockEdge::Posedge
    } else {
        ClockEdge::Negedge
    };

    let en_bits = {
        let e = find_pin(inputs, "EN");
        if e.is_empty() {
            find_pin(inputs, "E")
        } else {
            e
        }
    };
    let en_active_high = param_lsb_bool(params, "EN_POLARITY", true);

    let (async_rst_bit, async_rst_active_high, is_aload, aload_data_bits) = match kind {
        CellKind::Adff | CellKind::Adffe => (
            find_pin(inputs, "ARST").first().copied(),
            param_lsb_bool(params, "ARST_POLARITY", true),
            false,
            Vec::new(),
        ),
        CellKind::Aldff | CellKind::Aldffe => (
            find_pin(inputs, "ALOAD").first().copied(),
            param_lsb_bool(params, "ALOAD_POLARITY", true),
            true,
            find_pin(inputs, "AD").to_vec(),
        ),
        CellKind::GateDff => {
            let r = find_pin(inputs, "R");
            let l = find_pin(inputs, "L");
            if !r.is_empty() {
                let suffix = cell_type
                    .trim_start_matches("$_")
                    .split('_')
                    .nth(1)
                    .unwrap_or("PP");
                let active_high = suffix.as_bytes().get(1).copied() != Some(b'N');
                (r.first().copied(), active_high, false, Vec::new())
            } else if !l.is_empty() {
                let suffix = cell_type
                    .trim_start_matches("$_")
                    .split('_')
                    .nth(1)
                    .unwrap_or("PP");
                let active_high = suffix.as_bytes().get(1).copied() != Some(b'N');
                (
                    l.first().copied(),
                    active_high,
                    true,
                    find_pin(inputs, "AD").to_vec(),
                )
            } else {
                (None, true, false, Vec::new())
            }
        }
        _ => (None, true, false, Vec::new()),
    };

    let (sync_rst_bit, sync_rst_active_high) =
        if matches!(kind, CellKind::Sdff | CellKind::Sdffe | CellKind::Sdffce) {
            (
                find_pin(inputs, "SRST").first().copied(),
                param_lsb_bool(params, "SRST_POLARITY", true),
            )
        } else {
            (None, true)
        };

    let width = find_pin(outputs, "Q").len();
    let arst_values: Vec<Option<bool>> = match kind {
        CellKind::Adff | CellKind::Adffe => (0..width)
            .map(|i| Some(param_bit_at(params, "ARST_VALUE", i, false)))
            .collect(),
        CellKind::Aldff | CellKind::Aldffe => (0..width)
            .map(|i| aload_data_bits.get(i).and_then(|b| b.const_bool()))
            .collect(),
        CellKind::GateDff if async_rst_bit.is_some() && !is_aload => {
            // $_DFF_PN0_ / $_DFF_PP1_ : third suffix char is the reset value
            let suffix = cell_type
                .trim_start_matches("$_")
                .split('_')
                .nth(1)
                .unwrap_or("");
            let v = suffix.as_bytes().get(2).map(|c| *c == b'1');
            vec![v; width]
        }
        CellKind::GateDff if is_aload => (0..width)
            .map(|i| aload_data_bits.get(i).and_then(|b| b.const_bool()))
            .collect(),
        _ => vec![None; width],
    };

    FfInfo {
        arst_values,
        clk_bit: clk_pin.first().copied(),
        clk_edge,
        d_bits: find_pin(inputs, "D").to_vec(),
        q_bits: find_pin(outputs, "Q").to_vec(),
        en_bit: en_bits.first().copied(),
        en_active_high,
        async_rst_bit,
        async_rst_active_high,
        is_aload,
        aload_data_bits,
        sync_rst_bit,
        sync_rst_active_high,
        set_bits: find_pin(inputs, "SET").to_vec(),
        clr_bits: find_pin(inputs, "CLR").to_vec(),
        set_active_high: param_lsb_bool(params, "SET_POLARITY", true),
        clr_active_high: param_lsb_bool(params, "CLR_POLARITY", true),
    }
}

fn extract_latch_info(
    cell_type: &str,
    params: &IndexMap<String, String>,
    inputs: &[(String, Vec<BitId>)],
    outputs: &[(String, Vec<BitId>)],
) -> LatchInfo {
    let en = {
        let e = find_pin(inputs, "EN");
        if e.is_empty() {
            find_pin(inputs, "E")
        } else {
            e
        }
    };
    let default_pol = !cell_type.starts_with("$_DLATCH_N");
    LatchInfo {
        en_bit: en.first().copied(),
        en_active_high: param_lsb_bool(params, "EN_POLARITY", default_pol),
        d_bits: find_pin(inputs, "D").to_vec(),
        q_bits: find_pin(outputs, "Q").to_vec(),
        arst_bit: find_pin(inputs, "ARST").first().copied(),
    }
}

fn extract_mem_info(
    kind: CellKind,
    cell_name: &str,
    params: &IndexMap<String, String>,
    inputs: &[(String, Vec<BitId>)],
) -> MemInfo {
    let memid = params
        .get("MEMID")
        .cloned()
        .unwrap_or_else(|| cell_name.to_string());
    let mut port_clocks = Vec::new();

    let wr_clks = find_pin(inputs, "WR_CLK");
    for (idx, &clk) in wr_clks.iter().enumerate() {
        let clocked = param_bit_at(params, "WR_CLK_ENABLE", idx, true);
        let posedge = param_bit_at(params, "WR_CLK_POLARITY", idx, true);
        port_clocks.push(MemPortClock {
            is_write: true,
            port_index: idx,
            clk_bit: if clocked { Some(clk) } else { None },
            clk_edge: if posedge {
                ClockEdge::Posedge
            } else {
                ClockEdge::Negedge
            },
            clocked,
        });
    }

    let rd_clks = find_pin(inputs, "RD_CLK");
    for (idx, &clk) in rd_clks.iter().enumerate() {
        let clocked = param_bit_at(params, "RD_CLK_ENABLE", idx, false);
        let posedge = param_bit_at(params, "RD_CLK_POLARITY", idx, true);
        port_clocks.push(MemPortClock {
            is_write: false,
            port_index: idx,
            clk_bit: if clocked { Some(clk) } else { None },
            clk_edge: if posedge {
                ClockEdge::Posedge
            } else {
                ClockEdge::Negedge
            },
            clocked,
        });
    }

    if port_clocks.is_empty() && matches!(kind, CellKind::MemWrV2 | CellKind::MemRdV2) {
        let is_write = kind == CellKind::MemWrV2;
        let clocked = param_bit_at(params, "CLK_ENABLE", 0, is_write);
        let posedge = param_bit_at(params, "CLK_POLARITY", 0, true);
        let clk_bit = find_pin(inputs, "CLK")
            .first()
            .copied()
            .filter(|b| clocked && !b.is_const());
        port_clocks.push(MemPortClock {
            is_write,
            port_index: 0,
            clk_bit,
            clk_edge: if posedge {
                ClockEdge::Posedge
            } else {
                ClockEdge::Negedge
            },
            clocked,
        });
    }

    MemInfo { memid, port_clocks }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_yosys_json_with_aldff_and_net_attrs() {
        let json = r#"{
          "creator": "Yosys 0.70",
          "modules": {
            "t": {
              "attributes": { "top": "00000000000000000000000000000001" },
              "ports": {
                "clk": { "direction": "input", "bits": [2, 3] },
                "rst_n": { "direction": "input", "bits": [4] },
                "d": { "direction": "input", "bits": [5] },
                "q": { "direction": "output", "bits": [6] }
              },
              "cells": {
                "$driver$q": {
                  "type": "$aldff",
                  "parameters": {
                    "ALOAD_POLARITY": "00000000000000000000000000000000",
                    "CLK_POLARITY": "00000000000000000000000000000001",
                    "WIDTH": "00000000000000000000000000000001"
                  },
                  "attributes": { "src": "t.sv:10.3" },
                  "port_directions": { "AD": "input", "ALOAD": "input", "CLK": "input", "D": "input", "Q": "output" },
                  "connections": { "AD": ["0"], "ALOAD": [4], "CLK": [2], "D": [5], "Q": [6] }
                }
              },
              "netnames": {
                "q": {
                  "hide_name": 0,
                  "bits": [6],
                  "attributes": { "cdc_sync": "1", "hdlname": "q" }
                }
              }
            }
          }
        }"#;

        let nl = Netlist::from_yosys_json_str(json, "<test>", Some("t")).unwrap();
        assert_eq!(nl.top_module, "t");
        assert_eq!(nl.flop_cells.len(), 1);
        let cell = nl.cell(nl.flop_cells[0]);
        assert_eq!(cell.kind, CellKind::Aldff);
        let ff = cell.ff_info.as_ref().unwrap();
        assert!(ff.is_aload);
        assert!(!ff.async_rst_active_high);
        assert_eq!(ff.clk_edge, ClockEdge::Posedge);
        assert_eq!(ff.aload_data_bits, vec![BitId::CONST_0]);
        assert_eq!(nl.flop_display_name(cell.id), "q");
        let q_bit = ff.q_bits[0];
        assert!(nl.bit_attrs.contains_key(&q_bit));
    }
}
