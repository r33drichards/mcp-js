//! CompressionStream / DecompressionStream ops backed by flate2.
//!
//! One resource per stream holds the streaming (de)compressor; the JS
//! TransformStream wrapper (web_compat/compression.js) feeds chunks
//! through op_compression_write and drains with op_compression_finish.
//! Formats per the Compression Standard: "gzip", "deflate" (zlib-wrapped),
//! and "deflate-raw".

use std::cell::{Cell, RefCell};
use std::io::{self, Write};
use std::rc::Rc;

use deno_core::{OpState, Resource, op2};
use deno_error::JsErrorBox;
use flate2::write::{DeflateEncoder, GzDecoder, GzEncoder, ZlibEncoder};
use flate2::{Compression, Decompress, FlushDecompress, Status};

type BrotliEnc = brotli::CompressorWriter<Vec<u8>>;
type BrotliDec = brotli::DecompressorWriter<DecompressionOutput>;

// Output is charged against the configured heap-sized execution budget, with
// an independent ceiling for executions configured with very large heaps.
const MAX_DECOMPRESSION_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
// The fixed slack preserves small, highly-compressible payloads while the
// cumulative ratio bounds larger streams across any number of writes.
const MAX_DECOMPRESSION_RATIO: usize = 100;
const DECOMPRESSION_RATIO_SLACK_BYTES: usize = 1024 * 1024;
const DECOMPRESSION_EXECUTION_LIMIT_ERROR: &str =
    "decompressed output exceeds the per-execution limit";
const DECOMPRESSION_RATIO_LIMIT_ERROR: &str =
    "decompressed output exceeds the expansion ratio limit";

/// Shared by every decompressor in an execution so opening additional streams
/// cannot multiply the amount of native output allocated outside V8's quota.
#[derive(Clone)]
pub(super) struct DecompressionBudget {
    remaining: Rc<Cell<usize>>,
}

impl DecompressionBudget {
    pub(super) fn new(heap_memory_max_bytes: usize) -> Self {
        Self {
            remaining: Rc::new(Cell::new(
                heap_memory_max_bytes.min(MAX_DECOMPRESSION_OUTPUT_BYTES),
            )),
        }
    }

    fn charge(&self, bytes: usize) -> io::Result<()> {
        let remaining = self.remaining.get();
        if bytes > remaining {
            return Err(io::Error::other(DECOMPRESSION_EXECUTION_LIMIT_ERROR));
        }
        self.remaining.set(remaining - bytes);
        Ok(())
    }
}

/// A decoder output sink with both a stream expansion limit and the shared
/// execution limit. Decoder libraries write through this type before bytes
/// can enter a growable `Vec`, so rejected output is never allocated there.
struct DecompressionOutput {
    buffer: Vec<u8>,
    total_input: usize,
    total_output: usize,
    budget: DecompressionBudget,
}

impl DecompressionOutput {
    fn new(budget: DecompressionBudget) -> Self {
        Self {
            buffer: Vec::new(),
            total_input: 0,
            total_output: 0,
            budget,
        }
    }

    fn note_input(&mut self, bytes: usize) {
        self.total_input = self.total_input.saturating_add(bytes);
    }

    fn drain(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buffer)
    }
}

impl Write for DecompressionOutput {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let next_output = self
            .total_output
            .checked_add(data.len())
            .ok_or_else(|| io::Error::other(DECOMPRESSION_RATIO_LIMIT_ERROR))?;
        let ratio_limit = self
            .total_input
            .saturating_mul(MAX_DECOMPRESSION_RATIO)
            .saturating_add(DECOMPRESSION_RATIO_SLACK_BYTES);
        if next_output > ratio_limit {
            return Err(io::Error::other(DECOMPRESSION_RATIO_LIMIT_ERROR));
        }

