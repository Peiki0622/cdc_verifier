"""Entry-type-aware recursive directory tree comparator for corpus `--check` gates."""

from __future__ import annotations

import os
import stat
from pathlib import Path


def trees_equal(a: Path, b: Path, *, label: str = "corpus") -> list[str]:
    try:
        ma = stat.S_IFMT(a.lstat().st_mode)
        mb = stat.S_IFMT(b.lstat().st_mode)
    except OSError as exc:
        return [f"uncomparable: {a}: {exc}"]
    if ma != mb:
        return [f"type mismatch: {a}"]
    if ma == stat.S_IFLNK:
        return [f"symlink target differs: {a}"] if os.readlink(a) != os.readlink(b) else []
    if ma == stat.S_IFREG:
        return [f"differs: {a}"] if a.read_bytes() != b.read_bytes() else []
    if ma != stat.S_IFDIR:
        return [f"unsupported entry type: {a}"]
    a_entries = sorted(p.name for p in a.iterdir())
    b_entries = sorted(p.name for p in b.iterdir())
    a_set = set(a_entries)
    b_set = set(b_entries)
    diffs = [f"only in {label}: {a / x}" for x in a_entries if x not in b_set]
    diffs += [f"missing in {label}: {a / x}" for x in b_entries if x not in a_set]
    for name in a_entries:
        if name in b_set:
            diffs += trees_equal(a / name, b / name, label=label)
    return diffs
