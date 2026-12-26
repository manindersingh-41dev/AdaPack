#!/usr/bin/env python3
"""Compare system tar+gzip and Adapack, retaining reports only (Linux)."""
import argparse
import csv
import hashlib
import html
import json
import os
from pathlib import Path
import platform
import resource
import shutil
import statistics
import subprocess
import tempfile
import threading
import time

# Edit this list to choose the folders to showcase.
FOLDERS = [
    Path('/home/maninder-singh/Data/Programming/College'),
    Path('/home/maninder-singh/Data/Programming/Python_Programs'),
    Path('/home/maninder-singh/Data/Programming/Real_World'),
    Path('/home/maninder-singh/Data/Programming/watch_os'),
    Path('/home/maninder-singh/Data/Programming/AI'),
    Path('/home/maninder-singh/Data/ubuntu_backup'),
    Path('/home/maninder-singh/Data/College'),
    Path('/home/maninder-singh/tools'),
]
ROOT = Path(__file__).resolve().parents[1]
RESULTS = ROOT / "benchmarks" / "results"
GPU = Path('/sys/class/drm/card0/device')
SAMPLE_SECONDS = 0.2


def proc_numbers(path):
    try:
        result = {}
        for line in path.read_text().splitlines():
            key, sep, value = line.partition(':')
            if sep and value.strip().split() and value.strip().split()[0].isdigit():
                result[key] = int(value.strip().split()[0])
        return result
    except OSError:
        return {}


def gpu_value(name):
    try:
        return int((GPU / name).read_text().strip())
    except (OSError, ValueError):
        return None


def inventory(root):
    """Build a NUL-delimited tar list with exactly the regular files and directories."""
    if root.is_symlink() or not root.is_dir():
        raise ValueError(f'Expected a non-symlink directory: {root}')
    listing = bytearray(b'.\0')
    files = directories = original = links = 0
    for parent, dirs, names in os.walk(root, followlinks=False,
                                        onerror=lambda e: (_ for _ in ()).throw(e)):
        dirs.sort(); names.sort()
        for name in dirs[:] + names:
            path = Path(parent) / name
            if path.is_symlink():
                if name in dirs: dirs.remove(name)
                links += 1
                continue
            relative = path.relative_to(root).as_posix()
            relative.encode('utf-8')  # Adapack requires UTF-8 names.
            if path.is_dir(): directories += 1
            elif path.is_file():
                files += 1; original += path.stat().st_size
            else: raise ValueError(f'Unsupported file type: {path}')
            listing.extend(os.fsencode('./' + relative) + b'\0')
    return bytes(listing), dict(files=files, directories=directories, original_bytes=original, skipped_symlinks=links)


