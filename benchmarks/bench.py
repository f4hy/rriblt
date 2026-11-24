"""rriblt throughput and communication cost.

There is no other Python Rateless IBLT to compare against, so this reports
(a) wall-clock cost of a full reconciliation, and (b) bytes sent compared
with the naive approach of shipping every 16-byte digest.

Usage: python benchmarks/bench.py
"""

from __future__ import annotations

import os
import time

from rriblt import Decoder, Encoder

SYMBOL = 16
CASES = [(100_000, 10), (100_000, 1_000), (1_000_000, 100), (1_000_000, 10_000)]


def run(n: int, d: int) -> None:
    common = os.urandom(SYMBOL * (n - d // 2))
    only_a = os.urandom(SYMBOL * (d - d // 2))
    only_b = os.urandom(SYMBOL * (d // 2))

    t0 = time.perf_counter()
    enc = Encoder(SYMBOL)
    enc.add_many(common + only_a)  # flat buffer: one call, no per-item overhead
    dec = Decoder(SYMBOL)
    dec.add_many(common + only_b)
    t_load = time.perf_counter() - t0

    t0 = time.perf_counter()
    sent = 0
    batch = max(1, d // 20)
    while True:
        chunk = enc.produce(batch)
        sent += len(chunk)
        if dec.add_coded(chunk):
            break
    t_rec = time.perf_counter() - t0
    assert len(dec.remote_only()) + len(dec.local_only()) == d

    naive = n * SYMBOL
    print(
        f"{n:>10,} {d:>7,} | {t_load:>7.3f}s {t_rec:>8.3f}s | "
        f"{dec.cells_received:>7,} cells ({dec.cells_received / d:4.2f}x d) | "
        f"{sent / 1e3:>9,.1f} kB vs {naive / 1e6:>5.1f} MB naive ({naive / sent:>6,.0f}x less)"
    )


def main() -> None:
    print(f"symbol_size={SYMBOL}, cell_size={SYMBOL + 16}")
    print(f"{'set size':>10} {'diff':>7} | {'load':>8} {'reconcile':>9} | cells | bytes sent")
    for n, d in CASES:
        run(n, d)


if __name__ == "__main__":
    main()
