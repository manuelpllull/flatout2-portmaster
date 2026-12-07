#!/usr/bin/env python3
"""Checks an R36S run against the frame-rate targets, from the [FO2 FRAMES] lines (FO2_FRAME_STATS=1) of log.txt,
or from frames.csv (FO2_FRAME_STATS=2) for exact percentiles over every race frame.

  frame_targets.py log.txt [frames.csv] [--p50 30 --p90 28 --p99 25] [--skip-races N]

Prints each 600-frame window (FPS percentiles, physics steps per frame, clocks, temperature), so a slowdown over a
long session shows with its cause (CPU limit lowered = throttling), then the verdict. A target is met at 99 % of it:
frame times are taken after the swap, with a few tenths of a millisecond of jitter around the display's refresh.
"""
import argparse
import csv
import math
import re
import sys

NUM = r'(-?\d+(?:\.\d+)?)'
R_LINE = re.compile(r'\[FO2 FRAMES\] (?P<what>[^:]+): (\d+) frames \(' + NUM + r' s\): FPS p50 ' + NUM + r', p90 ' + NUM
                    + r', p99 ' + NUM + r', worst ' + NUM + r';.*?slower than 30/28/25 FPS: ' + NUM + '/' + NUM + '/' + NUM
                    + r' %; physics ' + NUM + r' steps/frame(?:; CPU (-?\d+) MHz \(limit (-?\d+)\), GPU (-?\d+) MHz, load (-?\d+)%, '
                    + NUM + r' C)?')


def pct(sorted_ms, p):
    if not sorted_ms:
        return 0.0
    k = max(1, math.ceil(p / 100.0 * len(sorted_ms)))
    return sorted_ms[k - 1]


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('log')
    ap.add_argument('csv', nargs='?')
    ap.add_argument('--p50', type=float, default=30)
    ap.add_argument('--p90', type=float, default=28)
    ap.add_argument('--p99', type=float, default=25)
    ap.add_argument('--skip-races', type=int, default=0, help='leave out the first N races (warm-up)')
    a = ap.parse_args()

    windows, summary = [], None
    with open(a.log, errors='replace') as f:
        for line in f:
            m = R_LINE.search(line)
            if not m:
                continue
            g = m.groups()
            what = g[0]
            rec = dict(what=what, frames=int(g[1]), secs=float(g[2]), p50=float(g[3]), p90=float(g[4]), p99=float(g[5]),
                       worst=float(g[6]), s30=float(g[7]), s28=float(g[8]), s25=float(g[9]), steps=float(g[10]))
            if g[11] is not None:
                rec.update(cpu=int(g[11]), limit=int(g[12]), gpu=int(g[13]), load=int(g[14]), temp=float(g[15]))
            if 'last 600' in what:
                windows.append(rec)
            elif what.startswith('all races'):
                summary = rec

    print('| window | FPS p50 | p90 | p99 | worst | <30 FPS % | physics steps/frame | CPU MHz (limit) | GPU MHz | C |')
    print('|---|---|---|---|---|---|---|---|---|---|')
    for w in windows:
        print('| %s | %.1f | %.1f | %.1f | %.1f | %.1f | %.2f | %s | %s | %s |' % (
            w['what'], w['p50'], w['p90'], w['p99'], w['worst'], w['s30'], w['steps'],
            '%d (%d)' % (w['cpu'], w['limit']) if 'cpu' in w else '-', w.get('gpu', '-'), w.get('temp', '-')))

    if a.csv:
        races, ms, prev, n = 0, [], 0, 0
        with open(a.csv) as f:
            for row in csv.DictReader(f):
                r = int(row['race'])
                if r and not prev:
                    races += 1
                    n = 0
                prev = r
                if r:
                    n += 1
                    if races > a.skip_races and n > 60:
                        ms.append(float(row['ms']))
        ms.sort()
        if not ms:
            sys.exit('no race frames in ' + a.csv)
        got = dict(p50=1000 / pct(ms, 50), p90=1000 / pct(ms, 90), p99=1000 / pct(ms, 99), frames=len(ms),
                   secs=sum(ms) / 1000, worst=1000 / ms[-1], src='frames.csv, %d races' % max(0, races - a.skip_races))
    elif summary:
        got = dict(summary, src='log, every race since launch')
    elif windows:
        sys.exit('no race ended in this log: give frames.csv (FO2_FRAME_STATS=2) for the verdict')
    else:
        sys.exit('no [FO2 FRAMES] lines: run with FO2_FRAME_STATS=1')

    print('\nVerdict (%s, %d frames, %.0f s, worst frame %.1f FPS):' % (got['src'], got['frames'], got['secs'], got['worst']))
    ok_all = True
    for k in ('p50', 'p90', 'p99'):
        want = getattr(a, k)
        ok = got[k] >= want * 0.99
        ok_all &= ok
        print('  %s: %.1f FPS (target %g) %s' % (k, got[k], want, 'met' if ok else 'NOT met'))
    print('  all targets met' if ok_all else '  targets not met')
    return 0 if ok_all else 1


if __name__ == '__main__':
    sys.exit(main())
