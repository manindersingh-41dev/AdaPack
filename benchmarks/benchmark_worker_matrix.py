#!/usr/bin/env python3
"""Measure Adapack worker settings without writing compressed archives."""
import argparse
import csv
import json
from pathlib import Path
import random
import statistics
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
RESULTS = ROOT / "benchmarks" / "results"
BASE = Path('/home/maninder-singh/Data/Programming')
SOURCES = {**{f'Programming/{n}': BASE / n for n in
              ('College', 'Python_Programs', 'Real_World', 'watch_os', 'AI')},
           'Data/ubuntu_backup': Path('/home/maninder-singh/Data/ubuntu_backup'),
           'Data/College': Path('/home/maninder-singh/Data/College'),
           'tools': Path('/home/maninder-singh/tools')}
MATRIX = [(f, b) for f in (2, 4, 6) for b in (1, 2, 4)]


def read_rows(path):
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


def write_report(out):
    rows = read_rows(out / 'results.jsonl')
    good = [r for r in rows if r['status'] == 'ok']
    with (out / 'metrics.csv').open('w', newline='') as f:
        fields = ['folder', 'file_workers', 'block_workers', 'phase', 'repeat', 'seconds',
                  'original_bytes', 'archive_bytes', 'files', 'directories', 'unarchivable_paths', 'status', 'error']
        writer = csv.DictWriter(f, fieldnames=fields, extrasaction='ignore')
        writer.writeheader(); writer.writerows(rows)
    lines = ['# Worker benchmark', '',
             'The compressor reads and compresses each regular file to a sink. '
             'Storage is the projected Adapack archive size in bytes. No archives or spools are written. '
             'Symbolic links are skipped. Timings include scanning and compression, without archive writes.', '',
             'The 3 × 3 matrix is screened once per folder. The two fastest settings in each folder '
             'are measured twice more. Table times are medians of available runs.', '',
             '| Folder | Original GiB | Best tested F/B | Median seconds | Projected GiB | Size reduction |',
             '|---|---:|---:|---:|---:|---:|']
    for name in SOURCES:
        group = [r for r in good if r['folder'] == name]
        if not group: continue
        configs = {(r['file_workers'], r['block_workers']) for r in group}
        ranked = []
        for f, b in configs:
            samples = [r for r in group if (r['file_workers'], r['block_workers']) == (f, b)]
            ranked.append((statistics.median(r['seconds'] for r in samples), f, b, samples))
        confirmed = [item for item in ranked if len(item[3]) >= 3]
        seconds, f, b, samples = min(confirmed or ranked, key=lambda x: x[0])
        r = samples[0]; original = r['original_bytes']; size = r['archive_bytes']
        reduction = 100 * (1 - size / original) if original else 0
        lines.append(f'| {name} | {original/2**30:.3f} | {f}/{b} | {seconds:.2f} | '
                     f'{size/2**30:.3f} | {reduction:.2f}% |')
    lines += ['', '## Times in seconds', '',
              '| Folder | ' + ' | '.join(f'{f}/{b}' for f, b in MATRIX) + ' |',
              '|---|' + '---:|' * len(MATRIX)]
    for name in SOURCES:
        cells = []
        for f, b in MATRIX:
            samples = [r['seconds'] for r in good if r['folder'] == name and
                       (r['file_workers'], r['block_workers']) == (f, b)]
            cells.append(f'{statistics.median(samples):.2f} ({len(samples)})' if samples else 'Pending')
        lines.append('| ' + ' | '.join([name] + cells) + ' |')
    lines += ['', 'Numbers in parentheses are sample counts. F/B means file workers/block workers. '
              'The two screening leaders receive the extra runs. A single-run setting can look faster due to noise. '
              'Compression uses Zstandard level 3 and automatic block sizes. Filesystem caching can affect timings.', '']
    lines += ['## Total screening time', '',
              'These totals use only the first run for each folder so every setting has the same sample count.', '',
              '| File/block workers | Total seconds |', '|---|---:|']
    totals = []
    for f, b in MATRIX:
        screen = [r for r in good if r['phase'] == 'screen' and
                  (r['file_workers'], r['block_workers']) == (f, b)]
        if len(screen) == len(SOURCES):
            totals.append((sum(r['seconds'] for r in screen), f, b))
    for seconds, f, b in sorted(totals):
        lines.append(f'| {f}/{b} | {seconds:.2f} |')
    lines.append('')
    incompatible = {r['folder']: r.get('unarchivable_paths', 0) for r in good
                    if r.get('unarchivable_paths', 0)}
    if incompatible:
        lines += ['## Archive compatibility', '']
        for name, count in incompatible.items():
            lines.append(f'- {name} has {count} paths rejected by the current Adapack format. '
                         'Its size is hypothetical until those paths are renamed.')
        lines.append('')
    resolved = {(r['folder'], r['file_workers'], r['block_workers'], r['phase'], r['repeat']) for r in good}
    errors = [r for r in rows if r['status'] != 'ok' and
              (r['folder'], r['file_workers'], r['block_workers'], r['phase'], r['repeat']) not in resolved]
    if errors:
        lines += ['## Errors', ''] + [f"- {r['folder']} {r['file_workers']}/{r['block_workers']} {r.get('error','')}" for r in errors]
    (out / 'RESULTS.md').write_text('\n'.join(lines) + '\n')


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--resume', type=Path)
    p.add_argument('--screen-only', action='store_true')
    args = p.parse_args()
    RESULTS.mkdir(parents=True, exist_ok=True)
    out = args.resume.resolve() if args.resume else Path(tempfile.mkdtemp(prefix='worker-matrix-', dir=RESULTS))
    binary = ROOT / 'target/release/adapack'
    if not binary.is_file(): raise RuntimeError('Build the release binary first')
    result_path = out / 'results.jsonl'
    rows = read_rows(result_path)
    done = {(r['folder'], r['file_workers'], r['block_workers'], r['phase'], r['repeat']) for r in rows if r['status'] == 'ok'}
    print(f'Output: {out}', flush=True)
    def run(name, f, b, phase, repeat):
        key = (name, f, b, phase, repeat)
        if key in done: return
        print(f'Starting {name} {f}/{b} {phase} {repeat}', flush=True)
        proc = subprocess.run([str(binary), 'measure', str(SOURCES[name]), '--file-workers', str(f),
                               '--block-workers', str(b), '--skip-symlinks'], capture_output=True, text=True)
        row = dict(folder=name, file_workers=f, block_workers=b, phase=phase, repeat=repeat)
        if proc.returncode:
            row.update(status='error', error=proc.stderr.strip())
        else:
            data = json.loads(proc.stdout)
            row.update(status='ok', seconds=data['elapsed_seconds'], original_bytes=data['original_bytes'],
                       archive_bytes=data['archive_bytes'], files=data['files'], directories=data['directories'],
                       unarchivable_paths=data.get('unarchivable_paths', 0))
        with result_path.open('a') as stream:
            stream.write(json.dumps(row) + '\n'); stream.flush()
        rows.append(row)
        if row['status'] == 'ok': done.add(key)
        print(json.dumps(row), flush=True)
        write_report(out)
    for index, name in enumerate(SOURCES):
        order = MATRIX.copy(); random.Random(701 + index).shuffle(order)
        for f, b in order: run(name, f, b, 'screen', 1)
    if not args.screen_only:
        for index, name in enumerate(SOURCES):
            screen = [r for r in rows if r['folder'] == name and r['phase'] == 'screen' and r['status'] == 'ok']
            leaders = sorted(screen, key=lambda r: r['seconds'])[:2]
            for repeat in (2, 3):
                order = [(r['file_workers'], r['block_workers']) for r in leaders]
                random.Random(900 + index * 3 + repeat).shuffle(order)
                for f, b in order: run(name, f, b, 'confirm', repeat)
    write_report(out)
    print(f'Completed: {out / "RESULTS.md"}', flush=True)


if __name__ == '__main__':
    main()
