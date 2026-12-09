"""Deterministic anchor-driven CDC/RDC mutation operators (M01..M12).

Every operator transforms only lines or blocks annotated with `//@mut` or
`//@mut-begin ... //@mut-end` in the valid seed designs under `corpus/valid/`.
"""

from __future__ import annotations

import re
from dataclasses import dataclass


@dataclass(frozen=True)
class MutationSpec:
    """One mutant specification (operator + optional variant + target anchor id)."""

    op: str
    variant: str = ""
    anchor_id: str = ""


@dataclass(frozen=True)
class MutationOutcome:
    """Mutated SystemVerilog source and expected corpus verification contract."""

    sv: str
    expect: dict


def parse_kv(text: str) -> dict[str, str]:
    """Parse `key=value` pairs from a `//@mut` annotation (supports balanced parens in rhs)."""
    out: dict[str, str] = {}
    i = 0
    n = len(text)
    while i < n:
        while i < n and text[i].isspace():
            i += 1
        if i >= n:
            break
        eq = text.find("=", i)
        if eq < 0:
            break
        key = text[i:eq].strip()
        j = eq + 1
        depth = 0
        while j < n:
            ch = text[j]
            if ch in "({[":
                depth += 1
            elif ch in ")}]":
                depth = max(0, depth - 1)
            elif ch.isspace() and depth == 0:
                break
            j += 1
        out[key] = text[eq + 1 : j]
        i = j
    return out


def _find_line_anchor(lines: list[str], site: str, anchor_id: str) -> tuple[int, dict[str, str]]:
    for idx, line in enumerate(lines):
        pos = line.find("//@mut ")
        if pos < 0:
            continue
        kv = parse_kv(line[pos + len("//@mut ") :])
        if kv.get("site") == site and (not anchor_id or kv.get("id") == anchor_id):
            return idx, kv
    raise ValueError(f"anchor `//@mut site={site} id={anchor_id}` not found")


def _find_block_anchor(lines: list[str], site: str, anchor_id: str) -> tuple[int, int, dict[str, str]]:
    for idx, line in enumerate(lines):
        pos = line.find("//@mut-begin ")
        if pos < 0:
            continue
        kv = parse_kv(line[pos + len("//@mut-begin ") :])
        if kv.get("site") == site and (not anchor_id or kv.get("id") == anchor_id):
            for end in range(idx + 1, len(lines)):
                if "//@mut-end" in lines[end]:
                    return idx, end, kv
            raise ValueError(f"unterminated `//@mut-begin site={site}` at line {idx + 1}")
    raise ValueError(f"block anchor `//@mut-begin site={site} id={anchor_id}` not found")


def _strip_mut_comment(line: str) -> str:
    pos = line.find("//@mut")
    return line[:pos].rstrip() if pos >= 0 else line


def _render_clean_sv(lines: list[str]) -> str:
    cleaned: list[str] = []
    for line in lines:
        if line.lstrip().startswith("//@mut"):
            continue
        cleaned.append(_strip_mut_comment(line))
    return "\n".join(cleaned) + "\n"


def strip_mut_annotations(sv: str) -> str:
    return _render_clean_sv(sv.splitlines())


def _indent(line: str) -> str:
    return line[: len(line) - len(line.lstrip(" \t"))]


def _replace_nba(code: str, dst: str, old_rhs: str, new_rhs: str) -> str:
    """Replace `<dst> <= <old_rhs>;` allowing arbitrary alignment spaces around `<=`."""
    pat = re.compile(rf"(\b{re.escape(dst)}\s*<=\s*){re.escape(old_rhs)}(\s*;)")
    if not pat.search(code):
        raise ValueError(f"expected `{dst} <= {old_rhs};` in `{code.strip()}`")
    return pat.sub(rf"\g<1>{new_rhs}\g<2>", code, count=1)


def _req(rule: str, **extra: object) -> dict:
    d: dict = {"rule": rule}
    d.update(extra)
    return d


