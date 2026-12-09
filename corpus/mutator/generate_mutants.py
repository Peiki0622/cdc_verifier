#!/usr/bin/env python3
"""Deterministic CDC/RDC mutant generator for `corpus/buggy/generated/`."""

from __future__ import annotations

import argparse
import functools
import json
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from operators import MutationSpec, apply_operator, strip_mut_annotations

MUTATOR_DIR = Path(__file__).resolve().parent
CORPUS = MUTATOR_DIR.parent
if str(CORPUS / "tools") not in sys.path:
    sys.path.insert(0, str(CORPUS / "tools"))
from tree_cmp import trees_equal  # noqa: E402
REPO = CORPUS.parent
OUT_DIR = CORPUS / "buggy" / "generated"

OP_SLUGS = {
    "M01": "m01_drop_stage",
    "M02": "m02_comb_before_sync",
    "M03": "m03_stage1_fanout",
    "M04": "m04_stage_corrupt",
    "M05": "m05_gray_remove",
    "M06": "m06_bus_raw_sync",
    "M07": "m07_qualifier_bypass",
    "M08": "m08_clock_misuse",
    "M09": "m09_latch_capture",
    "M10": "m10_reset_sync_remove",
    "M11": "m11_reset_data_drive",
    "M12": "m12_semantic",
}


def mutant_id(seed_name: str, entry: dict, multi_same_op: bool) -> str:
    seed_base = seed_name.removeprefix("v_")
    slug = OP_SLUGS[entry["op"]]
    suffix: list[str] = []
    if multi_same_op and entry.get("id"):
        suffix.append(entry["id"])
    if entry.get("variant"):
        suffix.append(entry["variant"])
    tail = f"_{'_'.join(suffix)}" if suffix else ""
    return f"m_{seed_base}__{slug}{tail}"


def ensure_mutated_rtl(mid: str, seed_name: str, seed_sv: str, mutated_sv: str) -> None:
    if mutated_sv == strip_mut_annotations(seed_sv):
        raise SystemExit(f"mutant `{mid}` produced identical RTL to seed `{seed_name}`")


