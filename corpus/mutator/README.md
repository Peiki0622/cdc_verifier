# Deterministic CDC/RDC Mutator

Generates the `corpus/buggy/generated/` partition deterministically from the 12 annotated
seed designs in `corpus/valid/` (`seeds.json`), using explicit `//@mut` and
`//@mut-begin` / `//@mut-end` anchors.

## Operators (`M01..M12`)

| Op | Name | Target defect | Expected rule |
|---|---|---|---|
| `M01` | `drop_stage` | Bypass stage-1 of a 2-FF sync chain | `CDC-002` / `CDC-005` |
| `M02` | `comb_before_sync` | Insert `&` / `|` / `^` / `?:` combinational logic before stage-1 | `CDC-003` |
| `M03` | `stage1_fanout` | Fan out metastable stage-1 to another destination consumer | `CDC-005` |
| `M04` | `stage_corrupt` | Insert logic between stages, flip stage-2 to `negedge`, or gate stage-2 | `CDC-005` |
| `M05` | `gray_remove` | Replace Gray encoder `b ^ (b >> 1)` with binary `b` | `CDC-004` |
| `M06` | `bus_raw_sync` | Replace qualified payload capture with raw per-bit 2-FF sync | `CDC-004` |
| `M07` | `qualifier_bypass` | Capture cross-domain payload unconditionally without qualifier | `CDC-001` |
| `M08` | `clock_misuse` | Sample clock as data, posedge-gate a clock, or raw mux clocks | `CDC-008` |
| `M09` | `latch_capture` | Replace stage-1 flip-flop with transparent latch | `CDC-009` |
| `M10` | `reset_sync_remove` | Bypass reset sync, drive foreign reset, or split async reset domain | `RDC-001` / `RDC-002` |
| `M11` | `reset_data_drive` | Combinational gate on async reset or inverted consumer polarity | `RDC-003` / `RDC-004` |
| `M12` | `semantic` | Protocol defects (`OBL-PULSE` / `OBL-FIFO` / `OBL-HANDSHAKE` / `OBL-RECONV`) | `CDC-006` / `CDC-013` / `CDC-014` / `CDC-015` |

## Usage

```bash
# Write generated mutants to corpus/buggy/generated/
python3 corpus/mutator/generate_mutants.py

# Validate mutant elaboration and M01..M11 structural metric differences
python3 corpus/mutator/generate_mutants.py --verify

# Compare freshly generated output byte-for-byte against corpus/buggy/generated/
python3 corpus/mutator/generate_mutants.py --check
```
