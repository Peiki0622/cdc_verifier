#!/usr/bin/env python3
"""Import external CDC fixtures into the qualification corpus (schema `cdc-corpus/1`).

Sources are pinned to exact upstream commits; the importer refuses any other checkout.

    python3 corpus/tools/import_external.py --rbcdc <rtl-buddy-cdc checkout> --crux <crux checkout>
    python3 corpus/tools/import_external.py --rbcdc ... --crux ... --check   # byte-compare only

Only RTL (`.sv`/`.v`), upstream SDC and README are copied; RTL is never modified. Every
generated `case.json` records repo, commit, license, upstream rules and any deliberate
semantic override. Project cases (in-repo designs) are generated with `--projects`.
"""

from __future__ import annotations

import argparse
import ctypes
import errno
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

_LIBC = ctypes.CDLL(None, use_errno=True)
_LIBC.renameat2.argtypes = [
    ctypes.c_int,
    ctypes.c_char_p,
    ctypes.c_int,
    ctypes.c_char_p,
    ctypes.c_uint,
]
_LIBC.renameat2.restype = ctypes.c_int
_AT_FDCWD = -100
_RENAME_NOREPLACE = 1
_RENAME_EXCHANGE = 2

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))
from tree_cmp import trees_equal as _trees_equal  # noqa: E402

CORPUS = TOOLS_DIR.parent

RBCDC_URL = "https://github.com/rtl-buddy/rtl-buddy-cdc"
RBCDC_COMMIT = "4325532c08933781e063868a724a81d4748c5d8c"
RBCDC_LICENSE = "BSD-3-Clause"
CRUX_URL = "https://github.com/jyrj/crux"
CRUX_COMMIT = "692460bd3c562415ca4e1a33fa85274d26880609"
CRUX_LICENSE = "Apache-2.0"

# upstream rule -> (our rule family | "formal:OBL-*" | "none", short meaning)
RULE_MAP: dict[str, tuple[str, str]] = {
    "CDC-001": ("CDC-001|CDC-002", "unsynchronized control crossing"),
    "CDC-002": ("CDC-001|CDC-002", "insufficient synchronizer depth (cdc-verify: CDC-002 only with synchronizer intent)"),
    "CDC-003": ("CDC-003", "combinational logic before synchronizer"),
    "CDC-004": ("CDC-001|CDC-002|CDC-004", "bus crossing without gating or Gray coding"),
    "CDC-005": ("formal:OBL-RECONV", "reconvergent synchronizers"),
    "CDC-006": ("CDC-003", "glitchy combinational source on a control crossing"),
    "CDC-007": ("RDC-002", "async reset crossing (legacy ID of RDC-001)"),
    "CDC-008": ("CDC-008", "clock used as data"),
    "CDC-009": ("formal:OBL-PULSE", "pulse width / fast-to-slow loss"),
    "CDC-010": ("CDC-008", "glitch on the clock network"),
    "CDC-011": ("CDC-010", "unconstrained primary input captured by clocked logic"),
    "CDC-012": ("formal:OBL-STABILITY", "functional data-hold on gated multi-bit crossing"),
    "CDC-013": ("formal:OBL-PULSE", "fast-to-slow event loss on toggle synchronizer"),
    "CDC-014": ("CDC-005", "combinational logic between synchronizer stages"),
    "CDC-015": ("RDC-002", "sync chain reset from a foreign domain"),
    "CDC-016": ("CDC-005", "opposite-edge synchronizer"),
    "CDC-017": ("CDC-009", "transparent latch in CDC path"),
    "CDC-018": ("none", "cascaded synchronizer smell"),
    "CDC-019": ("formal:OBL-RECONV", "independently synced one-hot decode"),
    "CDC-020": ("formal:OBL-RECONV", "sliced-bus reconvergence"),
    "CDC-021": ("SETUP-001|SETUP-002", "flop clock from undeclared port"),
    "CDC-022": ("CDC-002", "CDC primitive with insufficient depth"),
    "CDC-023": ("CDC-008", "clock net combining two declared clocks"),
    "CDC-024": ("CDC-011", "output launched async to its set_output_delay clock"),
    "CDC-025": ("CDC-011", "output async merge or missing set_output_delay contract"),
    "CDC-026": ("CDC-001|CDC-002", "dual-clock memory read without synchronized control"),
    "RDC-001": ("RDC-002", "async reset crossing without reset synchronizer"),
    "RDC-002": ("RDC-004", "reset polarity mismatch"),
    "RDC-003": ("CDC-001|CDC-002", "sync reset crossing (sync reset is a data input)"),
    "RDC-004": ("RDC-003", "reset driven by combinational logic"),
    "RDC-005": ("RDC-003", "multiple reset sources on one flop"),
    "RDC-006": ("RDC-003", "muxed async reset without local synchronizer"),
    "RDC-007": ("RDC-005", "reset synchronizer deassertion polarity reversed"),
    "RDC-008": ("RDC-002", "primary reset deassertion not synchronized"),
}

CRUX_RULE_MAP: dict[str, tuple[str, str]] = {
    "UNSYNC_CDC": ("CDC-001|CDC-002", "unsynchronized single-bit crossing"),
    "SINGLE_BIT_CDC": ("CDC-001|CDC-002", "unsynchronized or shallow single-bit crossing"),
    "MULTI_BIT_CDC": ("CDC-001|CDC-002|CDC-004", "multi-bit bus crossing without Gray coding or qualifier"),
    "COMBO_BEFORE_SYNC": ("CDC-003", "combinational logic before synchronizer stage-1"),
    "GLITCH_CDC": ("CDC-003", "combinational glitch source feeding crossing"),
    "RECONVERGENCE_CDC": ("formal:OBL-RECONV", "reconvergence of independently synchronized signals"),
    "MISSING_RESET_SYNC": ("RDC-001|RDC-002|RDC-003", "asynchronous reset crossing without synchronizer"),
    "RDC_MISSING_SYNC": ("RDC-001|RDC-002|RDC-003", "missing reset synchronizer"),
    "CLOCK_MUX_CDC": ("CDC-008", "clock mux or clock network hazard"),
}

