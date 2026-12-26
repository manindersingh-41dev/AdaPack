use adapack::{pack, pack_excluding, unpack, Config};
use adaptive_compression::Method;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        for attempt in 0..100 {
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!(
                ".archive-test-{}-{stamp}-{attempt}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("cannot create fixture: {e}"),
            }
        }
        panic!("cannot create a unique fixture");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn config() -> Config {
    Config {
        file_workers: 4,
        block_workers: 2,
        method: Method::Zstd,
        level: Default::default(),
        block_size: Some(64 * 1024),
    }
}

#[test]
fn restores_tree_and_protects_existing_outputs() {
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    let archive = fixture.0.join("archive.apak");
    let restored = fixture.0.join("restored");
    fs::create_dir_all(source.join("nested/empty")).unwrap();
    let data: Vec<u8> = (0..400_000).map(|i| (i % 251) as u8).collect();
    fs::write(source.join("nested/data.bin"), &data).unwrap();
    fs::write(source.join("readme.txt"), b"hello").unwrap();
    let packed = pack(&source, &archive, config()).unwrap();
    assert_eq!(packed.files, 2);
    assert_eq!(packed.directories, 2);
    let original_archive = fs::read(&archive).unwrap();
    assert!(pack(&source, &archive, config()).is_err());
    assert_eq!(fs::read(&archive).unwrap(), original_archive);
    assert!(pack(&source, &source.join("inside.apak"), config()).is_err());
    assert!(!source.join("inside.apak").exists());

    let unpacked = unpack(&archive, &restored, config()).unwrap();
    assert_eq!(unpacked.original_bytes, packed.original_bytes);
    assert_eq!(fs::read(restored.join("nested/data.bin")).unwrap(), data);
    assert!(restored.join("nested/empty").is_dir());
    assert!(unpack(&archive, &restored, config()).is_err());
    assert_eq!(fs::read(restored.join("readme.txt")).unwrap(), b"hello");

    let mut corrupt = original_archive;
    let last_payload_byte = corrupt.len() - 2;
    corrupt[last_payload_byte] ^= 1;
    let corrupt_path = fixture.0.join("corrupt.apak");
    fs::write(&corrupt_path, corrupt).unwrap();
    assert!(unpack(&corrupt_path, &fixture.0.join("bad"), config()).is_err());
}

#[test]
fn rejects_unsafe_archive_paths_before_creating_destination() {
    let fixture = Fixture::new();
    let archive = fixture.0.join("unsafe.apak");
    let mut file = fs::File::create(&archive).unwrap();
    file.write_all(b"ACDIR001").unwrap();
    file.write_all(&[1]).unwrap();
    file.write_all(&2u32.to_le_bytes()).unwrap();
    file.write_all(b"..").unwrap();
    file.write_all(&0o755u32.to_le_bytes()).unwrap();
    file.write_all(&[0]).unwrap();
    let destination = fixture.0.join("destination");
    assert!(unpack(&archive, &destination, config()).is_err());
    assert!(!destination.exists());
}

#[cfg(unix)]
#[test]
fn rejects_symbolic_links() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), b"data").unwrap();
    symlink("file", source.join("link")).unwrap();
    assert!(pack(&source, &fixture.0.join("archive"), config()).is_err());
    let archive = fixture.0.join("excluded.apak");
    let stats = pack_excluding(&source, &archive, config(), &["link".to_owned()]).unwrap();
    assert_eq!(stats.files, 1);
    assert!(pack_excluding(
        &source,
        &fixture.0.join("invalid.apak"),
        config(),
        &["../file".to_owned()]
    )
    .is_err());
}

#[test]
fn measured_size_matches_packed_archive() {
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    let archive = fixture.0.join("archive.apak");
    fs::create_dir_all(source.join("nested/empty")).unwrap();
    fs::write(source.join("nested/data.bin"), vec![42; 200_000]).unwrap();
    fs::write(source.join("empty.txt"), []).unwrap();

    let measured = adapack::measure(&source, config(), false).unwrap();
    let packed = pack(&source, &archive, config()).unwrap();
    assert_eq!(measured.files, packed.files);
    assert_eq!(measured.directories, packed.directories);
    assert_eq!(measured.original_bytes, packed.original_bytes);
    assert_eq!(measured.archive_bytes, packed.archive_bytes);
    assert_eq!(packed.archive_bytes, fs::metadata(archive).unwrap().len());
}