def apply_operator(sv: str, spec: MutationSpec, has_payload: bool) -> MutationOutcome:
    """Apply `spec` to `sv` and return the mutated RTL and expectation contract."""
    lines = sv.splitlines()
    op = spec.op
    var = spec.variant
    aid = spec.anchor_id
    payload_allow = ["CDC-001"] if has_payload else []

    if op == "M01":
        idx, kv = _find_line_anchor(lines, "sync_s2", aid)
        code = _strip_mut_comment(lines[idx])
        dst, s1, src = kv["dst"], kv["s1"], kv["src"]
        lines[idx] = _replace_nba(code, dst, s1, src)
        return MutationOutcome(
            sv=_render_clean_sv(lines),
            expect={
                "verdict": "fail",
                "require": [_req("CDC-002|CDC-005")],
                "allow": payload_allow,
            },
        )

    if op == "M02":
        idx, kv = _find_line_anchor(lines, "sync_s1", aid)
        code = _strip_mut_comment(lines[idx])
        dst, src, alt = kv["dst"], kv["src"], kv["alt"]
        sel = kv.get("sel", alt)
        expr_map = {
            "a": f"({src} & {alt})",
            "o": f"({src} | {alt})",
            "x": f"({src} ^ {alt})",
            "m": f"({sel} ? {src} : {alt})",
        }
        if var not in expr_map:
            raise ValueError(f"M02: unknown variant `{var}`")
        lines[idx] = _replace_nba(code, dst, src, expr_map[var])
        return MutationOutcome(
            sv=_render_clean_sv(lines),
            expect={
                "verdict": "fail",
                "require": [_req("CDC-003", sink_glob=f"*{dst}*")],
                "allow": payload_allow,
            },
        )

    if op == "M03":
        idx, kv = _find_line_anchor(lines, "s1_fanout", aid)
        code = _strip_mut_comment(lines[idx])
        dst, s1, local = kv["dst"], kv["s1"], kv["local"]
        lines[idx] = _replace_nba(code, dst, local, f"{s1} & {local}")
        return MutationOutcome(
            sv=_render_clean_sv(lines),
            expect={
                "verdict": "fail",
                "require": [_req("CDC-005")],
                "allow": payload_allow,
            },
        )

    if op == "M04":
        if var == "comb":
            idx, kv = _find_line_anchor(lines, "sync_s2", aid)
            code = _strip_mut_comment(lines[idx])
            dst, s1, mask = kv["dst"], kv["s1"], kv["mask"]
            lines[idx] = _replace_nba(code, dst, s1, f"{s1} & {mask}")
            return MutationOutcome(
                sv=_render_clean_sv(lines),
                expect={
                    "verdict": "fail",
                    "require": [_req("CDC-005")],
                    "allow": payload_allow,
                },
            )
        if var == "neg":
            idx, kv = _find_line_anchor(lines, "s2_edge", aid)
            code = _strip_mut_comment(lines[idx])
            clk = kv["clk"]
            if f"posedge {clk}" not in code:
                raise ValueError(f"M04:neg expected `posedge {clk}` on line {idx + 1}")
            lines[idx] = code.replace(f"posedge {clk}", f"negedge {clk}", 1)
            return MutationOutcome(
                sv=_render_clean_sv(lines),
                expect={
                    "verdict": "fail",
                    "require": [_req("CDC-005")],
                    "allow": payload_allow,
                },
            )
        if var == "en":
            idx, kv = _find_line_anchor(lines, "sync_s2", aid)
            code = _strip_mut_comment(lines[idx])
            dst, s1, en = kv["dst"], kv["s1"], kv["en"]
            pat = re.compile(rf"(\b{re.escape(dst)}\s*<=\s*{re.escape(s1)}\s*;)")
            if not pat.search(code):
                raise ValueError(f"M04:en expected `{dst} <= {s1};` on line {idx + 1}")
            lines[idx] = pat.sub(rf"if ({en}) \g<1>", code, count=1)
            return MutationOutcome(
                sv=_render_clean_sv(lines),
                expect={
                    "verdict": "fail",
                    "require": [_req("CDC-005")],
                    "allow": sorted(set(payload_allow + ["CDC-001"])),
                },
            )
        raise ValueError(f"M04: unknown variant `{var}`")

    if op == "M05":
        idx, kv = _find_line_anchor(lines, "gray_enc", aid)
        code = _strip_mut_comment(lines[idx])
        dst, bin_sig = kv["dst"], kv["bin"]
        eq = code.find("=")
        if eq < 0 or dst not in code[:eq]:
            raise ValueError(f"M05: expected assignment to `{dst}` on line {idx + 1}")
        lines[idx] = f"{code[:eq + 1]} {bin_sig};"
        return MutationOutcome(
            sv=_render_clean_sv(lines),
            expect={
                "verdict": "fail",
                "require": [_req("CDC-004")],
                "allow": [],
            },
        )

    if op == "M06":
        start, end, kv = _find_block_anchor(lines, "bus_raw_sync", aid)
        ind = _indent(lines[start])
        clk, rst, src, dst, w = kv["dst_clk"], kv["dst_rst"], kv["src"], kv["dst"], int(kv["width"])
        raw_s1 = f"{dst}_raw_sync1"
        repl = [
            f"{ind}logic [{w - 1}:0] {raw_s1};",
            f"{ind}always_ff @(posedge {clk} or negedge {rst}) begin",
            f"{ind}    if (!{rst}) begin",
            f"{ind}        {raw_s1} <= '0;",
            f"{ind}        {dst} <= '0;",
            f"{ind}    end else begin",
            f"{ind}        {raw_s1} <= {src};",
            f"{ind}        {dst} <= {raw_s1};",
            f"{ind}    end",
            f"{ind}end",
        ]
        lines[start : end + 1] = repl
        return MutationOutcome(
            sv=_render_clean_sv(lines),
            expect={
                "verdict": "fail",
                "require": [_req("CDC-004", sink_glob=f"*{dst}*")],
                "allow": [],
            },
        )

    if op == "M07":
        idx, kv = _find_line_anchor(lines, "qual_bypass", aid)
        code = _strip_mut_comment(lines[idx])
        dst, src = kv["dst"], kv["src"]
        if "else if (" in code and f"{dst} <= {src};" in code:
            ind = _indent(code)
            lines[idx] = f"{ind}else {dst} <= {src};"
        elif "if (" in code and "begin" in code:
            ind = _indent(code)
            lines[idx] = f"{ind}if (1'b1) begin"
        else:
            raise ValueError(f"M07: unsupported statement shape on line {idx + 1}: {code}")
        return MutationOutcome(
            sv=_render_clean_sv(lines),
            expect={
                "verdict": "fail",
                "require": [_req("CDC-001", sink_glob=f"*{dst}*")],
                "allow": [],
            },
        )

    if op == "M08":
        if var == "data":
            idx, kv = _find_line_anchor(lines, "s1_fanout", aid)
            code = _strip_mut_comment(lines[idx])
            dst, local, src_clk = kv["dst"], kv["local"], kv["src_clk"]
            lines[idx] = _replace_nba(code, dst, local, src_clk)
            return MutationOutcome(
                sv=_render_clean_sv(lines),
                expect={
                    "verdict": "fail",
                    "require": [_req("CDC-008", sink_glob=f"*{dst}*")],
                    "allow": [],
                },
            )
        if var in ("gate", "mux"):
            idx, kv = _find_line_anchor(lines, "clk_mux", aid)
            code = _strip_mut_comment(lines[idx])
            ind = _indent(code)
            clk_a, clk_b, bad_en, sel = kv["clk_a"], kv["clk_b"], kv["bad_en"], kv["sel"]
            if var == "gate":
                lines[idx] = f"{ind}wire gclk = {clk_a} & {bad_en};"
            else:
                lines[idx] = f"{ind}wire gclk = {sel} ? {clk_a} : {clk_b};"
            return MutationOutcome(
                sv=_render_clean_sv(lines),
                expect={
                    "verdict": "fail",
                    "require": [_req("CDC-008")],
                    "allow": [],
                },
            )
        raise ValueError(f"M08: unknown variant `{var}`")

    if op == "M09":
        start, end, kv = _find_block_anchor(lines, "latch_cap", aid)
        ind = _indent(lines[start])
        clk, q, src = kv["clk"], kv["q"], kv["src"]
        repl = [
            f"{ind}always_latch begin",
            f"{ind}    if ({clk}) {q} = {src};",
            f"{ind}end",
        ]
        lines[start : end + 1] = repl
        return MutationOutcome(
            sv=_render_clean_sv(lines),
            expect={
                "verdict": "fail",
                "require": [_req("CDC-009")],
                "allow": sorted(set(payload_allow + ["SETUP-005"])),
            },
        )

    if op == "M10":
        if var == "bypass":
            site = "rst_consumer" if aid == "cons" else "rst_consumer2"
            start, end, kv = _find_block_anchor(lines, site, aid)
            sync_rst, raw_rst = kv["sync_rst"], kv["raw_rst"]
            block = [l.replace(sync_rst, raw_rst) for l in lines[start + 1 : end]]
            lines[start : end + 1] = block
            return MutationOutcome(
                sv=_render_clean_sv(lines),
                expect={
                    "verdict": "fail",
                    "require": [_req("RDC-002", sink_glob=f"*{kv['q']}*")],
                    "allow": [],
                },
            )
        if var == "split_rst":
            idx, kv = _find_line_anchor(lines, "rst_pipe", aid)
            rst, alt_rst = kv["rst"], kv["alt_rst"]
            lines[idx] = _strip_mut_comment(lines[idx]).replace(rst, alt_rst)
            if f"!{rst}" not in lines[idx + 1]:
                raise ValueError(f"M10:split_rst expected `!{rst}` on line {idx + 2}")
            lines[idx + 1] = lines[idx + 1].replace(f"!{rst}", f"!{alt_rst}")
            return MutationOutcome(
                sv=_render_clean_sv(lines),
                expect={
                    "verdict": "fail",
                    "require": [_req("RDC-001")],
                    "allow": [],
                },
            )
        if var == "foreign":
            start, end, kv = _find_block_anchor(lines, "rst_consumer2", aid)
            sync_rst, foreign_rst = kv["sync_rst"], kv["foreign_rst"]
            block = [l.replace(sync_rst, foreign_rst) for l in lines[start + 1 : end]]
            lines[start : end + 1] = block
            return MutationOutcome(
                sv=_render_clean_sv(lines),
                expect={
                    "verdict": "fail",
                    "require": [_req("RDC-002", sink_glob=f"*{kv['q']}*")],
                    "allow": [],
                },
            )
        raise ValueError(f"M10: unknown variant `{var}`")

    if op == "M11":
        site = "rst_consumer" if aid == "cons" else "rst_consumer2"
        start, end, kv = _find_block_anchor(lines, site, aid)
        ind = _indent(lines[start])
        clk, sync_rst, clr, q, d = kv["clk"], kv["sync_rst"], kv["clr"], kv["q"], kv["d"]
        if var == "comb":
            repl = [
                f"{ind}wire bad_rst_n = {sync_rst} & ~{clr};",
                f"{ind}always_ff @(posedge {clk} or negedge bad_rst_n) begin",
                f"{ind}    if (!bad_rst_n) {q} <= 1'b0;",
                f"{ind}    else            {q} <= {d};",
                f"{ind}end",
            ]
            lines[start : end + 1] = repl
            return MutationOutcome(
                sv=_render_clean_sv(lines),
                expect={
                    "verdict": "fail",
                    "require": [_req("RDC-003", sink_glob=f"*{q}*")],
                    "allow": [],
                },
            )
        if var == "pol":
            repl = [
                f"{ind}always_ff @(posedge {clk} or posedge {sync_rst}) begin",
                f"{ind}    if ({sync_rst}) {q} <= 1'b0;",
                f"{ind}    else            {q} <= {d} & ~{clr};",
                f"{ind}end",
            ]
            lines[start : end + 1] = repl
            return MutationOutcome(
                sv=_render_clean_sv(lines),
                expect={
                    "verdict": "fail",
                    "require": [_req("RDC-004", sink_glob=f"*{q}*")],
                    "allow": [],
                },
            )
        raise ValueError(f"M11: unknown variant `{var}`")

    if op == "M12":
        if var == "pulse":
            idx, kv = _find_line_anchor(lines, "sync_s1", aid)
            code = _strip_mut_comment(lines[idx])
            dst, src, raw = kv["dst"], kv["src"], kv["pulse_raw"]
            lines[idx] = _replace_nba(code, dst, src, raw)
            return MutationOutcome(
                sv=_render_clean_sv(lines),
                expect={
                    "verdict": "fail",
                    "require": [{"rule": "CDC-013"}],
                    "plan": {"min_sync_chains": 1},
                    "formal": {"obligation": "OBL-PULSE", "expect": "cex"},
                },
            )
        if var == "fifo":
            idx, kv = _find_line_anchor(lines, "fifo_full", aid)
            code = _strip_mut_comment(lines[idx])
            eq = code.find("=")
            lines[idx] = f"{code[:eq + 1]} {kv['rhs']};"
            return MutationOutcome(
                sv=_render_clean_sv(lines),
                expect={
                    "verdict": "fail",
                    "require": [{"rule": "CDC-015"}],
                    "plan": {"min_gray_buses": 2, "min_payloads": 1},
                    "formal": {"obligation": "OBL-FIFO", "expect": "cex"},
                },
            )
        if var == "hs":
            idx, kv = _find_line_anchor(lines, "hs_hold", aid)
            dst, src = kv["dst"], kv["src"]
            del lines[idx]
            inserted = False
            for j in range(max(0, idx - 6), idx):
                if "alt_a <= alt_a_in;" in lines[j]:
                    lines.insert(j + 1, f"{_indent(lines[j])}{dst} <= {src};")
                    inserted = True
                    break
            if not inserted:
                raise ValueError("M12:hs could not locate insertion point before hs_hold")
            return MutationOutcome(
                sv=_render_clean_sv(lines),
                expect={
                    "verdict": "fail",
                    "require": [{"rule": "CDC-014"}],
                    "plan": {"min_sync_chains": 2, "min_payloads": 1},
                    "formal": {"obligation": "OBL-HANDSHAKE", "expect": "cex"},
                },
            )
        if var == "reconv":
            start, end, kv = _find_block_anchor(lines, "reconv_inject", "")
            ind = _indent(lines[start])
            clk, rst, src, peer, out = kv["clk"], kv["rst"], kv["src"], kv["peer"], kv["out"]
            repl = [
                f"{ind}logic reconv_s1, reconv_s2;",
                f"{ind}always_ff @(posedge {clk} or negedge {rst}) begin",
                f"{ind}    if (!{rst}) begin reconv_s1 <= 1'b0; reconv_s2 <= 1'b0; end",
                f"{ind}    else        begin reconv_s1 <= {src}; reconv_s2 <= reconv_s1; end",
                f"{ind}end",
                f"{ind}always_ff @(posedge {clk} or negedge {rst}) begin",
                f"{ind}    if (!{rst}) {out} <= 1'b0;",
                f"{ind}    else        {out} <= {peer} & ~reconv_s2;",
                f"{ind}end",
            ]
            lines[start : end + 1] = repl
            return MutationOutcome(
                sv=_render_clean_sv(lines),
                expect={
                    "verdict": "fail",
                    "require": [{"rule": "CDC-006"}],
                    "plan": {"min_reconvergences": 1},
                    "formal": {"obligation": "OBL-RECONV", "expect": "cex"},
                },
            )
        raise ValueError(f"M12: unknown variant `{var}`")

    raise ValueError(f"unknown operator `{op}`")