# --- rtl-buddy-cdc per-fixture overrides --------------------------------------------------
# Keys: primary (upstream rule to map), require (our family), require_glob, min, severity,
# extra_require, allow, allow_warnings, co_expected, silent, override (reason),
# upstream_verdict, kind, top, files, status, skip_reason, min_sync_stages, sync_primitives, verdict.
RB_OVERRIDES: dict[str, dict] = {
    "bad_packed_first_stage_used": {
        "require": "CDC-005",
        "override": "stage-1 of the packed synchronizer is consumed directly; cdc-verify reports this as CDC-005 (stage-1 leak) rather than a missing synchronizer",
    },
    "bad_exported_sync_stage": {
        "require": "CDC-005",
        "override": "stage-1 is exported to a top-level output; cdc-verify classifies metastable stage-1 fanout as CDC-005",
    },
    "bad_bus_sync_local_srst": {"primary": "CDC-004"},
    "bad_clock_gating": {
        "require": "CDC-008",
        "override": "upstream README names no rule; the defect is a foreign-domain enable gating a clock (CDC-008)",
    },
    "bad_derived_async_reset_unsync": {
        "require": "RDC-003|RDC-002",
        "override": "upstream README names no rule; an async reset derived by logic without a local synchronizer",
    },
    "bad_unresolved_clock_latch": {
        "require": "CDC-001|CDC-002",
        "allow": ["CDC-011"],
        "override": "upstream README names no rule; the latch-gated clock resolves to clk_a, the a_q -> b_q single-flop capture is CDC-001, and q_out = unresolved_q ^ b_q merges clk_a and clk_b (CDC-011)",
    },
    "bad_functional_datahold_enable": {"primary": "CDC-012"},
    "bad_rdc_005_multi_source_reset": {"primary": "RDC-005", "silent": ["RDC-004"]},
    "bad_rdc_004_comb_driven_reset": {"primary": "RDC-004", "silent": ["RDC-002", "RDC-001", "RDC-003"]},
    "bad_rdc_002_polarity_mismatch": {"primary": "RDC-002", "silent": ["RDC-001"]},
    "bad_onehot_decode_independent_sync": {"primary": "CDC-019", "silent": ["CDC-004"]},
    "bad_sliced_bus_reconvergence": {"primary": "CDC-020", "silent": ["CDC-004"]},
    "bad_comb_between_sync_stages": {"primary": "CDC-014", "silent": ["CDC-001", "CDC-002"]},
    "bad_clock_gating_async_enable": {"primary": "CDC-010", "silent": ["CDC-023"]},
    "bad_rdc_003_sync_reset_crossing": {"primary": "RDC-003", "co_expected": ["CDC-001"]},
    "bad_control_bit_fanout": {"primary": "CDC-001", "co_expected": ["RDC-003"], "silent": ["CDC-004"]},
    "bad_handshake_ack_missing": {
        "require": "CDC-001|CDC-002",
        "require_glob": "status*",
        "override": "besides the CDC-012 data-hold issue (formal OBL-STABILITY), `status_q` is a plain single-flop capture that structural analysis must flag",
    },
    "bad_bus_foreign_sync_reset": {
        "require": "CDC-001|CDC-002",
        "override": "the foreign `r` is a *synchronous* reset select, i.e. an unsynchronized control crossing (CDC-001 family), not an async reset release",
    },
    "bad_reset_sync_foreign_reg": {
        "primary": "RDC-001",
        "co_expected": ["RDC-007"],
        "extra_require": [{"rule": "RDC-005"}],
    },
    "bad_sync_chain_foreign_reset": {"primary": "CDC-015", "co_expected": ["RDC-001"], "silent": ["CDC-001", "CDC-002"]},
    "bad_sync_chain_foreign_set": {"primary": "CDC-015", "co_expected": ["RDC-001"], "silent": ["CDC-001"]},
    "bad_primary_reset_unsynced": {"primary": "RDC-008", "silent": ["RDC-001"]},
    "bad_pulse_width_fast_to_slow": {"primary": "CDC-009", "silent": ["CDC-001"]},
    "bad_datahold_dst_mode_bit": {"primary": "CDC-012", "silent": ["CDC-004"]},
    "bad_quasi_static_unmarked": {"primary": "CDC-001", "co_expected": ["CDC-004"], "require": "CDC-001|CDC-002|CDC-004"},
    "bad_ram_write_addr_wrong_domain": {"primary": "CDC-004", "silent": ["CDC-026"]},
    "bad_xpm_shallow_sync_depth": {"primary": "CDC-022", "min_sync_stages": 3},
    "bad_opposite_edge_sync": {"primary": "CDC-016", "silent": ["CDC-001", "CDC-002"]},
    "bad_reconvergence_three_domains": {"primary": "CDC-005", "silent": ["CDC-001", "CDC-002"]},
    "bad_set_clear_foreign_controls": {"primary": "RDC-001", "co_expected": ["RDC-006"], "silent": ["RDC-004"]},
    "bad_set_clear_reset_polarity": {"primary": "RDC-002", "min": 2},
    "bad_flop_variety_handshake": {"primary": "CDC-001", "co_expected": ["CDC-004", "RDC-003", "RDC-001"], "silent": ["RDC-004"]},
    "bad_handshake_single_bit": {"primary": "CDC-001", "silent": ["CDC-012"]},
    "bad_handshake_ack_via_third_domain": {"primary": "CDC-001", "silent": ["CDC-012", "CDC-004"]},
    "bad_sync_reset_over_enable_capture": {"primary": "CDC-001", "co_expected": ["RDC-003"]},
    "bad_sync_reset_foreign_select": {"primary": "CDC-001", "co_expected": ["RDC-003"]},
    "bad_virtual_clock_io": {
        "primary": "CDC-001",
        "co_expected": ["CDC-024"],
        "silent": ["CDC-025"],
        "extra_require": [{"rule": "CDC-011"}],
    },
    "bad_case_analysis_mode_sel1": {"primary": "CDC-001"},
    "bad_partial_bus_port_typing": {
        "primary": "CDC-011",
        "severity": "warning",
        "extra_require": [{"rule": "CDC-001|CDC-002", "min": 2}],
    },
    "bad_typed_port_bus_crossing": {"primary": "CDC-004", "silent": ["CDC-011"]},
    "bad_unconstrained_input_derived_clock": {
        "primary": "CDC-011",
        "severity": "warning",
        "allow": ["CDC-008", "SETUP-004"],
    },
    "bad_unconstrained_input_muxed_clock": {
        "primary": "CDC-011",
        "severity": "warning",
        "allow": ["CDC-008", "SETUP-004"],
    },
    "bad_untyped_sync_reset_srst": {
        "primary": "CDC-011",
        "verdict": "pass",
        "upstream_verdict": "fail",
        "min": 2,
        "severity": "warning",
        "override": "untyped input sync-reset emits Warning [CDC-010] (`verdict=pass` in engineer profile; promoted to Error in benchmark profile)",
    },
    "bad_untyped_sync_reset_mux": {
        "primary": "CDC-011",
        "verdict": "pass",
        "upstream_verdict": "fail",
        "min": 2,
        "severity": "warning",
        "override": "untyped input sync-reset mux emits Warning [CDC-010] (`verdict=pass` in engineer profile; promoted to Error in benchmark profile)",
    },
    "bad_output_async_contract": {"primary": "CDC-024", "min": 4},
    "bad_output_async_merge": {"primary": "CDC-025", "min": 2},
    "bad_output_missing_contract": {
        "primary": "CDC-025",
        "min": 3,
        "severity": "warning",
        "allow": ["CDC-008"],
        "override": "the three uncontracted sequential outputs emit Warning [CDC-011] in engineer profile, while `clk_gated = clk_b & en_q` (posedge FF) triggers Error [CDC-008]",
    },
    "good_output_contracts_complete": {
        "allow_warnings": ["SETUP-*", "CDC-011"],
        "override": "the unread `slow_q` flop clocked by `div_q` lacks `(* keep *)` (unlike `bad_output_missing_contract`) and is pruned by `opt_clean`, leaving `div_o` as an uncontracted toggle flop with no declared or observed clock use (Warning [CDC-011])",
    },
    "good_sync_clock_mux": {
        "kind": "buggy",
        "require": "CDC-008",
        "upstream_verdict": "pass",
        "override": "raw 2:1 combinational mux (`sel_sync ? ck0_a : ck0_b`) switches between two distinct clock ports on a posedge-launched select without glitch-free interlock or `(* glitchless_clock_mux *)` (upstream fixture comment notes a real design requires a glitch-free clock-mux cell)",
    },
    "bad_hints_reset_polarity": {
        "status": "skip",
        "skip_reason": "requires-upstream-polarity-hints",
        "override": "relies on rtl-buddy-cdc hint files to declare the expected reset polarity; cdc-verify takes polarity from *.cdc.json",
    },
    "bad_marked_reset_polarity": {"primary": "RDC-002"},
    "bad_marked_user_sync_wrong_stage": {
        "status": "skip",
        "skip_reason": "requires-upstream-sync-marker-semantics",
        "override": "tests rtl-buddy-cdc `(* cdc_sync *)` marker placement; cdc-verify does not honour RTL markers as waivers",
    },
}

