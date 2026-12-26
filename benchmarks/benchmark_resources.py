#!/usr/bin/env python3
"""Compare 4/2 and 6/2 compression resource usage without writing archives."""
import argparse
import csv
import json
import os
from pathlib import Path
import random
import statistics
import subprocess
import tempfile
import time

from benchmark_worker_matrix import ROOT, RESULTS, SOURCES

INTERVAL = 0.25
HZ = os.sysconf('SC_CLK_TCK')
GPU = Path('/sys/class/drm/card0/device')


def numbers(path):
    try:
        return {key: int(value.split()[0]) for key, value in
                (line.split(':', 1) for line in path.read_text().splitlines() if ':' in line)
                if value.strip().split() and value.strip().split()[0].isdigit()}
    except (OSError, ValueError):
        return {}


def read_number(path):
    try:
        return int(path.read_text().strip())
    except (OSError, ValueError):
        return None


def gpu_sample():
    return {'busy_percent': read_number(GPU / 'gpu_busy_percent'),
            'vram_bytes': read_number(GPU / 'mem_info_vram_used'),
            'gtt_bytes': read_number(GPU / 'mem_info_gtt_used')}


def process_sample(pid):
    root = Path('/proc') / str(pid)
    status = numbers(root / 'status')
    try:
        fields = (root / 'stat').read_text().rsplit(')', 1)[1].split()
        cpu = (int(fields[11]) + int(fields[12])) / HZ
    except (OSError, ValueError, IndexError):
        cpu = None
    io = numbers(root / 'io')
    return status, cpu, io


def gpu_handles(pid):
    try:
        return sum(any(s in os.readlink(fd) for s in ('/dev/dri/', '/dev/nvidia', '/dev/kfd'))
                   for fd in (Path('/proc') / str(pid) / 'fd').iterdir())
    except OSError:
        return None


def run(binary, name, files, repeat):
    source = SOURCES[name]
    cmd = [str(binary), 'measure', str(source), '--file-workers', str(files),
           '--block-workers', '2', '--skip-symlinks']
    start = time.monotonic()
    child = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    previous = None
    cpu_peak = rss_peak_sample = swap_peak = threads_peak = 0
    rss_weighted = rss_duration = 0.0
    observed_io = {}
    gpu = []
    max_gpu_handles = None
    next_gpu = start
    while True:
        now = time.monotonic()
        status, cpu, io = process_sample(child.pid)
        if cpu is not None and previous is not None and now > previous[0]:
            cpu_peak = max(cpu_peak, 100 * (cpu - previous[1]) / (now - previous[0]))
            if 'VmRSS' in status:
                rss_weighted += previous[2] * (now - previous[0]); rss_duration += now - previous[0]
        if cpu is not None:
            previous = (now, cpu, status.get('VmRSS', 0))
        rss_peak_sample = max(rss_peak_sample, status.get('VmRSS', 0))
        swap_peak = max(swap_peak, status.get('VmSwap', 0))
        threads_peak = max(threads_peak, status.get('Threads', 0))
        if io:
            for k, v in io.items(): observed_io[k] = max(observed_io.get(k, 0), v)
        if now >= next_gpu:
            gpu.append(gpu_sample())
            handles = gpu_handles(child.pid)
            if handles is not None:
                max_gpu_handles = max(max_gpu_handles or 0, handles)
            next_gpu = now + 1.0
        finished, wait_status, usage = os.wait4(child.pid, os.WNOHANG)
        if finished:
            child.returncode = os.waitstatus_to_exitcode(wait_status)
            break
        time.sleep(INTERVAL)
    stdout, stderr = child.stdout.read(), child.stderr.read()
    if child.returncode:
        raise RuntimeError(f'{name} {files}/2 failed: {stderr.strip()}')
    measured = json.loads(stdout)
    seconds = measured['elapsed_seconds']
    cpu_seconds = usage.ru_utime + usage.ru_stime
    def gpu_values(key): return [s[key] for s in gpu if s[key] is not None]
    def gpu_avg(key):
        v = gpu_values(key); return statistics.mean(v) if v else None
    def gpu_max(key):
        v = gpu_values(key); return max(v) if v else None
    return dict(folder=name, file_workers=files, block_workers=2, repeat=repeat,
                seconds=seconds, cpu_user_seconds=usage.ru_utime, cpu_system_seconds=usage.ru_stime,
                cpu_seconds=cpu_seconds, cpu_avg_percent_one_core=100*cpu_seconds/seconds,
                cpu_peak_percent_one_core_sampled=cpu_peak, peak_rss_kib=usage.ru_maxrss,
                mean_rss_kib_sampled=rss_weighted/rss_duration if rss_duration else None,
                peak_swap_kib_sampled=swap_peak, peak_threads_sampled=threads_peak,
                disk_read_bytes_observed=observed_io.get('read_bytes'),
                disk_write_bytes_observed=observed_io.get('write_bytes'),
                logical_read_bytes_observed=observed_io.get('rchar'),
                input_block_operations=usage.ru_inblock, output_block_operations=usage.ru_oublock,
                major_faults=usage.ru_majflt, minor_faults=usage.ru_minflt,
                gpu_system_busy_avg_percent=gpu_avg('busy_percent'),
                gpu_system_busy_peak_percent=gpu_max('busy_percent'),
                gpu_system_peak_vram_bytes=gpu_max('vram_bytes'),
                gpu_system_peak_gtt_bytes=gpu_max('gtt_bytes'), gpu_device_fds_peak_sampled=max_gpu_handles,
                gpu_samples=len(gpu), original_bytes=measured['original_bytes'],
                archive_bytes=measured['archive_bytes'], unarchivable_paths=measured['unarchivable_paths'])


