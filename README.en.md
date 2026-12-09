![cdc-verify](docs/assets/logo-banner.drawio.png)

[简体中文](README.md) · **English**

`cdc-verify` is a Verilog / SystemVerilog Clock Domain Crossing (CDC) and Reset Domain Crossing (RDC) checker built on Yosys and SymbiYosys. It combines structural netlist checks, multi-clock formal verification, and metastability simulation.

## Installation

Supported on **Linux** (`x86_64` / `aarch64`) with a Rust toolchain.

At runtime, `cdc-verify` looks up the following open-source EDA tools from `PATH` or `OSS_CAD_SUITE=/path/to/oss-cad-suite` ([OSS CAD Suite](https://github.com/YosysHQ/oss-cad-suite-build) ships all of them):

- **Required**: `yosys`, `sby`, `bitwuzla` (or `z3`), `iverilog`, `vvp`
- **Optional**: `yosys-slang` (`slang.so` plugin for full SystemVerilog support; falls back to Yosys's built-in frontend when absent), `verilator` (2-state `--timing` simulation backend)

Build and check tool discovery:

```bash
cargo build --release -j 3
./target/release/cdc-verify doctor
```

## Quick Start

[`examples/`](examples/) includes three self-contained examples (a dual-clock async FIFO, a handshake protocol bug, and a JSON config + `waivers.yaml` setup). Using [`examples/async_fifo/`](examples/async_fifo/), its `design.sdc` file is:

```tcl
create_clock -name wclk -period 10.0 [get_ports wclk]
create_clock -name rclk -period 13.0 [get_ports rclk]
set_clock_groups -asynchronous -group {wclk} -group {rclk}
set_input_delay -clock wclk 1.0 [get_ports {wrst_n winc wdata}]
set_input_delay -clock rclk 1.0 [get_ports {rrst_n rinc}]
```

Run structural checks, formal verification, and metastability simulation:

```bash
./target/release/cdc-verify verify \
  --sdc examples/async_fifo/design.sdc \
  --top async_fifo \
  examples/async_fifo/async_fifo.sv
```

```text
=== CDC/RDC Structural Report: async_fifo ===
Profile : Engineer | Verdict: Pass (CDC/RDC checks passed (0 warning(s), 0 suppressed))
Census  : 11 FFs (11 assigned, 0 unassigned) | 0 latches | 1 memories | 0 reset-sync
Schemes : 8 sync chains | 2 sync buses (2 Gray) | 1 qualified payloads | 0 reconvergences | 0 unclassified

Domain Crossings:
      rclk -> wclk     | chains=4    buses=1   payloads=0    reconv=0   violations=0
      wclk -> rclk     | chains=4    buses=1   payloads=1    reconv=0   violations=0

Formal  : 3 obligations (2 classes, 1 reduced) | proven=0 bounded=3 cex=0 timeout=0 unknown=0 err=0
  [BoundedPass] OBL-GRAY:1 (rclk -> wclk) rptr_sync2 [smtbmc/bitwuzla(cut)(cut+cov)]
  [BoundedPass] OBL-GRAY:2 (wclk -> rclk) wptr_sync2 [smtbmc/bitwuzla(cut)]
  [BoundedPass] OBL-FIFO:1 (wclk -> rclk) \mem [smtbmc/bitwuzla]

Dynamic : Pass [iverilog] | cycles=2000 seeds=2 | jitter=8 x_win=0 mons=3 hits=14972 viols=0

Findings: 0 error(s), 0 warning(s), 0 info(s), 0 suppressed
```

Run individual passes as needed:

```bash
# Static structural lint only
cdc-verify lint --sdc design.sdc -F filelist.f --top chip_top

# Register a custom synchronizer module and filter known findings with a waiver file
cdc-verify lint --sdc design.sdc -F filelist.f --top chip_top \
  --sync-primitive my_sync_2ff --waivers waivers.yaml

# Multi-clock formal verification only
cdc-verify prove --sdc design.sdc -F filelist.f --top chip_top

# Emit a netlist with metastability jitter and X injection for an existing testbench
cdc-verify inject --sdc design.sdc --top chip_top chip_top.sv -o chip_top_cdc.sv
```

## Features

- **Structural Checks (`setup` / `lint`)**: Reads `.sdc` (`create_clock`, `create_generated_clock`, `set_clock_groups`, `set_case_analysis`, `set_false_path`) or `*.cdc.json` and traces clock and reset trees to every flip-flop. Recognizes multi-stage synchronizers, reset synchronizers, enable-gated MCP buses, `xpm_cdc_*`, and `--sync-primitive` modules; checks for missing synchronizers, combinational logic before stage-1 flops, stage-1 fanout, cross-domain latches, and unsynchronized async resets.
- **Formal Verification (`prove` / `lint --formal`)**: Runs `SymbiYosys` (`smtbmc` / `abc pdr`) on protocol properties that static netlist checks cannot verify, including single-bit-change Gray buses, reconvergence under 0/1-cycle skew, payload stability during destination capture, fast-to-slow pulse capture, Req/Ack or Valid/Ready handshakes, and async FIFO full/empty bounds. Writes `.vcd` counterexamples on failure.
- **Metastability & `X` Simulation (`lint --dynamic` / `inject`)**: Inserts 0/1-cycle random delay jitter on stage-1 synchronizers, 4-state `1'bx` transition-window injectors, and internal protocol checks without altering top-level module ports. Runs under a built-in harness (`iverilog` / `verilator --timing`) or an external testbench (`--tb-cmd` / `inject`).
- **Reports & Filtering**: Outputs `text`, `json`, `md`, or `sarif`, plus Graphviz `.dot` crossing graphs (`--emit-dot`). Supports YAML waivers (`--emit-waiver-template`, `--waivers`), diffing against a previous JSON report to show only new findings (`--baseline`), and a strict mode (`--profile benchmark`) that ignores RTL attributes and waivers.

## Subcommands

| Subcommand | Description | Example |
|---|---|---|
| `doctor` | Check installed EDA tools and versions | `cdc-verify doctor` |
| `setup` | Audit clock/reset tree coverage and `SETUP-001..005` | `cdc-verify setup --sdc design.sdc -F filelist.f --top top` |
| `lint` | Run structural CDC/RDC checks (optionally with `--formal` / `--dynamic`) | `cdc-verify lint --sdc design.sdc -F filelist.f --top top` |
| `prove` | Run standalone multi-clock formal verification | `cdc-verify prove --sdc design.sdc -F filelist.f --top top` |
| `verify` | Run structural checks, formal verification, and simulation in sequence | `cdc-verify verify --sdc design.sdc -F filelist.f --top top` |
| `inject` | Emit a simulation netlist with sync jitter, `X` injection, and checkers | `cdc-verify inject --top top --sdc design.sdc dut.sv -o dut_cdc.sv` |
| `analyze` | Run `lint` on a pre-elaborated Yosys JSON netlist (`--netlist`) | `cdc-verify analyze --netlist netlist.json --config cfg.cdc.json` |
| `validate-config` | Validate a `*.cdc.json` config file | `cdc-verify validate-config examples/multi_clock_bus/cdc_config.json` |
| `qualify` | Run the RTL test cases under `corpus/` | `cdc-verify qualify --corpus corpus --jobs 3` |

## Rules

| Code | Category | Description |
|---|---|---|
| `SETUP-001..005` | Setup | Flop without an assigned clock (`001`), invalid clock or SDC (`002`), unconstrained top-level input (`003`), multi-clock or async-load flop (`004`), inferred latch (`005`) |
| `CDC-001` / `CDC-002` | Structural | Unsynchronized domain crossing (`001`) / too few synchronizer stages (`002`) |
| `CDC-003` / `CDC-005` | Structural | Combinational logic before stage-1 flop (`003`) / stage-1 fanout, inter-stage logic, or mixed clock edges (`005`) |
| `CDC-004` (`OBL-GRAY`) | Structural / Formal / Sim | Multi-bit bus synchronized directly without single-bit-change Gray encoding |
| `CDC-006` (`OBL-RECONV`) | Structural / Formal / Sim | Independently synchronized paths reconverge unsafely under 0/1-cycle skew |
| `CDC-007..011` / `CDC-BBX` | Structural | Invalid multi-bit data crossing (`007`), clock-network glitch or clock used as data (`008`), cross-domain signal feeding a latch (`009`), unconstrained input sampled by multiple domains (`010`), top-level output domain mismatch or async domain mix (`011`), unrecognized blackbox or unflattened cell (`BBX`) |
| `CDC-012` (`OBL-STABILITY`) | Formal / Sim | Source data changes while the destination capture window is active |
| `CDC-013` (`OBL-PULSE`) | Formal / Sim | Fast-to-slow pulse missed across a clock boundary |
| `CDC-014` (`OBL-HANDSHAKE`) | Formal / Sim | Req/Ack or Valid/Ready cross-domain handshake error |
| `CDC-015` (`OBL-FIFO`) | Formal / Sim | Async FIFO full/empty check fails (overflow or underflow) |
| `RDC-001..005` | Reset (RDC) | Path across distinct async reset domains (`001`), async reset used in another clock domain without a reset synchronizer (`002`), combinational logic or data flop driving an async reset pin (`003`), reset polarity mismatch (`004`), reset synchronizer tied to its active reset level (`005`) |

## Project Layout

```text
cdc_verifier/
├── Cargo.toml                  # Rust crate (`cdc_verifier` library & `cdc-verify` CLI)
├── LICENSE-MIT / LICENSE-APACHE# MIT and Apache-2.0 licenses
├── README.md / README.en.md    # Chinese (default) and English documentation
├── rust/src/                   # Verifier source (frontend, IR, setup, structural, formal, dynamic)
├── examples/                   # Runnable examples (async FIFO, handshake bug, JSON config + waivers)
├── schemas/                    # JSON Schemas for `*.cdc.json` and JSON reports
├── docs/                       # Architecture notes (`ARCHITECTURE.md`) and logo files
├── corpus/                     # 370 positive/negative RTL test cases and comparison scripts
└── tests/                      # Unit and integration tests
```

## Development & Testing

Running the full test suite also requires `python3` (>= 3.10), `git`, `verilator`, and `yosys-slang` (tests and child EDA processes use at most 3 CPU cores):

```bash
cargo clippy --all-targets -j 3 -- -D warnings
cargo build --release -j 3
cargo test -j 3 -- --test-threads=3
./target/release/cdc-verify qualify --corpus corpus --jobs 3
```

See [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) for internal design notes and [`corpus/README.md`](corpus/README.md) for the RTL test suite layout.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) (`MIT OR Apache-2.0`), at your option. Third-party RTL test fixtures under `corpus/external/` retain their upstream BSD-3-Clause and Apache-2.0 licenses; see [`corpus/THIRD_PARTY_NOTICES.md`](corpus/THIRD_PARTY_NOTICES.md).
