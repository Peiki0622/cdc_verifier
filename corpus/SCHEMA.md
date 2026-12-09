# Qualification Corpus Schema (`cdc-corpus/1`)

Every case directory beneath `corpus/` contains a `case.json` validated strictly with
`#[serde(deny_unknown_fields)]` by `rust/src/corpus/mod.rs`.

## Fields

```jsonc
{
  "schema": "cdc-corpus/1",
  "id": "v_fifo_cummings_comb_read",      // Unique human-chosen natural key (no whitespace; avoid content-hash suffixes)
  "kind": "valid",                        // "valid" | "buggy"
  "family": "fifo",                       // Free-form grouping label (e.g. single_bit, bus, fifo, handshake, reset, clock, primitive, multi_domain, semantic, external, project)
  "description": "Human summary",         // Optional (omitted when empty)
  "origin": {
    "type": "self",                       // "self" | "mutant" | "external" | "project"
    "seed": null,                         // Required when type == "mutant"
    "operator": null,                     // Required when type == "mutant" ("M01".."M12")
    "repo": null,                         // Required when type == "external"
    "commit": null,                       // Required when type == "external"
    "path": null,                         // Upstream path or in-repo mutant path
    "license": "same-as-repo",            // Required non-empty license string when type == "external" (shipped fixtures use "BSD-3-Clause" or "Apache-2.0")
    "upstream_rules": [],                 // Original rule IDs scraped from upstream README
    "upstream_expected_rules": null,      // Optional list of upstream rules expected to fire; omit or null (when silent is also omitted/null) to infer from upstream_rules, whereas [] means explicitly none
    "upstream_silent_rules": null,        // Optional list of upstream rules expected to stay silent; omit or null (when expected is also omitted/null) to infer from upstream_rules, whereas [] means explicitly none
    "mapping_override": null,             // Reason if our expected rule intentionally differs from rule_map.json
    "upstream_verdict_override": null     // Optional upstream live verdict ("pass" | "fail") when it intentionally differs from expect.verdict
  },
  "design": {
    "top": "module_name",
    "files": ["dut.sv"],                  // Paths resolved relative to case dir (or use filelist)
    "filelist": null,
    "incdirs": [],
    "defines": [],
    "params": {},                         // Top-level parameter overrides (int or string)
    "frontend": "auto",                   // "auto" | "slang" | "verilog"
    "slang_flags": [],
    "sync_primitives": []                 // Passed as --sync-primitive
  },
  "constraints": {
    "sdc": "design.sdc",                  // Optional SDC path
    "config": null,                       // Optional cdc_config.json path
    "waivers": null                       // Optional waivers.yaml (applied in engineer profile only)
  },
  "run": {
    "profiles": ["engineer", "benchmark"],
    "options": {
      "min_sync_stages": null,
      "raw_multibit_limit": null
    }
  },
  "expect": {
    "verdict": "pass",                    // "pass" | "fail" | "inconclusive", or {"engineer": "...", "benchmark": "..."}
    "require": [],                        // Required findings (typically non-empty on buggy cases; see below)
    "allow": [],                          // Extra error rule codes allowed without hurting precision (supports prefix glob e.g. "SETUP-*")
    "forbid": [],                         // Rule codes forbidden at severity >= warning
    "allow_warnings": [],                 // Valid cases: warning codes allowed
    "plan": {                             // Optional CdcPlan fact assertions
      "min_sync_chains": null,
      "min_gray_buses": 2,
      "max_gray_buses": null,
      "min_payloads": 1,
      "min_reconvergences": null,
      "max_unclassified": null,
      "max_unassigned_ffs": 0             // Defaults to 0 for valid cases
    },
    "formal": {                           // Optional multi-clock formal proof expectation
      "obligation": "OBL-FIFO",           // OBL-GRAY | OBL-STABILITY | OBL-PULSE | OBL-HANDSHAKE | OBL-FIFO | OBL-RECONV
      "expect": "proven"                  // "proven" | "cex"
    },
    "dynamic": null                       // Optional dynamic metastability & X simulation expectation (see below)
  },
  "status": "active",                     // "active" | "skip"
  "skip_reason": null,                    // Omitted or null when status == "active"; nonblank string when status == "skip"
  "notes": null
}
```

For `"kind": "buggy"` cases, `expect` specifies the required rule findings and/or formal counterexample or dynamic violation (every active `"buggy"` case must declare at least one defect expectation across `expect.require` matching a scheduled profile, `expect.formal.expect == "cex"`, or `expect.dynamic.expect == "fail"`; because formal counterexamples and dynamic failures also emit error findings such as `CDC-015` for `OBL-FIFO`, `CDC-004` for `OBL-GRAY`, `CDC-001..CDC-003`, `CDC-006`, or `CDC-012..CDC-014`, any emitted error code must still be covered by `expect.require` or `expect.allow` to satisfy precision matching):