def generate_into(target_root: Path) -> list[tuple[str, Path, Path, str]]:
    """Write every mutant defined in `seeds.json` under `target_root`."""
    cfg = json.loads((MUTATOR_DIR / "seeds.json").read_text(encoding="utf-8"))
    if target_root.exists():
        shutil.rmtree(target_root)
    target_root.mkdir(parents=True)

    generated: list[tuple[str, Path, Path, str]] = []
    seen_ids: set[str] = set()

    for seed_entry in cfg["seeds"]:
        seed_name = seed_entry["seed"]
        has_payload = bool(seed_entry.get("has_payload", False))
        seed_dir = CORPUS / "valid" / seed_name
        seed_case = json.loads((seed_dir / "case.json").read_text(encoding="utf-8"))
        seed_sv = (seed_dir / "dut.sv").read_text(encoding="utf-8")
        seed_sdc = seed_dir / "design.sdc"

        counts: dict[tuple[str, str], int] = {}
        for m in seed_entry["mutations"]:
            key = (m["op"], m.get("variant", ""))
            counts[key] = counts.get(key, 0) + 1

        for m in seed_entry["mutations"]:
            key = (m["op"], m.get("variant", ""))
            mid = mutant_id(seed_name, m, counts[key] > 1)
            if mid in seen_ids:
                raise SystemExit(f"duplicate mutant id `{mid}`")
            seen_ids.add(mid)

            spec = MutationSpec(
                op=m["op"],
                variant=m.get("variant", ""),
                anchor_id=m.get("id", ""),
            )
            outcome = apply_operator(seed_sv, spec, has_payload)
            ensure_mutated_rtl(mid, seed_name, seed_sv, outcome.sv)

            mdir = target_root / mid
            mdir.mkdir(parents=True)
            (mdir / "dut.sv").write_text(outcome.sv, encoding="utf-8")
            constraints: dict = {}
            if seed_sdc.is_file():
                shutil.copyfile(seed_sdc, mdir / "design.sdc")
                constraints["sdc"] = "design.sdc"

            case = {
                "schema": "cdc-corpus/1",
                "id": mid,
                "kind": "buggy",
                "family": "semantic" if "formal" in outcome.expect else seed_case["family"],
                "origin": {
                    "type": "mutant",
                    "seed": seed_name,
                    "operator": m["op"],
                    "license": "same-as-repo",
                },
                "design": {
                    "top": seed_case["design"]["top"],
                    "files": ["dut.sv"],
                },
                "constraints": constraints,
                "run": {"profiles": ["engineer", "benchmark"]},
                "expect": outcome.expect,
                "status": "active",
            }
            (mdir / "case.json").write_text(
                json.dumps(case, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
            )
            generated.append((mid, seed_dir, mdir, m["op"]))

    return generated


def _lint_json(binary: Path, case_dir: Path) -> dict:
    case = json.loads((case_dir / "case.json").read_text(encoding="utf-8"))
    cmd = [
        str(binary),
        "lint",
        "--top",
        case["design"]["top"],
        "--format",
        "json",
    ]
    if case.get("constraints", {}).get("sdc"):
        cmd += ["--sdc", str(case_dir / case["constraints"]["sdc"])]
    cmd += [str(case_dir / f) for f in case["design"]["files"]]
    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if proc.returncode not in (0, 1):
        raise RuntimeError(f"cdc-verify failed (rc={proc.returncode}): {proc.stderr.strip()}")
    return json.loads(proc.stdout)


def _finding_signatures(doc: dict) -> list[tuple[str, str, str, str]]:
    return sorted(
        (
            str(f.get("code", "")),
            str(f.get("severity", "")),
            str(f.get("source") or ""),
            str(f.get("sink", "")),
        )
        for f in doc.get("findings", [])
    )


def verify_generated(binary: Path, items: list[tuple[str, Path, Path, str]]) -> tuple[int, int]:
    """Validate mutant elaboration and confirm M01..M11 alter structural metrics or findings."""
    seed_cache: dict[Path, dict] = {}
    struct_diff_checked = 0
    elab_only_checked = 0
    for mid, seed_dir, mdir, op in items:
        if seed_dir not in seed_cache:
            seed_cache[seed_dir] = _lint_json(binary, seed_dir)
        base = seed_cache[seed_dir]
        mut = _lint_json(binary, mdir)
        if op == "M12":
            elab_only_checked += 1
            continue
        base_m = base.get("metrics", {})
        mut_m = mut.get("metrics", {})
        keys = (
            "sync_chains",
            "sync_buses",
            "gray_sync_buses",
            "payload_crossings",
            "unclassified_crossings",
            "rdc_findings",
            "total_flops",
        )
        changed = any(base_m.get(k) != mut_m.get(k) for k in keys) or (
            _finding_signatures(mut) != _finding_signatures(base)
        )
        if not changed:
            raise SystemExit(
                f"structural metric check failed for `{mid}`: metrics and findings match seed"
            )
        struct_diff_checked += 1
    return struct_diff_checked, elab_only_checked


_trees_equal = functools.partial(trees_equal, label="committed")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "--check",
        action="store_true",
        help="compare freshly generated mutants byte-for-byte against corpus/buggy/generated/",
    )
    ap.add_argument(
        "--verify",
        action="store_true",
        help="validate mutant elaboration and M01..M11 structural metric differences",
    )
    ap.add_argument("--bin", type=Path, default=REPO / "target" / "release" / "cdc-verify")
    args = ap.parse_args()

    if args.check:
        with tempfile.TemporaryDirectory(prefix="cdc-mutator-check-") as tmp:
            tmp_out = Path(tmp) / "generated"
            items = generate_into(tmp_out)
            if not OUT_DIR.is_dir():
                print(f"missing committed directory: {OUT_DIR}")
                return 1
            diffs = _trees_equal(OUT_DIR, tmp_out)
            for d in diffs:
                print(d)
            print(
                f"mutator check ({len(items)} mutants):",
                "OK" if not diffs else f"{len(diffs)} difference(s)",
            )
            if diffs:
                return 1
            if args.verify:
                if not args.bin.is_file():
                    raise SystemExit(
                        f"binary not found: {args.bin} (run `cargo build --release` first)"
                    )
                struct_diff, elab_only = verify_generated(args.bin, items)
                print(
                    f"verified {len(items)} mutants ({struct_diff} structural + {elab_only} M12 protocol)"
                )
            return 0

    items = generate_into(OUT_DIR)
    if args.verify:
        if not args.bin.is_file():
            raise SystemExit(f"binary not found: {args.bin} (run `cargo build --release` first)")
        struct_diff, elab_only = verify_generated(args.bin, items)
        print(
            f"verified {len(items)} mutants ({struct_diff} structural + {elab_only} M12 protocol)"
        )
    print(f"generated {len(items)} mutants into {OUT_DIR}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
