# setsync: let rriblt find the diff, let rsync move the bytes

`setsync.py` finds which files differ between two directory trees, on the same
machine or over ssh. It needs network traffic proportional to the **number of
differences**, not the number of files.

```sh
pip install rriblt                      # on both machines

python setsync.py diff ./data backup-host:/srv/data
# M  reports/2026-11.csv                # differs on both sides
# >  images/new-photo.jpg               # only on the remote
# <  scratch/tmp.bin                    # only here
# setsync: 1,000,000 local / 1,000,000 remote files, 3 differ (...)
# setsync: 1.5 kB on the wire (...); sending every digest would take 16.0 MB
```

Pipe the result into rsync to copy just those files:

```sh
python setsync.py diff -q --pull -0 ./data host:/srv/data \
  | rsync -a --from0 --files-from=- host:/srv/data/ ./data/
```

`--pull` lists what to copy from remote to local (modified plus
remote-only), and `--push` lists the other direction. Deletions are reported
(`<`/`>`) but never acted on.

## Why not just rsync?

rsync is very good at **moving changes**: its delta algorithm sends only the
changed blocks of a changed file. It is not built to **find** the changed
files cheaply. Each run, the sender walks its tree and sends the full file
list (path, size, mtime), about 17 bytes per file after rsync's
compression, so the cost grows with the size of the tree even if nothing
changed.

`setsync` replaces only that step:

1. Both sides scan their trees in parallel and digest each file to 16 bytes:
   (path, type, size, mtime), or (path, content hash) with `--checksum`.
2. The remote side streams [rriblt](../../README.md) coded symbols, in
   batches that grow by 25% per round trip, until the local decoder recovers
   the symmetric difference. That takes about 1.35 coded symbols per
   differing digest, whatever the tree size.
3. The local side asks for the records (paths) behind the remote-only
   digests and classifies each path as modified, remote-only or local-only.

The remote side runs this same script, sent over ssh as `python3 -c`, so
there is nothing to install there beyond `rriblt`. The rriblt hash seed is
random per session, so neither side can craft collisions that stall
decoding.

## Benchmark

Trees of N empty files, copied with `cp -a`, then D changes in the copy (a
third modified, deleted and added). The setsync figure is total bytes in
both directions, and the result is checked against the changes actually
made. The rsync figure is "Total bytes sent" plus "received" for
`rsync -a -n --delete --stats`, a dry run covering only rsync's comparison.
Both run locally, through pipes. Source: [`bench.py`](./bench.py).

| files | changed | setsync bytes | cells | round trips | setsync time | rsync `-n` bytes | rsync time | traffic ratio |
|---|---|---|---|---|---|---|---|---|
| 100,000 | 10 | 1.5 kB | 32 | 2 | 0.61s | 1.7 MB | 1.75s | 1,099x |
| 100,000 | 100 | 12.0 kB | 250 | 8 | 0.77s | 1.7 MB | 1.63s | 141x |
| 100,000 | 1,000 | 97.6 kB | 1,853 | 17 | 1.14s | 1.7 MB | 1.67s | 17x |
| 1,000,000 | 10 | 1.5 kB | 32 | 2 | 5.80s | 16.9 MB | 15.62s | 10,983x |
| 1,000,000 | 100 | 10.4 kB | 200 | 7 | 7.95s | 16.9 MB | 14.93s | 1,631x |
| 1,000,000 | 1,000 | 97.6 kB | 1,853 | 17 | 13.53s | 16.9 MB | 15.85s | 174x |

Raw output is in [`results.txt`](./results.txt).

Results:

- With few changes, setsync needs **hundreds to over ten thousand times
  less traffic** than rsync's file list: 1.5 kB against 16.9 MB at 1M files
  and 10 changes. The setsync figure barely depends on the tree size.
- The advantage shrinks as changes approach a few percent of the files.
  Each change costs about 100 bytes: two digests for a modified file, about
  1.4 cells of 32 bytes per digest, and the path.
- 32 cells (1 kB) is the smallest batch, so tiny differences cost about
  1.5 kB however small they are.
- In these local runs, setsync's wall-clock time was similar to rsync's or
  better. That is not the point, though, and it isn't guaranteed. Most of
  setsync's time is scanning in Python, plus reconciliation CPU that grows
  with the number of differences. The win is bandwidth: slow, metered or
  high-latency links, and huge trees with few changes.

## Not just files: database rows

[`sqlite_rows.py`](./sqlite_rows.py) does the same for two copies of a
SQLite table. It finds the rows that changed, and how, without change logs,
timestamps or either side sending its table:

```
  changed  (6254, 'user6254', 'user6254@example.com', 760.94)  ->  (6254, 'user6254', 'user6254@example.com', 761.94)
  missing on replica  (99618, 'user99618', 'user99618@example.com', 56.12)
  extra on replica    (241519, 'new', 'new@example.com', 0.0)
  ...
200,000 rows, 25 differ. Exchanged 4.3 kB in 1.78s, versus 3.2 MB to send every row digest or 10.8 MB to send the table.
```

The byte count varies a little from run to run (3–5 kB), because the hash
seed is random per session.

## Limitations

This is a demo, not a backup tool.

- Only regular files and symlinks are compared. Empty directories,
  permissions and ownership are ignored.
- mtime mode assumes both sides preserve mtimes (rsync `-a` and `cp -a` do).
  Use `--checksum` otherwise, which reads every file on both sides.
- Scanning is single-threaded Python, a few seconds per million files.
