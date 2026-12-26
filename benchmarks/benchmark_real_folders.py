#!/usr/bin/env python3
"""Compare gzip, single-threaded zstd and Adapack. Delete each benchmark archive after measuring."""
import argparse
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
RESULTS = ROOT / "benchmarks" / "results"
NAMES = ['College', 'Python_Programs', 'Real_World', 'watch_os', 'AI']
CONFIGS = [('default', []), ('f2-b1', ['--file-workers', '2', '--block-workers', '1']),
           ('f4-b1', ['--file-workers', '4', '--block-workers', '1']),
           ('f6-b1', ['--file-workers', '6', '--block-workers', '1']),
           ('f4-b4', ['--file-workers', '4', '--block-workers', '4'])]


def inventory(base, name, manifest):
    count = size = links = 0
    with manifest.open('xb') as listing:
        listing.write(os.fsencode(name) + b'\0')
        for parent, dirs, files in os.walk(base / name, followlinks=False,
                                            onerror=lambda e: (_ for _ in ()).throw(e)):
            dirs.sort(); files.sort()
            for entry in dirs + files:
                path = Path(parent) / entry
                st = path.lstat()
                if stat.S_ISLNK(st.st_mode):
                    links += 1
                    continue
                if not (stat.S_ISDIR(st.st_mode) or stat.S_ISREG(st.st_mode)):
                    raise RuntimeError(f'Unsupported file type: {path}')
                listing.write(os.fsencode(path.relative_to(base)) + b'\0')
                if stat.S_ISREG(st.st_mode):
                    count += 1; size += st.st_size
    return count, size, links


def run(name, method, flags, output, base, binary, manifest):
    suffix = {'gzip': '.tar.gz', 'zstd': '.tar.zst'}.get(method, '.apak')
    archive = output / f'{name}-{method}{suffix}'
    log = output / f'{name}-{method}.log'
    if archive.exists():
        raise RuntimeError(f'Refusing to overwrite existing file: {archive}')
    print(f'Starting {name} {method}', flush=True)
    start = time.monotonic()
    try:
        with log.open('ab') as err:
            if method in ('gzip', 'zstd'):
                with archive.open('xb') as dest:
                    tar = subprocess.Popen(['tar', '-C', str(base), '--no-recursion', '--null',
                                            '-T', str(manifest), '-cf', '-'], stdout=subprocess.PIPE, stderr=err)
                    codec = ['gzip', '-6', '-c'] if method == 'gzip' else ['zstd', '--single-thread', '-3', '-q', '-c']
                    proc = subprocess.Popen(codec, stdin=tar.stdout, stdout=dest, stderr=err)
                    tar.stdout.close()
                    rc = proc.wait(); tar_rc = tar.wait()
                    if rc or tar_rc:
                        raise RuntimeError(f'{name} {method} failed ({tar_rc}, {rc}); see {log}')
                settings = {'level': 6 if method == 'gzip' else 3, 'compression_threads': 1}
            else:
                proc = subprocess.run([str(binary), 'pack', str(base / name), str(archive),
                                       '--skip-symlinks', *flags], capture_output=True)
                err.write(proc.stderr)
                if proc.returncode:
                    raise RuntimeError(f'{name} {method} failed ({proc.returncode}); see {log}')
                settings = json.loads(proc.stdout)
                settings.pop('elapsed_seconds', None)
        return {'folder': name, 'method': method, 'seconds': time.monotonic() - start,
                'archive_bytes': archive.stat().st_size, **settings}
    finally:
        # This invocation owns this new benchmark archive, including partial output on failure.
        if archive.is_file():
            archive.unlink()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--source', type=Path, default=Path('/home/maninder-singh/Data/Programming'))
    parser.add_argument('--resume', type=Path, help='Resume an existing benchmark output directory')
    args = parser.parse_args()
    for program in ('tar', 'gzip', 'zstd'):
        if not shutil.which(program): raise RuntimeError(f'{program} not found')
    binary = ROOT / 'target/release/adapack'
    if not binary.is_file(): raise RuntimeError('Build the release binary first')
    if args.resume:
        output = args.resume.resolve()
        base = Path((output / 'source.txt').read_text().strip())
        manifests = output / 'manifests'
    else:
        RESULTS.mkdir(parents=True, exist_ok=True)
        output = Path(tempfile.mkdtemp(prefix='real-benchmark-', dir=RESULTS))
        base = args.source.resolve()
        (output / 'source.txt').write_text(str(base) + '\n')
        manifests = output / 'manifests'; manifests.mkdir()
        for name in NAMES:
            count, size, links = inventory(base, name, manifests / f'{name}.nul')
            print(f'Inventory {name}: {count} files, {size} bytes, {links} links skipped', flush=True)
    print(f'Output: {output}', flush=True)
    results = output / 'results.jsonl'
    completed = set()
    if results.exists():
        for line in results.read_text().splitlines():
            row = json.loads(line); completed.add((row['folder'], row['method']))
    jobs = [(name, method, []) for name in NAMES for method in ('gzip', 'zstd', 'default')]
    jobs += [(name, method, flags) for method, flags in CONFIGS[1:] for name in NAMES]
    for name, method, flags in jobs:
        if (name, method) in completed: continue
        row = run(name, method, flags, output, base, binary, manifests / f'{name}.nul')
        with results.open('a') as f:
            f.write(json.dumps(row) + '\n'); f.flush()
        print(json.dumps(row), flush=True)
    print(f'Completed. Results: {results}', flush=True)


if __name__ == '__main__':
    main()
