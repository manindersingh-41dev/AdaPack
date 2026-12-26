//! Bounded parallel block compression in a versioned, checksummed container.
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::str::FromStr;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc, Arc,
};
use std::time::Instant;

const MAGIC: &[u8; 8] = b"ACBLOCK1";
const MIN_BLOCK: usize = 64 * 1024;
const MAX_BLOCK: usize = 64 * 1024 * 1024;
const BATCH_BUDGET: usize = 256 * 1024 * 1024;
const MAX_WORKERS: usize = 64;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Method {
    Store,
    Zlib,
    Zstd,
    Bzip2,
}

impl Method {
    fn id(self) -> u8 {
        match self {
            Self::Store => 0,
            Self::Zlib => 1,
            Self::Zstd => 2,
            Self::Bzip2 => 3,
        }
    }
    fn from_id(id: u8) -> io::Result<Self> {
        match id {
            0 => Ok(Self::Store),
            1 => Ok(Self::Zlib),
            2 => Ok(Self::Zstd),
            3 => Ok(Self::Bzip2),
            _ => Err(invalid("unknown compression method")),
        }
    }
}
impl std::fmt::Display for Method {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Store => "store",
            Self::Zlib => "zlib",
            Self::Zstd => "zstd",
            Self::Bzip2 => "bzip2",
        })
    }
}
impl FromStr for Method {
    type Err = io::Error;
    fn from_str(s: &str) -> io::Result<Self> {
        match s {
            "store" => Ok(Self::Store),
            "zlib" => Ok(Self::Zlib),
            "zstd" => Ok(Self::Zstd),
            "bzip2" => Ok(Self::Bzip2),
            _ => Err(invalid("method must be store, zlib, zstd or bzip2")),
        }
    }
}

/// User-facing speed and size presets. Each codec maps these to its own level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompressionLevel {
    Fast,
    #[default]
    Balanced,
    Smallest,
}

impl std::fmt::Display for CompressionLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Fast => "fast",
            Self::Balanced => "balanced",
            Self::Smallest => "smallest",
        })
    }
}

impl FromStr for CompressionLevel {
    type Err = io::Error;
    fn from_str(value: &str) -> io::Result<Self> {
        match value {
            "fast" => Ok(Self::Fast),
            "balanced" => Ok(Self::Balanced),
            "smallest" => Ok(Self::Smallest),
            _ => Err(invalid("level must be fast, balanced or smallest")),
        }
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub fn default_workers() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8)
}
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub method: Method,
    /// `None` preserves the codec's original default level.
    pub level: Option<CompressionLevel>,
    pub workers: usize,
    pub block_size: usize,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            method: Method::Zstd,
            level: None,
            workers: default_workers().min(4),
            block_size: 2 * 1024 * 1024,
        }
    }
}
impl Options {
    /// Recommended maximum when the caller has not requested a worker count.
    pub fn default_workers_for_size(input_bytes: u64, method: Method) -> usize {
        const GIB: u64 = 1024 * 1024 * 1024;
        match method {
            Method::Zstd => default_workers().min(if input_bytes >= GIB { 2 } else { 4 }),
            _ => default_workers(),
        }
    }

    /// Selects the block size and default worker count for a known input length.
    pub fn for_size_default(input_bytes: u64, method: Method) -> io::Result<Self> {
        Self::for_size(
            input_bytes,
            method,
            Self::default_workers_for_size(input_bytes, method),
        )
    }

