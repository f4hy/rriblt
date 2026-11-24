//! PyO3-free Rateless Invertible Bloom Lookup Tables (Rateless IBLT).
//!
//! Implements Yang, Gilad & Alizadeh, "Practical Rateless Set
//! Reconciliation", SIGCOMM 2024 (arXiv:2402.02668). Source symbols are
//! fixed-length byte strings. Every set defines an infinite sequence of
//! *coded symbols* (cells). Source symbol `s` is XOR-ed into cell `i` with
//! probability `1/(1+i/2)`, using a deterministic index sequence seeded by
//! `hash(s)`. Any prefix of A's sequence minus B's sequence is an IBLT of
//! the symmetric difference, which can be *peeled* once the prefix is
//! about 1.35-2x as long as the difference.
//!
//! The index mapping follows the authors' reference Go implementation
//! (`randomMapping.nextIndex`), with one deviation: the step is clamped to at
//! least 1, so a symbol is never mapped twice to the same cell. The Go code
//! can emit a zero step with probability about 2^-31 per step.
//!
//! Cell wire format: `sum[symbol_size] | count: i64 LE | hash: u64 LE`.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use xxhash_rust::xxh3::xxh3_64_with_seed;

pub const MAX_SYMBOL_SIZE: usize = 1 << 16;
const MAPPING_MUL: u64 = 0xda942042e4dd58b5;

#[inline]
pub fn cell_size(symbol_size: usize) -> usize {
    symbol_size + 16
}

pub fn check_symbol_size(l: usize) -> Result<(), String> {
    if l == 0 || l > MAX_SYMBOL_SIZE {
        return Err(format!("symbol_size must be in 1..={MAX_SYMBOL_SIZE}"));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct Mapping {
    prng: u64,
    last: u64,
}

impl Mapping {
    #[inline]
    fn new(hash: u64) -> Self {
        Self {
            prng: hash,
            last: 0,
        }
    }

    #[inline]
    fn advance(&mut self) -> u64 {
        self.prng = self.prng.wrapping_mul(MAPPING_MUL);
        let step = ((self.last as f64 + 1.5)
            * ((1u64 << 32) as f64 / ((self.prng as f64) + 1.0).sqrt() - 1.0))
            .ceil();
        // `as u64` saturates for huge/inf values; clamp to >= 1.
        let step = (step as u64).max(1);
        self.last = self.last.saturating_add(step);
        self.last
    }
}

#[inline]
fn xor_into(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d ^= s;
    }
}

/// A growable array of cells in struct-of-arrays layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cells {
    l: usize,
    sums: Vec<u8>,
    counts: Vec<i64>,
    hashes: Vec<u64>,
}

impl Cells {
    pub fn new(l: usize) -> Self {
        Self {
            l,
            sums: Vec::new(),
            counts: Vec::new(),
            hashes: Vec::new(),
        }
    }

    pub fn zeroed(l: usize, n: usize) -> Self {
        Self {
            l,
            sums: vec![0; n * l],
            counts: vec![0; n],
            hashes: vec![0; n],
        }
    }

    pub fn len(&self) -> usize {
        self.counts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }

    #[inline]
    fn sum(&self, i: usize) -> &[u8] {
        &self.sums[i * self.l..(i + 1) * self.l]
    }

    #[inline]
    fn apply(&mut self, i: usize, sym: &[u8], hash: u64, dir: i64) {
        let l = self.l;
        xor_into(&mut self.sums[i * l..(i + 1) * l], sym);
        self.hashes[i] ^= hash;
        self.counts[i] += dir;
    }

    fn push_raw(&mut self, raw: &[u8]) -> usize {
        let l = self.l;
        self.sums.extend_from_slice(&raw[..l]);
        self.counts
            .push(i64::from_le_bytes(raw[l..l + 8].try_into().unwrap()));
        self.hashes
            .push(u64::from_le_bytes(raw[l + 8..l + 16].try_into().unwrap()));
        self.len() - 1
    }

