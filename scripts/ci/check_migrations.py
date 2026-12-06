#!/usr/bin/env python3
"""Migrations are only ever appended.

A server applies `server/migrations` at startup and sqlx records the
checksum of every file it applied. A database of an earlier release holds
a prefix of today's files, so it upgrades cleanly exactly when:

- every migration file of that release is still here, byte for byte
  (an edited file fails the checksum check at startup; a removed one
  leaves the database with a version this build does not know), and
- every new file is numbered after all of the old ones (sqlx refuses to
  apply a version lower than one already applied).

This script checks both against one or more base revisions. With no
`--base` it compares with the latest stable and dev release tags, if any
exist. `server/tests/migrations.rs` then proves that the server upgrades
from every prefix of the current files, with data.

    python3 scripts/ci/check_migrations.py --base origin/main
    python3 scripts/ci/check_migrations.py --base HEAD^ --release-tags
    python3 scripts/ci/check_migrations.py --self-test
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

DIR = "server/migrations"
NAME = re.compile(r"^(\d{4})_[a-z0-9_]+\.sql$")


def git(*args: str, cwd: Path) -> bytes:
    return subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True).stdout


def files_at(rev: str | None, repo: Path) -> dict[str, bytes]:
    """Migration file name to content, at `rev` (None: the working tree)."""
    if rev is None:
        d = repo / DIR
        return {p.name: p.read_bytes() for p in sorted(d.iterdir()) if p.is_file()}
    names = git("ls-tree", "--name-only", f"{rev}:{DIR}", cwd=repo).decode().split()
    return {n: git("show", f"{rev}:{DIR}/{n}", cwd=repo) for n in names}


def shape_problems(new: dict[str, bytes]) -> list[str]:
    out = []
    for name in new:
        if not NAME.match(name):
            out.append(f"{name}: not named NNNN_lowercase_words.sql")
    versions = [int(NAME.match(n).group(1)) for n in new if NAME.match(n)]
    if sorted(versions) != list(range(1, len(versions) + 1)):
        out.append(f"versions are not 1..{len(versions)} without gaps or repeats: {sorted(versions)}")
    return out


def append_problems(old: dict[str, bytes], new: dict[str, bytes]) -> list[str]:
    out = []
    for name, content in old.items():
        if name not in new:
            out.append(f"{name}: removed or renamed (databases of the base have it applied)")
        elif new[name] != content:
            out.append(f"{name}: changed (databases of the base recorded its old checksum)")
    newest_old = max((int(NAME.match(n).group(1)) for n in old if NAME.match(n)), default=0)
    for name in new:
        m = NAME.match(name)
        if name not in old and m and int(m.group(1)) <= newest_old:
            out.append(f"{name}: added with a version at or below {newest_old}, the newest of the base")
    return out


def release_tags(repo: Path) -> list[str]:
    """The newest stable tag and the newest dev tag, where they exist,
    leaving out tags on HEAD itself: on a tag push the tag being built is
    not a previous release."""
    head = git("rev-parse", "HEAD", cwd=repo).decode().strip()
    on_head = set(git("tag", "--points-at", head, cwd=repo).decode().split())
    tags = [t for t in git("tag", "--list", "v*", "--sort=-v:refname", cwd=repo).decode().split()
            if t not in on_head]
    stable = [t for t in tags if re.fullmatch(r"v\d+\.\d+\.\d+", t)]
    dev = [t for t in tags if re.fullmatch(r"v\d+\.\d+\.\d+-dev\.\d+", t)]
    return stable[:1] + dev[:1]


def self_test() -> int:
    a, b = b"CREATE TABLE a ();\n", b"CREATE TABLE b ();\n"
    base = {"0001_init.sql": a}
    cases = [
        ({"0001_init.sql": a, "0002_more.sql": b}, 0),
        ({"0001_init.sql": b}, 1),
        ({"0002_more.sql": b}, 2),
        ({"0001_init.sql": a, "0003_skip.sql": b}, 1),
        ({"0001_init.sql": a, "0002_Bad-Name.sql": b}, 1),
        ({"0001_init.sql": a, "0001_again.sql": b}, 2),
    ]
    failed = 0
    for new, want in cases:
        got = shape_problems(new) + append_problems(base, new)
        if len(got) != want:
            failed += 1
            print(f"self-test: {sorted(new)}: expected {want} problems, got {got}")
    print("self-test:", "failed" if failed else "ok")
    return 1 if failed else 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--base", action="append", default=[], help="revision to compare with (repeatable)")
    ap.add_argument("--repo", default=str(Path(__file__).resolve().parents[2]))
    ap.add_argument("--release-tags", action="store_true",
                    help="also compare with the newest stable and dev release tags (the default without --base)")
    ap.add_argument("--self-test", action="store_true")
    a = ap.parse_args()
    if a.self_test:
        return self_test()
    repo = Path(a.repo)
    new = files_at(None, repo)
    bases = list(a.base)
    if a.release_tags or not bases:
        bases += [t for t in release_tags(repo) if t not in bases]
    bad = shape_problems(new)
    if not bases:
        print("no base revision given and no release tag exists: only the current files were checked")
    for rev in bases:
        try:
            git("rev-parse", "--verify", "--quiet", f"{rev}^{{commit}}", cwd=repo)
        except subprocess.CalledProcessError:
            print(f"error: {rev} is not a revision of this repository (fetch it first)")
            return 2
        try:
            old = files_at(rev, repo)
        except subprocess.CalledProcessError as e:
            # A base from before the server existed has no migrations.
            if any(m in e.stderr for m in (b"does not exist", b"not a tree", b"Not a valid object name")):
                old = {}
            else:
                print(f"cannot read {DIR} at {rev}: {e.stderr.decode().strip()}")
                return 2
        found = append_problems(old, new)
        print(f"against {rev}: {len(old)} migrations there, {len(new)} here, "
              f"{'ok' if not found else f'{len(found)} problems'}")
        bad += [f"against {rev}: {p}" for p in found]
    for p in bad:
        print(f"error: {p}")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
