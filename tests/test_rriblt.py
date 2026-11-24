import os
import random

import pytest
from hypothesis import given, settings
from hypothesis import strategies as st

from rriblt import Decoder, Encoder, Sketch, digest


def sym(i: int, size: int = 8) -> bytes:
    return i.to_bytes(size, "little")


def stream(a, b, size=8, seed=0, batch=1):
    enc = Encoder(size, seed)
    enc.add_many(a)
    dec = Decoder(size, seed)
    dec.add_many(b)
    while not dec.add_coded(enc.produce(batch)):
        assert dec.cells_received < 100_000
    return enc, dec


@settings(max_examples=200, deadline=None)
@given(
    st.sets(st.integers(0, 2**64 - 1), max_size=200),
    st.sets(st.integers(0, 2**64 - 1), max_size=200),
    st.integers(0, 2**64 - 1),
)
def test_recovers_exact_symmetric_difference(a, b, seed):
    a, b = {sym(x) for x in a}, {sym(x) for x in b}
    _, dec = stream(a, b, seed=seed)
    assert set(dec.remote_only()) == a - b
    assert set(dec.local_only()) == b - a
    assert len(dec.remote_only()) == len(a - b)  # no duplicates


def test_identical_sets_need_one_cell():
    s = [sym(i) for i in range(10_000)]
    _, dec = stream(s, s)
    assert dec.cells_received == 1
    assert dec.remote_only() == [] and dec.local_only() == []


def test_empty_sets():
    _, dec = stream([], [])
    assert dec.cells_received == 1
    _, dec = stream([sym(1)], [])
    assert dec.remote_only() == [sym(1)]


def test_communication_cost_is_proportional_to_difference():
    rng = random.Random(0)
    base = [rng.randbytes(32) for _ in range(50_000)]
    extra_a = [rng.randbytes(32) for _ in range(1500)]
    extra_b = [rng.randbytes(32) for _ in range(500)]
    _, dec = stream(base + extra_a, base + extra_b, size=32)
    assert set(dec.remote_only()) == set(extra_a)
    assert set(dec.local_only()) == set(extra_b)
    # Paper: ~1.35x the difference size for large differences.
    assert dec.cells_received < 1.6 * 2000


def test_flat_buffer_and_iterable_inputs_agree():
    syms = [sym(i) for i in range(500)]
    e1, e2 = Encoder(8), Encoder(8)
    e1.add_many(syms)
    e2.add_many(b"".join(syms))
    e3 = Encoder(8)
    for s in syms:
        e3.add(bytearray(s))
    assert e1.produce(100) == e2.produce(100) == e3.produce(100)
    assert len(e1) == 500 and e1.cells_produced == 100


def test_deterministic_across_insertion_order():
    syms = [sym(i) for i in range(300)]
    e1, e2 = Encoder(8, seed=5), Encoder(8, seed=5)
    e1.add_many(syms)
    e2.add_many(list(reversed(syms)))
    assert e1.produce(64) == e2.produce(64)


def test_seed_changes_encoding_and_must_match():
    syms = [sym(i) for i in range(50)]
    e1, e2 = Encoder(8, seed=1), Encoder(8, seed=2)
    e1.add_many(syms)
    e2.add_many(syms)
    assert e1.produce(10) != e2.produce(10)
    dec = Decoder(8, seed=2)
    dec.add_many(syms)
    e1.reset()
    e1.add_many(syms)
    assert not dec.add_coded(e1.produce(5))


def test_local_symbols_can_arrive_after_cells():
    a = [sym(i) for i in range(1000)]
    enc = Encoder(8)
    enc.add_many(a)
    dec = Decoder(8)
    dec.add_coded(enc.produce(30))
    dec.add_many(a[10:])
    while not dec.decoded:
        dec.add_coded(enc.produce(1))
    assert set(dec.remote_only()) == set(a[:10])
    assert dec.local_only() == []


def test_errors():
    with pytest.raises(ValueError):
        Encoder(0)
    enc = Encoder(8)
    with pytest.raises(ValueError):
        enc.add(b"short")
    with pytest.raises(ValueError):
        enc.add_many(b"123456789")  # not a multiple of 8
    with pytest.raises(TypeError):
        enc.add_many([1, 2])
    enc.add(sym(1))
    enc.produce()
    with pytest.raises(ValueError):
        enc.add(sym(2))
    enc.reset()
    enc.add(sym(2))
    dec = Decoder(8)
    with pytest.raises(ValueError):
        dec.add_coded(b"x" * 23)  # cell size is 24
    assert Decoder(8).cell_size == 24


def test_sketch_equals_encoder_prefix_and_roundtrips():
    syms = [sym(i) for i in range(1000)]
    sk = Sketch(8, 128, seed=9)
    sk.add_many(syms)
    enc = Encoder(8, seed=9)
    enc.add_many(syms)
    data = enc.produce(128)
    assert sk.to_bytes() == data
    assert Sketch.from_bytes(8, data, seed=9) == sk
    # A Decoder accepts a sketch as a stream prefix.
    dec = Decoder(8, seed=9)
    dec.add_many(syms[5:])
    assert dec.add_coded(sk.to_bytes())
    assert set(dec.remote_only()) == set(syms[:5])


def test_sketch_subtract_decode_add_remove():
    a = Sketch(16, 200)
    b = Sketch(16, 200)
    common = [os.urandom(16) for _ in range(5000)]
    only_a = [os.urandom(16) for _ in range(40)]
    only_b = [os.urandom(16) for _ in range(30)]
    a.add_many(common + only_a)
    b.add_many(common + only_b)
    pos, neg = (a - b).decode()
    assert set(pos) == set(only_a) and set(neg) == set(only_b)
    for s in only_a:
        a.remove(s)
    for s in only_b:
        a.add(s)
    assert a == b
    c = a.copy()
    c -= b
    assert c.decode() == ([], [])


def test_sketch_too_small_raises():
    a = Sketch(8, 10)
    a.add_many([sym(i) for i in range(1000)])
    with pytest.raises(ValueError, match="too large"):
        a.decode()
    with pytest.raises(ValueError):
        a.subtract(Sketch(8, 11))
    with pytest.raises(ValueError):
        a.subtract(Sketch(8, 10, seed=1))


def test_digest_helper():
    assert len(digest("hello")) == 16
    assert digest("hello") == digest(b"hello")
    assert len(digest(b"x", size=32)) == 32


def test_reprs():
    assert "symbol_size=8" in repr(Encoder(8))
    assert "decoded=False" in repr(Decoder(8))
    assert repr(Sketch(8, 4)) == "Sketch(symbol_size=8, num_cells=4, seed=0)"


def test_accepts_any_buffer():
    import array

    enc = Encoder(8)
    enc.add(memoryview(sym(1)))
    enc.add_many([bytearray(sym(2))])
    enc.add_many(array.array("Q", [3, 4]))  # flat buffer of two u64 symbols
    dec = Decoder(8)
    assert dec.add_coded(bytearray(enc.produce(20)))
    assert sorted(dec.remote_only()) == sorted(sym(i) for i in range(1, 5))
    Sketch.from_bytes(8, memoryview(Sketch(8, 3).to_bytes()))
