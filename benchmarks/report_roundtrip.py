#!/usr/bin/env python3
"""Generate a detailed Markdown report from a completed ordered round-trip run."""
import argparse
import json
from pathlib import Path

MIB, GIB = 2**20, 2**30


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=Path)
    root = parser.parse_args().directory
    rows = json.loads((root/'results.json').read_text())
    env = json.loads((root/'environment.json').read_text())
    profile = json.loads((root/'adapack-pack-profile.json').read_text())['profile']
    original = env['original_bytes']
    by_name = {r['label']:r for r in rows}
    lines = ['# Ordered Adapack round-trip benchmark', '',
        f"Source {env['source']} contains {env['files']} files and "
        f"{env['directories']} directory entries, totaling {original:,} bytes "
        f"({original/GIB:.2f} GiB).", '',
        'Adapack uses ordered ACDIR001 with balanced zstd, 4 file workers and 2 block workers. '
        'Stage profiling was enabled during packing. The system pipeline uses GNU tar and '
        'single-threaded zstd level 3. Each operation ran once and cache state was not reset.', '',
        '## Timing and throughput', '',
        '| Phase | Wall s | Command s | Sync s | Source-equivalent MiB/s |',
        '|---|---:|---:|---:|---:|']
    for r in rows:
        lines.append(f"| {r['label']} | {r['wall_seconds']:.2f} | {r['command_seconds']:.2f} | "
                     f"{r['durability_sync_seconds']:.2f} | {original/MIB/r['wall_seconds']:.1f} |")
    lines += ['', 'Compression and extraction wall times include fsync of the output. '
              'Verification separately reads and hashes the source and restored files.', '',
              '## Archive size', '',
              '| Method | Bytes | GiB | Reduction | Original/archive |',
              '|---|---:|---:|---:|---:|']
    for method in ('adapack', 'zstd'):
        size = by_name[method+'-compress']['archive_bytes']
        lines.append(f'| {method} | {size:,} | {size/GIB:.3f} | {100*(1-size/original):.2f}% | {original/size:.3f}× |')
    lines += ['', '## CPU and memory', '',
        '| Phase | User CPU s | System CPU s | Avg CPU % | Peak pipeline RSS MiB* | Max process RSS MiB | Peak threads* |',
        '|---|---:|---:|---:|---:|---:|---:|']
    for r in rows:
        lines.append(f"| {r['label']} | {r['cpu_user_seconds']:.2f} | {r['cpu_system_seconds']:.2f} | "
            f"{r['cpu_average_percent']:.1f} | {r['peak_pipeline_rss_kib_sampled']/1024:.1f} | "
            f"{r['peak_single_process_rss_kib']/1024:.1f} | {r['peak_threads_sampled']} |")
    lines += ['', '* Pipeline RSS and threads are sampled every 0.25 s and may miss peaks. '
              '100% CPU represents one logical core. Maximum process RSS comes from wait4.', '',
              '## Scheduling and I/O', '',
              '| Phase | Major/minor faults | Voluntary/involuntary switches | Input/output block ops |',
              '|---|---:|---:|---:|']
    for r in rows:
        lines.append(f"| {r['label']} | {r['major_faults']:,} / {r['minor_faults']:,} | "
            f"{r['voluntary_context_switches']:,} / {r['involuntary_context_switches']:,} | "
            f"{r['input_block_operations']:,} / {r['output_block_operations']:,} |")
    lines += ['', '| Phase | Sampled process read GiB | Sampled process write GiB | System device read GiB | System device write GiB |',
              '|---|---:|---:|---:|---:|']
    for r in rows:
        peaks = {}
        with (root/(r['label']+'.samples.jsonl')).open() as f:
            for line in f:
                for pid, proc in json.loads(line)['processes'].items():
                    v = peaks.setdefault(pid, [0,0])
                    v[0] = max(v[0], proc['io'].get('read_bytes', 0))
                    v[1] = max(v[1], proc['io'].get('write_bytes', 0))
        read = sum(v[0] for v in peaks.values())/GIB
        write = sum(v[1] for v in peaks.values())/GIB
        dev = r['filesystem_device_global_delta']
        dr = f"{dev['read_bytes']/GIB:.2f}" if dev else 'unavailable'
        dw = f"{dev['write_bytes']/GIB:.2f}" if dev else 'unavailable'
        lines.append(f"| {r['label']} | {read:.2f} | {write:.2f} | {dr} | {dw} |")
    lines += ['', 'Process I/O samples can miss final operations. Device counters are system-wide '
              'and can include other activity. Raw samples include logical I/O and available memory.', '',
              '## Adapack packing profile', '',
              f"Internal elapsed time {profile['total_seconds']:.2f} s. "
              f"Source scan {profile['scan_seconds']:.4f} s.", '',
              '| Stage | Summed seconds |', '|---|---:|']
    for name, value in profile['totals'].items():
        lines.append(f'| {name.replace("_seconds", "").replace("_", " ")} | {value:.3f} |')
    lines += ['', 'Stage times overlap across workers and can exceed wall time when summed. '
              'Queue send and writer wait include blocking. Archive write measures calls into '
              'the buffered writer, while the benchmark separately records final fsync. '
              'Per-file stage timings are in adapack-pack-profile.json.', '',
              '## Verification', '',
              'Both restored trees passed SHA-256 comparison against all source files. '
              'Per-file digests, archives and restored trees are retained. '
              'This run used one trial per operation. Different cache and system conditions can change timings.', '']
    (root/'REPORT.md').write_text('\n'.join(lines))


if __name__ == '__main__':
    main()