        self.budget.charge(data.len())?;
        self.buffer
            .try_reserve_exact(data.len())
            .map_err(|_| io::Error::other(DECOMPRESSION_EXECUTION_LIMIT_ERROR))?;
        self.buffer.extend_from_slice(data);
        self.total_output = next_output;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// zlib / raw-deflate decompression with explicit stream-state tracking:
/// the write-adapter API cannot report a truncated stream, but the spec
/// requires erroring on EOF before stream end (and on trailing junk).
struct FlateDec {
    inner: Decompress,
    out: DecompressionOutput,
    finished: bool,
}

impl FlateDec {
    fn new(zlib_header: bool, budget: DecompressionBudget) -> Self {
        Self {
            inner: Decompress::new(zlib_header),
            out: DecompressionOutput::new(budget),
            finished: false,
        }
    }

    /// Feed a chunk; returns true when trailing junk followed stream end.
    fn write(&mut self, data: &[u8]) -> std::io::Result<bool> {
        if self.finished {
            return Ok(!data.is_empty());
        }
        self.out.note_input(data.len());
        let mut consumed = 0usize;
        let mut output = [0u8; 32 * 1024];
        while consumed < data.len() {
            let before_in = self.inner.total_in();
            let before_out = self.inner.total_out();
            let status = self
                .inner
                .decompress(&data[consumed..], &mut output, FlushDecompress::None)
                .map_err(std::io::Error::other)?;
            let input_used = (self.inner.total_in() - before_in) as usize;
            let output_written = (self.inner.total_out() - before_out) as usize;
            consumed += input_used;
            self.out.write_all(&output[..output_written])?;
            match status {
                Status::StreamEnd => {
                    self.finished = true;
                    return Ok(consumed < data.len());
                }
                Status::Ok | Status::BufError => {
                    if input_used == 0 && output_written == 0 && consumed < data.len() {
                        // No forward progress: avoid a spin and treat as corrupt.
                        return Err(std::io::Error::other("corrupt deflate stream"));
                    }
                }
            }
        }
        Ok(false)
    }

    fn finish(mut self) -> std::io::Result<Vec<u8>> {
        let mut output = [0u8; 32 * 1024];
        if !self.finished {
            loop {
                let before_out = self.inner.total_out();
                let status = self
                    .inner
                    .decompress(&[], &mut output, FlushDecompress::Finish)
                    .map_err(std::io::Error::other)?;
                let output_written = (self.inner.total_out() - before_out) as usize;
                self.out.write_all(&output[..output_written])?;
                if status == Status::StreamEnd {
                    self.finished = true;
                    break;
                }
                if output_written == 0 {
                    return Err(std::io::Error::other("truncated deflate stream"));
                }
            }
        }
        Ok(self.out.drain())
    }
}

enum Ctx {
    GzEnc(GzEncoder<Vec<u8>>),
    ZlibEnc(ZlibEncoder<Vec<u8>>),
    RawEnc(DeflateEncoder<Vec<u8>>),
    GzDec(GzDecoder<DecompressionOutput>),
    ZlibDec(FlateDec),
    RawDec(FlateDec),
    BrEnc(Box<BrotliEnc>),
    BrDec(Box<BrotliDec>),
}

impl Ctx {
    fn write(&mut self, data: &[u8]) -> std::io::Result<bool> {
        // Writes go through a helper that tolerates zero-progress (a
        // decoder that has consumed a complete stream reports 0 for
        // trailing padding — the spec wants that input ignored, not an
        // error), and flushes afterwards: flate2's write adapters buffer
        // ~32KB internally; without the flush, small chunks never reach
        // the inner Vec and a reader on the transform's readable side
        // would wait forever.
        fn write_loop<W: Write>(w: &mut W, mut data: &[u8]) -> std::io::Result<bool> {
            while !data.is_empty() {
                let n = w.write(data)?;
                if n == 0 {
                    // Complete stream already consumed; `data` is trailing junk.
                    w.flush()?;
                    return Ok(true);
                }
                data = &data[n..];
            }
            w.flush()?;
            Ok(false)
        }
        match self {
            Ctx::GzEnc(w) => write_loop(w, data),
            Ctx::ZlibEnc(w) => write_loop(w, data),
            Ctx::RawEnc(w) => write_loop(w, data),
            Ctx::GzDec(w) => {
                w.get_mut().note_input(data.len());
                write_loop(w, data)
            }
            Ctx::ZlibDec(d) => d.write(data),
            Ctx::RawDec(d) => d.write(data),
            Ctx::BrEnc(w) => write_loop(w, data),
            Ctx::BrDec(w) => {
                w.get_mut().note_input(data.len());
                write_loop(w, data)
            }
        }
    }

