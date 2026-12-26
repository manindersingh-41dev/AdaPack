#!/usr/bin/env python3
"""Retained full compression/extraction benchmark for ordered Adapack and tar+zstd.

No benchmark archives or extracted files are removed, including on failure.
Linux only. Requires the release Adapack binary, GNU tar and zstd.
"""
import argparse
import datetime
import hashlib
import json
import os
from pathlib import Path
import platform
import resource
import shutil
import subprocess
import sys
import tempfile
import threading
import time

from benchmark_archives import device_stats, process_sample
from showcase_benchmark import inventory, proc_numbers

ROOT = Path(__file__).resolve().parents[1]
BINARY = ROOT / 'target/release/adapack'
GIB = 2**30
MIB = 2**20


def dump(path, value):
    path.write_text(json.dumps(value, indent=2) + '\n')


def sync_directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def sync_tree(root):
    for parent, dirs, files in os.walk(root, topdown=False):
        for name in files:
            with (Path(parent) / name).open('rb') as f:
                os.fsync(f.fileno())
        sync_directory(parent)
    sync_directory(root.parent)


class Monitor:
    def __init__(self, pids, device, path):
        self.pids, self.device, self.path = pids, device, path
        self.stop = threading.Event()
        self.peak_rss = self.peak_threads = 0
        self.samples = 0
        self.thread = threading.Thread(target=self.run, daemon=True)

    def run(self):
        with self.path.open('x') as log:
            while not self.stop.is_set():
                processes = {}
                for pid in tuple(self.pids):
                    status, io, ticks = process_sample(pid)
                    if status:
                        processes[str(pid)] = dict(rss_kib=status.get('VmRSS', 0),
                            threads=status.get('Threads', 0), cpu_ticks=ticks, io=io)
                rss = sum(p['rss_kib'] for p in processes.values())
                threads = sum(p['threads'] for p in processes.values())
                self.peak_rss = max(self.peak_rss, rss)
                self.peak_threads = max(self.peak_threads, threads)
                log.write(json.dumps(dict(monotonic_seconds=time.monotonic(), processes=processes,
                    rss_kib=rss, threads=threads, device_global=self.device and device_stats(self.device),
                    memory_available_kib=proc_numbers(Path('/proc/meminfo')).get('MemAvailable'))) + '\n')
                log.flush()
                self.samples += 1
                self.stop.wait(0.25)

    def start(self):
        self.thread.start()

    def finish(self):
        self.stop.set()
        self.thread.join()


def measure(output, label, commands, sync, stdin_path=None, stdout_path=None, prepare=None):
    """Run a pipeline, measure wait4 usage and durable output. Keep logs on errors."""
    pids, processes, usages = [], [], []
    device = output.stat().st_dev
    before = device_stats(device)
    monitor = Monitor(pids, device, output / (label + '.samples.jsonl'))
    start = time.monotonic()
    monitor.start()
    opened = []
    try:
        if prepare:
            prepare()
        input_stream = None
        if stdin_path:
            input_stream = stdin_path.open('rb')
            opened.append(input_stream)
        final_output = subprocess.DEVNULL
        if stdout_path:
            final_output = stdout_path.open('xb')
            opened.append(final_output)
        log = (output / (label + '.stderr.log')).open('xb')
        opened.append(log)
        previous = input_stream
        for i, command in enumerate(commands):
            p = subprocess.Popen(command, stdin=previous,
                stdout=final_output if i == len(commands)-1 else subprocess.PIPE, stderr=log)
            processes.append(p); pids.append(p.pid)
            if previous is not None and previous is not input_stream:
                previous.close()
            previous = p.stdout
        for p in processes:
            _, status, usage = os.wait4(p.pid, 0)
            p.returncode = os.waitstatus_to_exitcode(status)
            usages.append(usage)
        command_seconds = time.monotonic() - start
        if any(p.returncode for p in processes):
            raise RuntimeError(f'{label} failed: {[p.returncode for p in processes]}; outputs retained')
        sync_start = time.monotonic()
        sync()
        sync_seconds = time.monotonic() - sync_start
        elapsed = time.monotonic() - start
    finally:
        for p in processes:
            if p.returncode is None:
                p.kill()
                p.wait()
        for f in opened:
            f.close()
        monitor.finish()
    after = device_stats(device)
    delta = {k: after[k] - before[k] for k in before} if before and after else None
    user = sum(u.ru_utime for u in usages)
    system = sum(u.ru_stime for u in usages)
    return dict(label=label, commands=commands, wall_seconds=elapsed,
        command_seconds=command_seconds, durability_sync_seconds=sync_seconds,
        cpu_user_seconds=user, cpu_system_seconds=system, cpu_average_percent=100*(user+system)/elapsed,
        peak_single_process_rss_kib=max((u.ru_maxrss for u in usages), default=0),
        peak_pipeline_rss_kib_sampled=monitor.peak_rss, peak_threads_sampled=monitor.peak_threads,
        sample_interval_seconds=0.25, sample_count=monitor.samples,
        minor_faults=sum(u.ru_minflt for u in usages), major_faults=sum(u.ru_majflt for u in usages),
        voluntary_context_switches=sum(u.ru_nvcsw for u in usages),
        involuntary_context_switches=sum(u.ru_nivcsw for u in usages),
        input_block_operations=sum(u.ru_inblock for u in usages),
        output_block_operations=sum(u.ru_oublock for u in usages),
        filesystem_device_global_delta=delta)


