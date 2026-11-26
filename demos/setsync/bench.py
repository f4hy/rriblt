"""Compare setsync's traffic with rsync's on a tree where little changed.

    python demos/setsync/bench.py [--files N ...] [--changes D ...]

Builds a tree of N empty files, copies it with `cp -a`, then changes D files
in the copy: a third are modified, a third deleted and a third added. It
then measures:

- setsync: total bytes in both directions, and a check that the reported
  differences are exactly the ones made;
- rsync `-a -n --delete --stats`: "Total bytes sent" plus "received".

The rsync run is a dry run, so the figure covers only its file-list exchange
and comparison, not any data transfer. Empty files keep the trees cheap to
create (on tmpfs too); both tools look only at metadata here.
"""

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import setsync  # noqa: E402


def build(root: str, n: int) -> list[str]:
    paths = []
    for i in range(n):
        d = os.path.join(root, f"d{i // 1000:04d}")
        if i % 1000 == 0:
            os.makedirs(d)
        p = os.path.join(d, f"file-{i:07d}.dat")
        open(p, "wb").close()
        os.utime(p, (1_700_000_000 + i, 1_700_000_000 + i))
        paths.append(os.path.relpath(p, root))
    return paths


def mutate(root: str, paths: list[str], d: int) -> tuple[set, set, set]:
    step = max(1, len(paths) // max(d, 1))
    picked = paths[::step][:d]
    modified, deleted, added = set(), set(), set()
    for k, rel in enumerate(picked):
        p = os.path.join(root, rel)
        if k % 3 == 0:
            with open(p, "ab") as f:
                f.write(b"x")
            modified.add(rel)
        elif k % 3 == 1:
            os.remove(p)
            deleted.add(rel)
        else:
            new = os.path.join(os.path.dirname(rel), f"new-{k}.dat")
            open(os.path.join(root, new), "wb").close()
            added.add(new)
    return modified, deleted, added


def rsync_bytes(src: str, dst: str) -> int:
    out = subprocess.run(
        ["rsync", "-a", "-n", "--delete", "--stats", src + "/", dst + "/"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    sent = int(re.search(r"Total bytes sent: ([\d,]+)", out)[1].replace(",", ""))
    recv = int(re.search(r"Total bytes received: ([\d,]+)", out)[1].replace(",", ""))
    return sent + recv


def main() -> None:
    p = argparse.ArgumentParser()
    p.add_argument("--files", type=int, nargs="+", default=[100_000, 500_000])
    p.add_argument("--changes", type=int, nargs="+", default=[10, 1000])
    p.add_argument("--dir", default=None, help="scratch directory (default: system temp)")
    args = p.parse_args()

    have_rsync = shutil.which("rsync") is not None
    print(
        f"{'files':>10} {'changed':>8} | {'setsync':>10} {'cells':>7} {'RTs':>4} "
        f"{'time':>6} | {'rsync -n':>10} {'time':>6} | {'ratio':>7}"
    )
    for n in args.files:
        with tempfile.TemporaryDirectory(dir=args.dir) as tmp:
            a = os.path.join(tmp, "a")
            os.makedirs(a)
            paths = build(a, n)
            for d in args.changes:
                b = os.path.join(tmp, "b")
                subprocess.run(["cp", "-a", a, b], check=True)
                modified, deleted, added = mutate(b, paths, d)

                # Local = the changed copy, remote = the original.
                res = setsync.diff(b, a)
                got = {
                    "modified": set(map(os.fsdecode, res.modified)),
                    "deleted": set(map(os.fsdecode, res.remote_only)),
                    "added": set(map(os.fsdecode, res.local_only)),
                }
                want = {"modified": modified, "deleted": deleted, "added": added}
                assert got == want, "setsync reported the wrong differences"
                wire = res.bytes_sent + res.bytes_received

                if have_rsync:
                    t = time.perf_counter()
                    rs = rsync_bytes(a, b)
                    rs_time = time.perf_counter() - t
                    rs_cols = f"{setsync._fmt_bytes(rs):>10} {rs_time:>5.2f}s | {rs / wire:>6.0f}x"
                else:
                    rs_cols = f"{'n/a':>10} {'':>6} | {'':>7}"
                print(
                    f"{n:>10,} {d:>8,} | {setsync._fmt_bytes(wire):>10} {res.cells:>7,} "
                    f"{res.round_trips:>4} {res.seconds:>5.2f}s | {rs_cols}",
                    flush=True,
                )
                shutil.rmtree(b)


if __name__ == "__main__":
    main()
