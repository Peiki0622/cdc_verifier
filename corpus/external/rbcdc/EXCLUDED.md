# rtl-buddy-cdc fixtures not imported

Upstream: https://github.com/rtl-buddy/rtl-buddy-cdc @ `4325532c08933781e063868a724a81d4748c5d8c` (BSD-3-Clause).

| fixture | reason |
|---|---|
| `bad_cascaded_synchroniser` | style smell (upstream CDC-018), not a correctness defect in the cdc-verify catalog |
| `bad_source_sync_internal` | instantiates Yosys-internal `$_BUF_` gate primitives in RTL (rejected by slang and read_verilog -sv) |
| `bbx_input_sync` | hierarchical black-box abstraction parity test (cdc-verify operates on flattened netlists) |
| `bbx_input_sync_broken` | hierarchical black-box abstraction parity test (cdc-verify operates on flattened netlists) |
| `bbx_residual_declines` | hierarchical black-box abstraction parity test (cdc-verify operates on flattened netlists) |
| `bbx_shared_internal_violation` | hierarchical black-box abstraction parity test (cdc-verify operates on flattened netlists) |
| `blackbox_leaf_crossing` | requires `--blackboxed-module` hierarchical abstraction |
| `clock_combine_generated` | upstream expectation depends on suppression by generated-clock declaration (ambiguous flat semantics) |
| `clock_output_blackbox` | requires black-box abstraction of clock-forwarding tiles |
| `clock_through_latch` | upstream expectation depends on suppression semantics (ambiguous flat semantics) |
| `declared_pin_clock` | tests upstream inferred-clock advisory output only |
| `foreign_input_no_abstract` | hierarchical auto-abstraction parity test |
| `good_scan_mode_ignored` | tests the rtl-buddy-cdc `--ignore-scan-mode` flag (drops crossings from a scan-only source clock); cdc-verify models test mode with set_case_analysis / (* scan_en *) = 0, under which src_q (scan_clk) -> dst_q (func_clk) remains a real crossing |
| `good_source_sync_internal` | instantiates Yosys-internal `$_BUF_` gate primitives in RTL (rejected by slang and read_verilog -sv) |
| `inferred_gate_clock` | tests upstream inferred-clock advisory output only |
| `pragma_block_scope` | tests rtl-buddy-cdc comment pragmas (cdc-verify uses waivers.yaml) |
| `pragma_waived_single_ff` | tests rtl-buddy-cdc comment pragmas (cdc-verify uses waivers.yaml) |
| `safe_single_input` | black-box reconvergence gating test; flat expectation not specified upstream |
| `shared_subtree_compose` | hierarchical boundary summary caching test |
| `single_clock_leaf_abstract` | hierarchical auto-abstraction parity test |
| `slang_iface_port_top` | top-level interface ports are left unconnected (needs elaboration wrapper) |
| `tcl_generated_constraints` | SDC uses Tcl control flow (foreach/lappend); cdc-verify parses declarative SDC only |