    fn drain(&mut self) -> Vec<u8> {
        match self {
            Ctx::GzEnc(w) => std::mem::take(w.get_mut()),
            Ctx::ZlibEnc(w) => std::mem::take(w.get_mut()),
            Ctx::RawEnc(w) => std::mem::take(w.get_mut()),
            Ctx::GzDec(w) => w.get_mut().drain(),
            Ctx::ZlibDec(d) => d.out.drain(),
            Ctx::RawDec(d) => d.out.drain(),
            Ctx::BrEnc(w) => std::mem::take(w.get_mut()),
            Ctx::BrDec(w) => w.get_mut().drain(),
        }
    }

    fn finish(self) -> std::io::Result<Vec<u8>> {
        match self {
            Ctx::GzEnc(w) => w.finish(),
            Ctx::ZlibEnc(w) => w.finish(),
            Ctx::RawEnc(w) => w.finish(),
            Ctx::GzDec(w) => w.finish().map(|mut output| output.drain()),
            Ctx::ZlibDec(d) => d.finish(),
            Ctx::RawDec(d) => d.finish(),
            Ctx::BrEnc(w) => {
                let mut w = *w;
                w.flush()?;
                Ok(w.into_inner())
            }
            Ctx::BrDec(w) => w
                .into_inner()
                .map(|mut output| output.drain())
                .map_err(|_| std::io::Error::other("truncated brotli stream")),
        }
    }
}

struct CompressionResource {
    ctx: RefCell<Option<Ctx>>,
    /// Trailing junk after a complete compressed stream: the spec delivers
    /// the decoded output and then errors the stream.
    trailing_junk: Cell<bool>,
}

impl Resource for CompressionResource {
    fn name(&self) -> std::borrow::Cow<'_, str> {
        "compressionStream".into()
    }
}

#[op2(fast)]
fn op_compression_has_junk(state: &mut OpState, rid: u32) -> bool {
    state
        .resource_table
        .get::<CompressionResource>(rid)
        .map(|r| r.trailing_junk.get())
        .unwrap_or(false)
}

#[op2(fast)]
fn op_compression_new(
    state: &mut OpState,
    #[string] format: String,
    decompress: bool,
) -> Result<u32, JsErrorBox> {
    new_compression(state, &format, decompress, Compression::default())
}

#[op2(fast)]
fn op_node_zlib_new(
    state: &mut OpState,
    #[string] format: String,
    decompress: bool,
    level: i32,
) -> Result<u32, JsErrorBox> {
    if !(-1..=9).contains(&level) {
        return Err(JsErrorBox::range_error("Invalid compression level"));
    }
    let level = if level == -1 {
        Compression::default()
    } else {
        Compression::new(level as u32)
    };
    new_compression(state, &format, decompress, level)
}

fn new_compression(
    state: &mut OpState,
    format: &str,
    decompress: bool,
    level: Compression,
) -> Result<u32, JsErrorBox> {
    let decompression_budget = state.borrow::<DecompressionBudget>().clone();
    let ctx = match (format, decompress) {
        ("gzip", false) => Ctx::GzEnc(GzEncoder::new(Vec::new(), level)),
        ("deflate", false) => Ctx::ZlibEnc(ZlibEncoder::new(Vec::new(), level)),
        ("deflate-raw", false) => Ctx::RawEnc(DeflateEncoder::new(Vec::new(), level)),
        ("gzip", true) => Ctx::GzDec(GzDecoder::new(DecompressionOutput::new(
            decompression_budget.clone(),
        ))),
        ("deflate", true) => Ctx::ZlibDec(FlateDec::new(
            true,
            decompression_budget.clone(),
        )),
        ("deflate-raw", true) => Ctx::RawDec(FlateDec::new(
            false,
            decompression_budget.clone(),
        )),
        ("brotli", false) => Ctx::BrEnc(Box::new(brotli::CompressorWriter::new(
            Vec::new(),
            4096,
            5,
            22,
        ))),
        ("brotli", true) => Ctx::BrDec(Box::new(brotli::DecompressorWriter::new(
            DecompressionOutput::new(decompression_budget),
            4096,
        ))),
        _ => {
            return Err(JsErrorBox::type_error(format!(
                "Unsupported compression format: '{}'",
                format
            )));
        }
    };
    Ok(state.resource_table.add(CompressionResource {
        ctx: RefCell::new(Some(ctx)),
        trailing_junk: Cell::new(false),
    }))
}