    fn is_zero(&self, i: usize) -> bool {
        self.counts[i] == 0 && self.hashes[i] == 0 && self.sum(i).iter().all(|&b| b == 0)
    }

    pub fn write_range(&self, start: usize, end: usize, out: &mut Vec<u8>) {
        out.reserve((end - start) * cell_size(self.l));
        for i in start..end {
            out.extend_from_slice(self.sum(i));
            out.extend_from_slice(&self.counts[i].to_le_bytes());
            out.extend_from_slice(&self.hashes[i].to_le_bytes());
        }
    }

    pub fn from_bytes(l: usize, data: &[u8]) -> Result<Self, String> {
        let cs = cell_size(l);
        if !data.len().is_multiple_of(cs) {
            return Err(format!(
                "data length {} is not a multiple of the cell size {cs} (symbol_size + 16)",
                data.len()
            ));
        }
        let mut c = Self::new(l);
        for raw in data.chunks_exact(cs) {
            c.push_raw(raw);
        }
        Ok(c)
    }
}

/// Source symbols plus their position in the coded sequence, ordered by the
/// next cell index each one maps to.
#[derive(Clone, Debug)]
struct Window {
    l: usize,
    syms: Vec<u8>,
    hashes: Vec<u64>,
    maps: Vec<Mapping>,
    heap: BinaryHeap<Reverse<(u64, usize)>>,
}

impl Window {
    fn new(l: usize) -> Self {
        Self {
            l,
            syms: Vec::new(),
            hashes: Vec::new(),
            maps: Vec::new(),
            heap: BinaryHeap::new(),
        }
    }

    fn len(&self) -> usize {
        self.hashes.len()
    }

    fn add(&mut self, sym: &[u8], hash: u64, m: Mapping) {
        let k = self.len();
        self.syms.extend_from_slice(sym);
        self.hashes.push(hash);
        self.maps.push(m);
        self.heap.push(Reverse((m.last, k)));
    }

    /// Apply every symbol to the cells it maps to in the index range
    /// `[start, end)` (`cells[base + (idx - start)]`), then advance its
    /// mapping past `end`. Each symbol costs one heap pop/push per call no
    /// matter how many cells of the range it hits.
    fn apply_range(&mut self, start: u64, end: u64, cells: &mut Cells, base: usize, dir: i64) {
        let l = self.l;
        while let Some(mut top) = self.heap.peek_mut() {
            let Reverse((mut idx, k)) = *top;
            debug_assert!(idx >= start, "window fell behind the cell sequence");
            if idx >= end {
                break;
            }
            let (sym, h) = (&self.syms[k * l..(k + 1) * l], self.hashes[k]);
            let m = &mut self.maps[k];
            while idx < end {
                cells.apply(base + (idx - start) as usize, sym, h, dir);
                idx = m.advance();
            }
            *top = Reverse((idx, k));
        }
    }

    fn clear(&mut self) {
        self.syms.clear();
        self.hashes.clear();
        self.maps.clear();
        self.heap.clear();
    }
}

pub struct Encoder {
    l: usize,
    seed: u64,
    window: Window,
    produced: u64,
}

impl Encoder {
    pub fn new(l: usize, seed: u64) -> Result<Self, String> {
        check_symbol_size(l)?;
        Ok(Self {
            l,
            seed,
            window: Window::new(l),
            produced: 0,
        })
    }

    pub fn symbol_size(&self) -> usize {
        self.l
    }

    pub fn len(&self) -> usize {
        self.window.len()
    }

    pub fn is_empty(&self) -> bool {
        self.window.len() == 0
    }

    pub fn produced(&self) -> u64 {
        self.produced
    }

    pub fn add(&mut self, sym: &[u8]) -> Result<(), String> {
        if sym.len() != self.l {
            return Err(format!(
                "symbol has {} bytes, expected symbol_size={}",
                sym.len(),
                self.l
            ));
        }
        if self.produced > 0 {
            return Err(
                "cannot add symbols after coded symbols were produced; call reset()".into(),
            );
        }
        let h = xxh3_64_with_seed(sym, self.seed);
        self.window.add(sym, h, Mapping::new(h));
        Ok(())
    }