def run_processes(commands, input_data=None, count_output=False):
    """Run a pipeline, sample its process RSS and system GPU, and reap CPU usage."""
    children, readers, captured = [], [], {}
    samples, usages, codes = [], [], []
    peak_rss = peak_swap = peak_threads = 0
    io_max = {}
    done = threading.Event()
    end = []
    previous = None
    def drain(stream, key, count=False):
        try:
            if count:
                n = 0
                for chunk in iter(lambda: stream.read(1024 * 1024), b''): n += len(chunk)
                captured[key] = n
            else:
                captured[key] = stream.read()
        finally: stream.close()
    def reader(stream, key, count=False):
        t = threading.Thread(target=drain, args=(stream, key, count), daemon=True)
        t.start(); readers.append(t)
    def feed(stream, data):
        try: stream.write(data)
        except BrokenPipeError: pass
        finally: stream.close()
    try:
        for index, command in enumerate(commands):
            stdin = (subprocess.PIPE if input_data is not None else subprocess.DEVNULL) if index == 0 else children[-1].stdout
            p = subprocess.Popen(command, stdin=stdin, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            if index: children[-1].stdout.close()
            children.append(p)
            reader(p.stderr, f'err{index}')
        if input_data is not None:
            t = threading.Thread(target=feed, args=(children[0].stdin, input_data), daemon=True)
            t.start(); readers.append(t)
        reader(children[-1].stdout, 'out', count_output)
        def reap():
            try:
                for p in children:
                    _, status, usage = os.wait4(p.pid, 0)
                    p.returncode = os.waitstatus_to_exitcode(status)
                    usages.append(usage); codes.append(p.returncode)
                end.append(time.monotonic())
            finally: done.set()
        reaper = threading.Thread(target=reap, daemon=True); reaper.start()
        next_gpu = 0.0
        while not done.is_set():
            now = time.monotonic()
            rss = swap = threads = 0
            for p in children:
                status = proc_numbers(Path(f'/proc/{p.pid}/status'))
                rss += status.get('VmRSS', 0); swap += status.get('VmSwap', 0)
                threads += status.get('Threads', 0)
                for key, value in proc_numbers(Path(f'/proc/{p.pid}/io')).items():
                    io_max[p.pid, key] = max(io_max.get((p.pid, key), 0), value)
            peak_rss = max(peak_rss, rss); peak_swap = max(peak_swap, swap)
            peak_threads = max(peak_threads, threads)
            if now >= next_gpu:
                samples.append((gpu_value('gpu_busy_percent'), gpu_value('mem_info_vram_used')))
                next_gpu = now + 1.0
            done.wait(SAMPLE_SECONDS)
        reaper.join()
        for t in readers: t.join()
    except BaseException:
        for p in children:
            if p.returncode is None:
                try: p.kill()
                except ProcessLookupError: pass
        for p in children:
            if p.returncode is None:
                try: p.wait()
                except ChildProcessError: pass
        raise
    if any(codes):
        errors = ' | '.join(captured.get(f'err{i}', b'').decode(errors='replace').strip()
                            for i in range(len(children)))
        raise RuntimeError(f'Pipeline failed with {codes}: {errors}')
    def peak_gpu(index):
        values = [s[index] for s in samples if s[index] is not None]
        return max(values) if values else None
    def sum_io(key):
        values = [v for (pid, k), v in io_max.items() if k == key]
        return sum(values) if values else None
    return dict(end=end[0], output=captured.get('out'),
                cpu_user_seconds=sum(u.ru_utime for u in usages),
                cpu_system_seconds=sum(u.ru_stime for u in usages),
                peak_rss_kib=max([peak_rss] + [u.ru_maxrss for u in usages]),
                peak_swap_kib_sampled=peak_swap, peak_threads_sampled=peak_threads,
                disk_read_bytes_sampled=sum_io('read_bytes'), disk_write_bytes_sampled=sum_io('write_bytes'),
                gpu_system_busy_peak_percent=peak_gpu(0), gpu_system_vram_peak_bytes=peak_gpu(1))


def benchmark_system(root):
    start = time.monotonic(); cpu_start = resource.getrusage(resource.RUSAGE_SELF)
    listing, info = inventory(root)
    cpu_end = resource.getrusage(resource.RUSAGE_SELF)
    tar = ['tar', '-C', str(root), '--format=gnu', '--hard-dereference', '--no-recursion',
           '--null', '-T', '-', '-cf', '-']
    result = run_processes([tar, ['gzip', '-6', '-c']], listing, count_output=True)
    seconds = result.pop('end') - start
    size = result.pop('output')
    result['cpu_user_seconds'] += cpu_end.ru_utime - cpu_start.ru_utime
    result['cpu_system_seconds'] += cpu_end.ru_stime - cpu_start.ru_stime
    return dict(**info, **result, seconds=seconds, archive_bytes=size, unarchivable_paths=None)


def benchmark_adapack(root, binary, files, blocks):
    start = time.monotonic()
    cmd = [str(binary), 'measure', str(root), '--file-workers', str(files),
           '--block-workers', str(blocks), '--skip-symlinks']
    result = run_processes([cmd])
    seconds = result.pop('end') - start
    data = json.loads(result.pop('output'))
    return dict(**result, seconds=seconds, **{k: data[k] for k in
                ('files', 'directories', 'original_bytes', 'archive_bytes', 'unarchivable_paths')},
                skipped_symlinks=None)


def cpu_name():
    try:
        for line in Path('/proc/cpuinfo').read_text().splitlines():
            if line.startswith('model name'): return line.split(':', 1)[1].strip()
    except OSError: pass
    return platform.machine()


def machine_info():
    mem = proc_numbers(Path('/proc/meminfo'))
    binary = ROOT / 'target/release/adapack'
    return dict(os=platform.platform(), python=platform.python_version(), cpu=cpu_name(),
                compressor_sha256=hashlib.sha256(binary.read_bytes()).hexdigest(),
                logical_cpus=len(os.sched_getaffinity(0)),
                ram_gib=round(mem.get('MemTotal', 0) / 1024**2, 2),
                gzip=subprocess.check_output(['gzip', '--version'], text=True).splitlines()[0],
                tar=subprocess.check_output(['tar', '--version'], text=True).splitlines()[0])


def label_folders(folders):
    labels, used = [], set()
    for path in folders:
        label = path.name or 'root'
        if sum(p.name == path.name for p in folders) > 1: label = f'{path.parent.name}/{label}'
        if label in used: label = f'{label} ({len(labels)+1})'
        used.add(label); labels.append(label)
    return labels


def summaries(rows):
    groups = {}
    for row in rows: groups.setdefault((row['folder'], row['method']), []).append(row)
    out = {}
    for key, values in groups.items():
        numeric = ('seconds', 'cpu_user_seconds', 'cpu_system_seconds', 'peak_rss_kib',
                   'peak_swap_kib_sampled', 'peak_threads_sampled', 'archive_bytes', 'original_bytes',
                   'files', 'directories', 'disk_read_bytes_sampled', 'disk_write_bytes_sampled',
                   'gpu_system_busy_peak_percent', 'gpu_system_vram_peak_bytes', 'unarchivable_paths',
                   'skipped_symlinks')
        med = {}
        for field in numeric:
            v = [r[field] for r in values if r.get(field) is not None]
            med[field] = statistics.median(v) if v else None
        med['runs'] = len(values)
        out[key] = med
    return out


def size_text(value):
    if value is None: return 'Unavailable'
    for unit, scale in [('GiB', 2**30), ('MiB', 2**20), ('KiB', 2**10)]:
        if value >= scale: return f'{value/scale:.2f} {unit}'
    return f'{value:.0f} B'


def time_text(value):
    return f'{value*1000:.1f} ms' if value < 1 else f'{value:.2f} s'


def write_reports(out, rows, labels, machine, args):
    (out / 'results.json').write_text(json.dumps(dict(machine=machine, settings={
        'repeats': args.repeats, 'file_workers': args.file_workers, 'block_workers': args.block_workers,
        'alternate_order': args.alternate_order}, runs=rows), indent=2) + '\n')
    if rows:
        with (out / 'metrics.csv').open('w', newline='') as f:
            writer = csv.DictWriter(f, fieldnames=list(rows[0])); writer.writeheader(); writer.writerows(rows)
    stats = summaries(rows)
    lines = ['# Compression showcase', '',
             f"{machine['cpu']} · {machine['logical_cpus']} logical CPUs · {machine['ram_gib']} GiB RAM", '',
             f"System uses GNU tar + gzip level 6. Adapack uses Zstandard level 3 with "
             f"{args.file_workers} file and {args.block_workers} block workers. Values are medians of completed runs.", '',
             '| Folder | Original | gzip time | Adapack time | Speedup | gzip size | Adapack size | Adapack vs gzip size |',
             '|---|---:|---:|---:|---:|---:|---:|---:|']
    cards = []
    for name in labels:
        a, b = stats.get((name, 'gzip')), stats.get((name, 'adapack'))
        if not a or not b: continue
        speed = a['seconds'] / b['seconds'] if b['seconds'] else 0
        delta = 100 * (b['archive_bytes'] / a['archive_bytes'] - 1) if a['archive_bytes'] else 0
        lines.append(f"| {name} | {size_text(a['original_bytes'])} | {time_text(a['seconds'])} | "
                     f"{time_text(b['seconds'])} | {speed:.2f}× | {size_text(a['archive_bytes'])} | "
                     f"{size_text(b['archive_bytes'])} | {delta:+.1f}% |")
        cards.append((name, a, b))
    lines += ['', '## Resource usage', '',
              '| Folder | gzip CPU s | Adapack CPU s | gzip peak RSS | Adapack peak RSS | '
              'gzip disk reads | Adapack disk reads | gzip GPU peak* | Adapack GPU peak* |',
              '|---|---:|---:|---:|---:|---:|---:|---:|---:|']
    for name, a, b in cards:
        cpu = lambda x: x['cpu_user_seconds'] + x['cpu_system_seconds']
        gpu = lambda x: f"{x['gpu_system_busy_peak_percent']:.0f}%" if x['gpu_system_busy_peak_percent'] is not None else 'Unavailable'
        lines.append(f"| {name} | {cpu(a):.2f} | {cpu(b):.2f} | "
                     f"{a['peak_rss_kib']/1024:.1f} MiB | {b['peak_rss_kib']/1024:.1f} MiB | "
                     f"{size_text(a['disk_read_bytes_sampled'])} | {size_text(b['disk_read_bytes_sampled'])} | "
                     f"{gpu(a)} | {gpu(b)} |")
    lines += ['', '* GPU busy is a system-wide sampled value and cannot be attributed to either compressor.']
    lines += ['', '## Method and limitations', '',
              'No archives or compressed spools are stored. gzip output is counted as a stream. '
              'Adapack size is projected from compressed blocks and container headers. '
              'Adapack timing excludes archive and spool writes, while gzip includes tar serialization. '
              'System timing includes the directory inventory. These are compression-only comparisons.', '',
              'Symbolic links are skipped by both methods. Hard-linked files are stored separately. '
              'RSS is an approximate sampled process-tree sum and can double-count shared pages. '
              'The benchmark driver and its file-list memory are excluded from RSS. '
              'CPU seconds include user and system time. GPU counters are system-wide and cannot be '
              'attributed to compression. Disk I/O counters are sampled and cache dependent.', '',
              'By default gzip runs first in each pair, which can warm the filesystem cache for Adapack. '
              'Use `--alternate-order` to alternate the order. No restore or integrity test is performed.', '']
    for name, _, b in cards:
        if b['unarchivable_paths']:
            lines.append(f"- {name} has {int(b['unarchivable_paths'])} path(s) rejected by Adapack packing. "
                         'Its projected size is hypothetical until those names are changed.')
    markdown = '\n'.join(lines) + '\n'
    (out / 'RESULTS.md').write_text(markdown)
    esc = html.escape
    body = ['<header><div class="eyebrow">Compression benchmark</div><h1>Compression showcase</h1>',
            f"<p>{esc(machine['cpu'])} · {machine['logical_cpus']} logical CPUs · "
            f"{machine['ram_gib']} GiB RAM</p>",
            f'<p>System tar + gzip versus Adapack with {args.file_workers}/{args.block_workers} workers. '
            f'Medians of up to {args.repeats} runs per method.</p></header>']
    if cards:
        a_time = sum(a['seconds'] for _, a, _ in cards)
        b_time = sum(b['seconds'] for _, _, b in cards)
        a_size = sum(a['archive_bytes'] for _, a, _ in cards)
        b_size = sum(b['archive_bytes'] for _, _, b in cards)
        body.append('<section><h2>Combined results</h2><div class="tiles">'
                    f'<article><small>Time speedup</small><strong>{a_time/b_time:.2f}×</strong>'
                    f'<span>{time_text(a_time)} → {time_text(b_time)}</span></article>'
                    f'<article><small>gzip size</small><strong>{size_text(a_size)}</strong></article>'
                    f'<article><small>Adapack projected size</small><strong>{size_text(b_size)}</strong></article>'
                    '</div><p>Totals sum the per-folder medians.</p></section>')
    for name, a, b in cards:
        body.append(f'<section><h2>{esc(name)}</h2>')
        for title, key in [('Elapsed time', 'seconds'), ('Compressed size', 'archive_bytes')]:
            maximum = max(a[key], b[key], 1e-9)
            body.append(f'<h3>{title}</h3>')
            for label, data, css in [('gzip', a, 'system'), ('Adapack', b, 'ours')]:
                width = 100 * data[key] / maximum
                value = time_text(data[key]) if key == 'seconds' else size_text(data[key])
                body.append(f'<div class="row"><span>{label}</span><div class="track">'
                            f'<div class="bar {css}" style="width:{width:.2f}%"></div></div>'
                            f'<b>{value}</b></div>')
        body.append('<h3>Resources</h3><div class="table-wrap"><table><thead><tr><th>Method</th><th>CPU time</th>'
                    '<th>Avg CPU</th><th>Peak RSS</th><th>Disk reads</th><th>GPU peak*</th></tr></thead><tbody>')
        for label, data in [('gzip', a), ('Adapack', b)]:
            cpu = data['cpu_user_seconds'] + data['cpu_system_seconds']
            busy = data['gpu_system_busy_peak_percent']
            gpu = f'{busy:.0f}%' if busy is not None else 'Unavailable'
            body.append(f'<tr><td>{label}</td><td>{time_text(cpu)}</td>'
                        f'<td>{100*cpu/data["seconds"]:.0f}%</td>'
                        f'<td>{data["peak_rss_kib"]/1024:.1f} MiB</td>'
                        f'<td>{size_text(data["disk_read_bytes_sampled"])}</td><td>{gpu}</td></tr>')
        body.append('</tbody></table></div><p>* GPU busy is system-wide and cannot be attributed to a compressor.</p>'
                    f'<p>{int(a["files"]):,} files · {int(a["directories"]):,} directories · '
                    f'{size_text(a["original_bytes"])} original · {a["skipped_symlinks"]} links skipped</p>')
        if b['unarchivable_paths']:
            body.append(f'<p class="warning">{int(b["unarchivable_paths"])} path(s) cannot be packed by Adapack. '
                        'Its size is hypothetical until those names are changed.</p>')
        body.append('</section>')
    body.append('<h2>Method and limitations</h2><pre>' + esc('\n'.join(lines[lines.index('## Method and limitations')+2:])) + '</pre>')
    (out / 'report.html').write_text('''<!doctype html><html lang="en"><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>Compression showcase</title>
<style>body{font:16px system-ui,sans-serif;max-width:850px;margin:40px auto;padding:0 18px;color:#182433;background:#f5f7fa}header{padding:12px 0}section{background:white;border:1px solid #dce3eb;border-radius:12px;padding:18px 22px;margin:16px 0}h1,h2,h3{margin:0 0 12px}h1{font-size:2.4rem;letter-spacing:-.04em}.eyebrow{font-size:12px;font-weight:700;text-transform:uppercase;letter-spacing:.14em;color:#167e72}h3{font-size:14px;margin-top:18px;color:#526477}.row{display:grid;grid-template-columns:70px 1fr 100px;align-items:center;gap:10px;margin:7px 0}.track{background:#e9edf3;border-radius:5px;height:14px}.bar{height:14px;border-radius:5px}.system{background:#718096}.ours{background:#167e72}b{text-align:right}.tiles{display:grid;grid-template-columns:repeat(auto-fit,minmax(150px,1fr));gap:12px}article{background:#eef5f4;border-radius:8px;padding:12px}article strong,article span,article small{display:block}article strong{font-size:1.5rem}.table-wrap{overflow-x:auto}table{border-collapse:collapse;width:100%;font-size:14px}th,td{text-align:right;padding:7px;border-bottom:1px solid #e3e8ef}th:first-child,td:first-child{text-align:left}.warning{color:#8a4b08}pre{white-space:pre-wrap;font:inherit;line-height:1.5}@media(max-width:480px){.row{grid-template-columns:55px 1fr 85px;gap:5px}section{padding:14px}}</style><body>''' + '\n'.join(body) + '</body></html>')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--folder', type=Path, action='append', help='Override the editable list; repeat for multiple folders')
    parser.add_argument('--repeats', type=int, default=3)
    parser.add_argument('--file-workers', type=int, default=4)
    parser.add_argument('--block-workers', type=int, default=2)
    parser.add_argument('--output', type=Path, help='New report directory outside all source folders')
    parser.add_argument('--no-build', action='store_true', help='Use the existing release binary')
    parser.add_argument('--alternate-order', action='store_true', help='Alternate which method runs first')
    args = parser.parse_args()
    if args.repeats < 1 or not (1 <= args.file_workers <= 64 and 1 <= args.block_workers <= 64):
        parser.error('repeats must be positive and workers must be between 1 and 64')
    folders = [p.expanduser().absolute() for p in (args.folder or FOLDERS)]
    for p in folders:
        if p.is_symlink() or not p.is_dir(): parser.error(f'Not a non-symlink directory: {p}')
    for command in ('tar', 'gzip'):
        if not shutil.which(command): parser.error(f'{command} is required')
    output_parent = args.output.absolute().parent if args.output else RESULTS
    if any(output_parent.resolve().is_relative_to(p.resolve()) for p in folders):
        parser.error('Report directory must be outside the source folders; use --output')
    binary = ROOT / 'target/release/adapack'
    if not args.no_build:
        env = os.environ.copy()
        cache = ROOT / '.cargo-home'
        if cache.is_dir(): env['CARGO_HOME'] = str(cache)
        subprocess.run(['cargo', 'build', '--release', '--locked', '--offline',
                        '--manifest-path', str(ROOT / 'Cargo.toml')], check=True, env=env)
    if not binary.is_file(): parser.error('Release binary missing; build it first')
    if args.output:
        out = args.output.absolute(); out.mkdir(parents=True, exist_ok=False)
    else:
        RESULTS.mkdir(parents=True, exist_ok=True)
        out = Path(tempfile.mkdtemp(prefix='showcase-results-', dir=RESULTS))
    labels = label_folders(folders); machine = machine_info(); rows = []
    print(f'Reports: {out}', flush=True)
    for index, (root, label) in enumerate(zip(folders, labels)):
        for repeat in range(1, args.repeats + 1):
            methods = ['gzip', 'adapack']
            if args.alternate_order and (index + repeat) % 2 == 0: methods.reverse()
            for method in methods:
                print(f'{label} · {method} · run {repeat}/{args.repeats}', flush=True)
                data = benchmark_system(root) if method == 'gzip' else benchmark_adapack(root, binary, args.file_workers, args.block_workers)
                row = dict(folder=label, method=method, repeat=repeat, **data)
                rows.append(row); write_reports(out, rows, labels, machine, args)
                print(f"  {time_text(data['seconds'])} · {size_text(data['archive_bytes'])}", flush=True)
            pair = [r for r in rows if r['folder'] == label and r['repeat'] == repeat]
            if len({(r['files'], r['directories'], r['original_bytes']) for r in pair}) != 1:
                raise RuntimeError(f'Source changed or methods saw different files: {label}')
    print(f'Completed. Open {out / "report.html"}', flush=True)


if __name__ == '__main__':
    main()
