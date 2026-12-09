//! JSON-level netlist instrumentation (`__cdc_sync_jitter`, `__cdc_x_window`, embedded monitors).

use super::fnv1a_salt;
use super::monitor::{
    build_obligation_monitors, build_x_check_monitor, monitor_meta_map, MonitorInstance,
    MonitorMeta,
};
use crate::eda::runner::run_command;
use crate::eda::toolchain::resolve_binary;
use crate::formal::harness::{build_harness_ports, PortRole};
use crate::formal::obligations::domain_clock_probe;
use crate::formal::FormalObligation;
use crate::ir::netlist::{BitId, CellId, Netlist};
use crate::model::{CdcPlan, ClockEdge, ClockRelation, SyncScheme};
use crate::setup::census::SetupResult;
use crate::setup::domain_map::DomainId;
use crate::structural::sync_detect::{direct_source_domain, peel_buf_only, single_flop_domain};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct InstrumentStats {
    pub jitter_chains: usize,
    pub x_windows: usize,
    pub x_check_flops: usize,
    pub monitors: usize,
    pub standalone_monitors: usize,
    pub monitors_by_id: HashMap<String, MonitorMeta>,
}

const HELPER_PRIMITIVES_SV: &str = r#"// Auto-generated CDC dynamic instrumentation primitives (`cdc-verify`)
`timescale 1ps/1ps

module __cdc_sync_jitter #(
  parameter [31:0] SALT = 32'h1,
  parameter integer CLK_POL = 1
) (
  input  logic dst_clk,
  input  logic rst_ok,
  input  logic d_in,
  output logic d_out
);
  wire clk_ev = CLK_POL ? dst_clk : ~dst_clk;
  logic prev_d = 1'b0;
  logic meta_en = 1'b1;
  int unsigned runtime_seed = 32'd1;
  logic [31:0] lfsr = (SALT == 32'd0) ? 32'd1 : SALT;
  initial begin
    if ($test$plusargs("cdc_meta_disable")) meta_en = 1'b0;
    if ($value$plusargs("cdc_meta_seed=%d", runtime_seed)) begin
      lfsr = SALT ^ runtime_seed;
      if (lfsr == 32'd0) lfsr = 32'd1;
    end
  end
  always @(posedge clk_ev) begin
    prev_d <= d_in;
    lfsr   <= {lfsr[30:0], lfsr[31] ^ lfsr[21] ^ lfsr[1] ^ lfsr[0]};
  end
  assign d_out = (rst_ok && meta_en && (d_in != prev_d) && lfsr[0]) ? prev_d : d_in;
endmodule

module __cdc_x_window #(
  parameter integer CLK_POL = 1
) (
  input  logic dst_clk,
  input  logic rst_ok,
  input  logic d_in,
  output logic d_out
);
`ifdef VERILATOR
  assign d_out = d_in;
`else
  wire clk_ev = CLK_POL ? dst_clk : ~dst_clk;
  logic prev_d;
  logic x_win = 1'b0;
  logic init_done = 1'b0;
  logic x_en = 1'b1;
  initial begin
    if ($test$plusargs("cdc_meta_disable") || $test$plusargs("cdc_no_x")) x_en = 1'b0;
    #0;
    if (!init_done && rst_ok === 1'b1 && (d_in === 1'b0 || d_in === 1'b1)) begin
      prev_d = d_in;
      init_done = 1'b1;
    end
  end
  always @(d_in or rst_ok) begin
    if (!rst_ok) begin
      x_win = 1'b0;
      prev_d = d_in;
      init_done = 1'b1;
    end else if (!init_done) begin
      x_win = 1'b0;
      if (d_in === 1'b0 || d_in === 1'b1) begin
        prev_d = d_in;
        init_done = 1'b1;
      end
    end else if (d_in !== prev_d) begin
      x_win = 1'b1;
      prev_d = d_in;
    end
  end
  always @(posedge clk_ev) begin
    x_win <= 1'b0;
  end
  assign d_out = (x_en && rst_ok && x_win) ? 1'bx : d_in;
`endif
endmodule

