//! Directory archives containing independently verified ACP files.
pub use adaptive_compression::CompressionLevel;
use adaptive_compression::{
    compress_stream_with_parts, compress_stream_with_progress, decompress_stream_with_progress,
    EncodedPart, Method, Options, StreamProfile,
};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Mutex};
use std::time::Instant;

const MAGIC: &[u8; 8] = b"ACDIR001";
const MAX_PATH: usize = 65_535;
const MAX_WORKERS: usize = 64;
const MIB: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub file_workers: usize,
    pub block_workers: usize,
    pub method: Method,
    pub level: CompressionLevel,
    pub block_size: Option<usize>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            file_workers: 4,
            block_workers: 2,
            method: Method::Zstd,
            level: CompressionLevel::Balanced,
            block_size: None,
        }
    }
}

impl Config {
    fn validate(self) -> io::Result<()> {
        if !(1..=MAX_WORKERS).contains(&self.file_workers)
            || !(1..=MAX_WORKERS).contains(&self.block_workers)
        {
            return Err(invalid("worker counts must be between 1 and 64"));
        }
        if let Some(block_size) = self.block_size {
            Options {
                method: self.method,
                level: Some(self.level),
                workers: self.block_workers,
                block_size,
            }
            .validate()?;
        }
        Ok(())
    }

    fn file_options(self, size: u64) -> io::Result<Options> {
        let mut options = Options::for_size(size, self.method, self.block_workers)?;
        options.level = Some(self.level);
        if let Some(block_size) = self.block_size {
            options.block_size = block_size;
            let blocks = size.div_ceil(block_size as u64).max(1);
            options.workers = self
                .block_workers
                .min(blocks.min(MAX_WORKERS as u64) as usize);
        }
        options.validate()?;
        Ok(options)
    }
}

#[derive(Debug, Default)]
pub struct Stats {
    pub files: usize,
    pub directories: usize,
    pub original_bytes: u64,
    pub archive_bytes: u64,
    pub unarchivable_paths: usize,
}

#[derive(Debug, Default, Serialize)]
pub struct PackProfile {
    pub total_seconds: f64,
    pub scan_seconds: f64,
    pub final_flush_seconds: f64,
    pub totals: ProfileTotals,
    pub files: Vec<FileProfile>,
}

#[derive(Debug, Default, Serialize)]
pub struct ProfileTotals {
    pub read_seconds: f64,
    pub hash_seconds: f64,
    pub compress_seconds: f64,
    pub ordered_wait_seconds: f64,
    pub queue_send_seconds: f64,
    pub writer_wait_seconds: f64,
    pub archive_write_seconds: f64,
    pub backpatch_seconds: f64,
}

#[derive(Debug, Default, Serialize)]
pub struct FileProfile {
    pub path: String,
    pub stream: StreamProfile,
    pub writer_wait_seconds: f64,
    pub archive_write_seconds: f64,
    pub backpatch_seconds: f64,
}

impl ProfileTotals {
    fn add(&mut self, file: &FileProfile) {
        self.read_seconds += file.stream.read_seconds;
        self.hash_seconds += file.stream.hash_seconds;
        self.compress_seconds += file.stream.compress_seconds;
        self.ordered_wait_seconds += file.stream.ordered_wait_seconds;
        self.queue_send_seconds += file.stream.emit_seconds;
        self.writer_wait_seconds += file.writer_wait_seconds;
        self.archive_write_seconds += file.archive_write_seconds;
        self.backpatch_seconds += file.backpatch_seconds;
    }
}

fn profile_timer(enabled: bool) -> Option<Instant> {
    enabled.then(Instant::now)
}

fn profile_seconds(start: Option<Instant>) -> f64 {
    start.map_or(0.0, |s| s.elapsed().as_secs_f64())
}

/// Progress for the current operation. Callbacks may run on multiple workers.
#[derive(Debug, Clone, Copy)]
pub enum ProgressEvent<'a> {
    Scanning,
    Started { files: usize, bytes: u64 },
    BytesProcessed(u64),
    FileCompleted { path: &'a str, bytes: u64 },
}

