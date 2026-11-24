# CLAUDE.md

## Overview

`rriblt` implements Rateless IBLT set reconciliation (Yang, Gilad &
Alizadeh, SIGCOMM 2024) in Rust, exposed to Python via PyO3/maturin.

- `src/core.rs`: PyO3-free. `Mapping` (symbol -> cell index sequence, port of
  the Go `randomMapping` with the step clamped to >= 1), `Cells`
  (struct-of-arrays cell storage and wire format), `Window` (symbols ordered
  by next cell index, applied per block via `apply_range`), `Encoder`,
  `Decoder` (local window, recovered remote-only/local-only windows, peeling
  queue), and `Sketch` (fixed prefix: add/remove/subtract/decode). Has Rust
  unit tests, including a mapping-density check against `1/(1+i/2)`.
- `src/lib.rs`: thin `#[pyclass]` wrappers. `try_bytes`/`as_bytes` accept any
  buffer-protocol object, and `for_each_symbol` takes either a flat buffer
  or an iterable of symbols.
- `python/rriblt/__init__.py`: re-exports, plus the `digest()` helper.

## Commands

```sh
cargo test --no-default-features
cargo fmt --check && cargo clippy --no-default-features --all-targets -- -D warnings
pip install -e '.[dev]' && maturin develop --release && pytest
ruff check . && ruff format --check .
python benchmarks/bench.py
```

## Invariants and gotchas

- Changing `Mapping`, the hash (`xxh3_64_with_seed`), or the cell wire format
  breaks interop with every previously produced stream or sketch. Treat any
  such change as a breaking change (major version bump) and document it.
- `Sketch::to_bytes` must stay byte-identical to `Encoder::produce` of the same
  length. There is a test for this.
- `Decoder::decoded()` means cell 0 is all-zero. Every symbol maps to cell 0,
  so cell 0 is the sum of everything not yet recovered.
- A symbol recovered as remote-only and later added locally also shows up as
  local-only. `Decoder::net` cancels such pairs when reporting results.
- Keep `version` in sync between `Cargo.toml` and `pyproject.toml`.
  `abi3-py311` must match `requires-python`.

## Releasing

`release.yml`: `workflow_dispatch` publishes to TestPyPI, and a `v*` tag
publishes to PyPI, both via Trusted Publishing (OIDC). A trusted publisher
must be configured first on pypi.org/test.pypi.org (owner `f4hy`, repo
`rriblt`, workflow `release.yml`, environment `pypi`/`testpypi`).
