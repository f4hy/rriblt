//! Rust-backed Rateless IBLT set reconciliation for Python.
//!
//! The algorithm lives in [`core`] (plain Rust, no PyO3). The classes here
//! are thin wrappers that only marshal bytes and errors.

pub mod core;

use pyo3::buffer::PyBuffer;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyList};
use std::borrow::Cow;

fn verr(e: String) -> PyErr {
    PyValueError::new_err(e)
}

/// Raw bytes of `obj` if it supports the buffer protocol: `bytes` is
/// borrowed, anything else (`bytearray`, `memoryview`, `array`, numpy
/// arrays of any dtype, ...) is copied via `memoryview(obj).cast("B")`.
fn try_bytes<'a>(obj: &'a Bound<'_, PyAny>) -> PyResult<Option<Cow<'a, [u8]>>> {
    if let Ok(b) = obj.cast::<PyBytes>() {
        return Ok(Some(Cow::Borrowed(b.as_bytes())));
    }
    if let Ok(buf) = PyBuffer::<u8>::get(obj) {
        return Ok(Some(Cow::Owned(buf.to_vec(obj.py())?)));
    }
    let py = obj.py();
    let Ok(mv) = py.import("builtins")?.getattr("memoryview")?.call1((obj,)) else {
        return Ok(None);
    };
    let flat = mv.call_method1("cast", ("B",))?;
    let buf = PyBuffer::<u8>::get(&flat)?;
    Ok(Some(Cow::Owned(buf.to_vec(py)?)))
}

fn as_bytes<'a>(obj: &'a Bound<'_, PyAny>) -> PyResult<Cow<'a, [u8]>> {
    try_bytes(obj)?.ok_or_else(|| {
        pyo3::exceptions::PyTypeError::new_err(format!(
            "expected a bytes-like object, got {}",
            obj.get_type()
                .name()
                .map(|n| n.to_string())
                .unwrap_or_default()
        ))
    })
}

/// Call `f` for each symbol in `symbols`: either a bytes-like object holding
/// concatenated `symbol_size`-byte symbols, or an iterable of bytes-like
/// symbols.
fn for_each_symbol(
    symbols: &Bound<'_, PyAny>,
    l: usize,
    mut f: impl FnMut(&[u8]) -> Result<(), String>,
) -> PyResult<()> {
    if let Some(flat) = try_bytes(symbols)? {
        if !flat.len().is_multiple_of(l) {
            return Err(verr(format!(
                "flat buffer of {} bytes is not a multiple of symbol_size={l}",
                flat.len()
            )));
        }
        for s in flat.chunks_exact(l) {
            f(s).map_err(verr)?;
        }
        return Ok(());
    }
    for item in symbols.try_iter()? {
        let item = item?;
        f(&as_bytes(&item)?).map_err(verr)?;
    }
    Ok(())
}

fn split<'py>(py: Python<'py>, flat: &[u8], l: usize) -> PyResult<Bound<'py, PyList>> {
    PyList::new(py, flat.chunks_exact(l).map(|s| PyBytes::new(py, s)))
}

/// Produces the coded-symbol stream for a set (run this on the sending side).
#[pyclass(name = "Encoder", module = "rriblt")]
pub struct PyEncoder {
    inner: core::Encoder,
    seed: u64,
}

#[pymethods]
impl PyEncoder {
    #[new]
    #[pyo3(signature = (symbol_size, seed=0))]
    fn new(symbol_size: usize, seed: u64) -> PyResult<Self> {
        Ok(Self {
            inner: core::Encoder::new(symbol_size, seed).map_err(verr)?,
            seed,
        })
    }

    /// Add one symbol (exactly `symbol_size` bytes). Not allowed once
    /// `produce` has been called (use `reset`).
    fn add(&mut self, symbol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.add(&as_bytes(symbol)?).map_err(verr)
    }

    /// Add many symbols: an iterable of `bytes`, or one bytes-like buffer of
    /// concatenated symbols (fastest, e.g. `numpy_array.tobytes()`).
    fn add_many(&mut self, symbols: &Bound<'_, PyAny>) -> PyResult<()> {
        let l = self.inner.symbol_size();
        let inner = &mut self.inner;
        for_each_symbol(symbols, l, |s| inner.add(s))
    }