fn total_source_bytes(files: &[SourceFile]) -> io::Result<u64> {
    files.iter().try_fold(0u64, |total, file| {
        total
            .checked_add(file.size)
            .ok_or_else(|| invalid("source size overflow"))
    })
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn validate_path(path: &str) -> io::Result<()> {
    if path.is_empty()
        || path.len() > MAX_PATH
        || path.split('/').any(|part| {
            part.is_empty() || part == "." || part == ".." || part.contains(['\\', ':', '\0'])
        })
    {
        return Err(invalid("invalid archive path"));
    }
    Ok(())
}

#[cfg(unix)]
fn mode(metadata: &fs::Metadata, _directory: bool) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o777
}
#[cfg(not(unix))]
fn mode(_metadata: &fs::Metadata, directory: bool) -> u32 {
    if directory {
        0o755
    } else {
        0o644
    }
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777))
}
#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

struct SourceFile {
    path: PathBuf,
    name: String,
    size: u64,
    mode: u32,
}

/// A directory to include as a top-level entry in a multi-input archive.
#[derive(Clone, Debug)]
pub struct InputDirectory {
    pub path: PathBuf,
    /// Optional archive name. Defaults to the directory's basename.
    pub archive_name: Option<String>,
}

impl InputDirectory {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            archive_name: None,
        }
    }
}

struct InputSet<'a> {
    directories: &'a [InputDirectory],
    include_roots: bool,
}

#[derive(Debug)]
struct Directory {
    name: String,
    mode: u32,
}

