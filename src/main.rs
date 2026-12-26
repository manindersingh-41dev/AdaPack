mod progress;

use adapack::{
    measure_inputs_with_progress, measure_with_progress, mib, pack_inputs_with_profile,
    pack_inputs_with_progress, pack_with_options_and_profile, pack_with_options_and_progress,
    unpack_with_progress, Config, InputDirectory,
};
use adaptive_compression::Method;
use progress::{Display, Mode};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn usage() -> &'static str {
    "Adapack — create and extract .apak archives

Usage:
  adapack pack SOURCE_DIRECTORY NEW_ARCHIVE [--store | --level fast|balanced|smallest]
  adapack pack NEW_ARCHIVE --input DIR --input DIR [options]
  adapack unpack ARCHIVE NEW_DIRECTORY
  adapack measure SOURCE_DIRECTORY [--store | --level fast|balanced|smallest]
  adapack measure --input DIR --input DIR [options]

Balanced compression is the default. If NEW_ARCHIVE has no extension, .apak
is appended. Archives and destination directories must be new.

Additional options:
  --input DIR                       Add a top-level input directory; repeatable
  --input-as NAME=DIR               Add a directory with a custom archive name
  -v, --verbose                     Show each completed file and progress
      --progress                    Show progress even when output is redirected
  -q, --quiet                       Suppress progress and the final summary
      --profile                     Include stage and per-file timings when packing
  --file-workers N                  Concurrent files (default 4)
  --block-workers N                 Workers per file (default 2)
  --method zstd|zlib|bzip2|store      Codec for pack or measure (default zstd)
  --block-size-mib N                Block size for pack or measure
  --exclude NAME                    Skip a basename when packing; repeatable
  --skip-symlinks                   Skip symbolic links when packing or measuring"
}

