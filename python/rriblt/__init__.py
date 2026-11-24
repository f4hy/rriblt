"""rriblt: Rust-backed Rateless IBLT set reconciliation for Python."""

from hashlib import blake2b

from ._rriblt import Decoder, Encoder, Sketch, __version__


def digest(item: bytes | str, size: int = 16) -> bytes:
    """Map an arbitrary item to a fixed-size symbol (BLAKE2b, `size` bytes).

    Rateless IBLTs reconcile fixed-length symbols. To reconcile variable-size
    records, reconcile their digests and keep a local `digest -> record` map
    to translate results back (then fetch the missing records by digest).
    16 bytes makes accidental collisions negligible (~2^-64 at 2^32 items).
    """
    if isinstance(item, str):
        item = item.encode()
    return blake2b(item, digest_size=size).digest()


__all__ = ["Decoder", "Encoder", "Sketch", "digest", "__version__"]