def load(path):
    return [json.loads(x) for x in path.read_text().splitlines()] if path.exists() else []


def report(out):
    rows = load(out / 'results.jsonl')
    if not rows: return
    with (out / 'metrics.csv').open('w', newline='') as f:
        writer = csv.DictWriter(f, fieldnames=list(rows[0])); writer.writeheader(); writer.writerows(rows)
    def samples(name, workers):
        return [r for r in rows if r['folder'] == name and r['file_workers'] == workers]
    def med(group, key):
        vals = [r[key] for r in group if r[key] is not None]
        return statistics.median(vals) if vals else None
    lines = ['# 4/2 versus 6/2 resource comparison', '',
             'Measurements use the compressor’s sink mode. No archives or spools are written. '
             'Times include scanning and compression. File and block workers are shown as F/B. '
             'Each setting is run three times per folder. Values are medians unless noted.', '',
             'CPU is process user plus system time divided by elapsed time. 100% means one logical CPU. '
             'Peak RSS is the median of the per-run kernel peak values. GPU readings are system-wide '
             'AMD driver counters and include other applications. They cannot be attributed to the compressor.', '',
             '| Folder | 4/2 time | 6/2 time | Time saved | 4/2 CPU | 6/2 CPU | 4/2 peak RAM | 6/2 peak RAM |',
             '|---|---:|---:|---:|---:|---:|---:|---:|']
    for name in SOURCES:
        a, b = samples(name, 4), samples(name, 6)
        if not a or not b: continue
        ta, tb = med(a, 'seconds'), med(b, 'seconds')
        lines.append(f"| {name} | {ta:.2f} s | {tb:.2f} s | {(1-tb/ta)*100:+.1f}% | "
                     f"{med(a,'cpu_avg_percent_one_core'):.0f}% | {med(b,'cpu_avg_percent_one_core'):.0f}% | "
                     f"{med(a,'peak_rss_kib')/1024:.1f} MiB | {med(b,'peak_rss_kib')/1024:.1f} MiB |")
    lines += ['', '## Aggregate', '',
              '| Setting | Sum of median times | Sum of median CPU seconds | Average CPU | Maximum observed RSS |',
              '|---|---:|---:|---:|---:|']
    for workers in (4, 6):
        groups = [samples(n, workers) for n in SOURCES]
        groups = [g for g in groups if g]
        if not groups: continue
        seconds = sum(med(g, 'seconds') for g in groups)
        cpu = sum(med(g, 'cpu_seconds') for g in groups)
        rss = max(r['peak_rss_kib'] for g in groups for r in g)
        lines.append(f'| {workers}/2 | {seconds:.2f} s | {cpu:.2f} s | {100*cpu/seconds:.1f}% | {rss/1024:.1f} MiB |')
    lines += ['', '## GPU and I/O', '',
              'GPU busy, VRAM and GTT are sampled system-wide. The raw CSV includes these values, '
              'sampled GPU device handles, peak threads, swap, process I/O and page faults. '
              'Process I/O byte counters are sampled and may miss the final fraction of a run. '
              'Disk reads depend on the filesystem cache. No archive writes are included.', '']
    for workers in (4, 6):
        group = [r for r in rows if r['file_workers'] == workers]
        if not group: continue
        def maximum(key):
            v=[r[key] for r in group if r[key] is not None]; return max(v) if v else None
        def avg(key):
            v=[r[key] for r in group if r[key] is not None]; return statistics.mean(v) if v else None
        busy = avg('gpu_system_busy_avg_percent')
        busy_text = f'{busy:.1f}%' if busy is not None else 'unavailable'
        lines.append(f"- {workers}/2 GPU system busy mean of run averages {busy_text}, "
                     f"peak {maximum('gpu_system_busy_peak_percent')}%. "
                     f"Maximum observed GPU device handles {maximum('gpu_device_fds_peak_sampled')}.")
        lines.append(f"- {workers}/2 system-wide GPU peak VRAM "
                     f"{(maximum('gpu_system_peak_vram_bytes') or 0)/2**30:.3f} GiB and GTT "
                     f"{(maximum('gpu_system_peak_gtt_bytes') or 0)/2**30:.3f} GiB.")
        reads = [med([r for r in group if r['folder'] == name], 'disk_read_bytes_observed')
                 for name in SOURCES if any(r['folder'] == name for r in group)]
        writes = [med([r for r in group if r['folder'] == name], 'disk_write_bytes_observed')
                  for name in SOURCES if any(r['folder'] == name for r in group)]
        lines.append(f"- {workers}/2 summed median observed disk reads "
                     f"{sum(x or 0 for x in reads)/2**30:.2f} GiB and writes "
                     f"{sum(x or 0 for x in writes)/2**30:.2f} GiB. "
                     f"Peak sampled threads {maximum('peak_threads_sampled')}, "
                     f"swap {maximum('peak_swap_kib_sampled')/1024:.1f} MiB, "
                     f"CPU {maximum('cpu_peak_percent_one_core_sampled'):.0f}%.")
    (out / 'RESULTS.md').write_text('\n'.join(lines) + '\n')


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--resume', type=Path)
    p.add_argument('--repeats', type=int, default=3)
    args = p.parse_args()
    RESULTS.mkdir(parents=True, exist_ok=True)
    out = args.resume.resolve() if args.resume else Path(tempfile.mkdtemp(prefix='resource-comparison-', dir=RESULTS))
    binary = ROOT / 'target/release/adapack'
    if not binary.is_file(): raise RuntimeError('Build release binary first')
    path = out / 'results.jsonl'
    done = {(r['folder'], r['file_workers'], r['repeat']) for r in load(path)}
    print(f'Output: {out}', flush=True)
    for index, name in enumerate(SOURCES):
        for repeat in range(1, args.repeats + 1):
            order = [4, 6] if (index + repeat) % 2 else [6, 4]
            for workers in order:
                if (name, workers, repeat) in done: continue
                print(f'Running {name} {workers}/2 repetition {repeat}', flush=True)
                row = run(binary, name, workers, repeat)
                with path.open('a') as f: f.write(json.dumps(row) + '\n'); f.flush()
                print(f"{row['seconds']:.2f}s, CPU {row['cpu_avg_percent_one_core']:.0f}%, "
                      f"peak RSS {row['peak_rss_kib']/1024:.1f} MiB", flush=True)
                report(out)
    report(out)
    print(f'Completed: {out / "RESULTS.md"}', flush=True)


if __name__ == '__main__':
    main()