    /// The next `n` coded symbols, serialized back to back
    /// (`n * cell_size` bytes).
    #[pyo3(signature = (n=1))]
    fn produce<'py>(&mut self, py: Python<'py>, n: usize) -> Bound<'py, PyBytes> {
        let mut out = Vec::new();
        self.inner.produce(n, &mut out);
        PyBytes::new(py, &out)
    }

    /// Forget all symbols and restart the coded sequence.
    fn reset(&mut self) {
        self.inner.reset();
    }

    #[getter]
    fn symbol_size(&self) -> usize {
        self.inner.symbol_size()
    }

    #[getter]
    fn cell_size(&self) -> usize {
        core::cell_size(self.inner.symbol_size())
    }

    #[getter]
    fn seed(&self) -> u64 {
        self.seed
    }

    /// Number of coded symbols produced so far.
    #[getter]
    fn cells_produced(&self) -> u64 {
        self.inner.produced()
    }

    fn __len__(&self) -> usize {
        self.inner.len()
    }

    fn __repr__(&self) -> String {
        format!(
            "Encoder(symbol_size={}, seed={}, symbols={}, cells_produced={})",
            self.inner.symbol_size(),
            self.seed,
            self.inner.len(),
            self.inner.produced()
        )
    }
}

/// Consumes a remote coded-symbol stream and recovers the symmetric
/// difference against the local set (run this on the receiving side).
#[pyclass(name = "Decoder", module = "rriblt")]
pub struct PyDecoder {
    inner: core::Decoder,
    seed: u64,
}

#[pymethods]
impl PyDecoder {
    #[new]
    #[pyo3(signature = (symbol_size, seed=0))]
    fn new(symbol_size: usize, seed: u64) -> PyResult<Self> {
        Ok(Self {
            inner: core::Decoder::new(symbol_size, seed).map_err(verr)?,
            seed,
        })
    }

    /// Add one symbol of the local set.
    fn add(&mut self, symbol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.add_local(&as_bytes(symbol)?).map_err(verr)
    }

    /// Add many local symbols (iterable of `bytes`, or one flat buffer).
    fn add_many(&mut self, symbols: &Bound<'_, PyAny>) -> PyResult<()> {
        let l = self.inner.symbol_size();
        let inner = &mut self.inner;
        for_each_symbol(symbols, l, |s| inner.add_local(s))
    }

    /// Feed coded symbols (output of `Encoder.produce`, in order). Returns
    /// `decoded`.
    fn add_coded(&mut self, py: Python<'_>, data: &Bound<'_, PyAny>) -> PyResult<bool> {
        let data = as_bytes(data)?;
        let inner = &mut self.inner;
        py.detach(|| inner.add_coded(&data)).map_err(verr)?;
        Ok(self.inner.decoded())
    }

    /// True once the full symmetric difference has been recovered.
    #[getter]
    fn decoded(&self) -> bool {
        self.inner.decoded()
    }

    /// Symbols the remote set has and the local set lacks.
    fn remote_only<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        split(py, &self.inner.remote_only(), self.inner.symbol_size())
    }

    /// Symbols the local set has and the remote set lacks.
    fn local_only<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        split(py, &self.inner.local_only(), self.inner.symbol_size())
    }

    /// Forget everything (local set and received cells).
    fn reset(&mut self) {
        self.inner.reset();
    }

    #[getter]
    fn symbol_size(&self) -> usize {
        self.inner.symbol_size()
    }

    #[getter]
    fn cell_size(&self) -> usize {
        core::cell_size(self.inner.symbol_size())
    }

    #[getter]
    fn seed(&self) -> u64 {
        self.seed
    }

    #[getter]
    fn cells_received(&self) -> usize {
        self.inner.cells_received()
    }

    fn __len__(&self) -> usize {
        self.inner.local_len()
    }

    fn __repr__(&self) -> String {
        format!(
            "Decoder(symbol_size={}, seed={}, local_symbols={}, cells_received={}, decoded={})",
            self.inner.symbol_size(),
            self.seed,
            self.inner.local_len(),
            self.inner.cells_received(),
            if self.inner.decoded() {
                "True"
            } else {
                "False"
            }
        )
    }
}

