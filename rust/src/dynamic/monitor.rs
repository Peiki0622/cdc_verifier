//! Protocol & 4-state `X`-capture monitors compatible with both `iverilog` and `Verilator`.

use super::fnv1a_salt;
use crate::formal::obligations::domain_clock_probe_for_bits;
use crate::formal::{FormalObligation, ObligationSpec};
use crate::ir::netlist::{BitId, Netlist};
use crate::model::ClockEdge;
use crate::setup::census::SetupResult;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt::Write as _;

/// One JSON cell instance to insert inside `top_module` plus its metadata for violation lookup.
pub struct MonitorInstance {
    pub cell_name: String,
    pub cell_json: Value,
    pub sv_module_def: String,
    pub monitor_id: String,
    pub rule_code: String,
    pub src_domain: String,
    pub dst_domain: String,
    pub sink: String,
    pub src_loc: Option<String>,
}

/// Metadata indexed by `monitor_id` for lossless violation recovery from simulation output.
#[derive(Debug, Clone)]
pub struct MonitorMeta {
    pub rule_code: String,
    pub src_domain: String,
    pub dst_domain: String,
    pub sink: String,
    pub src_loc: Option<String>,
}

fn sv_str_lit(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for b in s.bytes() {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            b'\n' => out.push_str("\\n"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(b as char),
            _ => {
                let _ = write!(out, "\\{:03o}", b);
            }
        }
    }
    out.push('"');
    out
}

fn pol(edge: ClockEdge) -> i32 {
    if edge == ClockEdge::Posedge {
        1
    } else {
        0
    }
}