    /// Append the next `n` coded symbols to `out`.
    pub fn produce(&mut self, n: usize, out: &mut Vec<u8>) {
        let mut cells = Cells::zeroed(self.l, n);
        let start = self.produced;
        self.produced += n as u64;
        self.window
            .apply_range(start, self.produced, &mut cells, 0, 1);
        cells.write_range(0, n, out);
    }

    pub fn reset(&mut self) {
        self.window.clear();
        self.produced = 0;
    }
}

pub struct Decoder {
    l: usize,
    seed: u64,
    cells: Cells,
    /// Our own set, subtracted from incoming cells.
    local: Window,
    /// Recovered symbols only the remote side has (count +1).
    remote_only: Window,
    /// Recovered symbols only we have (count -1).
    local_only: Window,
    queue: Vec<usize>,
}

impl Decoder {
    pub fn new(l: usize, seed: u64) -> Result<Self, String> {
        check_symbol_size(l)?;
        Ok(Self {
            l,
            seed,
            cells: Cells::new(l),
            local: Window::new(l),
            remote_only: Window::new(l),
            local_only: Window::new(l),
            queue: Vec::new(),
        })
    }

    pub fn symbol_size(&self) -> usize {
        self.l
    }

    pub fn cells_received(&self) -> usize {
        self.cells.len()
    }

    pub fn local_len(&self) -> usize {
        self.local.len()
    }

    #[inline]
    fn hash(&self, sym: &[u8]) -> u64 {
        xxh3_64_with_seed(sym, self.seed)
    }

    /// Apply `sym` to every cell already received, returning its mapping
    /// positioned at the first cell not yet received.
    fn apply_existing(&mut self, sym: &[u8], h: u64, dir: i64) -> Mapping {
        let mut m = Mapping::new(h);
        let n = self.cells.len() as u64;
        while m.last < n {
            let i = m.last as usize;
            self.cells.apply(i, sym, h, dir);
            self.queue.push(i);
            m.advance();
        }
        m
    }

    /// Add a symbol of our own set. May be called at any time.
    pub fn add_local(&mut self, sym: &[u8]) -> Result<(), String> {
        if sym.len() != self.l {
            return Err(format!(
                "symbol has {} bytes, expected symbol_size={}",
                sym.len(),
                self.l
            ));
        }
        let h = self.hash(sym);
        let m = self.apply_existing(sym, h, -1);
        self.local.add(sym, h, m);
        if !self.queue.is_empty() {
            self.peel();
        }
        Ok(())
    }

    /// Feed one or more serialized coded symbols (the remote's sequence, in
    /// order, continuing where the previous call stopped).
    pub fn add_coded(&mut self, data: &[u8]) -> Result<(), String> {
        let cs = cell_size(self.l);
        if !data.len().is_multiple_of(cs) {
            return Err(format!(
                "data length {} is not a multiple of the cell size {cs} (symbol_size + 16)",
                data.len()
            ));
        }
        let start = self.cells.len();
        for raw in data.chunks_exact(cs) {
            self.cells.push_raw(raw);
        }
        let end = self.cells.len();
        let (s, e) = (start as u64, end as u64);
        self.local.apply_range(s, e, &mut self.cells, start, -1);
        self.remote_only
            .apply_range(s, e, &mut self.cells, start, -1);
        self.local_only.apply_range(s, e, &mut self.cells, start, 1);
        self.queue.extend(start..end);
        self.peel();
        Ok(())
    }

    fn pure(&self, i: usize) -> bool {
        let c = self.cells.counts[i];
        (c == 1 || c == -1) && self.hash(self.cells.sum(i)) == self.cells.hashes[i]
    }

    fn peel(&mut self) {
        while let Some(i) = self.queue.pop() {
            if !self.pure(i) {
                continue;
            }
            let count = self.cells.counts[i];
            let h = self.cells.hashes[i];
            let sym = self.cells.sum(i).to_vec();
            // Remove the recovered symbol's contribution from every cell.
            let m = self.apply_existing(&sym, h, -count);
            if count == 1 {
                self.remote_only.add(&sym, h, m);
            } else {
                self.local_only.add(&sym, h, m);
            }
        }
    }