fn archive_path(path: &Path) -> PathBuf {
    if path.extension().is_none() {
        let mut name = path.as_os_str().to_os_string();
        name.push(".apak");
        PathBuf::from(name)
    } else {
        path.to_owned()
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().collect();
    if args.len() == 2 && (args[1] == "--help" || args[1] == "-h") {
        println!("{}", usage());
        return Ok(());
    }
    if args.len() < 3 {
        return Err(usage().into());
    }
    let command = args[1].to_str().ok_or("invalid command")?;
    if command != "pack" && command != "unpack" && command != "measure" {
        return Err(usage().into());
    }
    if args.len() == 3 && args[2] == "--help" {
        println!("{}", usage());
        return Ok(());
    }
    let is_option = |arg: &std::ffi::OsStr| arg.to_string_lossy().starts_with('-');
    let empty = Path::new("");
    let (source, destination, mut inputs, mut i, mut named_inputs) = match command {
        "pack" if args.get(3).is_some_and(|arg| !is_option(arg)) => (
            Path::new(&args[2]),
            Path::new(&args[3]),
            vec![InputDirectory::new(Path::new(&args[2]))],
            4,
            false,
        ),
        "pack" if args.get(3).is_some_and(|arg| is_option(arg)) => {
            (empty, Path::new(&args[2]), Vec::new(), 3, true)
        }
        "measure" if is_option(&args[2]) => (empty, empty, Vec::new(), 2, true),
        "measure" => (
            Path::new(&args[2]),
            empty,
            vec![InputDirectory::new(Path::new(&args[2]))],
            3,
            false,
        ),
        "unpack" if args.len() >= 4 => (
            Path::new(&args[2]),
            Path::new(&args[3]),
            Vec::new(),
            4,
            false,
        ),
        _ => return Err(usage().into()),
    };

    let mut config = Config::default();
    let mut excluded_names = Vec::new();
    let mut skip_symlinks = false;
    let mut store_requested = false;
    let mut level_requested = false;
    let mut method_requested = false;
    let mut verbose = false;
    let mut force_progress = false;
    let mut quiet = false;
    let mut profiling = false;
    while i < args.len() {
        let flag = args[i].to_str().ok_or("invalid option")?;
        match flag {
            "--verbose" | "-v" => {
                verbose = true;
                i += 1;
                continue;
            }
            "--progress" => {
                force_progress = true;
                i += 1;
                continue;
            }
            "--quiet" | "-q" => {
                quiet = true;
                i += 1;
                continue;
            }
            "--profile" if command == "pack" => {
                profiling = true;
                i += 1;
                continue;
            }
            _ => {}
        }
        if flag == "--skip-symlinks" && command != "unpack" {
            skip_symlinks = true;
            i += 1;
            continue;
        }
        if flag == "--store" && command != "unpack" {
            store_requested = true;
            i += 1;
            continue;
        }
        if (flag == "--input" || flag == "--input-as") && command != "unpack" {
            let value = args
                .get(i + 1)
                .filter(|value| !is_option(value))
                .ok_or("missing input directory")?;
            let input = if flag == "--input" {
                InputDirectory::new(Path::new(value))
            } else {
                let value = value.to_str().ok_or("named input must be UTF-8")?;
                let (name, path) = value
                    .split_once('=')
                    .filter(|(name, path)| !name.is_empty() && !path.is_empty())
                    .ok_or("--input-as requires NAME=DIR")?;
                InputDirectory {
                    path: PathBuf::from(path),
                    archive_name: Some(name.to_owned()),
                }
            };
            inputs.push(input);
            named_inputs = true;
            i += 2;
            continue;
        }
        let value = args
            .get(i + 1)
            .and_then(|s| s.to_str())
            .ok_or("missing option value")?;
        match flag {
            "--file-workers" => config.file_workers = value.parse()?,
            "--block-workers" => config.block_workers = value.parse()?,
            "--method" if command != "unpack" => {
                config.method = value.parse()?;
                method_requested = true;
            }
            "--level" if command != "unpack" => {
                config.level = value.parse()?;
                level_requested = true;
            }
            "--exclude" if command == "pack" => excluded_names.push(value.to_owned()),
            "--block-size-mib" if command != "unpack" => {
                config.block_size = Some(mib(value.parse()?)?)
            }
            _ => return Err(format!("unknown option {flag}\n{}", usage()).into()),
        }
        i += 2;
    }
    if quiet && (verbose || force_progress) {
        return Err("--quiet cannot be combined with --verbose or --progress".into());
    }
    if named_inputs && inputs.is_empty() {
        return Err("at least one --input or --input-as directory is required".into());
    }
    if quiet && profiling {
        return Err("--quiet cannot be combined with --profile".into());
    }
    if store_requested && method_requested {
        return Err("--store and --method cannot be used together".into());
    }
    if level_requested && (store_requested || config.method == Method::Store) {
        return Err("--level cannot be used with storage without compression".into());
    }
    if store_requested {
        config.method = Method::Store;
    }

    let start = Instant::now();
    let mode = if quiet {
        Mode::Quiet
    } else if verbose {
        Mode::Verbose
    } else if force_progress {
        Mode::Progress
    } else {
        Mode::Auto
    };
    let display = Display::new(mode);
    let report = |event: adapack::ProgressEvent<'_>| display.event(event);
    let mut profile = None;
    let result = match command {
        "pack" if named_inputs && profiling => pack_inputs_with_profile(
            &inputs,
            &archive_path(destination),
            config,
            &excluded_names,
            skip_symlinks,
            &report,
        )
        .map(|(stats, timings)| {
            profile = Some(timings);
            stats
        }),
        "pack" if named_inputs => pack_inputs_with_progress(
            &inputs,
            &archive_path(destination),
            config,
            &excluded_names,
            skip_symlinks,
            &report,
        ),
        "pack" if profiling => pack_with_options_and_profile(
            source,
            &archive_path(destination),
            config,
            &excluded_names,
            skip_symlinks,
            &report,
        )
        .map(|(stats, timings)| {
            profile = Some(timings);
            stats
        }),
        "pack" => pack_with_options_and_progress(
            source,
            &archive_path(destination),
            config,
            &excluded_names,
            skip_symlinks,
            &report,
        ),
        "measure" if named_inputs => {
            measure_inputs_with_progress(&inputs, config, skip_symlinks, &report)
        }
        "measure" => measure_with_progress(source, config, skip_symlinks, &report),
        _ => unpack_with_progress(source, destination, config, &report),
    };
    display.finish(result.is_ok());
    let stats = result?;
    if quiet {
        return Ok(());
    }
    let mut summary = json!({
        "files": stats.files,
        "directories": stats.directories,
        "original_bytes": stats.original_bytes,
        "archive_bytes": stats.archive_bytes,
        "unarchivable_paths": stats.unarchivable_paths,
        "file_workers": config.file_workers,
        "block_workers": config.block_workers,
        "elapsed_seconds": start.elapsed().as_secs_f64()
    });
    if let Some(profile) = profile {
        summary["profile"] = serde_json::to_value(profile)?;
    }
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
