#!/usr/bin/env python3
"""Benchmark complete, durable archive creation. Archives are always retained."""
import argparse
import datetime
import json
import os
from pathlib import Path
import platform
import resource
import shutil
import subprocess
import tempfile
import threading
import time

from showcase_benchmark import inventory, proc_numbers

ROOT = Path(__file__).resolve().parents[1]
BINARY = ROOT / 'target/release/adapack'
VERIFY_APAK = ROOT / 'target/release/examples/verify_apak'
RESULTS = ROOT / 'benchmarks/results'
GPU = Path('/sys/class/drm/card0/device')
MIB = 2**20
GIB = 2**30


def numbers(path):
    try:
        return {k: int(v.strip()) for k, v in
                (line.split(':', 1) for line in path.read_text().splitlines() if ':' in line)
                if v.strip().isdigit()}
    except (OSError, ValueError):
        return {}


def number(path):
    try:
        return int(path.read_text().strip())
    except (OSError, ValueError):
        return None


def device_stats(device):
    try:
        path = Path(f'/sys/dev/block/{os.major(device)}:{os.minor(device)}/stat')
        values = list(map(int, path.read_text().split()))
        return dict(read_ops=values[0], read_bytes=values[2]*512, read_ms=values[3],
                    write_ops=values[4], write_bytes=values[6]*512, write_ms=values[7],
                    io_busy_ms=values[9], weighted_io_ms=values[10])
    except (OSError, ValueError, IndexError):
        return None


def process_sample(pid):
    base = Path(f'/proc/{pid}')
    status = proc_numbers(base / 'status')
    io = numbers(base / 'io')
    try:
        fields = (base / 'stat').read_text().rsplit(')', 1)[1].split()
        ticks = int(fields[11]) + int(fields[12])
    except (OSError, ValueError, IndexError):
        ticks = None
    return status, io, ticks


class Sampler:
    """Sample only benchmark processes. Device and GPU counters are system-wide."""
    def __init__(self, device):
        self.device = device
        self.pids = []
        self.stop = threading.Event()
        self.samples = []
        self.io = {}
        self.cpu_peak = None
        self.previous_cpu = {}
        self.previous_time = None
        self.thread = threading.Thread(target=self.run, daemon=True)

    def run(self):
        hz = os.sysconf('SC_CLK_TCK')
        while not self.stop.is_set():
            now = time.monotonic()
            rss = threads = 0
            cpu_delta = 0
            for pid in tuple(self.pids):
                status, io, ticks = process_sample(pid)
                rss += status.get('VmRSS', 0)
                threads += status.get('Threads', 0)
                for key, value in io.items():
                    self.io[pid, key] = max(self.io.get((pid, key), 0), value)
                if ticks is not None:
                    if pid in self.previous_cpu:
                        cpu_delta += max(0, ticks - self.previous_cpu[pid])
                    self.previous_cpu[pid] = ticks
            if self.previous_time is not None and now > self.previous_time:
                cpu = 100 * cpu_delta / hz / (now - self.previous_time)
                self.cpu_peak = max(self.cpu_peak or 0, cpu)
            self.previous_time = now
            self.samples.append((now, rss, threads, number(GPU / 'gpu_busy_percent'),
                                 number(GPU / 'mem_info_vram_used'),
                                 proc_numbers(Path('/proc/meminfo')).get('MemAvailable')))
            self.stop.wait(0.25)

    def start(self):
        self.thread.start()

    def finish(self):
        self.stop.set()
        self.thread.join()

    def metrics(self):
        def peak(index):
            values = [s[index] for s in self.samples if s[index] is not None]
            return max(values) if values else None
        def minimum(index):
            values = [s[index] for s in self.samples if s[index] is not None]
            return min(values) if values else None
        def sum_io(key):
            values = [v for (_, k), v in self.io.items() if k == key]
            return sum(values) if values else None
        # Time-weighted sampled RSS includes the final flush interval.
        weighted = duration = 0.0
        for a, b in zip(self.samples, self.samples[1:]):
            dt = b[0] - a[0]
            weighted += a[1] * dt
            duration += dt
        return dict(peak_rss_kib_sampled=peak(1),
                    mean_rss_kib_sampled=weighted / duration if duration else (self.samples[0][1] if self.samples else 0),
                    peak_threads_sampled=peak(2), peak_cpu_percent_sampled=self.cpu_peak,
                    gpu_system_busy_peak_percent=peak(3), gpu_system_vram_peak_bytes=peak(4),
                    system_mem_available_min_kib=minimum(5), sample_interval_seconds=0.25,
                    process_io_sampled={k: sum_io(k) for k in
                      ('rchar', 'wchar', 'syscr', 'syscw', 'read_bytes', 'write_bytes', 'cancelled_write_bytes')})


