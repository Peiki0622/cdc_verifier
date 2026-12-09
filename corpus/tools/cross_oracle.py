#!/usr/bin/env python3
"""Cross-Oracle audit for `cdc-verify` against `rtl-buddy-cdc` (204 cases) and `crux` (14 cases).

Supports two modes:
  * `--mode upstream` (default, offline): runs `cdc-verify qualify` across `corpus/external/`
    (`<= 3` CPU cores). For fixtures whose pinned upstream metadata declares rule IDs
    (`rtl-buddy-cdc`), compares `cdc-verify`'s emitted `error_codes` + `warning_codes` against
    `origin.upstream_expected_rules` and `origin.upstream_silent_rules` mapped through
    `corpus/rule_map.json`. Pinned `crux` upstream tests specify pass/fail expectations without
    per-fixture rule lists, so offline `crux` cases are audited verdict-only (or via documented
    override); rule-by-rule `crux` comparison on the 13 unwaived `crux` cases requires
    `--mode live --crux-bin` (`crux.realistic_soc` uses a converted `cdc-verify` `waivers.yaml`
    without a native external waiver file and is reported explicitly as `UNSUPPORTED` in live mode).
  * `--mode live`: additionally invokes external `--rtl-buddy-bin` and/or `--crux-bin` binaries
    in isolated sessions (with `SIGSTOP` + run-token `/proc` tree `SIGKILL` reaping on timeout)
    on all unwaived single-top SDC fixtures, enforcing verdict parity and live-to-local mapped
    rule coverage (`MISMATCH`) while labeling documented overrides (`OVERRIDE`) and any
    unexcused extra `cdc-verify` diagnostics (`LOCAL_ONLY(...)`) separately from `MATCH`.
"""

from __future__ import annotations

import argparse
import codecs
import itertools
import json
import math
import os
import re
import signal
import subprocess
import sys
import tempfile
import threading
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import BinaryIO

HERE = Path(__file__).resolve().parent
CORPUS_DIR = HERE.parent
CDC_ROOT = CORPUS_DIR.parent
DEFAULT_BIN = CDC_ROOT / "target/release/cdc-verify"

VALID_OUR_RULES: frozenset[str] = frozenset(
    {f"SETUP-{i:03d}" for i in range(1, 6)}
    | {f"CDC-{i:03d}" for i in range(1, 16)}
    | {"CDC-BBX"}
    | {f"RDC-{i:03d}" for i in range(1, 6)}
)
LIVE_RULE_RE = re.compile(
    r"\b(?:(?:CDC|RDC|SETUP)-\d{3}|[A-Z][A-Z0-9]*(?:_[A-Z0-9]+)*_(?:CDC|RDC|SYNC|CLOCK|RESET))\b"
)
_RUN_COUNTER = itertools.count(1)

FORMAL_OBL_TO_RULE: dict[str, str] = {
    "formal:OBL-GRAY": "CDC-004",
    "formal:OBL-RECONV": "CDC-006",
    "formal:OBL-STABILITY": "CDC-012",
    "formal:OBL-PULSE": "CDC-013",
    "formal:OBL-HANDSHAKE": "CDC-014",
    "formal:OBL-FIFO": "CDC-015",
}


def cap_cpu_affinity(max_cores: int = 3) -> None:
    if max_cores <= 0:
        return
    if hasattr(os, "sched_getaffinity") and hasattr(os, "sched_setaffinity"):
        cpus = sorted(os.sched_getaffinity(0))
        if len(cpus) > max_cores:
            start = (os.getpid() * max_cores) % len(cpus)
            chosen = {cpus[(start + i) % len(cpus)] for i in range(max_cores)}
            os.sched_setaffinity(0, chosen)


def _env_has_token(env_bytes: bytes, prefix: bytes, token_b: bytes) -> bool:
    for item in env_bytes.split(b"\x00"):
        if item.startswith(prefix):
            if token_b in item[len(prefix) :].split(b","):
                return True
    return False


def _is_protected_id(pid: int, self_pid: int, self_pgrp: int, self_sid: int) -> bool:
    return pid <= 1 or pid in (self_pid, self_pgrp, self_sid)


def _validate_live_root_pid(
    root_pid: int,
    token_b: bytes | None,
    prefix: bytes,
    my_uid: int,
    self_pid: int,
    self_pgrp: int,
    self_sid: int,
) -> bool:
    if _is_protected_id(root_pid, self_pid, self_pgrp, self_sid):
        return False
    pdir = Path(f"/proc/{root_pid}")
    try:
        if pdir.stat().st_uid != my_uid:
            return False
        if token_b is not None:
            try:
                if _env_has_token((pdir / "environ").read_bytes(), prefix, token_b):
                    return True
            except OSError:
                pass
        stat = (pdir / "stat").read_text(encoding="utf-8", errors="ignore")
        rparen = stat.rfind(")")
        if rparen < 0:
            return False
        fields = stat[rparen + 2 :].split()
        ppid, pgrp, sid = int(fields[1]), int(fields[2]), int(fields[3])
    except (OSError, ValueError, IndexError):
        return False
    if _is_protected_id(pgrp, self_pid, self_pgrp, self_sid) or _is_protected_id(
        sid, self_pid, self_pgrp, self_sid
    ):
        return False
    return ppid == self_pid and sid == root_pid


def compile_live_rule_regex(suite_key: str, rule_map: dict) -> re.Pattern[str]:
    suite_tbl = rule_map.get(suite_key)
    known = (
        [rf"\b{re.escape(k)}\b" for k in sorted(suite_tbl, key=len, reverse=True)]
        if isinstance(suite_tbl, dict)
        else []
    )
    return re.compile("|".join(known + [LIVE_RULE_RE.pattern]))