    /// True once the symmetric difference has been fully recovered.
    pub fn decoded(&self) -> bool {
        !self.cells.is_empty() && self.cells.is_zero(0)
    }

    /// Recovered symbols on one side, minus any that were also recovered on
    /// the other side. That happens when a local symbol is added after the
    /// decoder already peeled it as remote-only: signed, the two cancel.
    fn net(&self, mine: &Window, other: &Window) -> Vec<u8> {
        let l = self.l;
        if other.len() == 0 {
            return mine.syms.clone();
        }
        let mut cancel: std::collections::HashMap<&[u8], usize> = Default::default();
        for s in other.syms.chunks_exact(l) {
            *cancel.entry(s).or_default() += 1;
        }
        let mut out = Vec::with_capacity(mine.syms.len());
        for s in mine.syms.chunks_exact(l) {
            match cancel.get_mut(s) {
                Some(c) if *c > 0 => *c -= 1,
                _ => out.extend_from_slice(s),
            }
        }
        out
    }

    /// Symbols the remote side has that we don't, flattened.
    pub fn remote_only(&self) -> Vec<u8> {
        self.net(&self.remote_only, &self.local_only)
    }

    /// Symbols we have that the remote side doesn't, flattened.
    pub fn local_only(&self) -> Vec<u8> {
        self.net(&self.local_only, &self.remote_only)
    }

    pub fn reset(&mut self) {
        self.cells = Cells::new(self.l);
        self.local.clear();
        self.remote_only.clear();
        self.local_only.clear();
        self.queue.clear();
    }
}

/// A fixed-length prefix of the coded sequence that supports insertion,
/// deletion and subtraction. Its serialization is identical to the first
/// `num_cells` symbols an [`Encoder`] would produce for the same set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sketch {
    seed: u64,
    cells: Cells,
}

impl Sketch {
    pub fn new(l: usize, num_cells: usize, seed: u64) -> Result<Self, String> {
        check_symbol_size(l)?;
        Ok(Self {
            seed,
            cells: Cells::zeroed(l, num_cells),
        })
    }

    pub fn from_bytes(l: usize, data: &[u8], seed: u64) -> Result<Self, String> {
        check_symbol_size(l)?;
        Ok(Self {
            seed,
            cells: Cells::from_bytes(l, data)?,
        })
    }