def file_sync(path):
    with path.open('rb') as f:
        os.fsync(f.fileno())
    sync_directory(path.parent)


def verify_tree(source, restored, report):
    def digest(path):
        h = hashlib.sha256()
        with path.open('rb') as f:
            for data in iter(lambda: f.read(8*MIB), b''):
                h.update(data)
        return h.hexdigest()
    expected_dirs, expected_files = set(), set()
    for parent, dirs, files in os.walk(source, followlinks=False):
        base = Path(parent)
        dirs[:] = [name for name in dirs if not (base/name).is_symlink()]
        expected_dirs.update((base/name).relative_to(source).as_posix() for name in dirs)
        expected_files.update((base/name).relative_to(source).as_posix() for name in files
                              if not (base/name).is_symlink())
    actual_dirs, actual_files = set(), set()
    for parent, dirs, files in os.walk(restored):
        base = Path(parent)
        actual_dirs.update((base/name).relative_to(restored).as_posix() for name in dirs)
        actual_files.update((base/name).relative_to(restored).as_posix() for name in files)
    if expected_dirs != actual_dirs or expected_files != actual_files:
        raise RuntimeError('Restored tree differs from source')
    with report.open('x') as log:
        for name in sorted(expected_files):
            original = digest(source/name)
            result = digest(restored/name)
            log.write(json.dumps(dict(path=name, source_sha256=original, restored_sha256=result)) + '\n')
            log.flush()
            if original != result:
                raise RuntimeError(f'Checksum mismatch: {name}')
    print(f'Verified {len(expected_files)} files', flush=True)


