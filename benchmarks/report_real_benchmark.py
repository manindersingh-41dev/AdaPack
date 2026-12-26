#!/usr/bin/env python3
"""Render a Markdown comparison from a real-folder benchmark results.jsonl."""
import argparse
import json
from pathlib import Path

NAMES = ['College', 'Python_Programs', 'Real_World', 'watch_os', 'AI']
METHODS = ['gzip', 'zstd', 'default', 'f2-b1', 'f4-b1', 'f6-b1', 'f4-b4']


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('directory', type=Path)
    args = p.parse_args()
    rows = [json.loads(line) for line in (args.directory / 'results.jsonl').read_text().splitlines()]
    data = {(r['folder'], r['method']): r for r in rows}
    lines = ['# Compression benchmark', '',
             'Each cell shows elapsed packing time in seconds and archive size in GiB. '
             'Each configuration was run once. Archives were deleted after measurement.', '',
             'System gzip uses level 6. System Zstandard uses level 3 with `--single-thread`. '
             'Both system tools compress a tar stream. Adapack uses its own archive format, '
             'Zstandard and automatic block sizing. All methods omit symbolic links.', '',
             '| Folder | gzip | Single-thread zstd | Adapack default |',
             '|---|---:|---:|---:|']
    def cell(name, method):
        row = data.get((name, method))
        return f"{row['seconds']:.2f} s / {row['archive_bytes']/2**30:.3f} GiB" if row else 'Pending'
    for name in NAMES:
        lines.append('| ' + ' | '.join([name] + [cell(name, m) for m in METHODS[:3]]) + ' |')
    lines += ['', '## Adapack worker configurations', '',
              'F is file workers and B is block workers. Default was F4/B2 in this environment.', '',
              '| Folder | Default | F2/B1 | F4/B1 | F6/B1 | F4/B4 |',
              '|---|---:|---:|---:|---:|---:|']
    for name in NAMES:
        lines.append('| ' + ' | '.join([name] + [cell(name, m) for m in METHODS[2:]]) + ' |')
    lines += ['', 'The archive formats have different metadata and compression boundaries. '
              'Times include writing the archive to disk and do not include a forced disk flush. '
              'Filesystem caching and other system activity can affect single-run timings.', '']
    dest = args.directory / 'RESULTS.md'
    dest.write_text('\n'.join(lines))
    print(dest)


if __name__ == '__main__':
    main()
