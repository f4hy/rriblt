"""Find the rows that differ between two copies of a SQLite table.

    python demos/setsync/sqlite_rows.py [ROWS] [CHANGES]

The same idea as setsync, without files or rsync. Each side digests every
row, both sides reconcile the digests with rriblt, and only the differing
rows are looked up. The "network" here is a byte counter, but the
messages are exactly what two database hosts would exchange.

It finds which rows changed, and how they changed, without either side
sending its table, without per-row timestamps or a change log, and without
knowing the number of changes in advance.
"""

import json
import random
import sqlite3
import sys
import time

from rriblt import Decoder, Encoder, digest

SIZE = 16


def make_db(rows: int) -> sqlite3.Connection:
    db = sqlite3.connect(":memory:")
    db.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, email TEXT, credit REAL)")
    rng = random.Random(1)
    db.executemany(
        "INSERT INTO users VALUES (?, ?, ?, ?)",
        (
            (i, f"user{i}", f"user{i}@example.com", round(rng.uniform(0, 1000), 2))
            for i in range(rows)
        ),
    )
    return db


def row_digests(db: sqlite3.Connection) -> dict[bytes, tuple]:
    # Any canonical row encoding works; both sides must use the same one.
    return {
        digest(json.dumps(row).encode(), SIZE): row
        for row in db.execute("SELECT * FROM users ORDER BY id")
    }


def main() -> None:
    rows = int(sys.argv[1]) if len(sys.argv) > 1 else 200_000
    changes = int(sys.argv[2]) if len(sys.argv) > 2 else 25

    primary, replica = make_db(rows), make_db(rows)
    rng = random.Random(2)
    for _ in range(changes):
        op, i = rng.choice(["update", "delete", "insert"]), rng.randrange(rows)
        if op == "update":
            replica.execute("UPDATE users SET credit = credit + 1 WHERE id = ?", (i,))
        elif op == "delete":
            replica.execute("DELETE FROM users WHERE id = ?", (i,))
        else:
            replica.execute(
                "INSERT OR IGNORE INTO users VALUES (?, ?, ?, ?)",
                (rows + i, "new", "new@example.com", 0.0),
            )

    t = time.perf_counter()
    p_rows, r_rows = row_digests(primary), row_digests(replica)
    seed = random.SystemRandom().getrandbits(63)
    enc = Encoder(SIZE, seed=seed)  # on the primary
    enc.add_many(b"".join(p_rows))
    dec = Decoder(SIZE, seed=seed)  # on the replica
    dec.add_many(b"".join(r_rows))

    wire = 0
    while not dec.decoded:
        chunk = enc.produce(max(32, dec.cells_received // 4))
        wire += len(chunk) + 4  # + a request
        dec.add_coded(chunk)
    # The replica asks the primary for the rows behind digests it lacks.
    missing = dec.remote_only()
    wire += len(missing) * SIZE
    from_primary = [p_rows[d] for d in missing]
    wire += sum(len(json.dumps(r)) for r in from_primary)
    only_replica = [r_rows[d] for d in dec.local_only()]
    elapsed = time.perf_counter() - t

    primary_by_id = {r[0]: r for r in from_primary}
    replica_by_id = {r[0]: r for r in only_replica}
    for i in sorted(primary_by_id.keys() | replica_by_id.keys()):
        p, r = primary_by_id.get(i), replica_by_id.get(i)
        if p and r:
            print(f"  changed  {p}  ->  {r}")
        elif p:
            print(f"  missing on replica  {p}")
        else:
            print(f"  extra on replica    {r}")

    table_bytes = sum(len(json.dumps(r)) for r in p_rows.values())
    print(
        f"\n{rows:,} rows, {len(primary_by_id.keys() | replica_by_id.keys())} differ. "
        f"Exchanged {wire / 1000:.1f} kB in {elapsed:.2f}s, versus "
        f"{len(p_rows) * SIZE / 1e6:.1f} MB to send every row digest "
        f"or {table_bytes / 1e6:.1f} MB to send the table."
    )


if __name__ == "__main__":
    main()