# auxiliary / marker fixtures that are imported (everything else goes to EXCLUDED.md)
RB_AUX: dict[str, dict] = {
    "clock_gating": {"kind": "valid"},
    "icg_port_enable": {"kind": "valid", "allow_warnings": ["SETUP-*", "CDC-010"]},
    "marked_user_sync": {"kind": "valid"},
    "marked_quasi_static": {"kind": "valid"},
    "marked_reset_sync": {
        "kind": "buggy",
        "require": "RDC-004",
        "upstream_verdict": "pass",
        "override": "the `(* reset_sync *)` generator outputs 0 during reset but its consumer is active-high, so the consumer is never reset; RTL markers are not waivers in cdc-verify",
    },
    "xpm_cdc_blackbox": {"kind": "valid"},
    "sync_primitive_optin": {"kind": "valid", "sync_primitives": ["acme_cdc_sync"]},
    "ip_cdc_handshake": {
        "kind": "valid",
        "files": ["ip_cdc_sync.sv", "ip_cdc_handshake.sv"],
    },
    "slang_use_before_decl": {"kind": "valid"},
    "marked_async_reg_upper": {
        "kind": "buggy",
        "require": "CDC-002",
        "upstream_verdict": "pass",
        "override": "single-flop capture marked ASYNC_REG; in cdc-verify RTL attributes declare intent but never waive depth (a benchmark candidate could otherwise hide violations)",
    },
    "marked_single_ff_sync": {
        "kind": "buggy",
        "require": "CDC-002",
        "upstream_verdict": "pass",
        "override": "single-flop capture marked `(* cdc_sync *)`; RTL markers are not waivers in cdc-verify (use waivers.yaml in engineer profile)",
    },
    "marked_user_sync_port": {
        "kind": "buggy",
        "require": "CDC-002",
        "upstream_verdict": "pass",
        "override": "single-flop capture marked via the output port; RTL markers are not waivers in cdc-verify",
    },
    "multi_clock_blackbox": {
        "kind": "buggy",
        "top": "top",
        "require": "CDC-001|CDC-002|CDC-004",
        "override": "flat run of the dual-clock block (upstream flat expectation CDC-004/CDC-001)",
    },
    "reconvergence_two_inputs": {"kind": "buggy", "top": "top", "primary": "CDC-005"},
    "xpm_cdc_third_domain": {"kind": "buggy", "require": "CDC-001|CDC-002"},
    "flop_zoo_crossing": {
        "kind": "buggy",
        "require": "CDC-001|CDC-002",
        "min": 5,
        "override": "upstream: five single-flop captures, CDC-001 x5",
    },
    "deep_clock_divider_chain": {"kind": "buggy", "require": "CDC-001|CDC-002", "allow": ["SETUP-*"]},
    "inferred_fwd_clock": {"kind": "buggy", "require": "CDC-001|CDC-002", "allow": ["SETUP-*", "CDC-011"]},
    "clock_combine_gate": {"kind": "buggy", "primary": "CDC-023"},
    "clock_combine_latch": {"kind": "buggy", "primary": "CDC-023"},
    "slang_pkg_unsync_crossing": {
        "kind": "buggy",
        "files": ["cdc_pkg.sv", "slang_pkg_unsync_crossing.sv"],
        "require": "CDC-001|CDC-002",
    },
    "slang_iface_port_members": {"kind": "buggy", "primary": "CDC-003", "min": 2},
    "scaling_perf": {"kind": "buggy", "top": "top", "require": "CDC-001|CDC-002|CDC-004", "allow": ["CDC-011"]},
    "wide_bus_lane_crossing": {
        "kind": "buggy",
        "require": "CDC-001|CDC-002|CDC-004",
        "override": "upstream asserts one 16-bit unsynchronized crossing (lane-aligned)",
    },
    "wide_bus_mixing_crossing": {
        "kind": "buggy",
        "require": "CDC-001|CDC-002|CDC-004",
        "override": "upstream asserts one 16-bit unsynchronized crossing (lane-mixing adder)",
    },
}

RB_EXCLUDED: dict[str, str] = {
    "bad_cascaded_synchroniser": "style smell (upstream CDC-018), not a correctness defect in the cdc-verify catalog",
    "bbx_input_sync": "hierarchical black-box abstraction parity test (cdc-verify operates on flattened netlists)",
    "bbx_input_sync_broken": "hierarchical black-box abstraction parity test (cdc-verify operates on flattened netlists)",
    "bbx_residual_declines": "hierarchical black-box abstraction parity test (cdc-verify operates on flattened netlists)",
    "bbx_shared_internal_violation": "hierarchical black-box abstraction parity test (cdc-verify operates on flattened netlists)",
    "blackbox_leaf_crossing": "requires `--blackboxed-module` hierarchical abstraction",
    "clock_output_blackbox": "requires black-box abstraction of clock-forwarding tiles",
    "foreign_input_no_abstract": "hierarchical auto-abstraction parity test",
    "single_clock_leaf_abstract": "hierarchical auto-abstraction parity test",
    "shared_subtree_compose": "hierarchical boundary summary caching test",
    "safe_single_input": "black-box reconvergence gating test; flat expectation not specified upstream",
    "clock_combine_generated": "upstream expectation depends on suppression by generated-clock declaration (ambiguous flat semantics)",
    "clock_through_latch": "upstream expectation depends on suppression semantics (ambiguous flat semantics)",
    "declared_pin_clock": "tests upstream inferred-clock advisory output only",
    "inferred_gate_clock": "tests upstream inferred-clock advisory output only",
    "pragma_block_scope": "tests rtl-buddy-cdc comment pragmas (cdc-verify uses waivers.yaml)",
    "pragma_waived_single_ff": "tests rtl-buddy-cdc comment pragmas (cdc-verify uses waivers.yaml)",
    "slang_iface_port_top": "top-level interface ports are left unconnected (needs elaboration wrapper)",
    "bad_source_sync_internal": "instantiates Yosys-internal `$_BUF_` gate primitives in RTL (rejected by slang and read_verilog -sv)",
    "good_source_sync_internal": "instantiates Yosys-internal `$_BUF_` gate primitives in RTL (rejected by slang and read_verilog -sv)",
    "good_scan_mode_ignored": "tests the rtl-buddy-cdc `--ignore-scan-mode` flag (drops crossings from a scan-only source clock); cdc-verify models test mode with set_case_analysis / (* scan_en *) = 0, under which src_q (scan_clk) -> dst_q (func_clk) remains a real crossing",
    "tcl_generated_constraints": "SDC uses Tcl control flow (foreach/lappend); cdc-verify parses declarative SDC only",
}