#[op2]
#[buffer]
fn op_compression_write(
    state: &mut OpState,
    rid: u32,
    #[buffer] chunk: &[u8],
) -> Result<Vec<u8>, JsErrorBox> {
    let res = state
        .resource_table
        .get::<CompressionResource>(rid)
        .map_err(|_| JsErrorBox::type_error("Invalid compression stream"))?;
    if res.trailing_junk.get() {
        return Err(JsErrorBox::type_error(
            "Junk found after end of compressed data.".to_string(),
        ));
    }
    let mut guard = res.ctx.borrow_mut();
    let ctx = guard
        .as_mut()
        .ok_or_else(|| JsErrorBox::type_error("Compression stream already finished"))?;
    let junk = ctx
        .write(chunk)
        .map_err(|e| JsErrorBox::type_error(format!("Compression error: {}", e)))?;
    if junk {
        res.trailing_junk.set(true);
    }
    Ok(ctx.drain())
}

#[op2]
#[buffer]
fn op_compression_finish(state: &mut OpState, rid: u32) -> Result<Vec<u8>, JsErrorBox> {
    let res = state
        .resource_table
        .take::<CompressionResource>(rid)
        .map_err(|_| JsErrorBox::type_error("Invalid compression stream"))?;
    if res.trailing_junk.get() {
        return Err(JsErrorBox::type_error(
            "Junk found after end of compressed data.".to_string(),
        ));
    }
    let ctx = res
        .ctx
        .borrow_mut()
        .take()
        .ok_or_else(|| JsErrorBox::type_error("Compression stream already finished"))?;
    ctx.finish()
        .map_err(|e| JsErrorBox::type_error(format!("Compression error: {}", e)))
}

crate::engine::hooks::inventory::registered_extension!(
    compression_ext,
    ops = [
        op_compression_new,
        op_node_zlib_new,
        op_compression_write,
        op_compression_finish,
        op_compression_has_junk,
    ],
);

pub fn create_extension() -> deno_core::Extension {
    compression_ext::init()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decompression_output_enforces_cumulative_ratio() {
        let budget = DecompressionBudget::new(MAX_DECOMPRESSION_OUTPUT_BYTES);
        let mut output = DecompressionOutput::new(budget);
        output.note_input(1);
        let allowed = DECOMPRESSION_RATIO_SLACK_BYTES + MAX_DECOMPRESSION_RATIO;

        output.write_all(&vec![0; allowed]).unwrap();
        let error = output.write_all(&[0]).unwrap_err();

        assert_eq!(error.to_string(), DECOMPRESSION_RATIO_LIMIT_ERROR);
    }

    #[test]
    fn decompression_output_shares_execution_budget() {
        let budget = DecompressionBudget::new(6);
        let mut first = DecompressionOutput::new(budget.clone());
        let mut second = DecompressionOutput::new(budget);
        first.note_input(4);
        second.note_input(2);

        first.write_all(b"safe").unwrap();
        second.write_all(b"ok").unwrap();
        let error = first.write_all(b"!").unwrap_err();

        assert_eq!(first.drain(), b"safe");
        assert_eq!(second.drain(), b"ok");
        assert_eq!(error.to_string(), DECOMPRESSION_EXECUTION_LIMIT_ERROR);
    }
}
