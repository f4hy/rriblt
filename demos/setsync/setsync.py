#!/usr/bin/env python3
"""setsync: find which files differ between two directory trees with
rateless set reconciliation (rriblt), then let rsync move the bytes.

    python setsync.py diff LOCAL [HOST:]REMOTE         # list the differences
    python setsync.py diff LOCAL HOST:REMOTE --pull -0 \\
        | rsync -a --from0 --files-from=- HOST:REMOTE/ LOCAL/

The traffic needed to find the differences grows with the number of
differing files, not with the size of the trees. rsync, by comparison, sends
its whole file list (about 17 bytes per file) on every run.

Each side summarizes every file as one 16-byte digest of (path, type, size,
mtime), or of (path, content hash) with --checksum. The remote side streams
rriblt coded symbols until the local decoder recovers the symmetric
difference. Only then are the differing records (paths) sent.

The remote side runs this same script, piped over ssh as `python3 -c`, so
it only needs Python and `pip install rriblt`.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import secrets
import shlex
import struct
import subprocess
import sys
import time
from dataclasses import dataclass, field
from typing import BinaryIO

from rriblt import Decoder, Encoder, digest

PROTOCOL = 1
SYMBOL_SIZE = 16
MIN_BATCH = 32

# --------------------------------------------------------------------------
# Scanning


def _content_hash(path: bytes) -> bytes:
    h = hashlib.blake2b(digest_size=16)
    with open(path, "rb") as f:
        while chunk := f.read(1 << 20):
            h.update(chunk)
    return h.hexdigest().encode()


def scan(root: str | bytes, checksum: bool = False) -> dict[bytes, bytes]:
    """Map digest -> record for every regular file and symlink under `root`.

    A record is `relpath NUL type NUL size NUL mtime` (or `relpath NUL type
    NUL contenthash` with `checksum`). Paths are raw bytes, so names that
    are not valid UTF-8 survive. Directories themselves are not recorded,
    which means empty directories are ignored.
    """
    root = os.fsencode(root)
    out: dict[bytes, bytes] = {}
    stack = [b""]
    while stack:
        rel = stack.pop()
        with os.scandir(os.path.join(root, rel) if rel else root) as it:
            for e in it:
                r = rel + b"/" + e.name if rel else e.name
                if e.is_dir(follow_symlinks=False):
                    stack.append(r)
                    continue
                if e.is_symlink():
                    meta = b"l\0" + os.readlink(e.path)
                elif e.is_file(follow_symlinks=False):
                    if checksum:
                        meta = b"f\0" + _content_hash(e.path)
                    else:
                        st = e.stat(follow_symlinks=False)
                        meta = b"f\0%d\0%d" % (st.st_size, int(st.st_mtime))
                else:
                    continue  # sockets, fifos, devices
                record = r + b"\0" + meta
                out[digest(record, SYMBOL_SIZE)] = record
    return out


def record_path(record: bytes) -> bytes:
    return record.split(b"\0", 1)[0]


# --------------------------------------------------------------------------
# Wire protocol (length-prefixed frames over a pair of pipes)
#
#   client -> server   hello: JSON {protocol, seed, checksum}
#   server -> client   header: JSON {protocol, count}      (after scanning)
#   client -> server   b"C" u32 n      -> next n coded symbols
#                      b"R" u32 k + k digests -> the k records, framed
#                      b"Q"            -> quit


class Pipe:
    """Counts every byte that crosses the wire, in both directions."""

    def __init__(self, rx: BinaryIO, tx: BinaryIO):
        self.rx, self.tx = rx, tx
        self.sent = self.received = 0

    def write(self, data: bytes) -> None:
        self.tx.write(data)
        self.sent += len(data)

    def flush(self) -> None:
        self.tx.flush()

    def read(self, n: int) -> bytes:
        buf = bytearray()
        while len(buf) < n:
            chunk = self.rx.read(n - len(buf))
            if not chunk:
                raise EOFError("peer closed the connection")
            buf += chunk
        self.received += n
        return bytes(buf)

    def send_frame(self, data: bytes) -> None:
        self.write(struct.pack("<I", len(data)) + data)

    def recv_frame(self) -> bytes:
        (n,) = struct.unpack("<I", self.read(4))
        return self.read(n)

    def recv_u32(self) -> int:
        return struct.unpack("<I", self.read(4))[0]


def serve(root: str) -> None:
    """Remote side: scan `root`, then answer requests on stdin/stdout."""
    pipe = Pipe(sys.stdin.buffer, sys.stdout.buffer)
    hello = json.loads(pipe.recv_frame())
    if hello["protocol"] != PROTOCOL:
        raise SystemExit(f"setsync: protocol mismatch ({hello['protocol']} != {PROTOCOL})")
    entries = scan(root, hello["checksum"])
    enc = Encoder(SYMBOL_SIZE, seed=hello["seed"])
    enc.add_many(b"".join(entries))
    pipe.send_frame(json.dumps({"protocol": PROTOCOL, "count": len(entries)}).encode())
    pipe.flush()
    while True:
        try:
            cmd = pipe.read(1)
        except EOFError:
            return
        if cmd == b"C":
            pipe.send_frame(enc.produce(pipe.recv_u32()))
        elif cmd == b"R":
            k = pipe.recv_u32()
            wanted = pipe.read(k * SYMBOL_SIZE)
            for i in range(k):
                pipe.send_frame(entries[wanted[i * SYMBOL_SIZE : (i + 1) * SYMBOL_SIZE]])
        elif cmd == b"Q":
            return
        else:
            raise SystemExit(f"setsync: bad command {cmd!r}")
        pipe.flush()


# --------------------------------------------------------------------------
# Local side


@dataclass
class Result:
    local_files: int
    remote_files: int
    modified: list[bytes] = field(default_factory=list)  # differ on both sides
    remote_only: list[bytes] = field(default_factory=list)  # missing locally
    local_only: list[bytes] = field(default_factory=list)  # missing remotely
    bytes_sent: int = 0
    bytes_received: int = 0
    cells: int = 0
    round_trips: int = 0
    seconds: float = 0.0

    @property
    def differences(self) -> int:
        return len(self.modified) + len(self.remote_only) + len(self.local_only)


def split_remote(spec: str) -> tuple[str | None, str]:
    """rsync-style `host:path`. A colon after a slash is part of a path."""
    head, sep, tail = spec.partition(":")
    if sep and "/" not in head and head:
        return head, tail or "."
    return None, spec


def server_command(remote: str, remote_python: str, ssh: str) -> list[str]:
    host, path = split_remote(remote)
    if host is None:
        return [sys.executable, os.path.abspath(__file__), "serve", path]
    with open(os.path.abspath(__file__)) as f:
        source = f.read()
    remote_cmd = " ".join(shlex.quote(a) for a in (remote_python, "-c", source, "serve", path))
    return [*shlex.split(ssh), host, remote_cmd]


def diff(
    local: str,
    remote: str,
    *,
    checksum: bool = False,
    remote_python: str = "python3",
    ssh: str = "ssh",
) -> Result:
    """Reconcile the file trees at `local` and `remote` (`[host:]path`)."""
    t0 = time.perf_counter()
    seed = secrets.randbits(63)  # secret per session: peers can't craft collisions
    proc = subprocess.Popen(
        server_command(remote, remote_python, ssh),
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
    )
    assert proc.stdin and proc.stdout
    pipe = Pipe(proc.stdout, proc.stdin)
    try:
        hello = {"protocol": PROTOCOL, "seed": seed, "checksum": checksum}
        pipe.send_frame(json.dumps(hello).encode())
        pipe.flush()

        # Both sides scan in parallel.
        entries = scan(local, checksum)
        dec = Decoder(SYMBOL_SIZE, seed=seed)
        dec.add_many(b"".join(entries))
        header = json.loads(pipe.recv_frame())
        res = Result(local_files=len(entries), remote_files=header["count"])

        # The decoder needs about 1.35x the difference; it cannot need more
        # than a small multiple of both sets combined.
        limit = 2 * (res.local_files + res.remote_files) + 1000
        batch = MIN_BATCH
        while True:
            pipe.write(b"C" + struct.pack("<I", batch))
            pipe.flush()
            res.round_trips += 1
            if dec.add_coded(pipe.recv_frame()):
                break
            if dec.cells_received > limit:
                raise RuntimeError("setsync: reconciliation did not converge")
            # Grow by 25% per round: at most 25% overshoot, O(log d) round trips.
            batch = max(MIN_BATCH, dec.cells_received // 4)
        res.cells = dec.cells_received

        # Fetch the remote records we lack, so we know their paths.
        wanted = dec.remote_only()
        if wanted:
            pipe.write(b"R" + struct.pack("<I", len(wanted)) + b"".join(wanted))
            pipe.flush()
            res.round_trips += 1
        remote_recs = [pipe.recv_frame() for _ in wanted]
        local_recs = [entries[d] for d in dec.local_only()]
        pipe.write(b"Q")
        pipe.flush()
    finally:
        proc.stdin.close()
        if proc.wait() != 0:
            raise RuntimeError(f"setsync: remote side exited with status {proc.returncode}")

    remote_paths = {record_path(r) for r in remote_recs}
    local_paths = {record_path(r) for r in local_recs}
    res.modified = sorted(remote_paths & local_paths)
    res.remote_only = sorted(remote_paths - local_paths)
    res.local_only = sorted(local_paths - remote_paths)
    res.bytes_sent, res.bytes_received = pipe.sent, pipe.received
    res.seconds = time.perf_counter() - t0
    return res


def _fmt_bytes(n: float) -> str:
    for unit in ("B", "kB", "MB", "GB"):
        if n < 1000 or unit == "GB":
            return f"{n:.0f} {unit}" if unit == "B" else f"{n:.1f} {unit}"
        n /= 1000
    raise AssertionError


def summary(res: Result) -> str:
    wire = res.bytes_sent + res.bytes_received
    every_digest = res.remote_files * SYMBOL_SIZE
    return (
        f"setsync: {res.local_files:,} local / {res.remote_files:,} remote files, "
        f"{res.differences:,} differ "
        f"({len(res.modified)} modified, {len(res.remote_only)} remote-only, "
        f"{len(res.local_only)} local-only)\n"
        f"setsync: {_fmt_bytes(wire)} on the wire "
        f"({res.cells:,} cells, {res.round_trips} round trips, {res.seconds:.2f}s); "
        f"sending every digest would take {_fmt_bytes(every_digest)}"
    )


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = p.add_subparsers(dest="cmd", required=True)

    d = sub.add_parser("diff", help="report the files that differ")
    d.add_argument("local")
    d.add_argument("remote", help="[HOST:]PATH")
    d.add_argument("-c", "--checksum", action="store_true", help="compare content, not mtime")
    mode = d.add_mutually_exclusive_group()
    mode.add_argument(
        "--pull", action="store_true", help="print only paths to copy remote -> local"
    )
    mode.add_argument(
        "--push", action="store_true", help="print only paths to copy local -> remote"
    )
    d.add_argument("-0", "--null", action="store_true", help="NUL-separate paths (rsync --from0)")
    d.add_argument("-q", "--quiet", action="store_true", help="no summary on stderr")
    d.add_argument("--remote-python", default="python3")
    d.add_argument("--ssh", default="ssh", help="remote shell command (default: ssh)")

    s = sub.add_parser("serve", help="internal: remote side of `diff`")
    s.add_argument("root")

    args = p.parse_args(argv)
    if args.cmd == "serve":
        serve(args.root)
        return 0

    res = diff(
        args.local,
        args.remote,
        checksum=args.checksum,
        remote_python=args.remote_python,
        ssh=args.ssh,
    )
    out = sys.stdout.buffer
    end = b"\0" if args.null else b"\n"
    if args.pull:
        lines = sorted(res.modified + res.remote_only)
    elif args.push:
        lines = sorted(res.modified + res.local_only)
    else:
        tagged = (
            [(path, b"M ") for path in res.modified]
            + [(path, b"> ") for path in res.remote_only]
            + [(path, b"< ") for path in res.local_only]
        )
        lines = [tag + path for path, tag in sorted(tagged)]
    for line in lines:
        out.write(line + end)
    out.flush()
    if not args.quiet:
        print(summary(res), file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
