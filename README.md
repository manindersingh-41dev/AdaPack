# Adapack

Adapack packs a directory tree into one `.apak` archive and restores it
into a new directory. Files are processed concurrently, and large files can
also use parallel block compression. Each file contains an independently
checksummed ACP stream. Zstandard is the default codec.

## Build and test

Rust 1.85 or newer and Cargo are required.

### Install on Linux

From the project directory, run

```bash
./install.sh
```

The script builds the release executable and installs it to `~/.local/bin`.
It prints a PATH command if that directory is not already on your PATH.
To add it to your Bash or Zsh configuration automatically, run
`./install.sh --modify-path`. Use `./install.sh --prefix /path/to/prefix`
to install to a different `bin` directory. The installer requires Rust,
Cargo, Make, and a working system linker. Run `./install.sh --help` for options.

### Install on macOS

Install Rust 1.85 or newer and Apple’s command-line tools first. If the tools
are missing, run `xcode-select --install` and complete the installation.
Then, from the project directory, run

```bash
./install-macos.sh
```

The script builds a release executable for the current Mac and installs it to
`~/.local/bin`. Use `./install-macos.sh --modify-path` to add the directory
to your Zsh or Bash startup file, or `./install-macos.sh --prefix /path/to/prefix`
to install into a different prefix’s `bin` directory. Run
`./install-macos.sh --help` for options. The first build may need network access
to download dependencies.

### Install on Windows

Install Rust 1.85 or newer and Visual Studio C++ Build Tools with the Windows
SDK. From PowerShell in the project directory, run

```powershell
.\install-windows.ps1
adapack --help
```

The installer builds `adapack.exe` and installs it to
`%LOCALAPPDATA%\Adapack\bin`. It adds that directory to your user PATH and
the current PowerShell process's PATH. Other open terminals may need to be
restarted. Administrator access is not required for the default location.

Use `.\install-windows.ps1 -Prefix C:\Tools\Adapack` to choose a different
prefix, or `-NoPath` to leave PATH unchanged. Run
`.\install-windows.ps1 -Help` for options. The first build may need network
access to download dependencies.

### Build manually

```bash
make build
make test
```

The Makefile uses the project-local `.cargo-home` cache. A first build may
need network access to download dependencies. The release executable is
`target/release/adapack`.

## Pack and restore

```bash
target/release/adapack pack my-project my-project.apak
target/release/adapack unpack my-project.apak restored-project
```

To combine multiple folders into one archive, repeat `--input`.

```bash
target/release/adapack pack combined.apak \
  --input /path/to/photos --input /path/to/videos
target/release/adapack unpack combined.apak restored
```

Each input is restored under its folder name. If two inputs have the same
name, give them distinct archive names with `--input-as`.

```bash
target/release/adapack pack combined.apak \
  --input-as work=/home/me/work/data --input-as personal=/home/me/home/data
target/release/adapack measure --input /path/to/photos --input /path/to/videos
```

You can also add `--input` to the original form, such as
`adapack pack first combined.apak --input second`. When multiple inputs are
specified, the first folder is included under its own name too. The archive
must be outside every input directory.

Balanced compression is used by default. If the archive name has no
extension, Adapack adds `.apak` automatically. To store files without
compression, use `--store`. To choose a compression preset, use `--level`.

```bash
target/release/adapack pack my-project backup-stored --store
target/release/adapack pack my-project backup-fast.apak --level fast
target/release/adapack pack my-project backup-small.apak --level smallest
```

The presets are `fast`, `balanced` (default), and `smallest`. Higher
compression levels can take longer and do not guarantee a particular size reduction.
`--store` and `--level` cannot be combined.

### Stage profiling

```bash
target/release/adapack pack my-project backup.apak --profile > profile.json
```

`--profile` adds a `profile` object to the JSON summary. It includes totals
and per-file timings for reading, hashing, compression, ordered block waits,
queue sends, writer waits, archive writes and header backpatching. Scan and
final buffer flush times are recorded separately. Times are elapsed seconds
summed across workers, so totals can exceed wall time. Archive writes and
flushes can be buffered by the OS and do not include an explicit disk fsync.
Profiling adds timing overhead and cannot be combined with `--quiet`.

## Progress and logging

Adapack shows a compact progress indicator in a terminal. Use `--verbose`
or `-v` to also see each completed file. The indicator reports processed
original bytes and completed files for `pack`, `unpack` and `measure`.

```bash
target/release/adapack pack my-project backup.apak --verbose
target/release/adapack unpack backup.apak restored-project --progress
target/release/adapack measure my-project --quiet
```