/// Build embedded monitor cell definitions + JSON instances from `FormalObligation`s.
pub fn build_obligation_monitors(
    nl: &Netlist,
    setup: &SetupResult,
    obligations: &[FormalObligation],
    rst_ok_raw: &Value,
) -> Vec<MonitorInstance> {
    let mut out = Vec::new();
    for (idx, obl) in obligations.iter().enumerate() {
        let mod_name = format!("__cdc_mon_{idx}");
        let cell_name = format!("__u_cdc_mon_{idx}");
        let rule = obl.kind.rule_code();
        let salt = fnv1a_salt(&obl.id);

        let raw_bits = |ids: &[u32]| -> Vec<Value> {
            ids.iter().map(|&b| nl.yosys_bit_json(BitId(b))).collect()
        };

        let built: Option<(Value, String)> = match &obl.spec {
            ObligationSpec::Gray { bus_bits } if bus_bits.len() >= 2 => {
                let Some(sclk) = domain_clock_probe_for_bits(nl, setup, &obl.src_domain, bus_bits)
                else {
                    continue;
                };
                let w = bus_bits.len();
                let mut sv = String::new();
                let _ = writeln!(
                    sv,
                    "module {mod_name} (input logic clk, input logic rst_ok, input logic [{}:0] bus);",
                    w - 1
                );
                emit_seed_and_clk(&mut sv, pol(sclk.edge), salt);
                let _ = writeln!(sv, "  logic [{}:0] prev = {w}'d0;", w - 1);
                let _ = writeln!(sv, "  wire [{}:0] diff = bus ^ prev;", w - 1);
                let _ = writeln!(sv, "  always @(posedge clk_ev) begin");
                let _ = writeln!(sv, "    prev <= bus;");
                let _ = writeln!(
                    sv,
                    "    if (!rst_ok) warm <= 3'd0; else if (warm < 3'd4) warm <= warm + 3'd1;"
                );
                let _ = writeln!(sv, "    if (rst_ok && warm == 3'd4) begin");
                let _ = writeln!(
                    sv,
                    "      if (diff != {w}'d0 && hits != 32'hFFFF_FFFF) hits <= hits + 32'd1;"
                );
                let _ = writeln!(
                    sv,
                    "      if (!fired && ((diff & (diff - {w}'d1)) != {w}'d0)) begin"
                );
                emit_fire(&mut sv, rule, &obl.id, &obl.sink);
                let _ = writeln!(sv, "      end\n    end\n  end");
                emit_final(&mut sv, &obl.id);
                let _ = writeln!(sv, "endmodule");

                let cj = json!({
                    "hide_name": 1,
                    "type": mod_name,
                    "parameters": {},
                    "attributes": {},
                    "port_directions": { "clk": "input", "rst_ok": "input", "bus": "input" },
                    "connections": {
                        "clk": [nl.yosys_bit_json(BitId(sclk.bit_id))],
                        "rst_ok": [rst_ok_raw.clone()],
                        "bus": raw_bits(bus_bits),
                    }
                });
                Some((cj, sv))
            }
            ObligationSpec::Fifo {
                wgray_bits,
                rgray_bits,
                max_occupancy: Some(max_occ),
                johnson,
            } if wgray_bits.len() >= 2 && wgray_bits.len() == rgray_bits.len() => {
                let (Some(wclk), Some(rclk)) = (
                    domain_clock_probe_for_bits(nl, setup, &obl.src_domain, wgray_bits),
                    domain_clock_probe_for_bits(nl, setup, &obl.dst_domain, rgray_bits),
                ) else {
                    continue;
                };
                let p = wgray_bits.len();
                let mut sv = String::new();
                let _ = writeln!(
                    sv,
                    "module {mod_name} (input logic sclk, input logic clk, input logic rst_ok, input logic [{}:0] wg, input logic [{}:0] rg);",
                    p - 1,
                    p - 1
                );
                emit_seed_and_clk(&mut sv, pol(rclk.edge), salt);
                let _ = writeln!(sv, "  wire sclk_ev = {} ? sclk : ~sclk;", pol(wclk.edge));
                let _ = writeln!(sv, "  logic [2:0] s_warm = 3'd0;");
                if *johnson {
                    let bw = (usize::BITS - (4 * p).leading_zeros()) as usize;
                    let pop_expr = |sig: &str| -> String {
                        let terms: Vec<String> = (0..p)
                            .map(|i| format!("{{{}'b0, {sig}[{i}]}}", bw - 1))
                            .collect();
                        format!("({})", terms.join(" + "))
                    };
                    let _ = writeln!(sv, "  wire [{}:0] wpop = {};", bw - 1, pop_expr("wg"));
                    let _ = writeln!(sv, "  wire [{}:0] rpop = {};", bw - 1, pop_expr("rg"));
                    let _ = writeln!(
                        sv,
                        "  wire [{}:0] wb = wg[{}] ? ({bw}'d{} - wpop) : wpop;",
                        bw - 1,
                        p - 1,
                        2 * p
                    );
                    let _ = writeln!(
                        sv,
                        "  wire [{}:0] rb = rg[{}] ? ({bw}'d{} - rpop) : rpop;",
                        bw - 1,
                        p - 1,
                        2 * p
                    );
                    let _ = writeln!(
                        sv,
                        "  wire [{}:0] occ = (wb >= rb) ? (wb - rb) : (wb + {bw}'d{} - rb);",
                        bw - 1,
                        2 * p
                    );
                } else {
                    let g2b = |sig: &str| -> String {
                        let terms: Vec<String> = (0..p)
                            .rev()
                            .map(|i| format!("(^{sig}[{}:{i}])", p - 1))
                            .collect();
                        format!("{{{}}}", terms.join(", "))
                    };
                    let _ = writeln!(sv, "  wire [{}:0] wb = {};", p - 1, g2b("wg"));
                    let _ = writeln!(sv, "  wire [{}:0] rb = {};", p - 1, g2b("rg"));
                    let _ = writeln!(sv, "  wire [{}:0] occ = wb - rb;", p - 1);
                }
                let _ = writeln!(
                    sv,
                    "  always @(posedge sclk_ev or negedge rst_ok) if (!rst_ok) s_warm <= 3'd0; else if (s_warm < 3'd4) s_warm <= s_warm + 3'd1;"
                );
                let _ = writeln!(
                    sv,
                    "  always @(posedge clk_ev or negedge rst_ok) if (!rst_ok) warm <= 3'd0; else if (warm < 3'd4) warm <= warm + 3'd1;"
                );
                let _ = writeln!(
                    sv,
                    "  always @(posedge sclk_ev or negedge sclk_ev or posedge clk_ev or negedge clk_ev) begin"
                );
                let _ = writeln!(
                    sv,
                    "    if (rst_ok && s_warm == 3'd4 && warm == 3'd4) begin"
                );
                let _ = writeln!(
                    sv,
                    "      if (occ != {p}'d0 && hits != 32'hFFFF_FFFF) hits <= hits + 32'd1;"
                );
                let _ = writeln!(sv, "      if (!fired && (occ > {p}'d{max_occ})) begin");
                emit_fire(&mut sv, rule, &obl.id, &obl.sink);
                let _ = writeln!(sv, "      end\n    end\n  end");
                emit_final(&mut sv, &obl.id);
                let _ = writeln!(sv, "endmodule");

                let cj = json!({
                    "hide_name": 1,
                    "type": mod_name,
                    "parameters": {},
                    "attributes": {},
                    "port_directions": { "sclk": "input", "clk": "input", "rst_ok": "input", "wg": "input", "rg": "input" },
                    "connections": {
                        "sclk": [nl.yosys_bit_json(BitId(wclk.bit_id))],
                        "clk": [nl.yosys_bit_json(BitId(rclk.bit_id))],
                        "rst_ok": [rst_ok_raw.clone()],
                        "wg": raw_bits(wgray_bits),
                        "rg": raw_bits(rgray_bits),
                    }
                });
                Some((cj, sv))
            }
            ObligationSpec::Reconvergence {
                lane_src_bits,
                dst_clk,
                ..
            } if lane_src_bits.len() >= 2 => {
                let Some(sclk) =
                    domain_clock_probe_for_bits(nl, setup, &obl.src_domain, lane_src_bits)
                else {
                    continue;
                };
                let m = lane_src_bits.len();
                let chunks = m.div_ceil(32);
                let mut sv = String::new();
                let _ = writeln!(
                    sv,
                    "module {mod_name} (input logic sclk, input logic clk, input logic rst_ok, input logic [{}:0] src);",
                    m - 1
                );
                emit_seed_and_clk(&mut sv, pol(dst_clk.edge), salt);
                for c in 1..chunks {
                    let csalt = fnv1a_salt(&format!("{}:{c}", obl.id));
                    let _ = writeln!(sv, "  logic [31:0] lfsr_{c} = 32'h{csalt:08x};");
                    let _ = writeln!(
                        sv,
                        "  initial if ($value$plusargs(\"cdc_meta_seed=%d\", runtime_seed)) begin lfsr_{c} = 32'h{csalt:08x} ^ runtime_seed; if (lfsr_{c} == 32'd0) lfsr_{c} = 32'd1; end"
                    );
                }
                let _ = writeln!(sv, "  wire sclk_ev = {} ? sclk : ~sclk;", pol(sclk.edge));
                let _ = writeln!(sv, "  logic [{}:0] sp = {m}'d0;", m - 1);
                let sel_expr = if chunks == 1 {
                    format!("lfsr[{}:0]", m - 1)
                } else {
                    let slices: Vec<String> = (0..chunks)
                        .rev()
                        .map(|c| {
                            let reg = if c == 0 {
                                "lfsr".to_string()
                            } else {
                                format!("lfsr_{c}")
                            };
                            let hi = (m - c * 32).min(32) - 1;
                            if hi == 0 {
                                format!("{reg}[0]")
                            } else {
                                format!("{reg}[{hi}:0]")
                            }
                        })
                        .collect();
                    format!("{{{}}}", slices.join(", "))
                };
                let _ = writeln!(sv, "  wire [{}:0] sel = {sel_expr};", m - 1);
                let _ = writeln!(sv, "  wire [{}:0] s1m = src ^ ((src ^ sp) & sel);", m - 1);
                let _ = writeln!(sv, "  always @(posedge sclk_ev) sp <= src;");
                let _ = writeln!(sv, "  always @(posedge clk_ev) begin");
                let _ = writeln!(
                    sv,
                    "    lfsr <= {{lfsr[30:0], lfsr[31] ^ lfsr[21] ^ lfsr[1] ^ lfsr[0]}};"
                );
                for c in 1..chunks {
                    let _ = writeln!(
                        sv,
                        "    lfsr_{c} <= {{lfsr_{c}[30:0], lfsr_{c}[31] ^ lfsr_{c}[21] ^ lfsr_{c}[1] ^ lfsr_{c}[0]}};"
                    );
                }
                let _ = writeln!(
                    sv,
                    "    if (!rst_ok) warm <= 3'd0; else if (warm < 3'd4) warm <= warm + 3'd1;"
                );
                let _ = writeln!(sv, "    if (rst_ok && warm == 3'd4 && meta_en) begin");
                let _ = writeln!(
                    sv,
                    "      if (src != sp && hits != 32'hFFFF_FFFF) hits <= hits + 32'd1;"
                );
                let _ = writeln!(sv, "      if (!fired && (s1m != src) && (s1m != sp)) begin");
                emit_fire(&mut sv, rule, &obl.id, &obl.sink);
                let _ = writeln!(sv, "      end\n    end\n  end");
                emit_final(&mut sv, &obl.id);
                let _ = writeln!(sv, "endmodule");

                let cj = json!({
                    "hide_name": 1,
                    "type": mod_name,
                    "parameters": {},
                    "attributes": {},
                    "port_directions": { "sclk": "input", "clk": "input", "rst_ok": "input", "src": "input" },
                    "connections": {
                        "sclk": [nl.yosys_bit_json(BitId(sclk.bit_id))],
                        "clk": [nl.yosys_bit_json(BitId(dst_clk.bit_id))],
                        "rst_ok": [rst_ok_raw.clone()],
                        "src": raw_bits(lane_src_bits),
                    }
                });
                Some((cj, sv))
            }
            ObligationSpec::PayloadStability {
                payload_bits,
                cap_en_lits,
                dst_clk,
                clock_ratio,
            } if !payload_bits.is_empty() && !cap_en_lits.is_empty() => {
                let Some(sclk) = clock_ratio.map(|(c, _, _)| c).or_else(|| {
                    domain_clock_probe_for_bits(nl, setup, &obl.src_domain, payload_bits)
                }) else {
                    continue;
                };
                let w = payload_bits.len();
                let ew = cap_en_lits.len();
                let en_bits: Vec<u32> = cap_en_lits.iter().map(|&(b, _)| b).collect();
                let en_terms: Vec<String> = cap_en_lits
                    .iter()
                    .enumerate()
                    .map(|(i, &(_, hi))| {
                        if hi {
                            format!("en[{i}]")
                        } else {
                            format!("~en[{i}]")
                        }
                    })
                    .collect();
                let mut sv = String::new();
                let _ = writeln!(
                    sv,
                    "module {mod_name} (input logic sclk, input logic clk, input logic rst_ok, input logic [{}:0] pay, input logic [{}:0] en);",
                    w - 1,
                    ew - 1
                );
                emit_seed_and_clk(&mut sv, pol(dst_clk.edge), salt);
                let _ = writeln!(sv, "  wire sclk_ev = {} ? sclk : ~sclk;", pol(sclk.edge));
                let _ = writeln!(sv, "  wire cap_en = {};", en_terms.join(" & "));
                let _ = writeln!(sv, "  logic [2:0] s_warm = 3'd0;");
                let _ = writeln!(sv, "  logic [{}:0] pay_s = {w}'d0, pay_d = {w}'d0;", w - 1);
                let _ = writeln!(sv, "  logic chg_tog = 1'b0, ack_tog = 1'b0;");
                let _ = writeln!(sv, "  always @(posedge sclk_ev) begin");
                let _ = writeln!(sv, "    pay_s <= pay;");
                let _ = writeln!(sv, "    if (!rst_ok) s_warm <= 3'd0; else if (s_warm < 3'd4) s_warm <= s_warm + 3'd1;");
                let _ = writeln!(
                    sv,
                    "    if (rst_ok && s_warm == 3'd4 && (pay != pay_s) && (chg_tog == ack_tog)) chg_tog <= ~ack_tog;"
                );
                let _ = writeln!(sv, "  end");
                let _ = writeln!(sv, "  always @(posedge clk_ev) begin");
                let _ = writeln!(sv, "    ack_tog <= chg_tog;");
                let _ = writeln!(sv, "    pay_d <= pay;");
                let _ = writeln!(
                    sv,
                    "    if (!rst_ok) warm <= 3'd0; else if (warm < 3'd4) warm <= warm + 3'd1;"
                );
                let _ = writeln!(sv, "    if (rst_ok && warm == 3'd4 && cap_en) begin");
                let _ = writeln!(sv, "      if (hits != 32'hFFFF_FFFF) hits <= hits + 32'd1;");
                let _ = writeln!(
                    sv,
                    "      if (!fired && ((chg_tog != ack_tog) || (pay != pay_d))) begin"
                );
                emit_fire(&mut sv, rule, &obl.id, &obl.sink);
                let _ = writeln!(sv, "      end\n    end\n  end");
                emit_final(&mut sv, &obl.id);
                let _ = writeln!(sv, "endmodule");

                let cj = json!({
                    "hide_name": 1,
                    "type": mod_name,
                    "parameters": {},
                    "attributes": {},
                    "port_directions": {
                        "sclk": "input", "clk": "input", "rst_ok": "input", "pay": "input", "en": "input"
                    },
                    "connections": {
                        "sclk": [nl.yosys_bit_json(BitId(sclk.bit_id))],
                        "clk": [nl.yosys_bit_json(BitId(dst_clk.bit_id))],
                        "rst_ok": [rst_ok_raw.clone()],
                        "pay": raw_bits(payload_bits),
                        "en": raw_bits(&en_bits),
                    }
                });
                Some((cj, sv))
            }
            ObligationSpec::Pulse {
                src_input_port,
                src_input_bit,
                dst_bit,
                src_clk,
                dst_clk,
                max_dst_latency,
                ..
            } => {
                let Some(&pidx) = nl.port_by_name.get(src_input_port) else {
                    continue;
                };
                let Some(&src_bid) = nl.ports[pidx].bits.get(*src_input_bit) else {
                    continue;
                };
                let lat = (*max_dst_latency).max(4);
                let cw = (u32::BITS - lat.saturating_add(1).leading_zeros()).max(5);
                let cw_hi = cw - 1;
                let cw_max = format!("{{{cw}{{1'b1}}}}");
                let mut sv = String::new();
                let _ = writeln!(
                    sv,
                    "module {mod_name} (input logic sclk, input logic clk, input logic rst_ok, input logic src_ev_in, input logic dst_ev_in);"
                );
                emit_seed_and_clk(&mut sv, pol(dst_clk.edge), salt);
                let _ = writeln!(sv, "  wire sclk_ev = {} ? sclk : ~sclk;", pol(src_clk.edge));
                let _ = writeln!(sv, "  logic [2:0] s_warm = 3'd0;");
                let _ = writeln!(sv, "  logic src_prev = 1'b0, dst_prev = 1'b0;");
                let _ = writeln!(sv, "  logic [4:0] src_gap = 5'h1F;");
                let _ = writeln!(sv, "  logic [{cw_hi}:0] wait_cnt = {cw}'d0;");
                let _ = writeln!(sv, "  logic [15:0] src_seq = 16'd0, seen_seq = 16'd0;");
                let _ = writeln!(sv, "  always @(posedge sclk_ev) begin");
                let _ = writeln!(sv, "    src_prev <= src_ev_in;");
                let _ = writeln!(
                    sv,
                    "    if (!rst_ok) begin s_warm <= 3'd0; src_gap <= 5'h1F; end else begin"
                );
                let _ = writeln!(sv, "      if (s_warm < 3'd4) s_warm <= s_warm + 3'd1;");
                let _ = writeln!(
                    sv,
                    "      if (s_warm == 3'd4 && src_ev_in && !src_prev && src_gap >= 5'd8 && ((src_seq - seen_seq) != 16'hFFFF)) begin src_seq <= src_seq + 16'd1; src_gap <= 5'd0; end"
                );
                let _ = writeln!(
                    sv,
                    "      else if (src_gap != 5'h1F) src_gap <= src_gap + 5'd1;"
                );
                let _ = writeln!(sv, "    end\n  end");
                let _ = writeln!(sv, "  always @(posedge clk_ev) begin");
                let _ = writeln!(sv, "    dst_prev <= dst_ev_in;");
                let _ = writeln!(sv, "    if (!rst_ok) begin warm <= 3'd0; wait_cnt <= {cw}'d0; seen_seq <= src_seq; end else begin");
                let _ = writeln!(
                    sv,
                    "      if (warm < 3'd4) begin warm <= warm + 3'd1; seen_seq <= src_seq; end"
                );
                let _ = writeln!(
                    sv,
                    "      else if (seen_seq != src_seq && dst_ev_in && !dst_prev) begin seen_seq <= seen_seq + 16'd1; wait_cnt <= {cw}'d0; if (hits != 32'hFFFF_FFFF) hits <= hits + 32'd1; end"
                );
                let _ = writeln!(sv, "      else if (seen_seq != src_seq) begin");
                let _ = writeln!(
                    sv,
                    "        if (wait_cnt != {cw_max}) wait_cnt <= wait_cnt + {cw}'d1;"
                );
                let _ = writeln!(sv, "        if (!fired && (wait_cnt != {cw_max}) && (wait_cnt + {cw}'d1 >= {cw}'d{lat})) begin");
                emit_fire(&mut sv, rule, &obl.id, &obl.sink);
                let _ = writeln!(sv, "        end\n      end\n    end\n  end");
                emit_final(&mut sv, &obl.id);
                let _ = writeln!(sv, "endmodule");

                let cj = json!({
                    "hide_name": 1,
                    "type": mod_name,
                    "parameters": {},
                    "attributes": {},
                    "port_directions": {
                        "sclk": "input", "clk": "input", "rst_ok": "input", "src_ev_in": "input", "dst_ev_in": "input"
                    },
                    "connections": {
                        "sclk": [nl.yosys_bit_json(BitId(src_clk.bit_id))],
                        "clk": [nl.yosys_bit_json(BitId(dst_clk.bit_id))],
                        "rst_ok": [rst_ok_raw.clone()],
                        "src_ev_in": [nl.yosys_bit_json(src_bid)],
                        "dst_ev_in": [nl.yosys_bit_json(BitId(*dst_bit))],
                    }
                });
                Some((cj, sv))
            }
            _ => None,
        };

        if let Some((cell_json, sv_module_def)) = built {
            out.push(MonitorInstance {
                cell_name,
                cell_json,
                sv_module_def,
                monitor_id: obl.id.clone(),
                rule_code: rule.to_string(),
                src_domain: obl.src_domain.clone(),
                dst_domain: obl.dst_domain.clone(),
                sink: obl.sink.clone(),
                src_loc: obl.src_loc.clone(),
            });
        }
    }
    out
}