module __cdc_inst_sentinel (
  input logic rst_ok
);
  wire _unused_ok = &{1'b0, rst_ok};
  int unsigned runtime_seed = 32'd1;
  initial begin
    if ($value$plusargs("cdc_meta_seed=%d", runtime_seed)) begin end
  end
  final begin
    $display("@@CDC_DUT_DONE|seed=%0d", runtime_seed);
  end
endmodule
"#;

fn alloc_raw_bit(cursor: &mut Option<u32>) -> Result<u32, String> {
    let id = (*cursor).ok_or_else(|| "Yosys raw bit ID space exhausted".to_string())?;
    *cursor = id.checked_add(1);
    Ok(id)
}

/// Rewrite `nl.raw_yosys_json` in memory with jitter/X-window/monitor cells and emit SystemVerilog.
#[allow(clippy::too_many_arguments)]
pub fn instrument_netlist(
    nl: &Netlist,
    setup: &SetupResult,
    plan: &CdcPlan,
    obligations: &[FormalObligation],
    enable_jitter: bool,
    enable_x_injection: bool,
    out_verilog: &Path,
    standalone_monitors: Option<(&Path, &[FormalObligation])>,
    timeout_sec: u64,
) -> Result<InstrumentStats, String> {
    let mut root: Value = serde_json::from_str(&nl.raw_yosys_json)
        .map_err(|e| format!("failed to parse cached Yosys JSON: {e}"))?;
    let mut next_bit: Option<u32> = nl
        .bit_raw_yosys
        .iter()
        .copied()
        .max()
        .map_or(Some(2), |m| m.max(1).checked_add(1));
    let mut extra_sv = String::from(HELPER_PRIMITIVES_SV);
    let mut stats = InstrumentStats::default();

    let cells_obj = root
        .get_mut("modules")
        .and_then(|v| v.get_mut(&nl.top_module))
        .and_then(|v| v.get_mut("cells"))
        .and_then(Value::as_object_mut)
        .ok_or_else(|| format!("module `{}` missing `cells` in Yosys JSON", nl.top_module))?;

    let (rst_ok_raw, rst_sv) = build_rst_ok_cell(nl, setup, cells_obj, &mut next_bit)?;
    extra_sv.push_str(&rst_sv);
    insert_unique_cell(
        cells_obj,
        "__u_cdc_inst_sentinel".into(),
        json!({
            "hide_name": 1,
            "type": "__cdc_inst_sentinel",
            "parameters": {},
            "attributes": {},
            "port_directions": { "rst_ok": "input" },
            "connections": { "rst_ok": [rst_ok_raw.clone()] }
        }),
    )?;

    // Sync-chain stage-1 `0/1`-cycle metastability jitter injection.
    let mut jitter_rewired_pins: HashSet<(CellId, String, usize)> = HashSet::new();
    if enable_jitter {
        for (idx, chain) in plan.sync_chains.iter().enumerate() {
            let src_bid = BitId(chain.src_bit_id);
            if src_bid.is_const() || chain.stage_cell_ids.is_empty() {
                continue;
            }
            let stage1 = CellId(chain.stage_cell_ids[0]);
            let Some((clk_bid, clk_edge)) =
                domain_clock_probe(nl, setup, &chain.dst_domain, Some(stage1))
                    .map(|p| (BitId(p.bit_id), p.edge))
            else {
                continue;
            };
            let Some((tgt_cid, pin_name, lane, d_in_bid)) =
                find_stage1_input_pin(nl, src_bid, stage1, BitId(chain.stage1_q_bit_id))
            else {
                continue;
            };
            let pin_key = (tgt_cid, pin_name, lane);
            if jitter_rewired_pins.contains(&pin_key) {
                continue;
            }
            let jit_raw = next_bit.ok_or_else(|| "Yosys raw bit ID space exhausted".to_string())?;
            if !replace_cell_pin_bit(
                cells_obj,
                &nl.cell(pin_key.0).name,
                &pin_key.1,
                pin_key.2,
                json!(jit_raw),
            ) {
                continue;
            }
            next_bit = jit_raw.checked_add(1);
            jitter_rewired_pins.insert(pin_key);
            let salt = fnv1a_salt(&chain.chain_id);
            let pol_bits = if clk_edge == ClockEdge::Posedge {
                "00000000000000000000000000000001"
            } else {
                "00000000000000000000000000000000"
            };
            insert_unique_cell(
                cells_obj,
                format!("__u_cdc_jit_{idx}"),
                json!({
                    "hide_name": 1,
                    "type": "__cdc_sync_jitter",
                    "parameters": {
                        "SALT": format!("{salt:032b}"),
                        "CLK_POL": pol_bits,
                    },
                    "attributes": {},
                    "port_directions": {
                        "dst_clk": "input", "rst_ok": "input", "d_in": "input", "d_out": "output"
                    },
                    "connections": {
                        "dst_clk": [nl.yosys_bit_json(clk_bid)],
                        "rst_ok": [rst_ok_raw.clone()],
                        "d_in": [nl.yosys_bit_json(d_in_bid)],
                        "d_out": [jit_raw],
                    }
                }),
            )?;
            stats.jitter_chains += 1;
        }
    }

    // Sink-scoped 4-state transition-window `1'bx` injection and destination FF `X` check.
    let mut all_monitors: Vec<MonitorInstance> = Vec::new();
    if enable_x_injection {
        let mut sync_internal_bits: HashSet<BitId> = HashSet::new();
        let mut sync_stage_cids: HashSet<CellId> = HashSet::new();
        let mut sync_stage1_cids: HashSet<CellId> = HashSet::new();
        let mut sync_stage1_pins: HashSet<(CellId, String, usize)> = HashSet::new();
        for c in &plan.sync_chains {
            sync_internal_bits.insert(BitId(c.stage1_q_bit_id));
            sync_internal_bits.insert(BitId(c.tail_q_bit_id));
            for &sid in &c.stage_cell_ids {
                let scid = CellId(sid);
                sync_stage_cids.insert(scid);
                if let Some(ref ff) = nl.cell(scid).ff_info {
                    sync_internal_bits.extend(ff.q_bits.iter().copied());
                }
            }
            if let Some(&s1_raw) = c.stage_cell_ids.first() {
                let s1 = CellId(s1_raw);
                sync_stage1_cids.insert(s1);
                if let Some((pcid, pname, plane, _)) =
                    find_stage1_input_pin(nl, BitId(c.src_bit_id), s1, BitId(c.stage1_q_bit_id))
                {
                    sync_stage1_pins.insert((pcid, pname, plane));
                }
            }
        }
        let mut x_rewired_pins: HashSet<(CellId, String, usize)> = HashSet::new();
        let mut x_wire_cache: HashMap<(BitId, BitId, ClockEdge), u32> = HashMap::new();
        let mut domain_excl_cache: HashMap<(CellId, DomainId), bool> = HashMap::new();
        let mut checked_flops: BTreeMap<CellId, (&'static str, String, String, Option<String>)> =
            BTreeMap::new();

        let mut hard_by_sink: HashMap<&str, (&'static str, &str, &str, Option<String>)> =
            HashMap::new();
        for f in &plan.hard_violations {
            let code = match f.code.as_str() {
                "CDC-001" => "CDC-001",
                "CDC-002" => "CDC-002",
                "CDC-003" => "CDC-003",
                "CDC-004" => "CDC-004",
                _ => continue,
            };
            if let (Some(sd), Some(dd)) = (f.src_domain.as_deref(), f.dst_domain.as_deref()) {
                hard_by_sink
                    .entry(f.sink.as_str())
                    .or_insert_with(|| (code, sd, dd, f.src_loc.clone()));
            }
        }

        let mut targets: Vec<(CellId, &'static str, &str, &str, Option<String>)> = plan
            .payload_crossings
            .iter()
            .filter(|p| p.src_kind != "mem")
            .map(|p| {
                let code = if p.scheme == SyncScheme::Handshake {
                    "CDC-014"
                } else {
                    "CDC-012"
                };
                (
                    CellId(p.dst_cell_id),
                    code,
                    p.src_domain.as_str(),
                    p.dst_domain.as_str(),
                    p.src_loc.clone(),
                )
            })
            .chain(plan.unclassified_crossings.iter().map(|u| {
                (
                    CellId(u.dst_cell_id),
                    "CDC-001",
                    u.src_domain.as_str(),
                    u.dst_domain.as_str(),
                    u.src_loc.clone(),
                )
            }))
            .collect();
        if !hard_by_sink.is_empty() {
            for &cid in &nl.flop_cells {
                if sync_stage_cids.contains(&cid) {
                    continue;
                }
                let Some(q0) = nl
                    .cell(cid)
                    .ff_info
                    .as_ref()
                    .and_then(|ff| ff.q_bits.first().copied())
                else {
                    continue;
                };
                let lbl = nl.bit_label(q0);
                let base = crate::structural::sync_detect::strip_trailing_bit_index(&lbl);
                if let Some((code, sd, dd, loc)) = hard_by_sink
                    .get(base)
                    .or_else(|| hard_by_sink.get(lbl.as_str()))
                {
                    targets.push((cid, code, sd, dd, loc.clone()));
                }
            }
        }

        for (dst_cid, code, src_dom_name, dst_dom_name, loc) in targets {
            let Some((dst_dom, _)) = single_flop_domain(setup, dst_cid) else {
                continue;
            };
            let Some(ref ff) = nl.cell(dst_cid).ff_info else {
                continue;
            };
            let Some(dclk_bid) = ff.clk_bit.filter(|b| !b.is_const()) else {
                continue;
            };
            let local_edge = ff.clk_edge;
            let boundary_pins = collect_dst_exclusive_boundary_pins(
                nl,
                setup,
                dst_cid,
                dst_dom,
                &sync_internal_bits,
                &sync_stage1_cids,
                &sync_stage1_pins,
                &mut domain_excl_cache,
            );
            let mut flop_touched = false;
            for (tgt_cid, pin_name, lane, src_bid) in boundary_pins {
                let pin_key = (tgt_cid, pin_name, lane);
                if jitter_rewired_pins.contains(&pin_key) {
                    continue;
                }
                if x_rewired_pins.contains(&pin_key) {
                    flop_touched = true;
                    continue;
                }
                if !has_cell_pin_bit(cells_obj, &nl.cell(pin_key.0).name, &pin_key.1, pin_key.2) {
                    continue;
                }
                let x_key = (src_bid, dclk_bid, local_edge);
                let x_raw = if let Some(&cached) = x_wire_cache.get(&x_key) {
                    cached
                } else {
                    let b = alloc_raw_bit(&mut next_bit)?;
                    let pol_bits = if local_edge == ClockEdge::Posedge {
                        "00000000000000000000000000000001"
                    } else {
                        "00000000000000000000000000000000"
                    };
                    insert_unique_cell(
                        cells_obj,
                        format!("__u_cdc_xwin_{}", stats.x_windows),
                        json!({
                            "hide_name": 1,
                            "type": "__cdc_x_window",
                            "parameters": { "CLK_POL": pol_bits },
                            "attributes": {},
                            "port_directions": {
                                "dst_clk": "input", "rst_ok": "input", "d_in": "input", "d_out": "output"
                            },
                            "connections": {
                                "dst_clk": [nl.yosys_bit_json(dclk_bid)],
                                "rst_ok": [rst_ok_raw.clone()],
                                "d_in": [nl.yosys_bit_json(src_bid)],
                                "d_out": [b],
                            }
                        }),
                    )?;
                    stats.x_windows += 1;
                    x_wire_cache.insert(x_key, b);
                    b
                };
                if replace_cell_pin_bit(
                    cells_obj,
                    &nl.cell(pin_key.0).name,
                    &pin_key.1,
                    pin_key.2,
                    json!(x_raw),
                ) {
                    x_rewired_pins.insert(pin_key);
                    flop_touched = true;
                }
            }
            if flop_touched {
                checked_flops.entry(dst_cid).or_insert_with(|| {
                    (
                        code,
                        src_dom_name.to_string(),
                        dst_dom_name.to_string(),
                        loc,
                    )
                });
            }
        }

        for (idx, (dst_cid, (code, sdom, ddom, loc))) in checked_flops.into_iter().enumerate() {
            let cell = nl.cell(dst_cid);
            let Some(ref ff) = cell.ff_info else { continue };
            let Some(dclk_bid) = ff.clk_bit.filter(|b| !b.is_const()) else {
                continue;
            };
            if ff.q_bits.is_empty() {
                continue;
            }
            let q_raw: Vec<Value> = ff.q_bits.iter().map(|&b| nl.yosys_bit_json(b)).collect();
            let sink_label = nl.bit_label(ff.q_bits[0]);
            let mon = build_x_check_monitor(
                idx,
                code,
                nl.yosys_bit_json(dclk_bid),
                ff.clk_edge,
                rst_ok_raw.clone(),
                q_raw,
                &sdom,
                &ddom,
                &sink_label,
                loc,
            );
            stats.x_check_flops += 1;
            all_monitors.push(mon);
        }
    }

    // Protocol obligation monitors (embedded and optional standalone monitor SV file).
    let obl_mons = build_obligation_monitors(nl, setup, obligations, &rst_ok_raw);
    stats.monitors = obl_mons.len();
    all_monitors.extend(obl_mons);

    for m in &all_monitors {
        extra_sv.push('\n');
        extra_sv.push_str(&m.sv_module_def);
        insert_unique_cell(cells_obj, m.cell_name.clone(), m.cell_json.clone())?;
    }
    stats.monitors_by_id = monitor_meta_map(&all_monitors);

    if let Some((mon_path, ext_obls)) = standalone_monitors {
        let ext_mons = build_obligation_monitors(nl, setup, ext_obls, &json!("1"));
        stats.standalone_monitors = ext_mons.len();
        let mut mon_sv = String::from(
            "// Standalone CDC protocol monitors (`cdc-verify inject`)\n`timescale 1ps/1ps\n",
        );
        for m in &ext_mons {
            mon_sv.push('\n');
            mon_sv.push_str(&m.sv_module_def);
        }
        if let Some(parent) = mon_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(mon_path, mon_sv).map_err(|e| format!("failed to write monitors SV: {e}"))?;
    }

    emit_instrumented_verilog(&root, &extra_sv, out_verilog, timeout_sec)?;
    Ok(stats)
}

fn insert_unique_cell(
    cells_obj: &mut serde_json::Map<String, Value>,
    name: String,
    val: Value,
) -> Result<(), String> {
    let escaped = format!("\\{name}");
    if cells_obj.contains_key(&name) || cells_obj.contains_key(&escaped) {
        return Err(format!(
            "dynamic instrumentation cell name collision on `{name}` in DUT netlist"
        ));
    }
    cells_obj.insert(name, val);
    Ok(())
}

fn build_rst_ok_cell(
    nl: &Netlist,
    setup: &SetupResult,
    cells_obj: &mut serde_json::Map<String, Value>,
    next_bit: &mut Option<u32>,
) -> Result<(Value, String), String> {
    let ports = build_harness_ports(nl, setup);
    let mut rst_raw_bits: Vec<Value> = Vec::new();
    let mut inv_bits: Vec<bool> = Vec::new();
    for hp in &ports {
        if let PortRole::Reset {
            ref bit_active_low,
            ref bit_const,
            ..
        } = hp.role
        {
            if let Some(&pidx) = nl.port_by_name.get(&hp.name) {
                for (bpos, &bid) in nl.ports[pidx].bits.iter().enumerate() {
                    if !bid.is_const() && bit_const.get(bpos).copied().flatten().is_none() {
                        let active_low = bit_active_low.get(bpos).copied().unwrap_or(true);
                        rst_raw_bits.push(nl.yosys_bit_json(bid));
                        inv_bits.push(!active_low);
                    }
                }
            }
        }
    }
    if rst_raw_bits.is_empty() {
        return Ok((json!("1"), String::new()));
    }
    let out_raw = alloc_raw_bit(next_bit)?;
    let w = rst_raw_bits.len();
    let mask_lit: String = inv_bits
        .iter()
        .rev()
        .map(|&inv| if inv { '1' } else { '0' })
        .collect();
    let mut sv = String::new();
    let _ = writeln!(
        sv,
        "\nmodule __cdc_rst_ok (input logic [{}:0] rst_in, output logic rst_ok);",
        w - 1
    );
    let _ = writeln!(sv, "  assign rst_ok = &(rst_in ^ {w}'b{mask_lit});");
    let _ = writeln!(sv, "endmodule");

    insert_unique_cell(
        cells_obj,
        "__u_cdc_rst_ok".into(),
        json!({
            "hide_name": 1,
            "type": "__cdc_rst_ok",
            "parameters": {},
            "attributes": {},
            "port_directions": { "rst_in": "input", "rst_ok": "output" },
            "connections": { "rst_in": rst_raw_bits, "rst_ok": [out_raw] }
        }),
    )?;
    Ok((json!(out_raw), sv))
}

fn find_stage1_input_pin(
    nl: &Netlist,
    src_bid: BitId,
    stage1_cid: CellId,
    stage1_q_bid: BitId,
) -> Option<(CellId, String, usize, BitId)> {
    use crate::ir::netlist::{BitDriver, CellKind};

    let s1 = nl.cell(stage1_cid);
    if let Some(ref ff) = s1.ff_info {
        if let Some(lane_pos) = ff.q_bits.iter().position(|&q| q == stage1_q_bid) {
            let d_bit = *ff.d_bits.get(lane_pos)?;
            if peel_buf_only(nl, d_bit) == src_bid {
                for (pname, bits) in &s1.inputs {
                    if matches!(
                        pname.as_str(),
                        "CLK" | "C" | "ARST" | "ALOAD" | "SRST" | "SET" | "CLR" | "EN" | "E"
                    ) {
                        continue;
                    }
                    if bits.get(lane_pos) == Some(&d_bit) {
                        return Some((stage1_cid, pname.clone(), lane_pos, d_bit));
                    }
                }
            }
            if let Some(BitDriver::CellOut {
                cell_id: mid_cid,
                bit_pos: mid_out_pos,
                ..
            }) = nl.driver_of(d_bit)
            {
                let mid = nl.cell(mid_cid);
                if mid.kind.is_combinational()
                    && !nl.output_port_sinks.contains_key(&d_bit)
                    && nl
                        .sinks_of(d_bit)
                        .iter()
                        .all(|sk| sk.cell_id == stage1_cid && sk.bit_pos == lane_pos as u32)
                {
                    let mp = mid_out_pos as usize;
                    if matches!(mid.kind, CellKind::Buf | CellKind::Mux) {
                        for (pname, bits) in &mid.inputs {
                            if pname != "S" {
                                if let Some(&ib) =
                                    bits.get(mp).filter(|&&ib| peel_buf_only(nl, ib) == src_bid)
                                {
                                    return Some((mid_cid, pname.clone(), mp, ib));
                                }
                            }
                        }
                    } else if mid
                        .outputs
                        .iter()
                        .flat_map(|(_, v)| v)
                        .all(|&ob| ob == d_bit)
                    {
                        for (pname, bits) in &mid.inputs {
                            if let Some((pos, &ib)) = bits
                                .iter()
                                .enumerate()
                                .find(|(_, &b)| peel_buf_only(nl, b) == src_bid)
                            {
                                return Some((mid_cid, pname.clone(), pos, ib));
                            }
                        }
                    }
                }
            }
            return None;
        }
    }
    for (pname, bits) in &s1.inputs {
        if matches!(
            pname.as_str(),
            "CLK" | "C" | "ARST" | "ALOAD" | "SRST" | "SET" | "CLR"
        ) {
            continue;
        }
        if let Some((pos, &ib)) = bits
            .iter()
            .enumerate()
            .find(|(_, &b)| peel_buf_only(nl, b) == src_bid)
        {
            return Some((stage1_cid, pname.clone(), pos, ib));
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn collect_dst_exclusive_boundary_pins(
    nl: &Netlist,
    setup: &SetupResult,
    dst_cid: CellId,
    dst_dom: DomainId,
    sync_internal_bits: &HashSet<BitId>,
    sync_stage1_cids: &HashSet<CellId>,
    sync_stage1_pins: &HashSet<(CellId, String, usize)>,
    excl_cache: &mut HashMap<(CellId, DomainId), bool>,
) -> Vec<(CellId, String, usize, BitId)> {
    let mut out = Vec::new();
    let Some(ref ff) = nl.cell(dst_cid).ff_info else {
        return out;
    };
    let mut queue: VecDeque<CellId> = VecDeque::new();
    let mut visited: HashSet<CellId> = HashSet::new();

    let inspect_pin = |cid: CellId,
                       pname: &str,
                       bits: &[BitId],
                       out: &mut Vec<(CellId, String, usize, BitId)>,
                       queue: &mut VecDeque<CellId>,
                       visited: &mut HashSet<CellId>,
                       excl_cache: &mut HashMap<(CellId, DomainId), bool>| {
        for (lane, &ib) in bits.iter().enumerate() {
            if ib.is_const()
                || sync_internal_bits.contains(&ib)
                || sync_stage1_pins.contains(&(cid, pname.to_string(), lane))
                || setup.domain_map.clock_port_bits.contains(&ib)
                || setup.domain_map.reset_port_bits.contains(&ib)
            {
                continue;
            }
            if let Some((sdom, _, _, is_static)) = direct_source_domain(nl, setup, ib) {
                if !is_static
                    && setup.domain_map.relation(sdom, dst_dom) == ClockRelation::Asynchronous
                {
                    out.push((cid, pname.to_string(), lane, ib));
                }
                continue;
            }
            if let Some(crate::ir::netlist::BitDriver::CellOut { cell_id: drv, .. }) =
                nl.driver_of(ib)
            {
                if nl.cell(drv).kind.is_combinational()
                    && visited.len() < 1024
                    && cell_feeds_only_domain(nl, setup, drv, dst_dom, sync_stage1_cids, excl_cache)
                    && visited.insert(drv)
                {
                    queue.push_back(drv);
                }
            }
        }
    };

    inspect_pin(
        dst_cid,
        "D",
        &ff.d_bits,
        &mut out,
        &mut queue,
        &mut visited,
        excl_cache,
    );
    while let Some(cid) = queue.pop_front() {
        let cell = nl.cell(cid);
        for (pname, bits) in &cell.inputs {
            inspect_pin(
                cid,
                pname,
                bits,
                &mut out,
                &mut queue,
                &mut visited,
                excl_cache,
            );
        }
    }
    out
}

fn cell_feeds_only_domain(
    nl: &Netlist,
    setup: &SetupResult,
    start: CellId,
    dst_dom: DomainId,
    sync_stage1_cids: &HashSet<CellId>,
    cache: &mut HashMap<(CellId, DomainId), bool>,
) -> bool {
    if let Some(&ans) = cache.get(&(start, dst_dom)) {
        return ans;
    }
    let mut queue = VecDeque::from([start]);
    let mut seen = HashSet::from([start]);
    let mut ok = true;
    while let Some(cid) = queue.pop_front() {
        for (_, outs) in &nl.cell(cid).outputs {
            for &ob in outs {
                if nl.output_port_sinks.contains_key(&ob) {
                    ok = false;
                    break;
                }
                for sk in nl.sinks_of(ob) {
                    let sc = nl.cell(sk.cell_id);
                    if sc.kind.is_combinational() {
                        if seen.len() > 2048 {
                            ok = false;
                            break;
                        }
                        if seen.insert(sk.cell_id) {
                            queue.push_back(sk.cell_id);
                        }
                    } else if sc.kind.is_flop() {
                        if sync_stage1_cids.contains(&sk.cell_id)
                            || single_flop_domain(setup, sk.cell_id).map(|(d, _)| d)
                                != Some(dst_dom)
                        {
                            ok = false;
                            break;
                        }
                    } else {
                        ok = false;
                        break;
                    }
                }
                if !ok {
                    break;
                }
            }
            if !ok {
                break;
            }
        }
        if !ok {
            break;
        }
    }
    cache.insert((start, dst_dom), ok);
    ok
}

fn has_cell_pin_bit(
    cells_obj: &serde_json::Map<String, Value>,
    cell_name: &str,
    pin_name: &str,
    lane: usize,
) -> bool {
    cells_obj
        .get(cell_name)
        .and_then(|c| c.get("connections"))
        .and_then(|c| c.get(pin_name))
        .and_then(Value::as_array)
        .is_some_and(|arr| lane < arr.len())
}

fn replace_cell_pin_bit(
    cells_obj: &mut serde_json::Map<String, Value>,
    cell_name: &str,
    pin_name: &str,
    lane: usize,
    new_bit: Value,
) -> bool {
    let Some(arr) = cells_obj
        .get_mut(cell_name)
        .and_then(|c| c.get_mut("connections"))
        .and_then(|c| c.get_mut(pin_name))
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let Some(slot) = arr.get_mut(lane) else {
        return false;
    };
    *slot = new_bit;
    true
}

fn emit_instrumented_verilog(
    root: &Value,
    extra_sv_header: &str,
    out_verilog: &Path,
    timeout_sec: u64,
) -> Result<(), String> {
    let yosys = resolve_binary("yosys").ok_or_else(|| "yosys binary not found".to_string())?;
    let tmp = tempfile::Builder::new()
        .prefix("cdc-verify-inst-")
        .tempdir()
        .map_err(|e| format!("failed to create temp dir: {e}"))?;
    let json_path = tmp.path().join("dut_inst.json");
    let raw_v_path = tmp.path().join("dut_raw.sv");
    let json_bytes =
        serde_json::to_vec(root).map_err(|e| format!("failed to serialize JSON: {e}"))?;
    fs::write(&json_path, json_bytes).map_err(|e| format!("failed to write JSON: {e}"))?;

    let script = "read_json dut_inst.json; pmuxtree; bwmuxmap; bmuxmap; demuxmap; write_verilog -noattr -sv dut_raw.sv".to_string();
    let args = vec!["-q".to_string(), "-p".to_string(), script];
    let res = run_command(
        &yosys.display().to_string(),
        &args,
        Some(tmp.path()),
        Duration::from_secs(timeout_sec.max(10)),
    )
    .map_err(|e| format!("failed to invoke yosys: {e}"))?;
    if res.timed_out {
        return Err(format!(
            "yosys write_verilog timed out after {timeout_sec}s"
        ));
    }
    if res.exit_code != 0 {
        return Err(format!(
            "yosys write_verilog failed (rc={}): {}",
            res.exit_code,
            res.stderr.trim()
        ));
    }

    let body = fs::read_to_string(&raw_v_path)
        .map_err(|e| format!("failed to read emitted Verilog: {e}"))?;
    if let Some(parent) = out_verilog.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut full = String::with_capacity(extra_sv_header.len() + body.len() + 4);
    full.push_str(extra_sv_header);
    full.push('\n');
    full.push_str(&body);
    fs::write(out_verilog, full)
        .map_err(|e| format!("failed to write `{}`: {e}", out_verilog.display()))
}