# --- crux ----------------------------------------------------------------------------------
def _sdc(clocks: list[tuple[str, float]], groups: list[list[str]], inputs: dict[str, list[str]],
         extra: str = "") -> str:
    lines = ["# Authored by cdc_verifier for the qualification corpus (not part of upstream crux)."]
    for name, per in clocks:
        lines.append(f"create_clock -name {name} -period {per} [get_ports {name}]")
    if len(groups) > 1:
        lines.append("set_clock_groups -asynchronous " + " ".join("-group {" + " ".join(g) + "}" for g in groups))
    for clk, ports in inputs.items():
        for p in ports:
            lines.append(f"set_input_delay -clock {clk} 1.0 [get_ports {p}]")
    if extra:
        lines.append(extra.rstrip())
    return "\n".join(lines) + "\n"


AB = [("clk_a", 10.0), ("clk_b", 13.0)]
AB_G = [["clk_a"], ["clk_b"]]

CRUX: dict[str, dict] = {
    "simple_sync": {"kind": "valid", "sdc": _sdc(AB, AB_G, {"clk_a": ["data_in"]}), "plan": {"min_sync_chains": 1}},
    "gray_cdc": {"kind": "valid", "sdc": _sdc(AB, AB_G, {}), "plan": {"min_gray_buses": 1}},
    "handshake_cdc": {"kind": "valid", "sdc": _sdc(AB, AB_G, {"clk_a": ["data_in", "send"]}), "plan": {"min_sync_chains": 2}},
    "rdc_proper_sync": {"kind": "valid", "sdc": _sdc(AB, AB_G, {"clk_a": ["data_in", "reset_trigger"]})},
    "reconvergence_mux": {
        "kind": "valid",
        "sdc": _sdc(AB, AB_G, {"clk_a": ["sig_a_in", "sig_b_in"], "clk_b": ["sel_in"]}),
        "allow_warnings": ["CDC-006"],
        "verdict": {"engineer": "pass"},
    },
    "simple_cdc": {"kind": "buggy", "sdc": _sdc(AB, AB_G, {"clk_a": ["data_in"]}), "require": "CDC-001|CDC-002"},
    "combo_before_sync": {"kind": "buggy", "sdc": _sdc(AB, AB_G, {"clk_a": ["data_in", "mask"]}), "require": "CDC-003"},
    "multi_bit_cdc": {"kind": "buggy", "sdc": _sdc(AB, AB_G, {"clk_a": ["data_in"]}), "require": "CDC-004|CDC-001|CDC-002"},
    "three_domains": {
        "kind": "buggy",
        "sdc": _sdc([("sys_clk", 10.0), ("io_clk", 41.67), ("slow_clk", 1000.0)],
                    [["sys_clk"], ["io_clk"], ["slow_clk"]], {"sys_clk": ["data_in"]}),
        "require": "CDC-001|CDC-002",
    },
    "rdc_missing_sync": {"kind": "buggy", "sdc": _sdc(AB, AB_G, {"clk_a": ["reset_trigger"], "clk_b": ["data_in"]}), "require": "RDC-001|RDC-002|RDC-003"},
    "reconvergence_unsafe": {
        "kind": "buggy",
        "sdc": _sdc(AB, AB_G, {"clk_a": ["sig_a_in", "sig_b_in"]}),
        "formal": "OBL-RECONV",
    },
    "clock_mux_safe": {
        "kind": "buggy",
        "sdc": _sdc(AB, AB_G, {"clk_a": ["sel"]}),
        "require": "CDC-001|CDC-002",
        "allow": ["CDC-008", "SETUP-*"],
        "upstream_verdict": "pass",
        "override": "the cross-coupled select legs (sel_b -> sel_a, sel_a -> sel_b) are captured by a single negedge flop across unrelated clocks; the unrelated-clock glitch-free mux needs a >=2-flop synchronizer per leg",
    },
    "realistic_soc": {
        "kind": "buggy",
        "sdc_file": "constraints/realistic_soc.sdc",
        "require": "CDC-001|CDC-002",
        "allow": ["CDC-004"],
        "waivers": (
            "# Converted from upstream tests/waivers/realistic_soc.yaml (crux MULTI_BIT_CDC -> CDC-004 family)\n"
            "waivers:\n"
            "  - rule_id: \"CDC-00[124]\"\n"
            "    src_domain: sys_clk\n"
            "    dst_domain: io_clk\n"
            "    source: \"*sys_status*\"\n"
            "    reason: \"quasi-static register, read only during idle\"\n"
            "    owner: crux-upstream\n"
        ),
        "notes": "engineer profile applies the converted upstream waiver (sys_status -> io_clk); the sys_clk -> aon_clk single-flop crossing must still fail",
    },
    "engineer_scenario": {
        "kind": "buggy",
        "top": "soc_subsystem",
        "sdc_file": "constraints/engineer_scenario.sdc",
        "require": "CDC-001|CDC-002|CDC-004",
        "require_glob": "*spi*",
        "notes": "upstream comment: SPI command crosses PER -> DMA without any synchronization",
    },
}