#[test]
fn presets_and_store_round_trip_and_measure() {
    use adapack::CompressionLevel;
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    let data: Vec<u8> = (0..200_000)
        .map(|i| ((i * 17 + i / 31) % 251) as u8)
        .collect();
    fs::write(source.join("data"), &data).unwrap();
    for method in [Method::Zstd, Method::Zlib, Method::Bzip2, Method::Store] {
        for level in [
            CompressionLevel::Fast,
            CompressionLevel::Balanced,
            CompressionLevel::Smallest,
        ] {
            let config = Config {
                method,
                level,
                ..config()
            };
            let archive = fixture.0.join(format!("{method}-{level}.apak"));
            let destination = fixture.0.join(format!("{method}-{level}"));
            let measured = adapack::measure(&source, config, false).unwrap();
            let packed = pack(&source, &archive, config).unwrap();
            assert_eq!(measured.archive_bytes, packed.archive_bytes);
            unpack(&archive, &destination, Config::default()).unwrap();
            assert_eq!(fs::read(destination.join("data")).unwrap(), data);
        }
    }
}

#[test]
fn cli_defaults_store_levels_and_extension() {
    use std::process::Command;
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file.txt"), b"hello world ".repeat(1000)).unwrap();
    let binary = env!("CARGO_BIN_EXE_adapack");
    let run = |args: &[&std::ffi::OsStr]| Command::new(binary).args(args).output().unwrap();
    let default_archive = fixture.0.join("default");
    let result = run(&[
        "pack".as_ref(),
        source.as_os_str(),
        default_archive.as_os_str(),
    ]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let default_archive = fixture.0.join("default.apak");
    assert!(default_archive.is_file());
    let balanced = fixture.0.join("balanced.apak");
    let result = run(&[
        "pack".as_ref(),
        source.as_os_str(),
        balanced.as_os_str(),
        "--level".as_ref(),
        "balanced".as_ref(),
    ]);
    assert!(result.status.success());
    assert_eq!(
        fs::read(&default_archive).unwrap(),
        fs::read(&balanced).unwrap()
    );
    for level in ["fast", "smallest"] {
        let archive = fixture.0.join(format!("{level}.apak"));
        let result = run(&[
            "pack".as_ref(),
            source.as_os_str(),
            archive.as_os_str(),
            "--level".as_ref(),
            level.as_ref(),
        ]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let stored = fixture.0.join("stored.apak");
    let result = run(&[
        "pack".as_ref(),
        source.as_os_str(),
        stored.as_os_str(),
        "--store".as_ref(),
    ]);
    assert!(result.status.success());
    let restored = fixture.0.join("restored");
    let result = run(&["unpack".as_ref(), stored.as_os_str(), restored.as_os_str()]);
    assert!(result.status.success());
    assert_eq!(
        fs::read(restored.join("file.txt")).unwrap(),
        b"hello world ".repeat(1000)
    );
    let rejected = fixture.0.join("rejected.apak");
    let result = run(&[
        "pack".as_ref(),
        source.as_os_str(),
        rejected.as_os_str(),
        "--store".as_ref(),
        "--level".as_ref(),
        "fast".as_ref(),
    ]);
    assert!(!result.status.success());
    assert!(!rejected.exists());
    let result = run(&[
        "measure".as_ref(),
        source.as_os_str(),
        "--level".as_ref(),
        "invalid".as_ref(),
    ]);
    assert!(!result.status.success());
}

#[test]
fn cli_progress_modes_keep_summary_separate() {
    use std::process::Command;
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("one.txt"), b"one").unwrap();
    fs::write(source.join("two.txt"), b"two").unwrap();
    let binary = env!("CARGO_BIN_EXE_adapack");
    let archive = fixture.0.join("archive.apak");
    let packed = Command::new(binary)
        .arg("pack")
        .arg(&source)
        .arg(&archive)
        .arg("--verbose")
        .output()
        .unwrap();
    assert!(packed.status.success());
    let summary: serde_json::Value = serde_json::from_slice(&packed.stdout).unwrap();
    assert_eq!(summary["files"], 2);
    let log = String::from_utf8(packed.stderr).unwrap();
    assert!(log.contains("Scanning..."));
    assert!(log.contains("one.txt") && log.contains("two.txt"));
    assert!(log.contains("100%"));

    let unpacked = Command::new(binary)
        .arg("unpack")
        .arg(&archive)
        .arg(fixture.0.join("restored"))
        .arg("--progress")
        .output()
        .unwrap();
    assert!(unpacked.status.success());
    let log = String::from_utf8(unpacked.stderr).unwrap();
    assert!(log.contains("100%"));
    assert!(!log.contains("one.txt"));

    let measured = Command::new(binary)
        .arg("measure")
        .arg(&source)
        .output()
        .unwrap();
    assert!(measured.status.success());
    assert!(measured.stderr.is_empty());
    let quiet = Command::new(binary)
        .arg("measure")
        .arg(&source)
        .arg("-q")
        .output()
        .unwrap();
    assert!(quiet.status.success());
    assert!(quiet.stdout.is_empty() && quiet.stderr.is_empty());
    let conflict = Command::new(binary)
        .arg("measure")
        .arg(&source)
        .args(["--quiet", "--verbose"])
        .output()
        .unwrap();
    assert!(!conflict.status.success());
    assert!(!conflict.stderr.is_empty());
}

#[test]
fn progress_events_account_for_all_bytes_and_files() {
    use adapack::ProgressEvent;
    use std::sync::Mutex;
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("large"), vec![42; 400_000]).unwrap();
    fs::write(source.join("empty"), []).unwrap();
    let events = Mutex::new(Vec::new());
    let report = |event: ProgressEvent<'_>| {
        let entry = match event {
            ProgressEvent::Scanning => ("scan", 0),
            ProgressEvent::Started { files, bytes } => {
                assert_eq!(files, 2);
                ("start", bytes)
            }
            ProgressEvent::BytesProcessed(bytes) => ("bytes", bytes),
            ProgressEvent::FileCompleted { bytes, .. } => ("file", bytes),
        };
        events.lock().unwrap().push(entry);
    };
    adapack::measure_with_progress(&source, config(), false, &report).unwrap();
    let events = events.into_inner().unwrap();
    assert_eq!(events[0], ("scan", 0));
    assert_eq!(events[1], ("start", 400_000));
    assert_eq!(
        events
            .iter()
            .filter(|e| e.0 == "bytes")
            .map(|e| e.1)
            .sum::<u64>(),
        400_000
    );
    assert_eq!(events.iter().filter(|e| e.0 == "file").count(), 2);
}