def summary(output, results, info):
    lines = ['# Ordered Adapack and zstd benchmark', '',
        f"Source: `{info['source']}`", '',
        'All archives and restored trees are retained. Times include durable sync. '
        'Verification is measured separately. zstd uses GNU tar and single-threaded level 3. '
        'Adapack uses ACDIR001, balanced zstd, 4 file workers and 2 block workers. Packing includes stage profiling.', '',
        '| Phase | Wall s | Command s | Sync s | CPU s | Peak RSS MiB* | Avg CPU % | Size GiB |',
        '|---|---:|---:|---:|---:|---:|---:|---:|']
    for row in results:
        size = row.get('archive_bytes')
        lines.append(f"| {row['label']} | {row['wall_seconds']:.2f} | {row['command_seconds']:.2f} | "
            f"{row['durability_sync_seconds']:.2f} | {row['cpu_user_seconds']+row['cpu_system_seconds']:.2f} | "
            f"{row['peak_pipeline_rss_kib_sampled']/1024:.1f} | {row['cpu_average_percent']:.1f} | "
            f"{size/GIB:.2f} |" if size is not None else
            f"| {row['label']} | {row['wall_seconds']:.2f} | {row['command_seconds']:.2f} | "
            f"{row['durability_sync_seconds']:.2f} | {row['cpu_user_seconds']+row['cpu_system_seconds']:.2f} | "
            f"{row['peak_pipeline_rss_kib_sampled']/1024:.1f} | {row['cpu_average_percent']:.1f} | — |")
    lines += ['', '* RSS is sampled every 0.25 s and can miss short peaks. '
        'JSON contains exact wait4 CPU usage, faults, context switches and block operations. '
        'Sample logs contain process I/O and system-wide device counters. '
        'Cache state is not reset. Runs are sequential and order can affect results.', '']
    (output/'RESULTS.md').write_text('\n'.join(lines))
    dump(output/'results.json', results)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--folder', type=Path)
    parser.add_argument('--output', type=Path)
    parser.add_argument('--verify-tree', nargs=3, type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.verify_tree:
        verify_tree(*args.verify_tree)
        return
    if not args.folder:
        parser.error('--folder is required')
    source = args.folder.resolve()
    listing, info = inventory(source)
    parent = args.output.absolute().parent if args.output else ROOT/'benchmarks/results'
    parent.mkdir(parents=True, exist_ok=True)
    if parent.resolve().is_relative_to(source):
        parser.error('output must be outside the source')
    for command in ('tar', 'zstd'):
        if not shutil.which(command):
            parser.error(f'{command} is required')
    if not BINARY.is_file():
        parser.error('build the release Adapack binary first')
    required = int(info['original_bytes'] * 4.08) + 10*GIB
    free = shutil.disk_usage(parent).free
    if free < required:
        parser.error(f'{required/GIB:.1f} GiB required, {free/GIB:.1f} GiB free')
    if args.output:
        output = args.output.absolute()
        output.mkdir(exist_ok=False)
    else:
        output = Path(tempfile.mkdtemp(prefix='ordered-full-' + source.name + '-', dir=parent))
    print(f'Output: {output}', flush=True)
    manifest = output/'source-manifest.nul'
    manifest.write_bytes(listing)
    info.update(source=str(source), platform=platform.platform(), cpu_count=os.cpu_count(),
        started_utc=datetime.datetime.now(datetime.timezone.utc).isoformat(),
        zstd=subprocess.check_output(['zstd', '--version'], text=True).strip(),
        tar=subprocess.check_output(['tar', '--version'], text=True).splitlines()[0],
        adapack_binary=str(BINARY), adapack_options=['--profile', '--file-workers', '4', '--block-workers', '2'],
        available_bytes_before=free, required_bytes_estimate=required)
    dump(output/'environment.json', info)
    results = []
    def record(row):
        results.append(row)
        summary(output, results, info)
        print(f"{row['label']}: {row['wall_seconds']:.2f} s", flush=True)
    a = output/(source.name + '.apak')
    z = output/(source.name + '.tar.zst')
    ar = output/'restored-adapack'
    zr = output/'restored-zstd'
    record(measure(output, 'adapack-compress',
        [[str(BINARY), 'pack', str(source), str(a), '--profile', '--skip-symlinks',
          '--file-workers', '4', '--block-workers', '2']],
        lambda: file_sync(a), stdout_path=output/'adapack-pack-profile.json'))
    results[-1]['archive_bytes'] = a.stat().st_size
    summary(output, results, info)
    record(measure(output, 'zstd-compress',
        [['tar', '-C', str(source), '--format=gnu', '--hard-dereference', '--no-recursion',
          '--null', '-T', '-', '-cf', '-'], ['zstd', '--single-thread', '-3', '-q', '-c']],
        lambda: file_sync(z), stdin_path=manifest, stdout_path=z))
    results[-1]['archive_bytes'] = z.stat().st_size
    summary(output, results, info)
    record(measure(output, 'adapack-extract',
        [[str(BINARY), 'unpack', str(a), str(ar), '--quiet']], lambda: sync_tree(ar)))
    record(measure(output, 'zstd-extract',
        [['zstd', '-dq', '-c', str(z)], ['tar', '--no-same-owner', '-xf', '-', '-C', str(zr)]],
        lambda: sync_tree(zr), prepare=lambda: zr.mkdir()))
    for label, restored in [('adapack', ar), ('zstd', zr)]:
        record(measure(output, label+'-verify',
            [[sys.executable, str(Path(__file__).resolve()), '--verify-tree', str(source),
              str(restored), str(output/(label+'-sha256.jsonl'))]],
            lambda: sync_directory(output)))
    print(f'All outputs retained in {output}', flush=True)


if __name__ == '__main__':
    main()