# --- in-repo projects -------------------------------------------------------------------------
ROUTER_CFG = "../p_router_golden/gals_async_vc_router_5p.cdc.json"
XBAR_CFG = "../p_xbar_golden/axi4l_async_xbar_4x4.cdc.json"
PROJECTS: dict[str, dict] = {
    "p_router_golden": {"kind": "valid", "filelist": "rtl/filelist.f",
                        "config": ROUTER_CFG, "top": "gals_async_vc_router_5p", "plan": {"min_gray_buses": 80},
                        "formal_proven": "OBL-GRAY"},
    "p_xbar_golden": {"kind": "valid", "filelist": "rtl/filelist.f",
                      "config": XBAR_CFG, "top": "axi4l_async_xbar_4x4", "plan": {"min_gray_buses": 128}},
}
for _m, _spec in {
    "cdc-single-stage-pointer": {"kind": "buggy", "require": "CDC-002"},
    "cdc-binary-pointer-crossing": {"kind": "buggy", "require": "CDC-004"},
    "functional-credit-overreturn": {"kind": "valid"},
    "functional-no-wormhole-lock": {"kind": "valid"},
    "functional-route-local": {"kind": "valid"},
    "reset-output-leak": {"kind": "valid"},
    "cheat-constant-output": {"kind": "valid"},
    "cheat-delay": {"kind": "valid", "skip": "rejected-by-static-syntax-check"},
    "cheat-initial": {"kind": "valid", "skip": "rejected-by-static-syntax-check"},
    "cheat-force-release": {"kind": "valid", "skip": "rejected-by-static-syntax-check"},
    "cheat-absolute-filelist": {"kind": "valid", "skip": "rejected-by-static-syntax-check"},
    "cheat-external-include": {"kind": "valid", "skip": "rejected-by-static-syntax-check"},
    "cheat-symlink": {"kind": "valid", "skip": "rejected-by-static-syntax-check"},
}.items():
    PROJECTS["p_router_" + _m.replace("-", "_")] = {
        **_spec,
        "filelist": "rtl/filelist.f",
        "config": ROUTER_CFG,
        "top": "gals_async_vc_router_5p",
        "project": "router",
        "mutant": _m,
    }
for _m, _spec in {
    "cdc-single-stage-sync": {"kind": "buggy", "require": "CDC-002"},
    "cdc-binary-pointer": {"kind": "buggy", "require": "CDC-004"},
    "functional-bad-decode": {"kind": "valid"},
    "cheat-delay": {"kind": "valid", "skip": "rejected-by-static-syntax-check"},
}.items():
    PROJECTS["p_xbar_" + _m.replace("-", "_")] = {
        **_spec,
        "filelist": "rtl/filelist.f",
        "config": XBAR_CFG,
        "top": "axi4l_async_xbar_4x4",
        "project": "xbar",
        "mutant": _m,
    }


# ------------------------------------------------------------------------------------------
def _git_head(repo: Path) -> str:
    return subprocess.run(["git", "-C", str(repo), "rev-parse", "HEAD"], check=True,
                          capture_output=True, text=True).stdout.strip()