def _start_pipe_drain(
    pipe: BinaryIO | None,
    rule_rx: re.Pattern[str] | None = None,
    head_cap: int = 4 * 1024 * 1024,
    tail_cap: int = 4 * 1024 * 1024,
) -> tuple[threading.Thread, list[str | None], set[str]]:
    box: list[str | None] = ["", None]
    found_rules: set[str] = set()

    def _reader() -> None:
        if pipe is None:
            return
        head = bytearray()
        tail = bytearray()
        decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")
        carry = ""
        truncated = False
        try:
            while True:
                chunk = pipe.read(65536)
                if not chunk:
                    break
                if rule_rx is not None:
                    text = carry + decoder.decode(chunk, final=False)
                    cut = -1
                    for idx in range(len(text) - 1, -1, -1):
                        ch = text[idx]
                        if not (ch.isalnum() or ch in "_-"):
                            cut = idx
                            break
                    if cut >= 0:
                        for m in rule_rx.finditer(text[: cut + 1]):
                            found_rules.add(m.group(0))
                        rem = text[cut + 1 :]
                    else:
                        rem = text
                    if len(rem) > 256:
                        safe_end = len(rem) - 128
                        for m in rule_rx.finditer(rem):
                            if m.end() <= safe_end:
                                found_rules.add(m.group(0))
                        lead = "_" if (rem[-257].isalnum() or rem[-257] == "_") else "-"
                        carry = lead + rem[-256:]
                    else:
                        carry = rem
                view = memoryview(chunk)
                if len(head) < head_cap:
                    take = min(head_cap - len(head), len(view))
                    head.extend(view[:take])
                    view = view[take:]
                if len(view) > 0:
                    truncated = True
                    if tail_cap > 0:
                        if len(view) >= tail_cap:
                            tail[:] = view[len(view) - tail_cap :]
                        else:
                            tail.extend(view)
                            if len(tail) > tail_cap:
                                del tail[:-tail_cap]
            if rule_rx is not None:
                rem_txt = carry + decoder.decode(b"", final=True)
                for m in rule_rx.finditer(rem_txt):
                    found_rules.add(m.group(0))
        except OSError as exc:
            box[1] = f"pipe read failed: {exc}"
        finally:
            try:
                pipe.close()
            except OSError:
                pass
        if not truncated:
            box[0] = head.decode("utf-8", errors="replace")
        else:
            box[0] = (
                f"{head.decode('utf-8', errors='replace')}\n"
                f"...[output truncated]...\n"
                f"{tail.decode('utf-8', errors='replace')}"
            )

    t = threading.Thread(target=_reader, daemon=True)
    t.start()
    return t, box, found_rules


def kill_process_tree(root_pid: int, token: str | None = None, *, child_reaped: bool = False) -> None:
    """Freeze (`SIGSTOP`) then `SIGKILL` session `root_pid`, run-token bearers, and nested descendants."""
    my_uid = os.geteuid()
    self_pid = os.getpid()
    self_pgrp = os.getpgrp()
    self_sid = os.getsid(0)
    if _is_protected_id(root_pid, self_pid, self_pgrp, self_sid):
        return

    prefix = b"CDC_VERIFY_XORACLE_TOKEN="
    token_b = token.encode("utf-8") if token is not None else None
    root_valid = (not child_reaped) and _validate_live_root_pid(
        root_pid, token_b, prefix, my_uid, self_pid, self_pgrp, self_sid
    )
    if not root_valid and token_b is None:
        return
    if root_valid:
        try:
            os.killpg(root_pid, signal.SIGSTOP)
        except OSError:
            pass

    all_pids: set[int] = {root_pid} if root_valid else set()
    all_pgids: set[int] = {root_pid} if root_valid else set()
    proc_root = Path("/proc")

    for _ in range(2):
        rows: list[tuple[int, int, int, int]] = []
        children: dict[int, list[int]] = {}
        pgids: dict[int, int] = {}
        target_pids: set[int] = {root_pid} if root_valid else set()
        target_sids: set[int] = {root_pid} if root_valid else set()
        if proc_root.is_dir():
            for entry in proc_root.iterdir():
                if not entry.name.isdigit():
                    continue
                try:
                    pid = int(entry.name)
                    if _is_protected_id(pid, self_pid, self_pgrp, self_sid):
                        continue
                    if entry.stat().st_uid != my_uid:
                        continue
                    stat = (entry / "stat").read_text(encoding="utf-8", errors="ignore")
                    rparen = stat.rfind(")")
                    if rparen < 0:
                        continue
                    fields = stat[rparen + 2 :].split()
                    ppid, pgrp, sid = int(fields[1]), int(fields[2]), int(fields[3])
                    if token_b is not None:
                        try:
                            env_b = (entry / "environ").read_bytes()
                            if _env_has_token(env_b, prefix, token_b):
                                target_pids.add(pid)
                                target_sids.add(pid)
                                if not _is_protected_id(sid, self_pid, self_pgrp, self_sid):
                                    target_sids.add(sid)
                        except OSError:
                            pass
                    rows.append((pid, ppid, pgrp, sid))
                    children.setdefault(ppid, []).append(pid)
                    pgids[pid] = pgrp
                except (OSError, ValueError, IndexError):
                    continue

        while True:
            prev = len(target_pids)
            for pid in list(target_pids):
                for k in children.get(pid, ()):
                    if not _is_protected_id(k, self_pid, self_pgrp, self_sid):
                        target_pids.add(k)
                        target_sids.add(k)
            for pid, ppid, _, sid in rows:
                if not _is_protected_id(pid, self_pid, self_pgrp, self_sid) and (
                    sid in target_sids or ppid in target_pids
                ):
                    target_pids.add(pid)
                    target_sids.add(pid)
            if len(target_pids) == prev:
                break

        if not target_pids:
            break

        for pid in target_pids:
            pg = pgids.get(pid, 0)
            if not _is_protected_id(pg, self_pid, self_pgrp, self_sid):
                all_pgids.add(pg)
                try:
                    os.killpg(pg, signal.SIGSTOP)
                except OSError:
                    pass
            if not _is_protected_id(pid, self_pid, self_pgrp, self_sid):
                all_pids.add(pid)
                try:
                    os.kill(pid, signal.SIGSTOP)
                except OSError:
                    pass

    for pgrp in all_pgids:
        if not _is_protected_id(pgrp, self_pid, self_pgrp, self_sid):
            try:
                os.killpg(pgrp, signal.SIGKILL)
            except OSError:
                pass
    for pid in all_pids:
        if not _is_protected_id(pid, self_pid, self_pgrp, self_sid):
            try:
                os.kill(pid, signal.SIGKILL)
            except OSError:
                pass