#[test]
fn streaming_pack_is_deterministic_and_creates_no_spools() {
    use adapack::ProgressEvent;
    use std::sync::atomic::{AtomicBool, Ordering};
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    for i in 0..12 {
        let data: Vec<u8> = (0..600_000)
            .map(|n| ((n * 37 + i * 19) % 251) as u8)
            .collect();
        fs::write(source.join(format!("{i:02}.bin")), data).unwrap();
    }
    let observed = AtomicBool::new(false);
    let report = |event: ProgressEvent<'_>| {
        if matches!(event, ProgressEvent::BytesProcessed(_)) {
            observed.store(true, Ordering::Relaxed);
            assert!(!fs::read_dir(&fixture.0).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains("spool")
            }));
        }
    };
    let parallel = fixture.0.join("parallel.apak");
    let sequential = fixture.0.join("sequential.apak");
    let config = Config {
        method: Method::Store,
        ..config()
    };
    adapack::pack_with_options_and_progress(&source, &parallel, config, &[], false, &report)
        .unwrap();
    assert!(observed.load(Ordering::Relaxed));
    pack(
        &source,
        &sequential,
        Config {
            file_workers: 1,
            ..config
        },
    )
    .unwrap();
    assert_eq!(fs::read(parallel).unwrap(), fs::read(sequential).unwrap());
}