/// Build a 4-state `X`-latching detector on a destination FF `Q` vector (`CDC-012`).
#[allow(clippy::too_many_arguments)]
pub fn build_x_check_monitor(
    idx: usize,
    rule_code: &str,
    clk_raw: Value,
    clk_edge: ClockEdge,
    rst_ok_raw: Value,
    q_raw: Vec<Value>,
    src_domain: &str,
    dst_domain: &str,
    sink: &str,
    src_loc: Option<String>,
) -> MonitorInstance {
    let mod_name = format!("__cdc_xchk_{idx}");
    let cell_name = format!("__u_cdc_xchk_{idx}");
    let mon_id = format!("X-CAP:{idx}");
    let w = q_raw.len().max(1);

    let mut sv = String::new();
    let _ = writeln!(
        sv,
        "module {mod_name} (input logic clk, input logic rst_ok, input logic [{}:0] q_sig);",
        w - 1
    );
    let _ = writeln!(sv, "`ifndef VERILATOR");
    emit_seed_and_clk(&mut sv, pol(clk_edge), fnv1a_salt(&mon_id));
    let _ = writeln!(sv, "  always @(posedge clk_ev) begin");
    let _ = writeln!(
        sv,
        "    if (!rst_ok) warm <= 3'd0; else if (warm < 3'd4) warm <= warm + 3'd1;"
    );
    let _ = writeln!(
        sv,
        "    if (rst_ok && warm == 3'd4 && !fired && ((^q_sig) === 1'bx)) begin"
    );
    emit_fire(&mut sv, rule_code, &mon_id, sink);
    let _ = writeln!(sv, "    end\n  end");
    let _ = writeln!(sv, "`endif");
    let _ = writeln!(sv, "endmodule");

    let cj = json!({
        "hide_name": 1,
        "type": mod_name,
        "parameters": {},
        "attributes": {},
        "port_directions": { "clk": "input", "rst_ok": "input", "q_sig": "input" },
        "connections": { "clk": [clk_raw], "rst_ok": [rst_ok_raw], "q_sig": q_raw }
    });
    MonitorInstance {
        cell_name,
        cell_json: cj,
        sv_module_def: sv,
        monitor_id: mon_id,
        rule_code: rule_code.to_string(),
        src_domain: src_domain.to_string(),
        dst_domain: dst_domain.to_string(),
        sink: sink.to_string(),
        src_loc,
    }
}