def run_pgroup(
    argv: list[str],
    cwd: Path,
    timeout_sec: float,
    rule_rx: re.Pattern[str] | None = None,
) -> tuple[int | None, str, bool, str | None, list[str]]:
    if not math.isfinite(timeout_sec) or timeout_sec <= 0.0:
        return None, "", False, f"invalid timeout: {timeout_sec}", []
    token = f"{os.getpid()}_{next(_RUN_COUNTER)}"
    run_env = os.environ.copy()
    prev_tok = run_env.get("CDC_VERIFY_XORACLE_TOKEN", "")
    run_env["CDC_VERIFY_XORACLE_TOKEN"] = f"{prev_tok},{token}" if prev_tok else token
    try:
        proc = subprocess.Popen(
            argv,
            cwd=str(cwd),
            env=run_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
    except OSError as exc:
        return None, "", False, f"spawn failed: {exc}", []

    out_t, out_box, stream_rules = _start_pipe_drain(proc.stdout, rule_rx=rule_rx)
    timed_out = False
    child_reaped = False
    try:
        proc.wait(timeout=timeout_sec)
        child_reaped = True
    except subprocess.TimeoutExpired:
        timed_out = True
        kill_process_tree(proc.pid, token, child_reaped=False)
        try:
            proc.wait(timeout=2.0)
            child_reaped = True
        except subprocess.TimeoutExpired:
            kill_process_tree(proc.pid, token, child_reaped=False)
    finally:
        kill_process_tree(proc.pid, token, child_reaped=child_reaped)

    out_t.join(timeout=5.0)
    if out_t.is_alive():
        return (
            None,
            "",
            timed_out,
            "subprocess output pipe failed to drain after process exit",
            [],
        )
    read_err = out_box[1] if len(out_box) > 1 else None
    if read_err is not None and not timed_out:
        return (
            None,
            "",
            False,
            read_err,
            [],
        )
    return (
        None if timed_out else proc.returncode,
        out_box[0] or "",
        timed_out,
        None,
        sorted(stream_rules),
    )


def _collect_case_files(root: Path, out: list[Path]) -> None:
    with os.scandir(root) as it:
        entries = sorted(it, key=lambda e: e.name)
    for entry in entries:
        if entry.is_symlink():
            continue
        if entry.is_dir(follow_symlinks=False):
            if entry.name.startswith(".") or entry.name in ("mutator", "tools"):
                continue
            _collect_case_files(Path(entry.path), out)
        elif entry.is_file(follow_symlinks=False) and entry.name == "case.json":
            out.append(Path(entry.path))


SUITE_KEYS = {
    "rbcdc": "rtl-buddy-cdc",
    "crux": "crux",
}


def resolve_suite(cid: str) -> tuple[str, str]:
    prefix, sep, rest = cid.partition(".")
    if not sep or not rest or prefix not in SUITE_KEYS:
        raise ValueError(
            f"unrecognized external suite prefix in case id `{cid}` (expected `rbcdc.<case>` or `crux.<case>`)"
        )
    return prefix, SUITE_KEYS[prefix]


def load_external_specs(ext_dir: Path) -> dict[str, tuple[Path, dict]]:
    paths: list[Path] = []
    _collect_case_files(ext_dir, paths)
    paths.sort()
    specs: dict[str, tuple[Path, dict]] = {}
    for p in paths:
        doc = json.loads(p.read_text(encoding="utf-8"))
        cid = doc["id"]
        if not isinstance(cid, str) or not cid or any(ch.isspace() for ch in cid):
            raise ValueError(f"invalid case id in `{p}`")
        resolve_suite(cid)
        if cid in specs:
            raise ValueError(f"duplicate case id `{cid}` (second at `{p}`)")
        specs[cid] = (p.parent, doc)
    return specs


def validate_rule_map(rule_map: object) -> str | None:
    if not isinstance(rule_map, dict):
        return "rule map root must be a JSON object"
    schema = rule_map.get("schema")
    if schema != "cdc-corpus-rule-map/1":
        return f"rule map `schema` must be `'cdc-corpus-rule-map/1'` (got {schema!r})"
    sources = rule_map.get("sources")
    if not isinstance(sources, dict):
        return "rule map missing object key `sources`"
    for suite_key in ("rtl-buddy-cdc", "crux"):
        src = sources.get(suite_key)
        if not isinstance(src, dict):
            return f"rule map `sources` missing object key `{suite_key}`"
        for field in ("repo", "commit", "license"):
            val = src.get(field)
            if not isinstance(val, str) or not val.strip():
                return f"rule map `sources.{suite_key}.{field}` must be a non-empty string"
        suite_tbl = rule_map.get(suite_key)
        if not isinstance(suite_tbl, dict) or not suite_tbl:
            return f"rule map missing non-empty rule table object `{suite_key}`"
        for u_rule, entry in suite_tbl.items():
            if not isinstance(u_rule, str) or not u_rule.strip():
                return f"rule map `{suite_key}` contains empty rule key"
            if not isinstance(entry, dict):
                return f"rule map `{suite_key}.{u_rule}` must be an object"
            meaning = entry.get("meaning")
            if not isinstance(meaning, str) or not meaning.strip():
                return f"rule map `{suite_key}.{u_rule}.meaning` must be a non-empty string"
            tag, _ = map_upstream_rule(suite_key, u_rule, rule_map)
            if tag not in ("mapped", "none"):
                return f"rule map `{suite_key}.{u_rule}.ours` has invalid target `{entry.get('ours')!r}`"
    return None


def _translate_glob_segment(pat: str, i: int, stop_at_brace: bool) -> tuple[str, int]:
    out: list[str] = []
    n = len(pat)
    while i < n:
        c = pat[i]
        if stop_at_brace and c in (",", "}"):
            break
        if c == "}":
            raise ValueError("unopened alternation `}`")
        if c == "\\":
            if i + 1 < n:
                out.append(re.escape(pat[i + 1]))
                i += 2
            else:
                out.append(re.escape("\\"))
                i += 1
        elif c == "*":
            if i + 1 < n and pat[i + 1] == "*":
                k = i
                while k < n and pat[k] == "*":
                    k += 1
                if (i == 0 or pat[i - 1] in ("/", "{", ",")) and k < n and pat[k] == "/":
                    out.append("(?:.*/)?")
                    i = k + 1
                else:
                    out.append(".*")
                    i = k
            else:
                out.append(".*")
                i += 1
        elif c == "?":
            out.append(".")
            i += 1
        elif c == "[":
            j = i + 1
            neg = ""
            if j < n and pat[j] in ("!", "^"):
                neg = "^"
                j += 1
            cls: list[str] = []
            if j < n and pat[j] == "]":
                cls.append(r"\]")
                j += 1
            while j < n and pat[j] != "]":
                if pat[j] == "\\" and j + 1 < n:
                    cls.append(re.escape(pat[j + 1]))
                    j += 2
                elif pat[j] == "[":
                    cls.append(r"\[")
                    j += 1
                else:
                    cls.append(pat[j])
                    j += 1
            if j >= n:
                raise ValueError("unclosed character class `[`")
            out.append(f"[{neg}{''.join(cls)}]")
            i = j + 1
        elif c == "{":
            alts: list[str] = []
            j = i + 1
            while True:
                seg, j = _translate_glob_segment(pat, j, True)
                alts.append(seg)
                if j >= n:
                    raise ValueError("unclosed alternation `{`")
                if pat[j] == "}":
                    j += 1
                    break
                j += 1
            out.append(f"(?:{'|'.join(alts)})")
            i = j
        else:
            out.append(re.escape(c))
            i += 1
    return "".join(out), i


def compile_case_glob(pat: str) -> re.Pattern[str]:
    body, end = _translate_glob_segment(pat, 0, False)
    if end != len(pat):
        raise ValueError(f"unexpected `{pat[end]}` in glob")
    return re.compile(rf"\A{body}\Z", re.DOTALL)


def validate_qualify_selection(
    qual_doc: dict,
    specs: dict[str, tuple[Path, dict]],
    filter_glob: str | None,
) -> tuple[set[str] | None, str | None]:
    cases = qual_doc.get("cases")
    if not isinstance(cases, list):
        return None, "`cdc-verify qualify` JSON missing `cases` array"
    if filter_glob is None:
        expected_ids = set(specs)
    else:
        try:
            rx = compile_case_glob(filter_glob)
        except (ValueError, re.error) as exc:
            return None, f"invalid `--filter` glob `{filter_glob}`: {exc}"
        expected_ids = {cid for cid in specs if rx.match(cid)}
    ran_ids: set[str] = set()
    dups: list[str] = []
    for row in cases:
        cid = row.get("id") if isinstance(row, dict) else None
        if not isinstance(cid, str) or not cid:
            return None, "`cdc-verify qualify` JSON contains case entry without string `id`"
        if cid in ran_ids and cid not in dups:
            dups.append(cid)
        ran_ids.add(cid)
    if dups:
        return None, f"`cdc-verify qualify` returned duplicate case IDs: {dups}"
    unknown = sorted(ran_ids - set(specs))
    if unknown:
        return None, f"`cdc-verify qualify` returned unknown external case IDs: {unknown}"
    if not expected_ids or not ran_ids:
        return None, "`cdc-verify qualify` returned 0 selected external cases"
    unexpected = sorted(ran_ids - expected_ids)
    if unexpected:
        return (
            None,
            f"`cdc-verify qualify` returned unexpected case IDs outside `--filter`: {unexpected[:10]}",
        )
    missing = sorted(expected_ids - ran_ids)
    if missing:
        return (
            None,
            f"`cdc-verify qualify` omitted {len(missing)} selected external fixture(s): {missing[:10]}",
        )
    return ran_ids, None


def validate_case_origin(cid: str, spec: dict, rule_map: dict) -> str | None:
    _, suite_key = resolve_suite(cid)
    expected = (rule_map.get("sources") or {}).get(suite_key) or {}
    origin = spec.get("origin")
    if not isinstance(origin, dict):
        return f"`{cid}`: missing `origin` object in case.json"
    for field in ("repo", "commit", "license"):
        got = origin.get(field)
        want = expected.get(field)
        if not isinstance(got, str) or got != want:
            return (
                f"`{cid}`: `origin.{field}` `{got!r}` does not match "
                f"`rule_map.sources.{suite_key}.{field}` `{want!r}`"
            )
    return None


def map_upstream_rule(suite_key: str, u_rule: str, rule_map: dict) -> tuple[str, set[str]]:
    """Map one upstream rule ID via `rule_map.json` into `cdc-verify` rule IDs.

    Returns `(tag, allowed_codes)` where `tag` is `"mapped"`, `"none"`, `"unmapped"`, or `"invalid"`.
    """
    suite_tbl = rule_map.get(suite_key)
    if not isinstance(suite_tbl, dict) or u_rule not in suite_tbl:
        return "unmapped", set()
    entry = suite_tbl[u_rule]
    ours_raw = entry.get("ours", "") if isinstance(entry, dict) else ""
    if not isinstance(ours_raw, str) or not ours_raw.strip():
        return "invalid", set()
    if ours_raw.strip() == "none":
        return "none", set()

    allowed: set[str] = set()
    for tok in (t.strip() for t in ours_raw.split("|")):
        mapped = FORMAL_OBL_TO_RULE.get(tok, tok)
        if mapped not in VALID_OUR_RULES:
            return "invalid", set()
        allowed.add(mapped)
    return "mapped", allowed


def build_live_argv(ext_bin: Path, suite: str, case_dir: Path, spec: dict) -> list[str]:
    design = spec.get("design", {})
    constraints = spec.get("constraints", {})
    run_opts = spec.get("run", {}).get("options", {})
    if design.get("filelist"):
        raise ValueError("live external comparison does not support `design.filelist` cases")
    for unsupported_key in ("incdirs", "defines", "params", "slang_flags"):
        if design.get(unsupported_key):
            raise ValueError(
                f"live external comparison does not support `design.{unsupported_key}`"
            )
    if constraints.get("config"):
        raise ValueError("live external comparison does not support `constraints.config`")
    if constraints.get("waivers"):
        raise ValueError("live external comparison does not support `constraints.waivers`")
    if run_opts.get("raw_multibit_limit") is not None:
        raise ValueError("live external comparison does not support `raw_multibit_limit`")
    files = [str(case_dir / f) for f in design.get("files", [])]
    if not files:
        raise ValueError("live external comparison requires non-empty `design.files`")
    sdc = constraints.get("sdc")
    top = design["top"]
    min_stages = run_opts.get("min_sync_stages")
    sync_prims = list(design.get("sync_primitives", []))

    cmd = [str(ext_bin)]
    if suite == "rbcdc":
        cmd.append("check")
    cmd += ["--top", top]
    if sdc:
        cmd += ["--sdc", str(case_dir / sdc)]
    if min_stages is not None:
        cmd += ["--sync-depth", str(min_stages)]
    for prim in sync_prims:
        cmd += ["--sync-primitive", str(prim)]
    cmd += files
    return cmd


def run_live_external(
    ext_bin: Path,
    suite: str,
    case_dir: Path,
    spec: dict,
    rule_map: dict,
    timeout_sec: float,
) -> dict:
    if suite not in SUITE_KEYS:
        raise ValueError(f"unrecognized external suite `{suite}`")
    suite_key = SUITE_KEYS[suite]
    if spec.get("constraints", {}).get("waivers"):
        return {
            "rc": None,
            "status": "unsupported",
            "verdict": "unsupported(waivers)",
            "rules": [],
            "detail": "case uses converted `cdc-verify` `constraints.waivers` without a native external waiver file",
        }
    try:
        cmd = build_live_argv(ext_bin, suite, case_dir, spec)
    except ValueError as exc:
        return {
            "rc": None,
            "status": "tool_error",
            "verdict": "tool_error(unsupported-input)",
            "rules": [],
            "detail": str(exc),
        }
    rule_rx = compile_live_rule_regex(suite_key, rule_map)
    rc, out, timed_out, spawn_err, rules = run_pgroup(
        cmd, case_dir, timeout_sec, rule_rx=rule_rx
    )
    if spawn_err is not None:
        return {
            "rc": None,
            "status": "tool_error",
            "verdict": "tool_error(spawn)",
            "rules": [],
            "detail": spawn_err,
        }
    tail = "\n".join(out.splitlines()[-6:])

    if timed_out:
        return {
            "rc": None,
            "status": "tool_error",
            "verdict": "timeout",
            "rules": rules,
            "detail": "timed out",
        }
    if rc is None or rc < 0 or rc >= 2:
        return {
            "rc": rc,
            "status": "tool_error",
            "verdict": f"tool_error(rc={rc})",
            "rules": rules,
            "detail": tail or f"rc={rc}",
        }
    if rc == 1 and not rules:
        return {
            "rc": rc,
            "status": "tool_error",
            "verdict": "tool_error(no-rules)",
            "rules": [],
            "detail": tail or "rc=1 without emitted rule code",
        }
    verdict = "pass" if rc == 0 else "fail"
    return {"rc": rc, "status": "ok", "verdict": verdict, "rules": rules, "detail": ""}


def audit_upstream_expectations(
    qual_doc: dict,
    specs: dict[str, tuple[Path, dict]],
    rule_map: dict,
) -> tuple[
    dict[str, dict[str, int]],
    list[tuple[str, list[str], list[str], str]],
    list[str],
    list[str],
    list[str],
]:
    summary = qual_doc["summary"]
    outcomes = sorted(qual_doc["cases"], key=lambda c: c["id"])
    errors: list[str] = []
    tool_errors: list[str] = []
    by_suite = {
        name: {
            "valid": 0,
            "buggy": 0,
            "skip": 0,
            "rule_matched": 0,
            "override": 0,
            "verdict_only": 0,
        }
        for name in ("rbcdc", "crux")
    }
    overrides: list[tuple[str, list[str], list[str], str]] = []
    rule_mismatches: list[str] = []
    active_count = 0

    for row in outcomes:
        cid = row["id"]
        suite, suite_key = resolve_suite(cid)
        _, spec = specs[cid]
        origin_err = validate_case_origin(cid, spec, rule_map)
        if origin_err is not None:
            tool_errors.append(origin_err)
            continue
        spec_status = spec.get("status", "active")
        spec_kind = spec.get("kind")
        if row.get("status") != spec_status or row.get("kind") != spec_kind:
            errors.append(
                f"`{cid}`: qualify metadata (`status={row.get('status')!r}`, `kind={row.get('kind')!r}`) "
                f"disagrees with case.json (`status={spec_status!r}`, `kind={spec_kind!r}`)"
            )
        if spec_status != "active":
            by_suite[suite]["skip"] += 1
            if row["outcome"] in ("error", "harness_error"):
                tool_errors.append(
                    f"`{cid}`: harness/tool execution error (`outcome={row['outcome']}`)"
                )
            elif row["outcome"] != "skipped":
                reason = spec.get("skip_reason") or "-"
                errors.append(
                    f"`{cid}`: non-active case (`status={row.get('status')}`, `outcome={row['outcome']}`, `skip_reason={reason}`) failed release gate"
                )
            continue
        if spec_kind not in ("valid", "buggy"):
            tool_errors.append(f"`{cid}`: invalid case.json kind `{spec_kind!r}`")
            continue
        active_count += 1
        by_suite[suite][spec_kind] += 1

        run0 = (row.get("runs") or [{}])[0]
        err_codes = list(run0.get("error_codes", []))
        warn_codes = list(run0.get("warning_codes", []))
        got_all = sorted(set(err_codes + warn_codes))
        got_set = set(got_all)

        if row["outcome"] in ("error", "harness_error"):
            tool_errors.append(
                f"`{cid}`: harness/tool execution error (`outcome={row['outcome']}`, got={got_all})"
            )
        elif row["outcome"] != "pass":
            errors.append(
                f"`{cid}`: corpus expectation `{spec_kind}` failed (`outcome={row['outcome']}`, got={got_all})"
            )

        origin = spec.get("origin") or {}
        raw_expected = origin.get("upstream_expected_rules")
        raw_silent = origin.get("upstream_silent_rules")
        up_all = list(origin.get("upstream_rules") or [])
        has_explicit_expect = raw_expected is not None or raw_silent is not None
        up_expected = list(raw_expected) if raw_expected is not None else []
        up_silent = list(raw_silent) if raw_silent is not None else []
        # Backward-compatible fallback if a custom fixture omits `upstream_expected_rules`/`upstream_silent_rules`.
        if not has_explicit_expect and up_all:
            if spec_kind == "valid":
                up_silent = list(up_all)
            else:
                up_expected = [up_all[0]]

        ov = origin.get("mapping_override")
        if ov:
            by_suite[suite]["override"] += 1
            overrides.append((cid, up_expected or up_all, got_all, str(ov)))
            continue

        if up_expected or up_silent:
            case_ok = True
            has_mapped_rule = False
            expected_union: set[str] = set()

            for u_rule in dict.fromkeys(up_all + up_expected + up_silent):
                tag, _ = map_upstream_rule(suite_key, u_rule, rule_map)
                if tag == "unmapped":
                    case_ok = False
                    rule_mismatches.append(
                        f"`{cid}`: upstream rule `{u_rule}` missing in `rule_map.json[{suite_key!r}]`"
                    )
                elif tag == "invalid":
                    case_ok = False
                    rule_mismatches.append(
                        f"`{cid}`: upstream rule `{u_rule}` has invalid target in `rule_map.json[{suite_key!r}]`"
                    )

            for u_rule in up_expected:
                tag, allowed = map_upstream_rule(suite_key, u_rule, rule_map)
                if tag == "mapped":
                    has_mapped_rule = True
                    expected_union |= allowed
                    if not (got_set & allowed):
                        case_ok = False
                        rule_mismatches.append(
                            f"`{cid}`: expected upstream `{u_rule}` maps to `{sorted(allowed)}`, "
                            f"but `cdc-verify` emitted `{got_all}`"
                        )

            for s_rule in up_silent:
                tag, s_allowed = map_upstream_rule(suite_key, s_rule, rule_map)
                if tag == "mapped":
                    has_mapped_rule = True
                    forbidden = s_allowed - expected_union
                    violated = got_set & forbidden
                    if violated:
                        case_ok = False
                        rule_mismatches.append(
                            f"`{cid}`: upstream silent rule `{s_rule}` (`{sorted(forbidden)}`) "
                            f"unexpectedly fired `{sorted(violated)}`"
                        )

            if spec_kind == "valid" and err_codes:
                case_ok = False
                rule_mismatches.append(f"`{cid}`: valid case emitted blocking errors `{err_codes}`")

            if case_ok:
                by_suite[suite]["rule_matched" if has_mapped_rule else "verdict_only"] += 1
        else:
            by_suite[suite]["verdict_only"] += 1

    harness_errs = list(summary.get("harness_errors", []))
    if harness_errs:
        tool_errors.append(f"qualify harness_errors={harness_errs}")
    if summary.get("false_positives") or summary.get("false_negatives"):
        errors.append(
            f"FP={len(summary.get('false_positives', []))}, "
            f"FN={len(summary.get('false_negatives', []))}"
        )
    errors.extend(rule_mismatches)

    ext_prec = float(summary.get("external_precision", 0.0)) * 100.0
    if active_count == 0 and not tool_errors:
        tool_errors.append("matched 0 active external cases for the supplied corpus and `--filter`")
    elif ext_prec < 90.0:
        errors.append(f"external precision {ext_prec:.1f}% < 90.0%")

    return by_suite, overrides, rule_mismatches, errors, tool_errors


def _code_allowed(patterns: list[str], code: str) -> bool:
    for raw in patterns:
        for pat in (p.strip() for p in raw.split("|") if p.strip()):
            if (pat.endswith("*") and code.startswith(pat[:-1])) or pat == code:
                return True
    return False


def audit_live_results(
    outcomes: list[dict],
    specs: dict[str, tuple[Path, dict]],
    rule_map: dict,
    live_results: dict[str, dict],
    has_prior_tool_errors: bool,
) -> tuple[list[tuple[str, str, str, str]], list[str], list[str]]:
    if not live_results:
        return [], [], []
    live_rows: list[tuple[str, str, str, str]] = []
    errors: list[str] = []
    tool_errors: list[str] = []
    live_compared = 0
    out_by_id = {r["id"]: (r.get("runs") or [{}])[0] for r in outcomes}

    for cid, lres in sorted(live_results.items()):
        _, spec = specs[cid]
        if validate_case_origin(cid, spec, rule_map) is not None:
            continue
        _, suite_key = resolve_suite(cid)
        ours = out_by_id.get(cid, {})
        o_verdict = ours.get("verdict", "-")
        err_codes = list(ours.get("error_codes", []))
        warn_codes = list(ours.get("warning_codes", []))
        o_codes = sorted(set(err_codes + warn_codes))
        o_str = f"`{o_verdict}` (`{','.join(o_codes) or '-'}`)"
        e_str = f"`{lres['verdict']}` (`{','.join(lres['rules']) or '-'}`)"
        origin_meta = spec.get("origin", {})
        has_ov = bool(origin_meta.get("mapping_override"))
        expected_live_verdict = origin_meta.get("upstream_verdict_override") or o_verdict

        if lres["status"] == "unsupported":
            status_cell = "UNSUPPORTED"
        elif lres["status"] != "ok":
            status_cell = "TOOL_ERROR"
            tool_errors.append(
                f"`{cid}` live external binary error: {lres['verdict']} ({lres['detail']})"
            )
        else:
            live_compared += 1
            mismatch_reasons: list[str] = []
            covered_local: set[str] = set()
            if lres["verdict"] != expected_live_verdict:
                mismatch_reasons.append(
                    f"live={lres['verdict']} vs expected={expected_live_verdict} (cdc-verify={o_verdict})"
                )
            if not has_ov:
                for u_rule in lres["rules"]:
                    tag, allowed = map_upstream_rule(suite_key, u_rule, rule_map)
                    if tag in ("unmapped", "invalid"):
                        mismatch_reasons.append(f"unmapped live rule `{u_rule}`")
                    elif tag == "mapped":
                        covered_local |= allowed
                        if not (set(o_codes) & allowed):
                            mismatch_reasons.append(
                                f"live `{u_rule}` -> `{sorted(allowed)}` not in `{o_codes}`"
                            )
            expect_meta = spec.get("expect") or {}
            allow_err = list(expect_meta.get("allow") or [])
            allow_warn = list(expect_meta.get("allow_warnings") or [])
            local_only = (
                []
                if has_ov
                else sorted(
                    {
                        c
                        for c in err_codes
                        if c not in covered_local and not _code_allowed(allow_err, c)
                    }
                    | {
                        c
                        for c in warn_codes
                        if c not in covered_local and not _code_allowed(allow_warn, c)
                    }
                )
            )
            if mismatch_reasons:
                status_cell = "MISMATCH"
                errors.append(f"`{cid}` live diff mismatch: {'; '.join(mismatch_reasons)}")
            elif has_ov:
                status_cell = "OVERRIDE"
            elif local_only:
                status_cell = f"LOCAL_ONLY({','.join(local_only)})"
            else:
                status_cell = "MATCH"
        live_rows.append((cid, o_str, e_str, status_cell))

    if live_compared == 0 and not has_prior_tool_errors and not tool_errors:
        tool_errors.append(
            "matched 0 live-comparable external cases (all selected cases were unsupported)"
        )
    return live_rows, errors, tool_errors


def render_markdown_report(
    summary: dict,
    rule_map: dict,
    by_suite: dict[str, dict[str, int]],
    overrides: list[tuple[str, list[str], list[str], str]],
    rule_mismatch_count: int,
    live_rows: list[tuple[str, str, str, str]],
) -> str:
    harness_err_count = len(summary.get("harness_errors", []))
    ext_prec = float(summary.get("external_precision", 0.0)) * 100.0
    rb_src = rule_map["sources"]["rtl-buddy-cdc"]
    cx_src = rule_map["sources"]["crux"]
    lines = [
        "# Cross-Oracle Audit Report (`cdc-verify` vs `rtl-buddy-cdc` & `crux`)",
        "",
        "## 1. Upstream Baselines & Non-Circular Rule-Map Audit",
        "",
        f"- **`rtl-buddy-cdc`**: `{rb_src['repo']}` @ `{rb_src['commit'][:12]}` ({rb_src['license']})",
        f"- **`crux`**: `{cx_src['repo']}` @ `{cx_src['commit'][:12]}` ({cx_src['license']})",
        f"- **Total external cases**: `{summary['total_cases']}` "
        f"(active valid `{summary['valid_active']}`, active buggy `{summary['buggy_active']}`, "
        f"skipped `{summary['skipped']}`)",
        f"- **Audit summary**: `FP = {len(summary['false_positives'])}`, "
        f"`FN = {len(summary['false_negatives'])}`, "
        f"`harness_errors = {harness_err_count}`, "
        f"`rule_map mismatches = {rule_mismatch_count}`, "
        f"`rule precision = {ext_prec:.1f}%` (wall `{summary['wall_ms']} ms`)",
        "",
        "| Suite | Active Valid | Active Buggy | Rule-Map Matched | Documented Override | Verdict-Only (No Mapped Rule ID) | Skipped |",
        "|---|---:|---:|---:|---:|---:|---:|",
    ]
    for s_name, counts in by_suite.items():
        lines.append(
            f"| `{s_name}` | {counts['valid']} | {counts['buggy']} | {counts['rule_matched']} | "
            f"{counts['override']} | {counts['verdict_only']} | {counts['skip']} |"
        )

    lines += [
        "",
        f"## 2. Documented Taxonomy Overrides ({len(overrides)} cases)",
        "",
        "| Case ID | Upstream Rule(s) | `cdc-verify` Rule(s) | Override Rationale |",
        "|---|---|---|---|",
    ]
    for cid, up, got, why in overrides:
        lines.append(f"| `{cid}` | `{','.join(up) or '-'}` | `{','.join(got) or 'pass'}` | {why} |")

    if live_rows:
        lines += [
            "",
            f"## 3. Live External Binary Diff ({len(live_rows)} cases)",
            "",
            "| Case ID | `cdc-verify` Verdict / Rules | External Binary Verdict / Rules | Audit |",
            "|---|---|---|---|",
        ]
        for cid, o_str, e_str, st in live_rows:
            lines.append(f"| `{cid}` | {o_str} | {e_str} | `{st}` |")

    lines.append("")
    return "\n".join(lines)


def build_markdown(
    qual_doc: dict,
    specs: dict[str, tuple[Path, dict]],
    rule_map: dict,
    live_results: dict[str, dict],
) -> tuple[str, list[str], list[str]]:
    by_suite, overrides, rule_mismatches, errors, tool_errors = audit_upstream_expectations(
        qual_doc, specs, rule_map
    )
    live_rows, live_errors, live_tool_errors = audit_live_results(
        qual_doc["cases"], specs, rule_map, live_results, bool(tool_errors)
    )
    errors.extend(live_errors)
    tool_errors.extend(live_tool_errors)
    md = render_markdown_report(
        qual_doc["summary"], rule_map, by_suite, overrides, len(rule_mismatches), live_rows
    )
    return md, errors, tool_errors


def emit_early_failure(out_path: Path | None, reason: str) -> int:
    print(f"error: {reason}", file=sys.stderr)
    if out_path is not None:
        md = (
            "# Cross-Oracle Audit Report — TOOL ERROR\n\n"
            f"- **Status**: `TOOL_ERROR` (`exit_code = 2`)\n"
            f"- **Detail**: {reason}\n"
        )
        try:
            out_path.parent.mkdir(parents=True, exist_ok=True)
            out_path.write_text(md, encoding="utf-8")
        except OSError as exc:
            print(
                f"error: failed to write cross-oracle error report `{out_path}`: {exc}",
                file=sys.stderr,
            )
    return 2


def _run_main(args: argparse.Namespace) -> int:
    if args.out is not None and args.out.exists() and args.out.is_dir():
        return emit_early_failure(None, f"`--out` path `{args.out}` is a directory")
    if not math.isfinite(args.timeout) or args.timeout <= 0.0 or not math.isfinite(args.timeout * 4.0):
        return emit_early_failure(
            args.out, f"`--timeout` must be a finite positive number, got `{args.timeout}`"
        )
    jobs = max(1, min(3, args.jobs))
    cdc_bin = args.cdc_verify_bin.resolve()
    if not (cdc_bin.is_file() and os.access(cdc_bin, os.X_OK)):
        return emit_early_failure(args.out, f"executable `cdc-verify` not found at `{cdc_bin}`")

    if args.mode == "upstream" and (args.rtl_buddy_bin is not None or args.crux_bin is not None):
        return emit_early_failure(
            args.out, "`--rtl-buddy-bin` / `--crux-bin` require `--mode live`"
        )
    if args.mode == "live" and args.rtl_buddy_bin is None and args.crux_bin is None:
        return emit_early_failure(
            args.out, "`--mode live` requires `--rtl-buddy-bin` and/or `--crux-bin`"
        )
    for b in (args.rtl_buddy_bin, args.crux_bin):
        if b is not None and not (b.is_file() and os.access(b, os.X_OK)):
            return emit_early_failure(
                args.out, f"external binary `{b}` is missing or not executable"
            )

    ext_dir = args.corpus_external.resolve()
    rule_map_path = args.rule_map.resolve()
    if not ext_dir.is_dir() or not rule_map_path.is_file():
        return emit_early_failure(
            args.out, f"missing external corpus `{ext_dir}` or rule map `{rule_map_path}`"
        )

    try:
        specs = load_external_specs(ext_dir)
        rule_map = json.loads(rule_map_path.read_text(encoding="utf-8"))
    except (OSError, ValueError, KeyError, TypeError) as exc:
        return emit_early_failure(args.out, f"failed to load corpus specs or rule map: {exc}")

    schema_err = validate_rule_map(rule_map)
    if schema_err is not None:
        return emit_early_failure(args.out, f"invalid rule map `{rule_map_path}`: {schema_err}")

    with tempfile.TemporaryDirectory(prefix="cdc-cross-oracle-") as tmp:
        q_json = Path(tmp) / "qualify_external.json"
        q_cmd = [
            str(cdc_bin),
            "qualify",
            "--corpus",
            str(ext_dir),
            "--jobs",
            str(jobs),
            "--json",
            str(q_json),
        ]
        if args.filter is not None:
            q_cmd += ["--filter", args.filter]
        rc, out, timed_out, spawn_err, _ = run_pgroup(
            q_cmd,
            CDC_ROOT,
            max(180.0, args.timeout * 4.0),
        )
        if spawn_err is not None or timed_out or rc not in (0, 1) or not q_json.is_file():
            return emit_early_failure(
                args.out,
                f"`cdc-verify qualify` execution error "
                f"(rc={rc}, timed_out={timed_out}, spawn_err={spawn_err}):\n{out[-800:]}",
            )
        qual_doc = json.loads(q_json.read_text(encoding="utf-8"))

    ran_ids, sel_err = validate_qualify_selection(qual_doc, specs, args.filter)
    if sel_err is not None or ran_ids is None:
        return emit_early_failure(args.out, sel_err or "invalid qualify selection")
    for cid in sorted(ran_ids):
        origin_err = validate_case_origin(cid, specs[cid][1], rule_map)
        if origin_err is not None:
            return emit_early_failure(args.out, origin_err)
    live_results: dict[str, dict] = {}
    extra_tool_errs: list[str] = []
    if args.mode == "live":
        ext_bins = {
            "rbcdc": args.rtl_buddy_bin,
            "crux": args.crux_bin,
        }
        tasks = []
        for cid, (cdir, spec) in specs.items():
            if cid not in ran_ids or spec.get("status", "active") != "active":
                continue
            suite, _ = resolve_suite(cid)
            ext_bin = ext_bins[suite]
            if ext_bin is not None:
                tasks.append((cid, ext_bin.resolve(), suite, cdir, spec))
        if not tasks:
            extra_tool_errs.append(
                "`--mode live` matched 0 runnable external cases for the supplied binary and filter"
            )
        else:
            with ThreadPoolExecutor(max_workers=jobs) as pool:
                futs = {
                    cid: pool.submit(run_live_external, b, suite, cdir, spec, rule_map, args.timeout)
                    for cid, b, suite, cdir, spec in tasks
                }
                for cid, fut in futs.items():
                    live_results[cid] = fut.result()

    md, errs, tool_errs = build_markdown(qual_doc, specs, rule_map, live_results)
    tool_errs = extra_tool_errs + tool_errs
    if tool_errs or errs:
        diag = ["## Audit Failures & Tool Errors", ""]
        for te in tool_errs:
            diag.append(f"- `TOOL_ERROR`: {te}")
        for e in errs:
            diag.append(f"- `MISMATCH`: {e}")
        diag.append("")
        md = md + "\n" + "\n".join(diag)
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(md, encoding="utf-8")
        print(
            f"cross-oracle report written to {args.out} "
            f"({len(ran_ids)} external cases, {len(errs)} mismatch(es), {len(tool_errs)} tool error(s))"
        )
    else:
        sys.stdout.write(md)

    for te in tool_errs:
        print(f"CROSS-ORACLE TOOL ERROR: {te}", file=sys.stderr)
    for e in errs:
        print(f"CROSS-ORACLE ERROR: {e}", file=sys.stderr)

    if tool_errs:
        return 2
    if errs or rc != 0:
        return 1
    return 0


class _CliParser(argparse.ArgumentParser):
    def error(self, message: str) -> None:
        raise ValueError(message)


def _peek_out_arg(raw_argv: list[str]) -> Path | None:
    for i, tok in enumerate(raw_argv):
        if tok == "--out" and i + 1 < len(raw_argv):
            return Path(raw_argv[i + 1])
        if tok.startswith("--out="):
            val = tok.split("=", 1)[1].strip()
            if val:
                return Path(val)
    return None


def main(argv: list[str] | None = None) -> int:
    cap_cpu_affinity(3)
    raw_argv = list(sys.argv[1:] if argv is None else argv)
    early_out = _peek_out_arg(raw_argv)
    ap = _CliParser(description=__doc__)
    ap.add_argument("--mode", choices=("upstream", "live"), default="upstream")
    ap.add_argument("--cdc-verify-bin", type=Path, default=DEFAULT_BIN)
    ap.add_argument("--rtl-buddy-bin", type=Path, default=None)
    ap.add_argument("--crux-bin", type=Path, default=None)
    ap.add_argument("--corpus-external", type=Path, default=CORPUS_DIR / "external")
    ap.add_argument("--rule-map", type=Path, default=CORPUS_DIR / "rule_map.json")
    ap.add_argument("--filter", type=str, default=None, help="optional case ID glob filter")
    ap.add_argument("--jobs", type=int, default=3)
    ap.add_argument("--timeout", type=float, default=60.0)
    ap.add_argument(
        "--out", type=Path, default=None, help="output Markdown path (prints to stdout if omitted)"
    )
    try:
        args = ap.parse_args(raw_argv)
    except ValueError as exc:
        return emit_early_failure(early_out, f"invalid CLI arguments: {exc}")
    try:
        return _run_main(args)
    except Exception as exc:
        return emit_early_failure(
            args.out, f"unexpected cross_oracle failure ({type(exc).__name__}): {exc}"
        )


if __name__ == "__main__":
    sys.exit(main())