`--progress` forces progress output when stderr is redirected. Progress and
file logs go to stderr, while the final JSON summary goes to stdout.
`--quiet` or `-q` suppresses progress and the summary. Errors still appear
on stderr. Quiet mode cannot be combined with `--verbose` or `--progress`.

The presets use Zstandard levels 1, 3 and 9 respectively. With `--method zlib`
or `--method bzip2`, they use levels 1, 6 and 9. Bzip2 levels also
affect its block size and memory use.

The archive must be outside the source directory. The archive and restored
directory must be new. Failed operations can leave partial output for
inspection.

Use `--exclude NAME` repeatedly with `pack` to omit matching basenames at
any depth. Nothing is excluded by default. Symbolic links are rejected unless
`--skip-symlinks` is supplied to `pack` or `measure`. Skipped links are not
restored.

```bash
target/release/adapack pack my-project my-project.apak \
  --exclude .venv --exclude target --skip-symlinks
```

## Options and behavior

The following options are available for advanced use.

- `--file-workers N` controls concurrent files. The default is 4.
- `--block-workers N` controls compression or restoration within each file.
  The default is 2. Both counts must be between 1 and 64.
- `--method zstd|zlib|bzip2|store` selects the codec for packing or measuring.
  Zstandard is the default. Use `--store` as the simpler way to disable
  compression. A level cannot be used with the store method.
- `--block-size-mib N` overrides automatic block sizing when packing or
  measuring. The shared codec validates block size and its worker budget.

Four file workers and two block workers can run up to eight compression jobs
at once, subject to file sizes and available resources. Workers transfer
ownership of encoded block buffers through a one-slot queue per file. The
maximum encoded block size is bounded by the configured block size and codec
container limits. Additional blocks may be in progress inside the codec.
The packer writes files in stable order
and backpatches each compressed length in the archive. Packing needs no
temporary spool files.

Adapack preserves relative paths, empty directories and Unix permission bits.
It does not preserve ownership, timestamps or hard-link relationships.
Symbolic links, special files and non-UTF-8 names are rejected. Paths are
validated during extraction, and each restored file is checked against its
ACP digest and original length. See [the archive format](docs/format.md).

## Measure without writing an archive

```bash
target/release/adapack measure my-project \
  --file-workers 4 --block-workers 2 --skip-symlinks
```

Measurement uses the same compression options as packing and reports the
projected archive size, including framing. It compresses to a sink and
excludes archive writes. The
`unarchivable_paths` count flags names that measurement can count but packing
would reject. A projected size for such a tree is hypothetical until the
names are changed.

## Benchmarks

```bash
python3 benchmarks/bench.py
python3 benchmarks/showcase_benchmark.py --folder /path/to/project \
  --repeats 3 --alternate-order
```

The synthetic benchmark generates temporary inputs and verifies restored
trees. The showcase compares Adapack with GNU tar and gzip on Linux and writes
reports under `benchmarks/results/` by default. Use `--help` for options.
The worker-matrix, resource and real-folder scripts have machine-specific
default source paths near the top of the scripts. Review those paths before
running large benchmarks. Existing benchmark outputs are preserved in
`benchmarks/results/`.

For complete archive creation timings with disk flushes and optional checksum
verification, build the verifier and run the full benchmark.

```bash
make build
CARGO_HOME="$PWD/.cargo-home" cargo build --release --locked --example verify_apak
python3 benchmarks/benchmark_archives.py --folder /path/to/folder --verify
```

This Linux benchmark retains `.apak`, `.tar.zst` and `.tar.gz` archives.
It requires substantial free disk space for the three outputs. Detailed metrics
and a Markdown summary are written beside the archives.

For a full ordered Adapack and tar+zstd round trip, including actual extraction
and source SHA-256 comparisons, run

```bash
python3 benchmarks/benchmark_roundtrip.py --folder /path/to/folder
python3 benchmarks/report_roundtrip.py /path/to/benchmark-results
```

The benchmark retains both archives and restored trees. It needs space for
roughly four copies of the input plus 10 GiB. Results include per-phase
resource samples and an Adapack packing profile. Packing is profiled during
the timed run.

## Project layout

- `src/` and `tests/` contain the multi-file application and its tests.
- `crates/acp-core/` contains the shared ACP block codec used by the archiver.
- `benchmarks/` contains multi-file benchmark scripts and saved results.
- `test_single_file/` contains the previous single-file CLI, web interface,
  research datasets, models, reports and environment. It is excluded from
  the main Cargo workspace and can be built independently with
  `make -C test_single_file build`.
# AdaPack
# AdaPack