def reap(process):
    _, status, usage = os.wait4(process.pid, 0)
    process.returncode = os.waitstatus_to_exitcode(status)
    return usage


def measure(source, destination, method):
    processes = []
    usage = []
    sampler = Sampler(destination.parent.stat().st_dev)
    device = destination.parent.stat().st_dev
    disk_before = device_stats(device)
    self_before = resource.getrusage(resource.RUSAGE_SELF)
    start = time.monotonic()
    sampler.start()
    info = {}
    scan_seconds = None
    cli_seconds = None
    try:
        if method in ('gzip', 'zstd'):
            scan_start = time.monotonic()
            listing, info = inventory(source)
            scan_seconds = time.monotonic() - scan_start
            with tempfile.TemporaryFile() as manifest, destination.open('xb') as output:
                manifest.write(listing)
                manifest.seek(0)
                command_start = time.monotonic()
                tar = subprocess.Popen(
                    ['tar', '-C', str(source), '--format=gnu', '--hard-dereference',
                     '--no-recursion', '--null', '-T', '-', '-cf', '-'],
                    stdin=manifest, stdout=subprocess.PIPE)
                processes.append(tar); sampler.pids.append(tar.pid)
                codec = ['gzip', '-6', '-c'] if method == 'gzip' else ['zstd', '--single-thread', '-3', '-q', '-c']
                compressor = subprocess.Popen(codec, stdin=tar.stdout, stdout=output)
                processes.append(compressor); sampler.pids.append(compressor.pid)
                tar.stdout.close()
                for process in processes:
                    usage.append(reap(process))
                command_seconds = time.monotonic() - command_start
                if any(p.returncode for p in processes):
                    raise RuntimeError(f'{method} failed; partial archive retained')
        else:
            command_start = time.monotonic()
            process = subprocess.Popen(
                [str(BINARY), 'pack', str(source), str(destination), '--skip-symlinks'],
                stdout=subprocess.PIPE)
            processes.append(process); sampler.pids.append(process.pid)
            stdout = process.stdout.read()
            process.stdout.close()
            usage.append(reap(process))
            command_seconds = time.monotonic() - command_start
            if process.returncode:
                raise RuntimeError('Adapack failed; partial archive retained')
            summary = json.loads(stdout)
            cli_seconds = summary.get('elapsed_seconds')
            info = {key: summary[key] for key in ('files', 'directories', 'original_bytes')}
        flush_start = time.monotonic()
        with destination.open('rb') as archive:
            os.fsync(archive.fileno())
        directory_fd = os.open(destination.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(directory_fd)
        finally:
            os.close(directory_fd)
        flush_seconds = time.monotonic() - flush_start
        elapsed = time.monotonic() - start
    finally:
        sampler.finish()
        for process in processes:
            if process.returncode is None:
                process.kill()
                process.wait()
    self_after = resource.getrusage(resource.RUSAGE_SELF)
    disk_after = device_stats(device)
    disk_delta = ({k: disk_after[k] - disk_before[k] for k in disk_before}
                  if disk_before and disk_after else None)
    cpu_user = sum(u.ru_utime for u in usage)
    cpu_system = sum(u.ru_stime for u in usage)
    size = destination.stat().st_size
    original = info['original_bytes']
    return dict(method=method, archive=str(destination), archive_bytes=size, **info,
                wall_seconds=elapsed, external_scan_seconds=scan_seconds,
                command_seconds=command_seconds, adapack_cli_seconds=cli_seconds,
                final_fsync_seconds=flush_seconds, cpu_user_seconds=cpu_user,
                cpu_system_seconds=cpu_system, cpu_avg_percent=100*(cpu_user+cpu_system)/elapsed,
                driver_cpu_seconds=(self_after.ru_utime+self_after.ru_stime
                                    -self_before.ru_utime-self_before.ru_stime),
                input_mib_per_second=original/MIB/elapsed, output_mib_per_second=size/MIB/elapsed,
                size_reduction_percent=100*(1-size/original) if original else None,
                original_to_archive_ratio=original/size if size else None,
                kernel_max_single_process_rss_kib=max(u.ru_maxrss for u in usage),
                minor_faults=sum(u.ru_minflt for u in usage), major_faults=sum(u.ru_majflt for u in usage),
                voluntary_context_switches=sum(u.ru_nvcsw for u in usage),
                involuntary_context_switches=sum(u.ru_nivcsw for u in usage),
                input_block_operations=sum(u.ru_inblock for u in usage),
                output_block_operations=sum(u.ru_oublock for u in usage),
                filesystem_device_counters_global_delta=disk_delta, **sampler.metrics())


def verify_archive(row):
    path = row['archive']
    commands = {'adapack': [str(VERIFY_APAK), path], 'zstd': ['zstd', '-tq', path],
                'gzip': ['gzip', '-t', path]}
    sampler = Sampler(Path(path).parent.stat().st_dev)
    start = time.monotonic()
    sampler.start()
    try:
        process = subprocess.Popen(commands[row['method']], stdout=subprocess.DEVNULL)
        sampler.pids.append(process.pid)
        usage = reap(process)
        elapsed = time.monotonic() - start
        if process.returncode:
            raise RuntimeError(f"{row['method']} verification failed; archive retained")
    finally:
        sampler.finish()
    return dict(passed=True, seconds=elapsed, cpu_user_seconds=usage.ru_utime,
                cpu_system_seconds=usage.ru_stime, kernel_max_rss_kib=usage.ru_maxrss,
                **sampler.metrics())


def write_summary(output, rows):
    methods = {row['method'] for row in rows}
    system_codecs = []
    if 'gzip' in methods:
        system_codecs.append('gzip level 6')
    if 'zstd' in methods:
        system_codecs.append('single-threaded Zstandard level 3')
    lines = ['# Full archive benchmark', '',
             'One creation per method. Times include writing and fsync of the archive and output directory.',
             *(['System methods use GNU tar with ' + ' or '.join(system_codecs) + '.'] if system_codecs else []),
             *(['Adapack uses Zstandard level 3 with 4 file workers and 2 block workers.'] if 'adapack' in methods else []), '',
             '| Method | Wall s | Size GiB | Reduction | CPU s | Peak RSS MiB* | Input MiB/s | Final fsync s |',
             '|---|---:|---:|---:|---:|---:|---:|---:|']
    for row in rows:
        lines.append(f"| {row['method']} | {row['wall_seconds']:.2f} | {row['archive_bytes']/GIB:.2f} | "
                     f"{row['size_reduction_percent']:.2f}% | "
                     f"{row['cpu_user_seconds']+row['cpu_system_seconds']:.2f} | "
                     f"{row['peak_rss_kib_sampled']/1024:.1f} | {row['input_mib_per_second']:.1f} | "
                     f"{row['final_fsync_seconds']:.2f} |")
    lines += ['', '* RSS is sampled every 0.25 s across benchmark child processes. '
              'The JSON includes CPU, I/O, faults, context switches, thread counts and optional GPU counters. '
              'Device and GPU counters are system-wide. Cache state was not reset.', '']
    lines += ['## CPU and memory', '',
              '| Method | User CPU s | System CPU s | Avg CPU %¹ | Peak threads | Mean RSS MiB | Major faults | Minor faults |',
              '|---|---:|---:|---:|---:|---:|---:|---:|']
    for row in rows:
        lines.append(f"| {row['method']} | {row['cpu_user_seconds']:.2f} | {row['cpu_system_seconds']:.2f} | "
                     f"{row['cpu_avg_percent']:.1f} | {row['peak_threads_sampled']} | "
                     f"{row['mean_rss_kib_sampled']/1024:.1f} | {row['major_faults']} | {row['minor_faults']} |")
    lines += ['', '¹ 100% represents one logical CPU. RSS and thread counts are sampled.', '',
              '## Process I/O', '',
              '| Method | Physical reads GiB* | Physical writes GiB* | Logical reads GiB* | Logical writes GiB* |',
              '|---|---:|---:|---:|---:|']
    def gib(value):
        return f'{value/GIB:.2f}' if value is not None else 'Unavailable'
    for row in rows:
        io = row['process_io_sampled']
        lines.append(f"| {row['method']} | {gib(io['read_bytes'])} | {gib(io['write_bytes'])} | "
                     f"{gib(io['rchar'])} | {gib(io['wchar'])} |")
    lines += ['', '* Process counters are sampled and can miss final I/O. Logical I/O includes pipes. '
              'Older Adapack versions used temporary spools. Device counters in JSON include other system activity.', '',
              '## Scheduling and block operations', '',
              '| Method | Voluntary switches | Involuntary switches | Input block ops | Output block ops |',
              '|---|---:|---:|---:|---:|']
    for row in rows:
        lines.append(f"| {row['method']} | {row['voluntary_context_switches']} | "
                     f"{row['involuntary_context_switches']} | {row['input_block_operations']} | "
                     f"{row['output_block_operations']} |")
    lines += ['', '## Verification', '',
              'Verification reads the archives without extracting them. Adapack checks each payload SHA-256. '
              'System tools check their compressed streams. These checks do not compare against the source tree.', '']
    for row in rows:
        if 'verification' in row:
            lines.append(f"- {row['method']} checksum verification passed in {row['verification']['seconds']:.2f} s.")
    (output / 'RESULTS.md').write_text('\n'.join(lines) + '\n')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--folder', type=Path, required=True)
    parser.add_argument('--output', type=Path, help='New output directory outside the source')
    parser.add_argument('--verify', action='store_true', help='Verify checksums after timing creation')
    parser.add_argument('--methods', nargs='+', choices=['adapack', 'zstd', 'gzip'],
                        default=['adapack', 'zstd', 'gzip'], help='Methods to run, in order')
    args = parser.parse_args()
    if len(set(args.methods)) != len(args.methods):
        parser.error('methods must be unique')
    source = args.folder.expanduser().resolve()
    if not source.is_dir():
        parser.error('source must be a directory')
    for command in (['tar'] if any(m != 'adapack' for m in args.methods) else []) + [
            m for m in args.methods if m != 'adapack']:
        if not shutil.which(command):
            parser.error(f'{command} is required')
    if 'adapack' in args.methods and not BINARY.is_file():
        parser.error('build target/release/adapack first')
    if args.verify and 'adapack' in args.methods and not VERIFY_APAK.is_file():
        parser.error('build the verify_apak example first')
    parent = args.output.absolute().parent if args.output else RESULTS
    if parent.resolve().is_relative_to(source):
        parser.error('output must be outside the source')
    parent.mkdir(parents=True, exist_ok=True)
    _, source_info = inventory(source)
    original = source_info['original_bytes']
    # Reserve space for retained archives and 5 GiB for other activity.
    reserve = 5 * GIB
    required = int(original * 1.02) * len(args.methods) + reserve
    if shutil.disk_usage(parent).free < required:
        parser.error(f'At least {required/GIB:.1f} GiB free is needed for the retained archives')
    if args.output:
        output = args.output.absolute()
        output.mkdir(exist_ok=False)
    else:
        output = Path(tempfile.mkdtemp(prefix=f'full-metrics-{source.name}-', dir=RESULTS))
    print(f'Output: {output}', flush=True)
    (output / 'environment.json').write_text(json.dumps(dict(
        source=str(source), platform=platform.platform(), cpu_count=os.cpu_count(),
        order=args.methods, source_inventory=source_info,
        zstd=subprocess.check_output(['zstd', '--version'], text=True).strip() if 'zstd' in args.methods else None,
        gzip=subprocess.check_output(['gzip', '--version'], text=True).splitlines()[0] if 'gzip' in args.methods else None,
        tar=subprocess.check_output(['tar', '--version'], text=True).splitlines()[0] if any(m != 'adapack' for m in args.methods) else None,
        started_utc=datetime.datetime.now(datetime.timezone.utc).isoformat()), indent=2) + '\n')
    results = []
    suffixes = {'adapack': '.apak', 'zstd': '.tar.zst', 'gzip': '.tar.gz'}
    for method in args.methods:
        if shutil.disk_usage(output).free < int(original * 1.02) + reserve:
            raise RuntimeError('Insufficient free space for next archive; existing files retained')
        archive = output / (source.name + suffixes[method])
        print(f'Creating {archive}', flush=True)
        row = measure(source, archive, method)
        if any(row[k] != source_info[k] for k in ('files', 'directories', 'original_bytes')):
            raise RuntimeError('Source inventory changed; archive retained')
        results.append(row)
        (output / 'results.json').write_text(json.dumps(results, indent=2) + '\n')
        write_summary(output, results)
        print(f"{method}: {row['wall_seconds']:.2f} s, {row['archive_bytes']/GIB:.2f} GiB", flush=True)
    if args.verify:
        for row in results:
            print(f"Verifying {row['method']}", flush=True)
            row['verification'] = verify_archive(row)
            (output / 'results.json').write_text(json.dumps(results, indent=2) + '\n')
            write_summary(output, results)
    print(f'Metrics: {output / "results.json"}', flush=True)


if __name__ == '__main__':
    main()