    pub fn symbol_size(&self) -> usize {
        self.cells.l
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    pub fn num_cells(&self) -> usize {
        self.cells.len()
    }

    pub fn update(&mut self, sym: &[u8], dir: i64) -> Result<(), String> {
        if sym.len() != self.cells.l {
            return Err(format!(
                "symbol has {} bytes, expected symbol_size={}",
                sym.len(),
                self.cells.l
            ));
        }
        let h = xxh3_64_with_seed(sym, self.seed);
        let mut m = Mapping::new(h);
        let n = self.cells.len() as u64;
        while m.last < n {
            self.cells.apply(m.last as usize, sym, h, dir);
            m.advance();
        }
        Ok(())
    }

    fn compatible(&self, other: &Sketch) -> Result<(), String> {
        if self.cells.l != other.cells.l
            || self.cells.len() != other.cells.len()
            || self.seed != other.seed
        {
            return Err("sketches must have the same symbol_size, num_cells and seed".into());
        }
        Ok(())
    }

    /// `self -= other`: the result sketches the difference.
    pub fn subtract(&mut self, other: &Sketch) -> Result<(), String> {
        self.compatible(other)?;
        xor_into(&mut self.cells.sums, &other.cells.sums);
        for (a, b) in self.cells.hashes.iter_mut().zip(&other.cells.hashes) {
            *a ^= b;
        }
        for (a, b) in self.cells.counts.iter_mut().zip(&other.cells.counts) {
            *a -= b;
        }
        Ok(())
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.cells.write_range(0, self.cells.len(), &mut out);
        out
    }

    /// Peel the sketch (typically a difference `A - B`). Returns
    /// `(positive, negative)` symbols, flattened (`A\B`, `B\A`), or `None`
    /// if the sketch is too small to decode.
    pub fn decode(&self) -> Option<(Vec<u8>, Vec<u8>)> {
        let mut d = Decoder::new(self.cells.l, self.seed).ok()?;
        d.add_coded(&self.to_bytes()).ok()?;
        let ok = (0..d.cells.len()).all(|i| d.cells.is_zero(i));
        ok.then(|| (d.remote_only(), d.local_only()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn sym(i: u64, l: usize) -> Vec<u8> {
        let mut v = vec![0u8; l];
        let b = i.to_le_bytes();
        let k = l.min(8);
        v[..k].copy_from_slice(&b[..k]);
        if l > 8 {
            v[8] = 0xAB;
        }
        v
    }

    fn split(flat: &[u8], l: usize) -> BTreeSet<Vec<u8>> {
        flat.chunks_exact(l).map(<[u8]>::to_vec).collect()
    }

    /// Stream cells from A's encoder into B's decoder; return #cells used.
    fn reconcile(a: &[u64], b: &[u64], l: usize, seed: u64) -> (usize, Decoder) {
        let mut enc = Encoder::new(l, seed).unwrap();
        for &x in a {
            enc.add(&sym(x, l)).unwrap();
        }
        let mut dec = Decoder::new(l, seed).unwrap();
        for &x in b {
            dec.add_local(&sym(x, l)).unwrap();
        }
        let mut buf = Vec::new();
        let mut n = 0;
        while !dec.decoded() {
            buf.clear();
            enc.produce(1, &mut buf);
            dec.add_coded(&buf).unwrap();
            n += 1;
            assert!(n < 100_000, "did not converge");
        }
        (n, dec)
    }

    #[test]
    fn mapping_density_is_about_one_over_one_plus_i_over_2() {
        // P(index i is hit) = 1/(1+i/2). Check at i = 0, 10, 100.
        let trials = 20_000u64;
        let mut hits = [0u32; 3];
        for t in 0..trials {
            let mut m = Mapping::new(xxh3_64_with_seed(&t.to_le_bytes(), 9));
            let mut seen = vec![m.last];
            while m.last <= 100 {
                seen.push(m.advance());
            }
            for (k, &i) in [0u64, 10, 100].iter().enumerate() {
                hits[k] += seen.contains(&i) as u32;
            }
        }
        for (k, &i) in [0u64, 10, 100].iter().enumerate() {
            let p = hits[k] as f64 / trials as f64;
            let want = 1.0 / (1.0 + i as f64 / 2.0);
            assert!((p - want).abs() < 0.02, "i={i} p={p} want={want}");
        }
    }

    #[test]
    fn identical_sets_decode_after_one_cell() {
        let s: Vec<u64> = (0..1000).collect();
        let (n, dec) = reconcile(&s, &s, 16, 0);
        assert_eq!(n, 1);
        assert!(dec.remote_only().is_empty() && dec.local_only().is_empty());
    }

    #[test]
    fn recovers_symmetric_difference() {
        for &l in &[1usize, 8, 32] {
            let a: Vec<u64> = (0..5000).collect();
            let b: Vec<u64> = (100..5100).collect();
            // With l=1 there are only 256 distinct symbols: shrink the sets.
            let (a, b) = if l == 1 {
                ((0..150).collect::<Vec<_>>(), (100..250).collect::<Vec<_>>())
            } else {
                (a, b)
            };
            let (_, dec) = reconcile(&a, &b, l, 7);
            let want_remote: BTreeSet<_> = a
                .iter()
                .filter(|x| !b.contains(x))
                .map(|&x| sym(x, l))
                .collect();
            let want_local: BTreeSet<_> = b
                .iter()
                .filter(|x| !a.contains(x))
                .map(|&x| sym(x, l))
                .collect();
            assert_eq!(split(&dec.remote_only(), l), want_remote, "l={l}");
            assert_eq!(split(&dec.local_only(), l), want_local, "l={l}");
        }
    }

    #[test]
    fn overhead_converges_toward_paper_value() {
        // d = 1000 differences: paper reports ~1.35-1.4x cells for large d.
        let a: Vec<u64> = (0..20_000).collect();
        let b: Vec<u64> = (1000..20_000).collect();
        let (n, dec) = reconcile(&a, &b, 8, 1);
        assert_eq!(dec.remote_only().len() / 8, 1000);
        let ratio = n as f64 / 1000.0;
        assert!(ratio > 1.1 && ratio < 1.8, "ratio {ratio}");
    }

    #[test]
    fn local_symbols_added_late_are_handled() {
        let a: Vec<u64> = (0..300).collect();
        let mut enc = Encoder::new(8, 0).unwrap();
        for &x in &a {
            enc.add(&sym(x, 8)).unwrap();
        }
        let mut buf = Vec::new();
        enc.produce(50, &mut buf);
        let mut dec = Decoder::new(8, 0).unwrap();
        dec.add_coded(&buf).unwrap();
        for x in 5..300u64 {
            dec.add_local(&sym(x, 8)).unwrap();
        }
        while !dec.decoded() {
            buf.clear();
            enc.produce(1, &mut buf);
            dec.add_coded(&buf).unwrap();
        }
        assert_eq!(
            split(&dec.remote_only(), 8),
            (0..5u64).map(|x| sym(x, 8)).collect()
        );
    }

    #[test]
    fn encoder_rejects_add_after_produce_and_bad_sizes() {
        let mut enc = Encoder::new(8, 0).unwrap();
        assert!(enc.add(&[0; 7]).is_err());
        enc.add(&[1; 8]).unwrap();
        enc.produce(1, &mut Vec::new());
        assert!(enc.add(&[2; 8]).is_err());
        enc.reset();
        enc.add(&[2; 8]).unwrap();
        assert!(Encoder::new(0, 0).is_err());
    }

    #[test]
    fn sketch_matches_encoder_prefix_and_decodes_difference() {
        let l = 8;
        let mut enc = Encoder::new(l, 3).unwrap();
        let mut sa = Sketch::new(l, 200, 3).unwrap();
        let mut sb = Sketch::new(l, 200, 3).unwrap();
        for x in 0..2000u64 {
            enc.add(&sym(x, l)).unwrap();
            sa.update(&sym(x, l), 1).unwrap();
        }
        for x in 50..2030u64 {
            sb.update(&sym(x, l), 1).unwrap();
        }
        let mut buf = Vec::new();
        enc.produce(200, &mut buf);
        assert_eq!(buf, sa.to_bytes());
        assert_eq!(Sketch::from_bytes(l, &buf, 3).unwrap(), sa);

        sa.subtract(&sb).unwrap();
        let (pos, neg) = sa.decode().expect("decodable");
        assert_eq!(split(&pos, l), (0..50u64).map(|x| sym(x, l)).collect());
        assert_eq!(split(&neg, l), (2000..2030u64).map(|x| sym(x, l)).collect());

        // Too small to hold the difference: decode fails cleanly.
        let mut small_a = Sketch::new(l, 10, 3).unwrap();
        let small_b = Sketch::new(l, 10, 3).unwrap();
        for x in 0..500u64 {
            small_a.update(&sym(x, l), 1).unwrap();
        }
        small_a.subtract(&small_b).unwrap();
        assert!(small_a.decode().is_none());
        assert!(small_a.subtract(&Sketch::new(l, 11, 3).unwrap()).is_err());
    }

    #[test]
    fn different_seeds_do_not_reconcile() {
        let mut enc = Encoder::new(8, 1).unwrap();
        enc.add(&sym(1, 8)).unwrap();
        let mut dec = Decoder::new(8, 2).unwrap();
        dec.add_local(&sym(1, 8)).unwrap();
        let mut buf = Vec::new();
        enc.produce(5, &mut buf);
        dec.add_coded(&buf).unwrap();
        assert!(!dec.decoded());
    }
}