```jsonc
{
  "expect": {
    "verdict": "fail",
    "require": [
      {
        "rule": "CDC-015",                // Rule ID or `|`-separated equivalence family (e.g. "CDC-001|CDC-002")
        "min": 1,                         // Minimum matching findings (>= 1, default 1)
        "severity": "error",              // Minimum severity: "error" | "warning" | "info"
        "sink_glob": null,                // Optional glob matched against finding sink or source
        "src_domain": null,
        "dst_domain": null,
        "profile": null                   // Optional profile restriction ("engineer" | "benchmark")
      }
    ],
    "allow": ["CDC-004"],                 // Optional extra error rule codes permitted by precision matching
    "formal": {
      "obligation": "OBL-FIFO",
      "expect": "cex"
    },
    "dynamic": {
      "expect": "fail",                   // "pass" | "fail"
      "simulator": "auto",                // Optional: "auto" | "iverilog" | "verilator"
      "cycles": 2000,                     // Optional cycle count per seed (64..=4294967295)
      "seeds": 2                          // Optional deterministic LFSR seed count (1..=16)
    }
  }
}
```

## Matching Semantics (`rust/src/corpus/matcher.rs`)

For every `(case, profile)` run:

- Verdict equals required `expect.verdict` (string or per-profile map covering every profile in `run.profiles`).
- Every `expect.require` entry matching the active profile hits at least `min` findings.
- Zero `expect.forbid` rules fire at severity `>= warning`.
- **Valid (`kind == "valid"`)**:
  - Zero error findings outside `expect.allow ∪ active_profile(expect.require)`.
  - Every warning finding code is covered by `expect.allow_warnings ∪ active_profile(expect.require)`.
  - `unassigned_flops <= plan.max_unassigned_ffs` (default `0`).
  - All `plan` structural count assertions hold.
  - If `expect.formal` is present (`expect.formal.expect == "proven"`), the formal engine must generate `>= 1` obligation of `expect.formal.obligation`, every matching obligation must achieve `proven` or `bounded_pass` (`bounded_pass` and active `proven` require non-vacuous `cover_hits >= 1`; quiescent `OBL-GRAY` `proven` via `abc/pdr(quiescent-gray)` verifies environment reachability first and legitimately records `cover_hits == 0`), and the overall `FormalSummary` must contain zero counterexamples or inconclusive outcomes.
  - If `expect.dynamic` is present (`expect.dynamic.expect == "pass"`), the dynamic engine must achieve `Pass` with zero violations.
- **Buggy (`kind == "buggy"`)**:
  - If `expect.formal` is present (`expect.formal.expect == "cex"`), the formal engine must produce at least one `Counterexample` for `expect.formal.obligation` accompanied by a non-empty regular VCD witness file (`vcd` pointing to a file containing `$var`, `$enddefinitions`, and at least one `#<time>` timestamp sample).
  - If `expect.dynamic` is present (`expect.dynamic.expect == "fail"`), the dynamic engine must produce `Fail` accompanied by at least one non-empty regular VCD witness file (`vcd` pointing to a file containing `$var`, `$enddefinitions`, and at least one `#<time>` timestamp sample).
  - **Precision**: every error finding code — including error findings emitted by formal counterexamples (`CDC-004`, `CDC-006`, `CDC-012..CDC-015`) and dynamic failures (`CDC-001..CDC-004`, `CDC-006`, `CDC-012..CDC-015`) — must belong to `active_profile(require) ∪ allow`.
    - For `self`, `mutant`, and `project` cases, unexpected errors are a **hard failure (100% strict precision)**, so an engine-only `expect.formal` / `expect.dynamic` case with empty `expect.require` must still list the emitted error rule(s) in `expect.allow` (or `expect.require`).
    - For `external` cases, unexpected errors contribute to the aggregate `external_precision` metric (gate: **>= 90%**).
- **Case status (`status`)**:
  - `active`: executed by the corpus runner; failure counts as FP (`valid`) or FN (`buggy`).
  - `skip`: not executed; requires a non-empty `skip_reason` documenting why the fixture is out of scope (for example `rejected-by-static-syntax-check` non-synthesizable cheat mutants or upstream-only hint files).

## Profile Policy

For `status == "active"` cases (`skip` cases are exempt from the origin profile-set schedule):

- Active `self`, `mutant`, and `project` cases must run **both** `engineer` and `benchmark` profiles and must supply an SDC or `cdc_config.json` constraint file.
- Active `external` cases must run `engineer` only, because upstream SDC files do not always constrain every top-level input port (`benchmark` treats missing port coverage as `inconclusive`).
