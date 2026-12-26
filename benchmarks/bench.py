#!/usr/bin/env python3
"""Benchmark Adapack file-level and block-level parallelism on a generated project."""

import argparse
import hashlib
import json
import random
import statistics
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
RESULTS = ROOT / "benchmarks" / "results"
DEFAULT_BINARY = ROOT / "target" / "release" / "adapack"
ARCHIVE_SUFFIX = ".apak"
MIB = 1024 * 1024
CONFIGS = [(1, 1), (1, 4), (1, 6), (2, 1), (4, 1),
           (6, 1), (2, 2), (4, 2), (6, 2)]


def create_project(root):
    (root / "src" / "modules").mkdir(parents=True)
    (root / "assets").mkdir()
    (root / "data").mkdir()
    (root / "empty-directory").mkdir()
    (root / "README.md").write_text("# Generated project\n")
    for index in range(160):
        text = (
            f"// Module {index}\n"
            f"pub fn process_{index}(value: u64) -> u64 {{\n"
            "    value.wrapping_mul(31).wrapping_add(7)\n"
            "}\n"
        ).encode()
        size = (1 + index % 32) * 1024
        (root / "src" / "modules" / f"module_{index:03}.rs").write_bytes(
            (text * (size // len(text) + 1))[:size]
        )
    executable = root / "src" / "run.sh"
    executable.write_text("#!/bin/sh\nprintf 'hello\\n'\n")
    executable.chmod(0o755)
    rng = random.Random(67241)
    log = b"service=storage level=info operation=read status=success\n"
    repeated = (log * (65536 // len(log) + 1))[:65536]

    def binary_file(path, size):
        with path.open("xb") as output:
            for chunk in range(size // 65536):
                output.write(rng.randbytes(65536) if chunk % 2 == 0 else repeated)

    for index in range(12):
        binary_file(root / "assets" / f"asset_{index:02}.bin", (1 + index % 4) * MIB)
    for index in range(2):
        binary_file(root / "data" / f"dataset_{index}.bin", 48 * MIB)


def file_hash(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(MIB), b""):
            digest.update(chunk)
    return digest.digest()


def tree_hash(root):
    digest = hashlib.sha256()
    for path in sorted(root.rglob("*")):
        name = path.relative_to(root).as_posix().encode()
        digest.update((b"D" if path.is_dir() else b"F") + len(name).to_bytes(4, "little") + name)
        if path.is_file():
            digest.update(file_hash(path))
            digest.update((path.stat().st_mode & 0o777).to_bytes(2, "little"))
    return digest.hexdigest()


def run(binary, *args):
    result = subprocess.run([str(binary), *map(str, args)], capture_output=True, text=True)
    if result.returncode:
        raise RuntimeError(result.stderr.strip() or "command failed")
    return json.loads(result.stdout)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--binary", type=Path, default=DEFAULT_BINARY,
                        help="Adapack executable (default: release build)")
    args = parser.parse_args()
    if args.repeats < 1:
        parser.error("--repeats must be positive")
    binary = args.binary.resolve()
    if not binary.is_file():
        parser.error("build the release executable first")
    results = {config: [] for config in CONFIGS}
    expected_archive = None
    RESULTS.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".benchmark-", dir=RESULTS) as temporary:
        base = Path(temporary)
        source = base / "project"
        create_project(source)
        expected_tree = tree_hash(source)
        order_rng = random.Random(189)
        for repeat in range(args.repeats):
            order = CONFIGS.copy()
            order_rng.shuffle(order)
            for file_workers, block_workers in order:
                with tempfile.TemporaryDirectory(prefix="run-", dir=base) as run_dir:
                    archive = Path(run_dir) / f"project{ARCHIVE_SUFFIX}"
                    restored = Path(run_dir) / "restored"
                    packed = run(binary, "pack", source, archive,
                                 "--file-workers", file_workers, "--block-workers", block_workers)
                    unpacked = run(binary, "unpack", archive, restored,
                                   "--file-workers", file_workers, "--block-workers", block_workers)
                    if tree_hash(restored) != expected_tree:
                        raise RuntimeError("restored tree differs from source")
                    archive_hash = file_hash(archive)
                    if expected_archive is None:
                        expected_archive = archive_hash
                    elif archive_hash != expected_archive:
                        raise RuntimeError("archive bytes differ across configurations")
                    results[file_workers, block_workers].append(
                        (packed["elapsed_seconds"], unpacked["elapsed_seconds"],
                         packed["archive_bytes"], packed["files"], packed["directories"],
                         packed["original_bytes"])
                    )
            print(f"Completed repetition {repeat + 1}/{args.repeats}", flush=True)
        print("file workers | block workers | pack s | unpack s | total s | archive MiB")
        for config in CONFIGS:
            samples = results[config]
            pack_time = statistics.median(x[0] for x in samples)
            unpack_time = statistics.median(x[1] for x in samples)
            total_time = statistics.median(x[0] + x[1] for x in samples)
            print(f"{config[0]:12} | {config[1]:13} | {pack_time:6.3f} | "
                  f"{unpack_time:8.3f} | {total_time:7.3f} | {samples[0][2] / MIB:.3f}")
        sample = results[CONFIGS[0]][0]
        print(f"Verified {sample[3]} files, {sample[4]} directories, "
              f"{sample[5] / MIB:.3f} MiB original.")
    print("All temporary benchmark files removed.")


if __name__ == "__main__":
    main()