    /// Selects a block size for a known input length. The worker count is a
    /// maximum and is reduced when there are fewer blocks or a memory limit
    /// would be exceeded.
    pub fn for_size(
        input_bytes: u64,
        method: Method,
        requested_workers: usize,
    ) -> io::Result<Self> {
        if !(1..=MAX_WORKERS).contains(&requested_workers) {
            return Err(invalid("workers must be between 1 and 64"));
        }
        const MIB: usize = 1024 * 1024;
        let block_size = if method == Method::Zstd {
            if input_bytes <= 2 * MIB as u64 {
                (input_bytes.max(MIN_BLOCK as u64) as usize).next_power_of_two()
            } else if (64 * MIB as u64..128 * MIB as u64).contains(&input_bytes) {
                4 * MIB
            } else {
                2 * MIB
            }
        } else if input_bytes <= 8 * MIB as u64 {
            // Keep small files in one block, including empty files.
            (input_bytes.max(MIN_BLOCK as u64) as usize).next_power_of_two()
        } else if input_bytes <= 128 * MIB as u64 {
            4 * MIB
        } else {
            8 * MIB
        };
        let blocks = input_bytes.div_ceil(block_size as u64).max(1);
        let workers = requested_workers
            .min(blocks.min(MAX_WORKERS as u64) as usize)
            .min(BATCH_BUDGET / block_size);
        let options = Self {
            method,
            level: None,
            workers,
            block_size,
        };
        options.validate()?;
        Ok(options)
    }

    pub fn validate(self) -> io::Result<()> {
        if !(1..=MAX_WORKERS).contains(&self.workers) {
            return Err(invalid("workers must be between 1 and 64"));
        }
        if !(MIN_BLOCK..=MAX_BLOCK).contains(&self.block_size) {
            return Err(invalid("block size must be between 64 KiB and 64 MiB"));
        }
        if self.block_size > BATCH_BUDGET / self.workers {
            return Err(invalid("workers times block size must be at most 256 MiB"));
        }
        Ok(())
    }
}
#[derive(Debug, Serialize)]
pub struct Stats {
    pub method: Method,
    pub original_bytes: u64,
    pub compressed_bytes: u64,
    pub blocks: u64,
    pub workers: usize,
    pub block_size: usize,
    pub sha256: String,
}

/// An encoded container part. Block data can be moved to another writer
/// without copying the compressed buffer.
pub enum EncodedPart {
    Header([u8; 13]),
    Block { raw_len: u32, data: Vec<u8> },
    Footer([u8; 44]),
}

impl EncodedPart {
    pub fn serialized_len(&self) -> u64 {
        match self {
            Self::Header(_) => 13,
            Self::Block { data, .. } => 8 + data.len() as u64,
            Self::Footer(_) => 44,
        }
    }

    pub fn write_to(self, output: &mut impl Write) -> io::Result<()> {
        match self {
            Self::Header(bytes) => output.write_all(&bytes),
            Self::Block { raw_len, data } => {
                let len =
                    u32::try_from(data.len()).map_err(|_| invalid("compressed block too large"))?;
                output.write_all(&raw_len.to_le_bytes())?;
                output.write_all(&len.to_le_bytes())?;
                output.write_all(&data)
            }
            Self::Footer(bytes) => output.write_all(&bytes),
        }
    }
}

/// Elapsed stage times. Compression is summed across parallel block jobs.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct StreamProfile {
    pub read_seconds: f64,
    pub hash_seconds: f64,
    pub compress_seconds: f64,
    pub ordered_wait_seconds: f64,
    pub emit_seconds: f64,
}

fn timer(enabled: bool) -> Option<Instant> {
    enabled.then(Instant::now)
}

fn seconds(start: Option<Instant>) -> f64 {
    start.map_or(0.0, |s| s.elapsed().as_secs_f64())
}

fn emit_timed(
    emit: &mut impl FnMut(EncodedPart) -> io::Result<()>,
    part: EncodedPart,
    profiling: bool,
    profile: &mut StreamProfile,
) -> io::Result<()> {
    let start = timer(profiling);
    let result = emit(part);
    profile.emit_seconds += seconds(start);
    result
}

fn pool(workers: usize) -> io::Result<rayon::ThreadPool> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .map_err(|e| io::Error::other(e.to_string()))
}