fn emit_seed_and_clk(sv: &mut String, clk_pol: i32, salt: u32) {
    let _ = writeln!(sv, "  wire clk_ev = {clk_pol} ? clk : ~clk;");
    let _ = writeln!(sv, "  logic [2:0] warm = 3'd0;");
    let _ = writeln!(sv, "  logic fired = 1'b0;");
    let _ = writeln!(sv, "  logic meta_en = 1'b1;");
    let _ = writeln!(sv, "  int unsigned runtime_seed = 32'd1;");
    let _ = writeln!(sv, "  logic [31:0] lfsr = 32'h{salt:08x};");
    let _ = writeln!(sv, "  int unsigned hits = 32'd0;");
    let _ = writeln!(sv, "  initial begin");
    let _ = writeln!(
        sv,
        "    if ($test$plusargs(\"cdc_meta_disable\")) meta_en = 1'b0;"
    );
    let _ = writeln!(
        sv,
        "    if ($value$plusargs(\"cdc_meta_seed=%d\", runtime_seed)) begin lfsr = 32'h{salt:08x} ^ runtime_seed; if (lfsr == 32'd0) lfsr = 32'd1; end"
    );
    let _ = writeln!(sv, "  end");
}

fn emit_fire(sv: &mut String, rule: &str, id: &str, sink: &str) {
    let rule_lit = sv_str_lit(rule);
    let id_lit = sv_str_lit(id);
    let sink_lit = sv_str_lit(sink);
    let _ = writeln!(sv, "        fired <= 1'b1;");
    let _ = writeln!(
        sv,
        "        $display(\"@@CDC_VIOLATION|%s|seed=%0d|time=%0t\", {id_lit}, runtime_seed, $time);"
    );
    let _ = writeln!(
        sv,
        "        if ($test$plusargs(\"cdc_fatal_on_error\")) $fatal(1, \"CDC violation %s on %s\", {rule_lit}, {sink_lit});"
    );
}

fn emit_final(sv: &mut String, id: &str) {
    let id_lit = sv_str_lit(id);
    let _ = writeln!(sv, "  final begin");
    let _ = writeln!(
        sv,
        "    if (hits > 0) $display(\"@@CDC_ACT|%s|%0d\", {id_lit}, hits);"
    );
    let _ = writeln!(sv, "  end");
}

/// Map `monitor_id -> MonitorMeta` for lossless recovery of rule, domain, sink, and location metadata.
pub fn monitor_meta_map(monitors: &[MonitorInstance]) -> HashMap<String, MonitorMeta> {
    monitors
        .iter()
        .map(|m| {
            (
                m.monitor_id.clone(),
                MonitorMeta {
                    rule_code: m.rule_code.clone(),
                    src_domain: m.src_domain.clone(),
                    dst_domain: m.dst_domain.clone(),
                    sink: m.sink.clone(),
                    src_loc: m.src_loc.clone(),
                },
            )
        })
        .collect()
}