#[test]
fn streaming_pack_cancels_other_workers_when_a_source_disappears() {
    use adapack::ProgressEvent;
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    for i in 0..8 {
        fs::write(source.join(format!("{i:02}.bin")), vec![42; 800_000]).unwrap();
    }
    let report = |event: ProgressEvent<'_>| {
        if matches!(event, ProgressEvent::Started { .. }) {
            fs::remove_file(source.join("00.bin")).unwrap();
        }
    };
    let result = adapack::pack_with_options_and_progress(
        &source,
        &fixture.0.join("partial.apak"),
        Config {
            method: Method::Store,
            ..config()
        },
        &[],
        false,
        &report,
    );
    assert!(result.is_err());
}

#[test]
fn profiling_preserves_archive_and_reports_stages() {
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(
        source.join("large.bin"),
        (0..900_000).map(|n| (n % 251) as u8).collect::<Vec<_>>(),
    )
    .unwrap();
    fs::write(source.join("empty.txt"), []).unwrap();
    let normal = fixture.0.join("normal.apak");
    let profiled = fixture.0.join("profiled.apak");
    pack(&source, &normal, config()).unwrap();
    let (stats, profile) =
        adapack::pack_with_options_and_profile(&source, &profiled, config(), &[], false, &|_| {})
            .unwrap();
    assert_eq!(stats.files, 2);
    assert_eq!(fs::read(normal).unwrap(), fs::read(&profiled).unwrap());
    assert_eq!(profile.files.len(), 2);
    assert!(profile.total_seconds > 0.0);
    assert!(profile.totals.read_seconds > 0.0);
    assert!(profile.totals.hash_seconds > 0.0);
    assert!(profile.totals.compress_seconds > 0.0);
    assert!(profile.totals.archive_write_seconds > 0.0);
    assert!(profile.totals.backpatch_seconds > 0.0);
    unpack(&profiled, &fixture.0.join("restored"), config()).unwrap();

    let result = std::process::Command::new(env!("CARGO_BIN_EXE_adapack"))
        .arg("pack")
        .arg(&source)
        .arg(fixture.0.join("cli.apak"))
        .arg("--profile")
        .output()
        .unwrap();
    assert!(result.status.success());
    let json: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(json["profile"]["files"].as_array().unwrap().len(), 2);
    assert!(
        json["profile"]["totals"]["queue_send_seconds"]
            .as_f64()
            .unwrap()
            >= 0.0
    );
}

#[test]
fn owned_blocks_match_stream_encoding_and_propagate_sink_errors() {
    use adaptive_compression::{compress_stream, compress_stream_with_parts, EncodedPart, Options};
    use std::io::{self, Cursor};
    let data: Vec<u8> = (0..800_000)
        .map(|n| ((n * 37 + n / 17) % 251) as u8)
        .collect();
    let options = Options {
        block_size: 64 * 1024,
        workers: 4,
        ..Options::default()
    };
    let mut expected = Vec::new();
    compress_stream(Cursor::new(&data), &mut expected, options).unwrap();
    let mut actual = Vec::new();
    compress_stream_with_parts(
        Cursor::new(&data),
        options,
        true,
        |part| part.write_to(&mut actual),
        |_| {},
    )
    .unwrap();
    assert_eq!(actual, expected);
    let error = compress_stream_with_parts(
        Cursor::new(data),
        options,
        true,
        |part| {
            if matches!(part, EncodedPart::Block { .. }) {
                Err(io::Error::other("test sink failure"))
            } else {
                Ok(())
            }
        },
        |_| {},
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "test sink failure");
}