fn compress_block(
    method: Method,
    level: Option<CompressionLevel>,
    data: &[u8],
) -> io::Result<Vec<u8>> {
    let index = match level {
        Some(CompressionLevel::Fast) => 0,
        Some(CompressionLevel::Balanced) | None => 1,
        Some(CompressionLevel::Smallest) => 2,
    };
    match method {
        Method::Store => Ok(data.to_vec()),
        Method::Zlib => {
            let mut encoder = flate2::write::ZlibEncoder::new(
                Vec::new(),
                flate2::Compression::new([1, 6, 9][index]),
            );
            encoder.write_all(data)?;
            encoder.finish()
        }
        Method::Zstd => zstd::stream::encode_all(data, [1, 3, 9][index]),
        Method::Bzip2 => {
            let mut encoder = bzip2::write::BzEncoder::new(
                Vec::new(),
                bzip2::Compression::new(if level.is_none() { 1 } else { [1, 6, 9][index] }),
            );
            encoder.write_all(data)?;
            encoder.finish()
        }
    }
}
fn decompress_block(method: Method, data: &[u8], expected: usize) -> io::Result<Vec<u8>> {
    if method == Method::Store {
        if data.len() != expected {
            return Err(invalid("stored block length mismatch"));
        }
        return Ok(data.to_vec());
    }
    let reader: Box<dyn Read + '_> = match method {
        Method::Zlib => Box::new(flate2::read::ZlibDecoder::new(data)),
        Method::Zstd => Box::new(zstd::stream::read::Decoder::new(data)?),
        Method::Bzip2 => Box::new(bzip2::read::BzDecoder::new(data)),
        Method::Store => unreachable!(),
    };
    let mut decoded = Vec::with_capacity(expected);
    reader.take(expected as u64 + 1).read_to_end(&mut decoded)?;
    if decoded.len() != expected {
        return Err(invalid("decoded block length mismatch"));
    }
    Ok(decoded)
}
fn read_block(input: &mut impl Read, size: usize) -> io::Result<Vec<u8>> {
    let mut data = vec![0; size];
    let mut used = 0;
    while used < size {
        match input.read(&mut data[used..]) {
            Ok(0) => break,
            Ok(n) => used += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    data.truncate(used);
    Ok(data)
}
fn read_u32(input: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}
fn read_u64(input: &mut impl Read) -> io::Result<u64> {
    let mut bytes = [0; 8];
    input.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

/// Compresses a stream into one ACBLOCK1 container. A dedicated reader hashes
/// and dispatches each block as soon as it is read. The caller writes results
/// in order, with a bounded number of blocks outstanding.
pub fn compress_stream(
    input: impl Read + Send,
    output: impl Write,
    options: Options,
) -> io::Result<Stats> {
    compress_stream_with_progress(input, output, options, |_| {})
}

/// Reports the uncompressed byte count of each block after it is encoded.
pub fn compress_stream_with_progress(
    input: impl Read + Send,
    mut output: impl Write,
    options: Options,
    on_block: impl FnMut(u64),
) -> io::Result<Stats> {
    let (stats, _) = compress_stream_with_parts(
        input,
        options,
        false,
        |part| part.write_to(&mut output),
        on_block,
    )?;
    output.flush()?;
    Ok(stats)
}

/// Encode in order and transfer ownership of each encoded block to `emit`.
/// The callback may apply backpressure. The caller is responsible for flushing
/// its output. Profiling records elapsed stage times.
pub fn compress_stream_with_parts(
    mut input: impl Read + Send,
    options: Options,
    profiling: bool,
    mut emit: impl FnMut(EncodedPart) -> io::Result<()>,
    mut on_block: impl FnMut(u64),
) -> io::Result<(Stats, StreamProfile)> {
    options.validate()?;
    let workers = pool(options.workers)?;
    let mut profile = StreamProfile::default();
    let mut header = [0; 13];
    header[..8].copy_from_slice(MAGIC);
    header[8] = options.method.id();
    header[9..].copy_from_slice(&(options.block_size as u32).to_le_bytes());
    emit_timed(
        &mut emit,
        EncodedPart::Header(header),
        profiling,
        &mut profile,
    )?;
    let compression_ns = profiling.then(|| Arc::new(AtomicU64::new(0)));
    // A slot is returned only after its block has been written. This bounds
    // reading, queued jobs, and completed results together.
    let max_in_flight = (options.workers * 2).min(BATCH_BUDGET / options.block_size);
    let (slot_tx, slot_rx) = mpsc::sync_channel(max_in_flight);
    for _ in 0..max_in_flight {
        slot_tx
            .send(())
            .map_err(|_| io::Error::other("queue stopped"))?;
    }
    let (job_tx, job_rx) = mpsc::channel();
    let (original_bytes, digest, mut compressed_bytes, blocks) =
        std::thread::scope(|scope| -> io::Result<_> {
            let pool = &workers;
            let reader_compression_ns = compression_ns.clone();
            let reader = std::thread::Builder::new()
                .name("compression-reader".into())
                .spawn_scoped(scope, move || -> io::Result<(u64, [u8; 32], f64, f64)> {
                    let mut hash = Sha256::new();
                    let mut size = 0u64;
                    let mut read_seconds = 0.0;
                    let mut hash_seconds = 0.0;
                    loop {
                        slot_rx
                            .recv()
                            .map_err(|_| io::Error::other("output stopped"))?;
                        let start = timer(profiling);
                        let block = read_block(&mut input, options.block_size)?;
                        read_seconds += seconds(start);
                        if block.is_empty() {
                            break;
                        }
                        let start = timer(profiling);
                        hash.update(&block);
                        hash_seconds += seconds(start);
                        size = size
                            .checked_add(block.len() as u64)
                            .ok_or_else(|| invalid("input too large"))?;
                        let raw_len = block.len();
                        let method = options.method;
                        let level = options.level;
                        let compression_ns = reader_compression_ns.clone();
                        let (sender, receiver) = mpsc::channel();
                        // Dispatch this block immediately. The reader can then
                        // read the next block while the pool compresses it.
                        pool.spawn_fifo(move || {
                            // Detached Rayon jobs must report panics to the
                            // caller to avoid aborting the process.
                            let start = timer(profiling);
                            let encoded =
                                std::panic::catch_unwind(|| compress_block(method, level, &block))
                                    .unwrap_or_else(|_| {
                                        Err(io::Error::other("compression worker panicked"))
                                    });
                            if let (Some(start), Some(total)) = (start, compression_ns) {
                                total.fetch_add(
                                    start.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                                    Ordering::Relaxed,
                                );
                            }
                            let _ = sender.send(encoded);
                        });
                        job_tx
                            .send((raw_len, receiver))
                            .map_err(|_| io::Error::other("output stopped"))?;
                    }
                    Ok((size, hash.finalize().into(), read_seconds, hash_seconds))
                })?;
            let written = (|| -> io::Result<(u64, u64)> {
                let mut bytes = 13u64;
                let mut blocks = 0u64;
                // Receivers arrive in input order, even if workers finish
                // their blocks in a different order.
                for (raw_len, receiver) in &job_rx {
                    let start = timer(profiling);
                    let encoded = receiver
                        .recv()
                        .map_err(|_| io::Error::other("compression worker stopped"))??;
                    profile.ordered_wait_seconds += seconds(start);
                    let encoded_len = encoded.len();
                    if encoded_len > options.block_size + options.block_size / 50 + 65536 {
                        return Err(invalid("compressed block exceeds container limit"));
                    }
                    emit_timed(
                        &mut emit,
                        EncodedPart::Block {
                            raw_len: raw_len as u32,
                            data: encoded,
                        },
                        profiling,
                        &mut profile,
                    )?;
                    on_block(raw_len as u64);
                    bytes = bytes
                        .checked_add(8 + encoded_len as u64)
                        .ok_or_else(|| invalid("container too large"))?;
                    blocks += 1;
                    // The reader may now allocate and dispatch another block.
                    let _ = slot_tx.send(());
                }
                Ok((bytes, blocks))
            })();
            // Wake a reader waiting for capacity if writing failed.
            drop(job_rx);
            drop(slot_tx);
            let read = reader
                .join()
                .map_err(|_| io::Error::other("compression reader panicked"));
            let (bytes, blocks) = written?;
            let (size, digest, read_seconds, hash_seconds) = read??;
            profile.read_seconds = read_seconds;
            profile.hash_seconds = hash_seconds;
            Ok((size, digest, bytes, blocks))
        })?;
    let digest = sha2::digest::Output::<Sha256>::from(digest);
    let mut footer = [0; 44];
    footer[4..12].copy_from_slice(&original_bytes.to_le_bytes());
    footer[12..].copy_from_slice(&digest);
    emit_timed(
        &mut emit,
        EncodedPart::Footer(footer),
        profiling,
        &mut profile,
    )?;
    if let Some(total) = compression_ns {
        profile.compress_seconds = total.load(Ordering::Relaxed) as f64 / 1e9;
    }
    compressed_bytes = compressed_bytes
        .checked_add(44)
        .ok_or_else(|| invalid("container too large"))?;
    Ok((
        Stats {
            method: options.method,
            original_bytes,
            compressed_bytes,
            blocks,
            workers: options.workers,
            block_size: options.block_size,
            sha256: format!("{digest:x}"),
        },
        profile,
    ))
}

/// Decodes blocks in parallel, writes them in order and verifies the footer.
pub fn decompress_stream(
    input: impl Read,
    output: impl Write,
    requested_workers: usize,
) -> io::Result<Stats> {
    decompress_stream_with_progress(input, output, requested_workers, |_| {})
}

/// Reports the uncompressed byte count of each decoded block written.
pub fn decompress_stream_with_progress(
    mut input: impl Read,
    mut output: impl Write,
    requested_workers: usize,
    mut on_block: impl FnMut(u64),
) -> io::Result<Stats> {
    if !(1..=MAX_WORKERS).contains(&requested_workers) {
        return Err(invalid("workers must be between 1 and 64"));
    }
    let mut magic = [0; 8];
    input.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid("not an ACBLOCK1 container"));
    }
    let mut id = [0];
    input.read_exact(&mut id)?;
    let method = Method::from_id(id[0])?;
    let block_size = read_u32(&mut input)? as usize;
    if !(MIN_BLOCK..=MAX_BLOCK).contains(&block_size) {
        return Err(invalid("invalid block size"));
    }
    let count = requested_workers.min(BATCH_BUDGET / block_size);
    let workers = pool(count)?;
    let mut hash = Sha256::new();
    let mut original_bytes = 0u64;
    let mut compressed_bytes = 13u64;
    let mut blocks = 0u64;
    let mut footer = None;
    while footer.is_none() {
        let mut batch = Vec::with_capacity(count);
        for _ in 0..count {
            let raw_len = read_u32(&mut input)? as usize;
            if raw_len == 0 {
                let total = read_u64(&mut input)?;
                let mut digest = [0; 32];
                input.read_exact(&mut digest)?;
                footer = Some((total, digest));
                compressed_bytes += 44;
                break;
            }
            if raw_len > block_size {
                return Err(invalid("invalid raw block length"));
            }
            let encoded_len = read_u32(&mut input)? as usize;
            if encoded_len == 0 || encoded_len > block_size + block_size / 50 + 65536 {
                return Err(invalid("invalid compressed block length"));
            }
            let mut encoded = vec![0; encoded_len];
            input.read_exact(&mut encoded)?;
            compressed_bytes = compressed_bytes
                .checked_add(8 + encoded_len as u64)
                .ok_or_else(|| invalid("container too large"))?;
            batch.push((raw_len, encoded));
        }
        let decoded: Vec<Vec<u8>> = workers.install(|| {
            batch
                .par_iter()
                .map(|(len, data)| decompress_block(method, data, *len))
                .collect::<io::Result<_>>()
        })?;
        for block in decoded {
            hash.update(&block);
            original_bytes = original_bytes
                .checked_add(block.len() as u64)
                .ok_or_else(|| invalid("output too large"))?;
            output.write_all(&block)?;
            on_block(block.len() as u64);
            blocks += 1;
        }
    }
    let (expected_size, expected_hash) = footer.unwrap();
    let digest = hash.finalize();
    if original_bytes != expected_size || digest.as_slice() != expected_hash {
        return Err(invalid("container SHA-256 or length mismatch"));
    }
    let mut trailing = [0];
    if input.read(&mut trailing)? != 0 {
        return Err(invalid("trailing data after container"));
    }
    output.flush()?;
    Ok(Stats {
        method,
        original_bytes,
        compressed_bytes,
        blocks,
        workers: count,
        block_size,
        sha256: format!("{digest:x}"),
    })
}