fn scan(
    root: &Path,
    current: &Path,
    dirs: &mut Vec<Directory>,
    files: &mut Vec<SourceFile>,
    excluded_names: &[String],
    skip_symlinks: bool,
    measure_only: bool,
) -> io::Result<()> {
    let mut children = fs::read_dir(current)?.collect::<io::Result<Vec<_>>>()?;
    children.sort_by_key(|entry| entry.file_name());
    for child in children {
        if child
            .file_name()
            .to_str()
            .is_some_and(|name| excluded_names.iter().any(|excluded| excluded == name))
        {
            continue;
        }
        let path = child.path();
        let metadata = fs::symlink_metadata(&path)?;
        if skip_symlinks && metadata.file_type().is_symlink() {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|_| invalid("invalid source path"))?;
        let name = relative
            .iter()
            .map(|part| {
                part.to_str()
                    .ok_or_else(|| invalid("source names must be UTF-8"))
            })
            .collect::<io::Result<Vec<_>>>()?
            .join("/");
        if !measure_only {
            validate_path(&name)?;
        }
        if metadata.file_type().is_symlink() {
            return Err(invalid(format!(
                "symbolic links are unsupported: {}",
                path.display()
            )));
        } else if metadata.is_dir() {
            dirs.push(Directory {
                name,
                mode: mode(&metadata, true),
            });
            scan(
                root,
                &path,
                dirs,
                files,
                excluded_names,
                skip_symlinks,
                measure_only,
            )?;
        } else if metadata.is_file() {
            files.push(SourceFile {
                path,
                name,
                size: metadata.len(),
                mode: mode(&metadata, false),
            });
        } else {
            return Err(invalid(format!(
                "unsupported file type: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn scan_inputs(
    inputs: &[InputDirectory],
    include_roots: bool,
    archive: Option<&Path>,
    excluded_names: &[String],
    skip_symlinks: bool,
    measure_only: bool,
) -> io::Result<(Vec<Directory>, Vec<SourceFile>)> {
    if inputs.is_empty() || (!include_roots && inputs.len() != 1) {
        return Err(invalid("at least one input directory is required"));
    }
    let archive_parent = archive
        .map(|path| {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            fs::canonicalize(parent)
        })
        .transpose()?;
    let mut roots = Vec::new();
    let mut names = HashSet::new();
    for input in inputs {
        let metadata = fs::symlink_metadata(&input.path)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(invalid(format!(
                "input must be a directory, not a symbolic link: {}",
                input.path.display()
            )));
        }
        let root = fs::canonicalize(&input.path)?;
        if archive_parent
            .as_ref()
            .is_some_and(|parent| parent.starts_with(&root))
        {
            return Err(invalid("archive must be outside every input directory"));
        }
        let name = if include_roots {
            let name = input
                .archive_name
                .clone()
                .or_else(|| {
                    root.file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_owned)
                })
                .ok_or_else(|| invalid("input needs an archive name"))?;
            validate_path(&name)?;
            if name.contains('/') {
                return Err(invalid(
                    "input archive name must be a single path component",
                ));
            }
            if !names.insert(name.clone()) {
                return Err(invalid(format!(
                    "duplicate input name {name:?}; use --input-as NAME=DIR to give it a unique name"
                )));
            }
            Some(name)
        } else {
            None
        };
        roots.push((root, name, mode(&metadata, true)));
    }
    let (mut dirs, mut files) = (Vec::new(), Vec::new());
    for (root, name, root_mode) in roots {
        let first_dir = dirs.len();
        let first_file = files.len();
        if let Some(name) = &name {
            dirs.push(Directory {
                name: name.clone(),
                mode: root_mode,
            });
        }
        scan(
            &root,
            &root,
            &mut dirs,
            &mut files,
            excluded_names,
            skip_symlinks,
            measure_only,
        )?;
        if let Some(name) = name {
            for dir in &mut dirs[first_dir + 1..] {
                dir.name = format!("{name}/{}", dir.name);
                if !measure_only {
                    validate_path(&dir.name)?;
                }
            }
            for file in &mut files[first_file..] {
                file.name = format!("{name}/{}", file.name);
                if !measure_only {
                    validate_path(&file.name)?;
                }
            }
        }
    }
    Ok((dirs, files))
}

fn write_name(output: &mut impl Write, tag: u8, name: &str, mode: u32) -> io::Result<()> {
    output.write_all(&[tag])?;
    output.write_all(&(name.len() as u32).to_le_bytes())?;
    output.write_all(name.as_bytes())?;
    output.write_all(&mode.to_le_bytes())
}

fn read_u32(input: &mut impl Read) -> io::Result<u32> {
    let mut b = [0; 4];
    input.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}
fn read_u64(input: &mut impl Read) -> io::Result<u64> {
    let mut b = [0; 8];
    input.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}
fn read_name(input: &mut impl Read) -> io::Result<(String, u32)> {
    let len = read_u32(input)? as usize;
    if len == 0 || len > MAX_PATH {
        return Err(invalid("invalid archive path length"));
    }
    let mut bytes = vec![0; len];
    input.read_exact(&mut bytes)?;
    let name = String::from_utf8(bytes).map_err(|_| invalid("archive path is not UTF-8"))?;
    validate_path(&name)?;
    let mode = read_u32(input)?;
    if mode & !0o777 != 0 {
        return Err(invalid("invalid archive permissions"));
    }
    Ok((name, mode))
}

// At most two jobs per worker are outstanding, including completed results
// waiting for an earlier file.
fn ordered_parallel<T, F, C>(
    count: usize,
    workers: usize,
    work: F,
    mut consume: C,
) -> io::Result<()>
where
    T: Send,
    F: Fn(usize) -> io::Result<T> + Sync,
    C: FnMut(usize, T) -> io::Result<()>,
{
    if count == 0 {
        return Ok(());
    }
    let workers = workers.min(count);
    let (job_tx, job_rx) = mpsc::channel::<usize>();
    let job_rx = Mutex::new(job_rx);
    let (result_tx, result_rx) = mpsc::channel::<(usize, io::Result<T>)>();
    std::thread::scope(|scope| -> io::Result<()> {
        for i in 0..workers {
            let jobs = &job_rx;
            let results = result_tx.clone();
            let work = &work;
            std::thread::Builder::new()
                .name(format!("file-worker-{i}"))
                .spawn_scoped(scope, move || loop {
                    let job = jobs.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok(index) = job else { break };
                    let result =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(index)))
                            .unwrap_or_else(|_| Err(io::Error::other("file worker panicked")));
                    if results.send((index, result)).is_err() {
                        break;
                    }
                })?;
        }
        drop(result_tx);
        let window = (workers * 2).min(count);
        let result = (|| -> io::Result<()> {
            for index in 0..window {
                job_tx
                    .send(index)
                    .map_err(|_| io::Error::other("file workers stopped"))?;
            }
            let mut dispatched = window;
            let mut next = 0;
            let mut ready = BTreeMap::new();
            while next < count {
                let (index, result) = result_rx
                    .recv()
                    .map_err(|_| io::Error::other("file workers stopped"))?;
                ready.insert(index, result?);
                while let Some(value) = ready.remove(&next) {
                    consume(next, value)?;
                    next += 1;
                    if dispatched < count {
                        job_tx
                            .send(dispatched)
                            .map_err(|_| io::Error::other("file workers stopped"))?;
                        dispatched += 1;
                    }
                }
            }
            Ok(())
        })();
        drop(job_tx);
        drop(result_rx);
        result
    })
}

// Each file has one queued encoded block at most. The codec enforces the
// maximum encoded size using its validated block size. A producer may also
// hold the next block while waiting for the writer.
const STREAM_QUEUE: usize = 1;

enum StreamMessage {
    Part(EncodedPart),
    Finished(io::Result<(u64, StreamProfile)>),
}

fn write_files_streaming(
    output: &mut (impl Write + Seek),
    files: &[SourceFile],
    config: Config,
    progress: &(dyn Fn(ProgressEvent<'_>) + Sync),
    mut profile: Option<&mut PackProfile>,
) -> io::Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let profiling = profile.is_some();
    let workers = config.file_workers.min(files.len());
    let (job_tx, job_rx) = mpsc::channel::<(usize, mpsc::SyncSender<StreamMessage>)>();
    let job_rx = Mutex::new(job_rx);
    std::thread::scope(|scope| -> io::Result<()> {
        let job_tx = job_tx;
        for worker in 0..workers {
            let jobs = &job_rx;
            std::thread::Builder::new()
                .name(format!("pack-worker-{worker}"))
                .spawn_scoped(scope, move || loop {
                    let job = jobs.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((index, sender)) = job else { break };
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let file = &files[index];
                        if !fs::symlink_metadata(&file.path)?.file_type().is_file() {
                            return Err(invalid(format!(
                                "source changed: {}",
                                file.path.display()
                            )));
                        }
                        let (stats, timings) = compress_stream_with_parts(
                            BufReader::new(File::open(&file.path)?),
                            config.file_options(file.size)?,
                            profiling,
                            |part| {
                                sender.send(StreamMessage::Part(part)).map_err(|_| {
                                    io::Error::new(
                                        io::ErrorKind::BrokenPipe,
                                        "archive writer stopped",
                                    )
                                })
                            },
                            |bytes| progress(ProgressEvent::BytesProcessed(bytes)),
                        )?;
                        if stats.original_bytes != file.size {
                            return Err(invalid(format!(
                                "source size changed: {}",
                                file.path.display()
                            )));
                        }
                        Ok((stats.compressed_bytes, timings))
                    }))
                    .unwrap_or_else(|_| Err(io::Error::other("file worker panicked")));
                    if sender.send(StreamMessage::Finished(result)).is_err() {
                        break;
                    }
                })?;
        }
        let mut pending = VecDeque::new();
        let result = (|| -> io::Result<()> {
            let mut next = 0;
            let dispatch = |index: usize, pending: &mut VecDeque<_>| -> io::Result<()> {
                let (sender, receiver) = mpsc::sync_channel(STREAM_QUEUE);
                job_tx
                    .send((index, sender))
                    .map_err(|_| io::Error::other("file workers stopped"))?;
                pending.push_back((index, receiver));
                Ok(())
            };
            while next < workers {
                dispatch(next, &mut pending)?;
                next += 1;
            }
            while let Some((index, receiver)) = pending.pop_front() {
                let file = &files[index];
                let mut file_profile = profiling.then(|| FileProfile {
                    path: file.name.clone(),
                    ..FileProfile::default()
                });
                let start = profile_timer(profiling);
                write_name(output, 2, &file.name, file.mode)?;
                output.write_all(&file.size.to_le_bytes())?;
                let length_offset = output.stream_position()?;
                output.write_all(&0u64.to_le_bytes())?;
                if let Some(p) = &mut file_profile {
                    p.archive_write_seconds += profile_seconds(start);
                }
                let mut written = 0u64;
                let (compressed, stream) = loop {
                    let start = profile_timer(profiling);
                    let message = receiver
                        .recv()
                        .map_err(|_| io::Error::other("file worker stopped"))?;
                    if let Some(p) = &mut file_profile {
                        p.writer_wait_seconds += profile_seconds(start);
                    }
                    match message {
                        StreamMessage::Part(part) => {
                            written = written
                                .checked_add(part.serialized_len())
                                .ok_or_else(|| invalid("compressed size overflow"))?;
                            let start = profile_timer(profiling);
                            part.write_to(output)?;
                            if let Some(p) = &mut file_profile {
                                p.archive_write_seconds += profile_seconds(start);
                            }
                        }
                        StreamMessage::Finished(result) => break result?,
                    }
                };
                if written != compressed {
                    return Err(invalid("compressed stream length mismatch"));
                }
                let start = profile_timer(profiling);
                let end = output.stream_position()?;
                output.seek(SeekFrom::Start(length_offset))?;
                output.write_all(&compressed.to_le_bytes())?;
                output.seek(SeekFrom::Start(end))?;
                if let Some(mut p) = file_profile {
                    p.backpatch_seconds = profile_seconds(start);
                    p.stream = stream;
                    if let Some(report) = profile.as_deref_mut() {
                        report.totals.add(&p);
                        report.files.push(p);
                    }
                }
                progress(ProgressEvent::FileCompleted {
                    path: &file.name,
                    bytes: file.size,
                });
                if next < files.len() {
                    dispatch(next, &mut pending)?;
                    next += 1;
                }
            }
            Ok(())
        })();
        // Dropping receivers wakes blocked producers on any write or seek error.
        drop(pending);
        drop(job_tx);
        result
    })
}