/// A fixed-size Rateless IBLT prefix supporting add/remove/subtract.
///
/// `Sketch(...).to_bytes()` equals the first `num_cells` coded symbols an
/// `Encoder` would produce for the same set, so the two interoperate.
#[pyclass(name = "Sketch", module = "rriblt", skip_from_py_object)]
#[derive(Clone)]
pub struct PySketch {
    inner: core::Sketch,
}

#[pymethods]
impl PySketch {
    #[new]
    #[pyo3(signature = (symbol_size, num_cells, seed=0))]
    fn new(symbol_size: usize, num_cells: usize, seed: u64) -> PyResult<Self> {
        Ok(Self {
            inner: core::Sketch::new(symbol_size, num_cells, seed).map_err(verr)?,
        })
    }

    fn add(&mut self, symbol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.update(&as_bytes(symbol)?, 1).map_err(verr)
    }

    fn remove(&mut self, symbol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.inner.update(&as_bytes(symbol)?, -1).map_err(verr)
    }

    fn add_many(&mut self, symbols: &Bound<'_, PyAny>) -> PyResult<()> {
        let l = self.inner.symbol_size();
        let inner = &mut self.inner;
        for_each_symbol(symbols, l, |s| inner.update(s, 1))
    }

    /// In place: `self -= other`.
    fn subtract(&mut self, other: &PySketch) -> PyResult<()> {
        self.inner.subtract(&other.inner).map_err(verr)
    }

    fn __sub__(&self, other: &PySketch) -> PyResult<PySketch> {
        let mut out = self.clone();
        out.subtract(other)?;
        Ok(out)
    }

    fn __isub__(&mut self, other: &PySketch) -> PyResult<()> {
        self.subtract(other)
    }

    /// Decode a (difference) sketch into `(positive, negative)` symbol
    /// lists. For `a - b` that is `(only in a, only in b)`. Raises
    /// `ValueError` if the sketch is too small for the difference.
    fn decode<'py>(&self, py: Python<'py>) -> PyResult<(Bound<'py, PyList>, Bound<'py, PyList>)> {
        let inner = &self.inner;
        let (pos, neg) = py.detach(|| inner.decode()).ok_or_else(|| {
            PyValueError::new_err(
                "sketch could not be decoded: the difference is too large for num_cells",
            )
        })?;
        let l = self.inner.symbol_size();
        Ok((split(py, &pos, l)?, split(py, &neg, l)?))
    }

    fn to_bytes<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.inner.to_bytes())
    }

    #[staticmethod]
    #[pyo3(signature = (symbol_size, data, seed=0))]
    fn from_bytes(symbol_size: usize, data: &Bound<'_, PyAny>, seed: u64) -> PyResult<Self> {
        Ok(Self {
            inner: core::Sketch::from_bytes(symbol_size, &as_bytes(data)?, seed).map_err(verr)?,
        })
    }

    fn copy(&self) -> Self {
        self.clone()
    }

    fn __eq__(&self, other: &PySketch) -> bool {
        self.inner == other.inner
    }

    #[getter]
    fn symbol_size(&self) -> usize {
        self.inner.symbol_size()
    }

    #[getter]
    fn num_cells(&self) -> usize {
        self.inner.num_cells()
    }

    #[getter]
    fn seed(&self) -> u64 {
        self.inner.seed()
    }

    fn __len__(&self) -> usize {
        self.inner.num_cells()
    }

    fn __repr__(&self) -> String {
        format!(
            "Sketch(symbol_size={}, num_cells={}, seed={})",
            self.inner.symbol_size(),
            self.inner.num_cells(),
            self.inner.seed()
        )
    }
}

#[pymodule]
fn _rriblt(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyEncoder>()?;
    m.add_class::<PyDecoder>()?;
    m.add_class::<PySketch>()?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}