#[test]
fn multiple_inputs_restore_under_distinct_roots_and_measure_matches() {
    use std::process::Command;
    let fixture = Fixture::new();
    let first = fixture.0.join("first");
    let second = fixture.0.join("second");
    fs::create_dir_all(first.join("empty")).unwrap();
    fs::create_dir_all(&second).unwrap();
    fs::write(first.join("same.txt"), b"first").unwrap();
    fs::write(second.join("same.txt"), b"second").unwrap();
    let archive = fixture.0.join("combined.apak");
    let binary = env!("CARGO_BIN_EXE_adapack");
    let packed = Command::new(binary)
        .arg("pack")
        .arg(&archive)
        .arg("--input")
        .arg(&first)
        .arg("--input")
        .arg(&second)
        .arg("--profile")
        .output()
        .unwrap();
    assert!(
        packed.status.success(),
        "{}",
        String::from_utf8_lossy(&packed.stderr)
    );
    let summary: serde_json::Value = serde_json::from_slice(&packed.stdout).unwrap();
    assert_eq!(summary["files"], 2);
    assert_eq!(summary["directories"], 3);
    assert!(summary["profile"].is_object());
    let measured = Command::new(binary)
        .arg("measure")
        .arg("--input")
        .arg(&first)
        .arg("--input")
        .arg(&second)
        .output()
        .unwrap();
    assert!(measured.status.success());
    let measured: serde_json::Value = serde_json::from_slice(&measured.stdout).unwrap();
    assert_eq!(summary["archive_bytes"], measured["archive_bytes"]);
    let restored = fixture.0.join("restored");
    unpack(&archive, &restored, config()).unwrap();
    assert_eq!(fs::read(restored.join("first/same.txt")).unwrap(), b"first");
    assert_eq!(
        fs::read(restored.join("second/same.txt")).unwrap(),
        b"second"
    );
    assert!(restored.join("first/empty").is_dir());
}

#[test]
fn duplicate_input_names_require_aliases_and_cannot_write_inside_inputs() {
    use adapack::{pack_inputs_with_progress, InputDirectory};
    let fixture = Fixture::new();
    let a = fixture.0.join("a/data");
    let b = fixture.0.join("b/data");
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    fs::write(a.join("file"), b"a").unwrap();
    fs::write(b.join("file"), b"b").unwrap();
    let inputs = vec![InputDirectory::new(&a), InputDirectory::new(&b)];
    let archive = fixture.0.join("combined.apak");
    assert!(pack_inputs_with_progress(&inputs, &archive, config(), &[], false, &|_| {}).is_err());
    assert!(!archive.exists());
    let named = vec![
        InputDirectory {
            path: a.clone(),
            archive_name: Some("alpha".into()),
        },
        InputDirectory {
            path: b.clone(),
            archive_name: Some("beta".into()),
        },
    ];
    assert!(pack_inputs_with_progress(
        &named,
        &a.join("inside.apak"),
        config(),
        &[],
        false,
        &|_| {}
    )
    .is_err());
    assert!(!a.join("inside.apak").exists());
    pack_inputs_with_progress(&named, &archive, config(), &[], false, &|_| {}).unwrap();
    let restored = fixture.0.join("restored");
    unpack(&archive, &restored, config()).unwrap();
    assert_eq!(fs::read(restored.join("alpha/file")).unwrap(), b"a");
    assert_eq!(fs::read(restored.join("beta/file")).unwrap(), b"b");
}

#[test]
fn cli_accepts_named_inputs_and_keeps_legacy_single_root_layout() {
    use std::process::Command;
    let fixture = Fixture::new();
    let source = fixture.0.join("data");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), b"content").unwrap();
    let binary = env!("CARGO_BIN_EXE_adapack");
    let legacy = fixture.0.join("legacy.apak");
    let output = Command::new(binary)
        .arg("pack")
        .arg(&source)
        .arg(&legacy)
        .output()
        .unwrap();
    assert!(output.status.success());
    let restored = fixture.0.join("legacy-restored");
    unpack(&legacy, &restored, config()).unwrap();
    assert_eq!(fs::read(restored.join("file")).unwrap(), b"content");
    let archive = fixture.0.join("named.apak");
    let named = format!("custom={}", source.display());
    let output = Command::new(binary)
        .arg("pack")
        .arg(&archive)
        .arg("--input-as")
        .arg(named)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let restored = fixture.0.join("named-restored");
    unpack(&archive, &restored, config()).unwrap();
    assert_eq!(fs::read(restored.join("custom/file")).unwrap(), b"content");
}