pub fn pack(source: &Path, archive: &Path, config: Config) -> io::Result<Stats> {
    pack_excluding(source, archive, config, &[])
}

/// Exclude matching file or directory basenames at any depth.
pub fn pack_excluding(
    source: &Path,
    archive: &Path,
    config: Config,
    excluded_names: &[String],
) -> io::Result<Stats> {
    pack_with_options(source, archive, config, excluded_names, false)
}

/// Pack with optional omission of symbolic links.
pub fn pack_with_options(
    source: &Path,
    archive: &Path,
    config: Config,
    excluded_names: &[String],
    skip_symlinks: bool,
) -> io::Result<Stats> {
    pack_with_options_and_progress(
        source,
        archive,
        config,
        excluded_names,
        skip_symlinks,
        &|_| {},
    )
}

/// Pack with progress notifications in addition to the usual options.
pub fn pack_with_options_and_progress(
    source: &Path,
    archive: &Path,
    config: Config,
    excluded_names: &[String],
    skip_symlinks: bool,
    progress: &(dyn Fn(ProgressEvent<'_>) + Sync),
) -> io::Result<Stats> {
    pack_internal(
        InputSet {
            directories: &[InputDirectory::new(source)],
            include_roots: false,
        },
        archive,
        config,
        excluded_names,
        skip_symlinks,
        progress,
        None,
    )
}

/// Pack and collect elapsed stage timings, including per-file timings.
pub fn pack_with_options_and_profile(
    source: &Path,
    archive: &Path,
    config: Config,
    excluded_names: &[String],
    skip_symlinks: bool,
    progress: &(dyn Fn(ProgressEvent<'_>) + Sync),
) -> io::Result<(Stats, PackProfile)> {
    pack_inputs_profiled(
        &[InputDirectory::new(source)],
        false,
        archive,
        config,
        excluded_names,
        skip_symlinks,
        progress,
    )
}

/// Pack input directories as named top-level entries in one archive.
pub fn pack_inputs_with_progress(
    inputs: &[InputDirectory],
    archive: &Path,
    config: Config,
    excluded_names: &[String],
    skip_symlinks: bool,
    progress: &(dyn Fn(ProgressEvent<'_>) + Sync),
) -> io::Result<Stats> {
    pack_internal(
        InputSet {
            directories: inputs,
            include_roots: true,
        },
        archive,
        config,
        excluded_names,
        skip_symlinks,
        progress,
        None,
    )
}

/// Pack named input directories and collect stage timings.
pub fn pack_inputs_with_profile(
    inputs: &[InputDirectory],
    archive: &Path,
    config: Config,
    excluded_names: &[String],
    skip_symlinks: bool,
    progress: &(dyn Fn(ProgressEvent<'_>) + Sync),
) -> io::Result<(Stats, PackProfile)> {
    pack_inputs_profiled(
        inputs,
        true,
        archive,
        config,
        excluded_names,
        skip_symlinks,
        progress,
    )
}

fn pack_inputs_profiled(
    inputs: &[InputDirectory],
    include_roots: bool,
    archive: &Path,
    config: Config,
    excluded_names: &[String],
    skip_symlinks: bool,
    progress: &(dyn Fn(ProgressEvent<'_>) + Sync),
) -> io::Result<(Stats, PackProfile)> {
    let start = Instant::now();
    let mut profile = PackProfile::default();
    let stats = pack_internal(
        InputSet {
            directories: inputs,
            include_roots,
        },
        archive,
        config,
        excluded_names,
        skip_symlinks,
        progress,
        Some(&mut profile),
    )?;
    profile.total_seconds = start.elapsed().as_secs_f64();
    Ok((stats, profile))
}

fn pack_internal(
    inputs: InputSet<'_>,
    archive: &Path,
    config: Config,
    excluded_names: &[String],
    skip_symlinks: bool,
    progress: &(dyn Fn(ProgressEvent<'_>) + Sync),
    mut profile: Option<&mut PackProfile>,
) -> io::Result<Stats> {
    config.validate()?;
    progress(ProgressEvent::Scanning);
    let scan_start = profile_timer(profile.is_some());
    for name in excluded_names {
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', ':', '\0']) {
            return Err(invalid("exclusions must be simple file or directory names"));
        }
    }
    let (dirs, files) = scan_inputs(
        inputs.directories,
        inputs.include_roots,
        Some(archive),
        excluded_names,
        skip_symlinks,
        false,
    )?;
    if let Some(p) = profile.as_deref_mut() {
        p.scan_seconds = profile_seconds(scan_start);
    }
    let original_bytes = total_source_bytes(&files)?;
    progress(ProgressEvent::Started {
        files: files.len(),
        bytes: original_bytes,
    });
    let output = File::options().write(true).create_new(true).open(archive)?;
    let mut output = BufWriter::new(output);
    output.write_all(MAGIC)?;
    for dir in &dirs {
        write_name(&mut output, 1, &dir.name, dir.mode)?;
    }
    write_files_streaming(
        &mut output,
        &files,
        config,
        progress,
        profile.as_deref_mut(),
    )?;
    output.write_all(&[0])?;
    let flush_start = profile_timer(profile.is_some());
    output.flush()?;
    if let Some(p) = profile {
        p.final_flush_seconds = profile_seconds(flush_start);
    }
    Ok(Stats {
        files: files.len(),
        directories: dirs.len(),
        original_bytes,
        archive_bytes: output.get_ref().metadata()?.len(),
        unarchivable_paths: 0,
    })
}

/// Run the same per-file compressor without creating an archive or spool files.
/// The byte count includes the ACDIR headers that packing would write.
pub fn measure(source: &Path, config: Config, skip_symlinks: bool) -> io::Result<Stats> {
    measure_with_progress(source, config, skip_symlinks, &|_| {})
}

/// Measure with progress notifications.
pub fn measure_with_progress(
    source: &Path,
    config: Config,
    skip_symlinks: bool,
    progress: &(dyn Fn(ProgressEvent<'_>) + Sync),
) -> io::Result<Stats> {
    measure_inputs_internal(
        &[InputDirectory::new(source)],
        false,
        config,
        skip_symlinks,
        progress,
    )
}

/// Measure a multi-input archive with named top-level directories.
pub fn measure_inputs_with_progress(
    inputs: &[InputDirectory],
    config: Config,
    skip_symlinks: bool,
    progress: &(dyn Fn(ProgressEvent<'_>) + Sync),
) -> io::Result<Stats> {
    measure_inputs_internal(inputs, true, config, skip_symlinks, progress)
}

fn measure_inputs_internal(
    inputs: &[InputDirectory],
    include_roots: bool,
    config: Config,
    skip_symlinks: bool,
    progress: &(dyn Fn(ProgressEvent<'_>) + Sync),
) -> io::Result<Stats> {
    config.validate()?;
    progress(ProgressEvent::Scanning);
    let (dirs, files) = scan_inputs(inputs, include_roots, None, &[], skip_symlinks, true)?;
    progress(ProgressEvent::Started {
        files: files.len(),
        bytes: total_source_bytes(&files)?,
    });
    let unarchivable_paths = dirs
        .iter()
        .filter(|d| validate_path(&d.name).is_err())
        .count()
        + files
            .iter()
            .filter(|f| validate_path(&f.name).is_err())
            .count();
    let mut archive_bytes = 9u64; // magic and end marker
    let mut original_bytes = 0u64;
    for dir in &dirs {
        archive_bytes = archive_bytes
            .checked_add(9 + dir.name.len() as u64)
            .ok_or_else(|| invalid("archive size overflow"))?;
    }
    ordered_parallel(
        files.len(),
        config.file_workers,
        |index| {
            let file = &files[index];
            if !fs::symlink_metadata(&file.path)?.file_type().is_file() {
                return Err(invalid(format!("source changed: {}", file.path.display())));
            }
            let stats = compress_stream_with_progress(
                BufReader::new(File::open(&file.path)?),
                BufWriter::new(io::sink()),
                config.file_options(file.size)?,
                |bytes| progress(ProgressEvent::BytesProcessed(bytes)),
            )?;
            if stats.original_bytes != file.size {
                return Err(invalid(format!(
                    "source size changed: {}",
                    file.path.display()
                )));
            }
            Ok(stats.compressed_bytes)
        },
        |index, compressed| {
            let file = &files[index];
            archive_bytes = archive_bytes
                .checked_add(25 + file.name.len() as u64)
                .and_then(|n| n.checked_add(compressed))
                .ok_or_else(|| invalid("archive size overflow"))?;
            original_bytes = original_bytes
                .checked_add(file.size)
                .ok_or_else(|| invalid("source size overflow"))?;
            progress(ProgressEvent::FileCompleted {
                path: &file.name,
                bytes: file.size,
            });
            Ok(())
        },
    )?;
    Ok(Stats {
        files: files.len(),
        directories: dirs.len(),
        original_bytes,
        archive_bytes,
        unarchivable_paths,
    })
}

struct ArchivedFile {
    name: String,
    mode: u32,
    size: u64,
    offset: u64,
    compressed: u64,
}

pub fn unpack(archive: &Path, destination: &Path, config: Config) -> io::Result<Stats> {
    unpack_with_progress(archive, destination, config, &|_| {})
}

/// Extract with progress notifications.
pub fn unpack_with_progress(
    archive: &Path,
    destination: &Path,
    config: Config,
    progress: &(dyn Fn(ProgressEvent<'_>) + Sync),
) -> io::Result<Stats> {
    config.validate()?;
    progress(ProgressEvent::Scanning);
    let mut input = File::open(archive)?;
    let archive_bytes = input.metadata()?.len();
    let mut magic = [0; 8];
    input.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid("not an ACDIR001 archive"));
    }
    let mut dirs = Vec::<Directory>::new();
    let mut files = Vec::<ArchivedFile>::new();
    let mut names = HashSet::new();
    let mut directories = HashSet::new();
    let mut original_bytes = 0u64;
    loop {
        let mut tag = [0];
        input.read_exact(&mut tag)?;
        if tag[0] == 0 {
            if input.stream_position()? != archive_bytes {
                return Err(invalid("trailing data after archive"));
            }
            break;
        }
        if tag[0] != 1 && tag[0] != 2 {
            return Err(invalid("unknown archive entry"));
        }
        let (name, mode) = read_name(&mut input)?;
        if !names.insert(name.clone()) {
            return Err(invalid("duplicate archive path"));
        }
        if let Some((parent, _)) = name.rsplit_once('/') {
            if !directories.contains(parent) {
                return Err(invalid("archive parent directory is missing"));
            }
        }
        if tag[0] == 1 {
            directories.insert(name.clone());
            dirs.push(Directory { name, mode });
        } else {
            let size = read_u64(&mut input)?;
            let compressed = read_u64(&mut input)?;
            let offset = input.stream_position()?;
            let end = offset
                .checked_add(compressed)
                .ok_or_else(|| invalid("entry length overflow"))?;
            if end > archive_bytes {
                return Err(invalid("truncated archive entry"));
            }
            input.seek(SeekFrom::Start(end))?;
            original_bytes = original_bytes
                .checked_add(size)
                .ok_or_else(|| invalid("archive size overflow"))?;
            files.push(ArchivedFile {
                name,
                mode,
                size,
                offset,
                compressed,
            });
        }
    }
    progress(ProgressEvent::Started {
        files: files.len(),
        bytes: original_bytes,
    });
    // Never overwrite an existing directory or file.
    fs::create_dir(destination)?;
    for dir in &dirs {
        fs::create_dir(destination.join(&dir.name))?;
    }
    ordered_parallel(
        files.len(),
        config.file_workers,
        |index| {
            let file = &files[index];
            let mut source = File::open(archive)?;
            source.seek(SeekFrom::Start(file.offset))?;
            let mut limited = source.take(file.compressed);
            let path = destination.join(&file.name);
            let dest = File::options().write(true).create_new(true).open(&path)?;
            let stats = decompress_stream_with_progress(
                BufReader::new(&mut limited),
                BufWriter::new(dest),
                config.block_workers,
                |bytes| progress(ProgressEvent::BytesProcessed(bytes)),
            )?;
            if stats.original_bytes != file.size || limited.limit() != 0 {
                return Err(invalid(format!("entry length mismatch: {}", file.name)));
            }
            set_mode(&path, file.mode)?;
            Ok(())
        },
        |index, ()| {
            let file = &files[index];
            progress(ProgressEvent::FileCompleted {
                path: &file.name,
                bytes: file.size,
            });
            Ok(())
        },
    )?;
    for dir in dirs.iter().rev() {
        set_mode(&destination.join(&dir.name), dir.mode)?;
    }
    Ok(Stats {
        files: files.len(),
        directories: dirs.len(),
        original_bytes,
        archive_bytes,
        unarchivable_paths: 0,
    })
}

pub fn mib(value: usize) -> io::Result<usize> {
    value
        .checked_mul(MIB)
        .ok_or_else(|| invalid("block size overflow"))
}