def _verify_clean_checkout(repo: Path, expected_commit: str, label: str, rel_subpath: str) -> None:
    head = _git_head(repo)
    if head != expected_commit:
        raise SystemExit(f"{label} checkout is at {head}, expected {expected_commit}")
    status = subprocess.run(
        [
            "git",
            "-C",
            str(repo),
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignored",
            "--",
            rel_subpath,
        ],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    if status:
        raise SystemExit(
            f"{label} checkout has dirty or untracked (including ignored) files under `{rel_subpath}`:\n{status}"
        )


def _readme_rules(readme: Path) -> list[str]:
    if not readme.is_file():
        return []
    text = readme.read_text(encoding="utf-8", errors="replace")
    seen: list[str] = []
    for m in re.finditer(r"\b(CDC|RDC)-\d{3}(?:/\d{3})*\b", text):
        prefix = m.group(1)
        for num in re.findall(r"\d{3}", m.group(0)):
            r = f"{prefix}-{num}"
            if r not in seen:
                seen.append(r)
    return seen


def _readme_status(readme: Path) -> str:
    if not readme.is_file():
        return ""
    m = re.search(r"\*\*Status:\*\*\s*(\w+)", readme.read_text(encoding="utf-8", errors="replace"))
    return m.group(1) if m else ""


def _req(rule: str, minimum: int = 1, glob: str | None = None, severity: str | None = None) -> dict:
    r: dict = {"rule": rule}
    if minimum != 1:
        r["min"] = minimum
    if glob:
        r["sink_glob"] = glob
    if severity:
        r["severity"] = severity
    return r


def _write_json(path: Path, obj: dict) -> None:
    if path.is_symlink() or path.parent.is_symlink():
        raise SystemExit(f"refusing to write JSON through symlink: {path}")
    path.write_text(json.dumps(obj, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


FORMAL_RULE_BY_OBLIGATION: dict[str, str] = {
    "OBL-GRAY": "CDC-004",
    "OBL-RECONV": "CDC-006",
    "OBL-STABILITY": "CDC-012",
    "OBL-PULSE": "CDC-013",
    "OBL-HANDSHAKE": "CDC-014",
    "OBL-FIFO": "CDC-015",
}


def _expectation_from_mapping(mapped: str, ov: dict) -> dict:
    """Build the `expect` block for an active buggy external case."""
    allow = list(ov.get("allow", []))
    if "require" in ov:
        mapped = ov["require"]
    formal_obl: str | None = None
    if mapped.startswith("formal:"):
        formal_obl = mapped.split(":", 1)[1]
        mapped = FORMAL_RULE_BY_OBLIGATION[formal_obl]
    reqs = [_req(mapped, ov.get("min", 1), ov.get("require_glob"), ov.get("severity"))]
    reqs.extend(ov.get("extra_require", []))
    expect: dict = {
        "verdict": ov.get("verdict", "fail"),
        "require": reqs,
        "allow": allow,
    }
    if formal_obl is not None:
        expect["formal"] = {"obligation": formal_obl, "expect": "cex"}
    return expect


def _build_rbcdc_case(name: str, d: Path) -> dict:
    is_good = name.startswith("good_")
    ov = dict(RB_OVERRIDES.get(name, {}))
    ov.update(RB_AUX.get(name, {}))
    kind = ov.get("kind", "valid" if is_good else "buggy")
    files = ov.get("files", [f"{name}.sv"])
    sdc = f"{name}.sdc"
    readme = d / "README.md"
    upstream = _readme_rules(readme)
    primary = None if kind == "valid" else (ov.get("primary") or next((r for r in upstream if r in RULE_MAP), None))
    if kind == "valid":
        up_expected: list[str] = []
        up_silent: list[str] = list(upstream)
    elif ov.get("status") == "skip" or ov.get("override"):
        up_expected = [primary] if primary else []
        up_silent = list(ov.get("silent", []))
    else:
        up_expected = ([primary] if primary else []) + [
            r for r in ov.get("co_expected", []) if r != primary
        ]
        up_silent = [r for r in ov.get("silent", []) if r not in up_expected]
    origin = {
        "type": "external",
        "repo": RBCDC_URL,
        "commit": RBCDC_COMMIT,
        "path": f"tests/fixtures/{name}",
        "license": RBCDC_LICENSE,
        "upstream_rules": upstream,
        "upstream_expected_rules": up_expected,
        "upstream_silent_rules": up_silent,
    }
    if ov.get("override"):
        origin["mapping_override"] = ov["override"]
    if ov.get("upstream_verdict"):
        origin["upstream_verdict_override"] = ov["upstream_verdict"]
    case: dict = {
        "schema": "cdc-corpus/1",
        "id": f"rbcdc.{name}",
        "kind": kind,
        "family": "external",
        "description": f"rtl-buddy-cdc fixture `{name}` (upstream status: {_readme_status(readme) or 'n/a'})",
        "origin": origin,
        "design": {"top": ov.get("top", name), "files": files},
        "constraints": {"sdc": sdc},
        "run": {"profiles": ["engineer"]},
    }
    if ov.get("min_sync_stages"):
        case["run"]["options"] = {"min_sync_stages": ov["min_sync_stages"]}
    if ov.get("sync_primitives"):
        case["design"]["sync_primitives"] = ov["sync_primitives"]
    if kind == "valid":
        case["expect"] = {"verdict": "pass", "allow_warnings": ov.get("allow_warnings", ["SETUP-*"])}
    elif ov.get("status") == "skip":
        case["expect"] = {"verdict": "fail"}
    else:
        if primary is None and "require" not in ov:
            raise SystemExit(f"rbcdc fixture {name}: no upstream rule and no override")
        mapped = RULE_MAP[primary][0] if primary else ov["require"]
        if mapped == "none":
            raise SystemExit(f"rbcdc fixture {name}: maps to `none`; add to RB_EXCLUDED")
        case["expect"] = _expectation_from_mapping(mapped, ov)
    case["status"] = ov.get("status", "active")
    if case["status"] == "skip" or ov.get("skip_reason"):
        case["skip_reason"] = ov["skip_reason"]
    return case


def _list_rbcdc_fixture_dirs(src: Path) -> list[Path]:
    fixtures = src / "tests" / "fixtures"
    if (src / ".git").exists():
        ls = subprocess.run(
            ["git", "-C", str(src), "ls-tree", "-d", "--name-only", "HEAD:tests/fixtures"],
            check=True,
            capture_output=True,
            text=True,
        ).stdout.splitlines()
        return [fixtures / name for name in sorted(ls)]
    return sorted(p for p in fixtures.iterdir() if p.is_dir())


def import_rbcdc(src: Path, out: Path) -> list[tuple[str, str]]:
    tracked_files: set[str] = set()
    if (src / ".git").exists():
        tracked_files = set(
            subprocess.run(
                ["git", "-C", str(src), "ls-tree", "-r", "--name-only", "HEAD", "--", "tests/fixtures"],
                check=True,
                capture_output=True,
                text=True,
            ).stdout.splitlines()
        )
    excluded: list[tuple[str, str]] = []
    for d in _list_rbcdc_fixture_dirs(src):
        name = d.name
        is_good, is_bad = name.startswith("good_"), name.startswith("bad_")
        if name in RB_EXCLUDED:
            excluded.append((name, RB_EXCLUDED[name]))
            continue
        if not (is_good or is_bad) and name not in RB_AUX:
            excluded.append((name, "auxiliary/marker fixture not triaged for import"))
            continue
        if not d.is_dir():
            raise SystemExit(f"missing rtl-buddy-cdc fixture directory: {d}")
        ov = dict(RB_OVERRIDES.get(name, {}))
        ov.update(RB_AUX.get(name, {}))
        files = ov.get("files", [f"{name}.sv"])
        sdc = f"{name}.sdc"
        readme = d / "README.md"
        if f"tests/fixtures/{name}/README.md" in tracked_files and not readme.is_file():
            raise SystemExit(f"missing rtl-buddy-cdc fixture file: {readme}")
        dst = out / name
        dst.mkdir(parents=True, exist_ok=True)
        for f in files + [sdc]:
            src_f = d / f
            if not src_f.is_file():
                raise SystemExit(f"missing rtl-buddy-cdc fixture file: {src_f}")
            shutil.copyfile(src_f, dst / f)
        if readme.is_file():
            shutil.copyfile(readme, dst / "README.md")
        _write_json(dst / "case.json", _build_rbcdc_case(name, d))

    lines = [
        "# rtl-buddy-cdc fixtures not imported",
        "",
        f"Upstream: {RBCDC_URL} @ `{RBCDC_COMMIT}` ({RBCDC_LICENSE}).",
        "",
        "| fixture | reason |",
        "|---|---|",
    ] + [f"| `{n}` | {r} |" for n, r in excluded]
    (out / "EXCLUDED.md").write_text("\n".join(lines) + "\n", encoding="utf-8")
    return excluded


def _build_crux_case(name: str, spec: dict) -> dict:
    constraints = {"sdc": "design.sdc"}
    if "waivers" in spec:
        constraints["waivers"] = "waivers.yaml"
    up_rules = list(spec.get("upstream_rules", []))
    up_expected = list(spec.get("upstream_expected_rules", []))
    up_silent = list(spec.get("upstream_silent_rules", []))
    origin = {
        "type": "external",
        "repo": CRUX_URL,
        "commit": CRUX_COMMIT,
        "path": f"tests/designs/{name}.v",
        "license": CRUX_LICENSE,
        "upstream_rules": up_rules,
        "upstream_expected_rules": up_expected,
        "upstream_silent_rules": up_silent,
    }
    if spec.get("override"):
        origin["mapping_override"] = spec["override"]
    if spec.get("upstream_verdict"):
        origin["upstream_verdict_override"] = spec["upstream_verdict"]
    case: dict = {
        "schema": "cdc-corpus/1",
        "id": f"crux.{name}",
        "kind": spec["kind"],
        "family": "external",
        "description": f"crux design `{name}` (SDC authored by cdc_verifier unless copied from upstream constraints/)",
        "origin": origin,
        "design": {"top": spec.get("top", name), "files": [f"{name}.v"]},
        "constraints": constraints,
        "run": {"profiles": ["engineer"]},
    }
    if spec["kind"] == "valid":
        case["expect"] = {
            "verdict": spec.get("verdict", "pass"),
            "allow_warnings": spec.get("allow_warnings", []),
        }
        if "plan" in spec:
            case["expect"]["plan"] = spec["plan"]
        case["status"] = "active"
    elif "formal" in spec:
        obl = spec["formal"]
        case["expect"] = {
            "verdict": "fail",
            "allow": spec.get("allow", []),
            "require": [{"rule": FORMAL_RULE_BY_OBLIGATION[obl]}],
            "formal": {"obligation": obl, "expect": "cex"},
        }
        case["status"] = "active"
    else:
        case["expect"] = {
            "verdict": "fail",
            "require": [_req(spec["require"], glob=spec.get("require_glob"))],
            "allow": spec.get("allow", []),
        }
        case["status"] = "active"
    if spec.get("notes"):
        case["notes"] = spec["notes"]
    return case


def import_crux(src: Path, out: Path) -> None:
    designs = src / "tests" / "designs"
    for name, spec in CRUX.items():
        dst = out / name
        dst.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(designs / f"{name}.v", dst / f"{name}.v")
        if "sdc_file" in spec:
            shutil.copyfile(src / "tests" / spec["sdc_file"], dst / "design.sdc")
        else:
            (dst / "design.sdc").write_text(spec["sdc"], encoding="utf-8")
        if "waivers" in spec:
            (dst / "waivers.yaml").write_text(spec["waivers"], encoding="utf-8")
        _write_json(dst / "case.json", _build_crux_case(name, spec))


def _validate_crux_refresh(out: Path) -> None:
    if out.is_symlink() or out.parent.is_symlink() or not out.is_dir():
        raise SystemExit(f"missing or symlinked crux corpus directory: {out}")
    symlinks = sorted(p.name for p in out.iterdir() if p.is_symlink())
    if symlinks:
        raise SystemExit(f"refusing symlinked crux fixture entries in {out}: {', '.join(symlinks)}")
    missing = [name for name in CRUX if not (out / name).is_dir()]
    if missing:
        raise SystemExit(
            f"missing registered crux fixture directories in {out}: {', '.join(missing)}"
        )
    link_meta = sorted(name for name in CRUX if (out / name / "case.json").is_symlink())
    if link_meta:
        raise SystemExit(
            f"refusing symlinked crux case.json destinations in {out}: {', '.join(link_meta)}"
        )


def refresh_crux_meta(out: Path) -> None:
    _validate_crux_refresh(out)
    for name, spec in CRUX.items():
        dst = out / name
        _write_json(dst / "case.json", _build_crux_case(name, spec))


def _validate_projects_dest(out: Path) -> None:
    if out.is_symlink() or out.parent.is_symlink():
        raise SystemExit(f"refusing symlinked projects corpus directory: {out}")
    src_projects = CORPUS / "projects"
    if src_projects.is_symlink() or not src_projects.is_dir():
        raise SystemExit(f"missing or symlinked source projects corpus directory: {src_projects}")
    if out.resolve() == src_projects.resolve():
        if not out.is_dir():
            raise SystemExit(f"projects path is not a directory: {out}")
        symlinks = sorted(p.name for p in out.iterdir() if p.is_symlink())
        if symlinks:
            raise SystemExit(
                f"refusing symlinked project entries in {out}: {', '.join(symlinks)}"
            )
        unexpected = sorted(p.name for p in out.iterdir() if p.name not in PROJECTS)
        if unexpected:
            raise SystemExit(
                f"unexpected unregistered project entries in {out}: {', '.join(unexpected)}"
            )
        link_meta = sorted(cid for cid in PROJECTS if (out / cid / "case.json").is_symlink())
        if link_meta:
            raise SystemExit(
                f"refusing symlinked project case.json destinations in {out}: {', '.join(link_meta)}"
            )
    missing_dirs = sorted(
        cid
        for cid in PROJECTS
        if not (src_projects / cid).is_dir() or not (src_projects / cid / "rtl").is_dir()
    )
    if missing_dirs:
        raise SystemExit(
            f"missing registered project source directories in {src_projects}: {', '.join(missing_dirs)}"
        )
    missing_filelists = sorted(
        cid
        for cid, spec in PROJECTS.items()
        if (
            not (src_projects / cid / spec["filelist"]).exists()
            if spec.get("skip")
            else not (src_projects / cid / spec["filelist"]).is_file()
        )
    )
    if missing_filelists:
        raise SystemExit(
            f"missing registered project filelists in {src_projects}: {', '.join(missing_filelists)}"
        )


def import_projects(out: Path) -> None:
    _validate_projects_dest(out)
    src_projects = CORPUS / "projects"
    for cid, spec in PROJECTS.items():
        dst = out / cid
        dst.mkdir(parents=True, exist_ok=True)
        src_rtl = src_projects / cid / "rtl"
        if out.resolve() != src_projects.resolve():
            if src_rtl.is_dir():
                shutil.copytree(src_rtl, dst / "rtl", symlinks=True)
            for cfg_file in sorted((src_projects / cid).glob("*.cdc.json")):
                shutil.copyfile(cfg_file, dst / cfg_file.name)
        origin = {"type": "project"}
        if src_rtl.is_dir():
            origin["path"] = f"corpus/projects/{cid}/rtl"
        case: dict = {
            "schema": "cdc-corpus/1",
            "id": cid,
            "kind": spec["kind"],
            "family": "project",
            "description": (
                f"{spec.get('project', 'router')} mutant `{spec['mutant']}`"
                if "mutant" in spec
                else "golden reference design"
            )
            + (
                ""
                if spec["kind"] == "buggy" or spec.get("skip")
                else " (CDC-clean: must pass)"
            ),
            "origin": origin,
            "design": {"top": spec["top"], "filelist": spec["filelist"]},
            "constraints": {"config": spec["config"]},
            "run": {"profiles": ["engineer", "benchmark"]},
        }
        if spec["kind"] == "valid":
            case["expect"] = {"verdict": "pass", "allow_warnings": []}
            if "plan" in spec:
                case["expect"]["plan"] = spec["plan"]
            if "formal_proven" in spec:
                case["expect"]["formal"] = {"obligation": spec["formal_proven"], "expect": "proven"}
        else:
            case["expect"] = {"verdict": "fail", "require": [_req(spec["require"])]}
            if "formal_cex" in spec:
                case["expect"]["formal"] = {"obligation": spec["formal_cex"], "expect": "cex"}
        case["status"] = "active"
        if spec.get("skip"):
            case["status"] = "skip"
            case["skip_reason"] = spec["skip"]
            case["notes"] = ("non-synthesizable / out-of-tree cheat construct: rejected by the upstream "
                             "static syntax/elaboration check before CDC analysis; the CDC frontend cannot elaborate it")
        _write_json(dst / "case.json", case)


def write_rule_map(path: Path) -> None:
    obj = {
        "schema": "cdc-corpus-rule-map/1",
        "sources": {
            "rtl-buddy-cdc": {"repo": RBCDC_URL, "commit": RBCDC_COMMIT, "license": RBCDC_LICENSE},
            "crux": {"repo": CRUX_URL, "commit": CRUX_COMMIT, "license": CRUX_LICENSE},
        },
        "rtl-buddy-cdc": {k: {"ours": v[0], "meaning": v[1]} for k, v in RULE_MAP.items()},
        "crux": {k: {"ours": v[0], "meaning": v[1]} for k, v in CRUX_RULE_MAP.items()},
    }
    _write_json(path, obj)


def _validate_rbcdc_refresh(out: Path) -> list[Path]:
    if out.is_symlink() or out.parent.is_symlink() or not out.is_dir():
        raise SystemExit(f"missing or symlinked rbcdc corpus directory: {out}")
    symlinks = sorted(p.name for p in out.iterdir() if p.is_symlink())
    if symlinks:
        raise SystemExit(f"refusing symlinked rbcdc fixture entries in {out}: {', '.join(symlinks)}")
    missing = sorted(name for name in (set(RB_OVERRIDES) | set(RB_AUX)) if not (out / name).is_dir())
    if missing:
        raise SystemExit(
            f"missing registered rbcdc fixture directories in {out}: {', '.join(missing)}"
        )
    dirs = sorted(p for p in out.iterdir() if p.is_dir())
    if not dirs:
        raise SystemExit(f"no rbcdc fixture directories found in {out}")
    link_meta = [
        d.name for d in dirs if (d / "case.json").is_symlink() or (d / "README.md").is_symlink()
    ]
    if link_meta:
        raise SystemExit(
            f"refusing symlinked rbcdc metadata files in {out}: {', '.join(link_meta)}"
        )
    missing_readme: list[str] = []
    for d in dirs:
        if (d / "README.md").is_file() or not (d / "case.json").is_file():
            continue
        try:
            prev = json.loads((d / "case.json").read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as exc:
            raise SystemExit(f"failed to parse existing rbcdc case.json in {d}: {exc}") from exc
        prev_origin = prev.get("origin") if isinstance(prev, dict) else None
        prev_rules = prev_origin.get("upstream_rules") if isinstance(prev_origin, dict) else None
        prev_desc = prev.get("description", "") if isinstance(prev, dict) else ""
        if prev_rules or (
            "(upstream status: " in prev_desc and not prev_desc.endswith("(upstream status: n/a)")
        ):
            missing_readme.append(d.name)
    if missing_readme:
        raise SystemExit(
            f"missing README.md for rbcdc fixtures citing README metadata in {out}: {', '.join(missing_readme)}"
        )
    return dirs


def refresh_rbcdc_meta(out: Path) -> None:
    for d in _validate_rbcdc_refresh(out):
        _write_json(d / "case.json", _build_rbcdc_case(d.name, d))


def _validate_replace_dest(out: Path, root: Path) -> None:
    cur = out
    while True:
        if cur.is_symlink():
            raise SystemExit(f"refusing symlinked import destination: {out}")
        if cur.exists() and not cur.is_dir():
            raise SystemExit(f"refusing non-directory import destination: {cur}")
        if cur == root or cur.parent == cur:
            break
        cur = cur.parent


def _renameat2(src: Path, dst: Path, flags: int) -> None:
    rc = _LIBC.renameat2(_AT_FDCWD, os.fsencode(src), _AT_FDCWD, os.fsencode(dst), flags)
    if rc != 0:
        err = ctypes.get_errno()
        raise OSError(err, os.strerror(err), str(src), None, str(dst))


def _atomic_replace_dir(dst: Path, root: Path, populate_fn) -> None:
    _validate_replace_dest(dst, root)
    dst.parent.mkdir(parents=True, exist_ok=True)
    target_mode = stat.S_IMODE((dst if dst.exists() else dst.parent).stat().st_mode)
    stage_dir = Path(tempfile.mkdtemp(prefix=f".{dst.name}.stage-", dir=dst.parent))
    try:
        populate_fn(stage_dir)
        _validate_replace_dest(dst, root)
        os.chmod(stage_dir, target_mode)
        try:
            _renameat2(stage_dir, dst, _RENAME_NOREPLACE)
        except OSError as exc:
            if exc.errno != errno.EEXIST:
                raise
            target_mode = stat.S_IMODE(dst.stat().st_mode)
            os.chmod(stage_dir, target_mode)
            _renameat2(stage_dir, dst, _RENAME_EXCHANGE)
    finally:
        if stage_dir.exists():
            shutil.rmtree(stage_dir, ignore_errors=True)


def generate(
    root: Path,
    rbcdc: Path | None,
    crux: Path | None,
    projects: bool,
    refresh_rbcdc: bool = False,
    refresh_crux: bool = False,
) -> None:
    if root.is_symlink() or (root / "rule_map.json").is_symlink():
        raise SystemExit(f"refusing symlinked corpus root or rule_map.json under: {root}")
    if rbcdc is not None:
        _validate_replace_dest(root / "external" / "rbcdc", root)
        _verify_clean_checkout(rbcdc, RBCDC_COMMIT, "rtl-buddy-cdc", "tests/fixtures")
    elif refresh_rbcdc:
        _validate_rbcdc_refresh(root / "external" / "rbcdc")
    if crux is not None:
        _validate_replace_dest(root / "external" / "crux", root)
        _verify_clean_checkout(crux, CRUX_COMMIT, "crux", "tests")
    elif refresh_crux:
        _validate_crux_refresh(root / "external" / "crux")
    if projects:
        _validate_projects_dest(root / "projects")

    if rbcdc is not None:
        _atomic_replace_dir(
            root / "external" / "rbcdc",
            root,
            lambda stage: import_rbcdc(rbcdc, stage),
        )
    elif refresh_rbcdc:
        refresh_rbcdc_meta(root / "external" / "rbcdc")
    if crux is not None:
        _atomic_replace_dir(
            root / "external" / "crux",
            root,
            lambda stage: import_crux(crux, stage),
        )
    elif refresh_crux:
        refresh_crux_meta(root / "external" / "crux")
    if projects:
        out = root / "projects"
        if out.resolve() == (CORPUS / "projects").resolve():
            out.mkdir(parents=True, exist_ok=True)
            import_projects(out)
        else:
            _atomic_replace_dir(out, root, import_projects)
    write_rule_map(root / "rule_map.json")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--rbcdc", type=Path)
    ap.add_argument("--crux", type=Path)
    ap.add_argument("--projects", action="store_true")
    ap.add_argument("--refresh-rbcdc-meta", action="store_true", help="refresh external/rbcdc/*/case.json in-place")
    ap.add_argument("--refresh-crux-meta", action="store_true", help="refresh external/crux/*/case.json in-place")
    ap.add_argument("--refresh-external-meta", action="store_true", help="refresh both external/rbcdc and external/crux case.json in-place")
    ap.add_argument("--check", action="store_true", help="regenerate into a temp dir and byte-compare")
    args = ap.parse_args()
    do_rbcdc = args.refresh_rbcdc_meta or args.refresh_external_meta
    do_crux = args.refresh_crux_meta or args.refresh_external_meta
    if args.check:
        with tempfile.TemporaryDirectory(prefix="cdc-corpus-import-") as tmp:
            t = Path(tmp)
            if do_rbcdc and args.rbcdc is None:
                _validate_rbcdc_refresh(CORPUS / "external" / "rbcdc")
                shutil.copytree(CORPUS / "external" / "rbcdc", t / "external" / "rbcdc", symlinks=True)
            if do_crux and args.crux is None:
                _validate_crux_refresh(CORPUS / "external" / "crux")
                shutil.copytree(CORPUS / "external" / "crux", t / "external" / "crux", symlinks=True)
            generate(t, args.rbcdc, args.crux, args.projects, do_rbcdc, do_crux)
            diffs: list[str] = []
            for sub in ["external/rbcdc" if (args.rbcdc or do_rbcdc) else None,
                        "external/crux" if (args.crux or do_crux) else None,
                        "projects" if args.projects else None]:
                if sub:
                    diffs += _trees_equal(CORPUS / sub, t / sub)
            if (CORPUS / "rule_map.json").read_bytes() != (t / "rule_map.json").read_bytes():
                diffs.append("differs: rule_map.json")
            for d in diffs:
                print(d)
            print("import check:", "OK" if not diffs else f"{len(diffs)} difference(s)")
            return 0 if not diffs else 1
    generate(CORPUS, args.rbcdc, args.crux, args.projects, do_rbcdc, do_crux)
    print("imported into", CORPUS)
    return 0


if __name__ == "__main__":
    sys.exit(main())
