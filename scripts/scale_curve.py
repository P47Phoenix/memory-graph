#!/usr/bin/env python3
"""Issue #108: the tokens-vs-performance curve (docs/spikes/scale-curve.md).

Pure Python, standard library only. Two subcommands:

  units --corpus DIR
      Print the index units in curve order, one per line with the
      cumulative MiB: every repo of the pinned bench corpus smallest first,
      then llvm-project split into its subdirectories (llvm/ and
      llvm/test/ split further), smallest first, so a point is a prefix of
      this list and each point is a superset of the one before.

  report --work DIR [--work DIR2 ...] [--csv OUT] [--svg-dir DIR]
      Read DIR/pNN/{scale.log,readbench.log,sample.csv} for every point of
      every work dir, write the CSV and one SVG chart per metric (tokens on
      a log x-axis).

  grow-units --src DIR --base-units TSV --copies K
      The 20 B extension's unit list (lines org<TAB>dir<TAB>MiB<TAB>cum
      MiB, dirs relative to --src): the base corpus's units in the
      committed order (--base-units, under base/), then the extension
      repos under ext/ smallest first, then salted copies s01..sK of all of
      those (scripts/salt-corpus.py), each copy in its own org scale-sKK.
"""
import argparse
import csv
import math
import os
import re
import sys

SKIP = {".git", "target", "node_modules"}
# Split in this order; each is replaced by its subdirectories.
SPLIT = ["llvm-project", "llvm-project/llvm", "llvm-project/llvm/test",
         "llvm-project/llvm/test/CodeGen"]


def tree_bytes(path):
    total = 0
    for root, dirs, files in os.walk(path):
        dirs[:] = [d for d in dirs if d not in SKIP]
        for f in files:
            try:
                total += os.path.getsize(os.path.join(root, f))
            except OSError:
                pass
    return total


def subdirs(corpus, rel):
    base = os.path.join(corpus, rel) if rel else corpus
    return [(rel + "/" + d) if rel else d
            for d in sorted(os.listdir(base))
            if d not in SKIP and not d.startswith(".")
            and os.path.isdir(os.path.join(base, d))]


def units(corpus):
    """Groups smallest first: plain repos, then each split level."""
    out = []
    levels = [""] + SPLIT
    for i, rel in enumerate(levels):
        nxt = levels[i + 1] if i + 1 < len(levels) else None
        group = [(u, tree_bytes(os.path.join(corpus, u)))
                 for u in subdirs(corpus, rel) if u != nxt]
        out += sorted((g for g in group if g[1] > 0), key=lambda g: (g[1], g[0]))
    return out


def cmd_units(a):
    cum = 0
    for u, b in units(a.corpus):
        cum += b
        print(f"{u}\t{b / 2**20:.1f}\t{cum / 2**20:.1f}")


def cmd_grow_units(a):
    real = []
    for line in open(a.base_units, encoding="utf-8"):
        f = line.rstrip("\n").split("\t")
        if f and f[0]:
            real.append(("base/" + f[0], float(f[1])))
    ext = os.path.join(a.src, "ext")
    group = [("ext/" + u, tree_bytes(os.path.join(ext, u)) / 2**20) for u in subdirs(ext, "")]
    group = sorted((g for g in group if g[1] > 0), key=lambda g: (g[1], g[0]))
    if a.keep:
        # Repos added later go after the ones a grown store already holds.
        old = [l.split("\t")[1] for l in open(a.keep, encoding="utf-8")
               if l.split("\t")[0] == "scale" and l.split("\t")[1].startswith("ext/")]
        group = ([g for u in old for g in group if g[0] == u]
                 + [g for g in group if g[0] not in old])
    real += group
    cum = 0.0
    for k in range(a.copies + 1):
        org, pre = ("scale", "") if k == 0 else (f"scale-s{k:02}", f"s{k:02}/")
        for u, mib in real:
            cum += mib
            print(f"{org}\t{pre}{u}\t{mib:.1f}\t{cum:.1f}")


def grab(pat, text, conv=float, default=None):
    m = re.search(pat, text)
    return conv(m.group(1)) if m else default


def parse_point(d):
    row = {"point": os.path.basename(d)}
    s = open(os.path.join(d, "scale.log"), encoding="utf-8", errors="replace").read()
    row["units"] = len([l for l in open(os.path.join(d, "units.txt")) if l.strip()])
    row["source_bytes"] = grab(r"source: (\d+) bytes", s, int)
    row["tokens"] = grab(r"indexed: (\d+) tokens", s, int)
    row["files"] = grab(r"tokens, (\d+) files", s, int)
    row["db_bytes"] = grab(r"; db (\d+) B", s, int)
    row["bytes_per_token"] = row["db_bytes"] / row["tokens"]
    # A grown point (scale-curve-grow.ps1) says so; its times are cumulative.
    row["grown"] = 1 if "grow: checkpoint" in s else 0
    emb = grab(r"embedded ingest: ([\d.]+) s", s)
    one = grab(r"1-node ingest via --server: ([\d.]+) s", s)
    three = grab(r"3-node ingest via the leader: ([\d.]+) s", s)
    t = row["tokens"]
    row["embedded_tok_s"] = t / emb
    row["node1_tok_s"] = t / one if one else None
    row["node3_tok_s"] = t / three if three else None
    row["node1_share"] = emb / one if one else None
    row["node3_share"] = emb / three if three else None
    row["reopen_s"] = grab(r"reopen: ([\d.]+) s", s)
    # The one-node server refused the write (its --min-free-disk guard).
    row["node1_refused"] = 1 if "disk full: write refused" in s and one is None else 0
    row["snapshot_build_s"] = grab(r"snapshot build: ([\d.]+) s", s)
    row["learner_install_s"] = grab(r"applied \d+ after ([\d.]+) s", s)
    row["log_replay_s"] = grab(r"profile 1-node node 1: .*apply ([\d.]+) s", s)
    row["store_bytes_1node"] = (grab(r"after snapshot\+purge: log_bytes=\d+ store_bytes=(\d+)", s, int)
                                or grab(r"1-node status: log_bytes=\d+ store_bytes=(\d+)", s, int))
    row["log_bytes_after_purge"] = grab(r"after snapshot\+purge: log_bytes=(\d+)", s, int)
    # Automatic snapshot builds during each ingest (copy mode rebuilds a
    # full store copy every max(1 GiB, 10% of the store) of log).
    i1 = s.find("1-node ingest via --server")
    i2 = s.find("snapshot transfer + install")
    i3 = s.find("3-node ingest via the leader")
    for name, seg in (("node1", s[:i1]), ("node3", s[i2:i3] if i3 > 0 else "")):
        took = [int(x) for x in re.findall(r"snapshot built index=\d+ took_ms=(\d+)", seg)]
        row[f"{name}_auto_snapshots"] = len(took)
        row[f"{name}_auto_snapshot_s"] = sum(took) / 1e3
    row["install_over_replay"] = (row["learner_install_s"] / row["log_replay_s"]
                                  if row["log_replay_s"] and row["learner_install_s"] else None)
    rb_path = os.path.join(d, "readbench.log")
    if os.path.exists(rb_path):
        r = open(rb_path, encoding="utf-8", errors="replace").read()
        row["readbench_tok_s"] = grab(r"ingest_tokens_per_sec=(\d+)", r, float)
        row["readbench_reopen_s"] = grab(r"reopen_secs=([\d.]+)", r)
        m = re.search(r"\| warm x\d+, timing off \| \d+ \| ([\d.]+) \| ([\d.]+) \|", r)
        if m:
            row["q_mixed_p50"], row["q_mixed_p95"] = float(m.group(1)), float(m.group(2))
        worst, worst_c = 0.0, None
        for m in re.finditer(r"scale query: class=(\S+) n=\d+ p50_ms=([\d.]+) "
                             r"p95_ms=([\d.]+) p99_ms=([\d.]+)", r):
            c = m.group(1).lower()
            for k, v in zip(("p50", "p95", "p99"), m.groups()[1:]):
                row[f"q_{c}_{k}"] = float(v)
            if float(m.group(3)) > worst:
                worst, worst_c = float(m.group(3)), c
        row["q_worst_p95"] = worst
        row["q_worst_class"] = worst_c
    for name in sorted(n for n in os.listdir(d) if re.fullmatch(r"sample.*\.csv", n)):
        sp = os.path.join(d, name)
        if not os.path.exists(sp):
            continue
        for rec in csv.DictReader(open(sp, encoding="utf-8-sig")):
            v = int(rec["value"])
            if rec["kind"] == "mem":
                k = "readbench" if name == "sample-rb.csv" else rec["name"]
                row[f"peak_ws_{k}"] = max(row.get(f"peak_ws_{k}") or 0, v)
            elif rec["kind"] == "disk" and name in ("sample.csv", "sample-one.csv"):
                row[f"disk_peak_{rec['name'].replace('+', '_')}"] = v
    if row.get("disk_peak_one_learner") and row["store_bytes_1node"]:
        row["transient_over_db"] = row["disk_peak_one_learner"] / row["store_bytes_1node"]
        row["leader_dir_over_db"] = row["disk_peak_one"] / row["store_bytes_1node"]
    return row


# (column, title, unit, limit or None)
CHARTS = [
    ("bytes_per_token", "DB bytes per token", "B/token", None),
    ("db_bytes", "DB size", "bytes", None),
    ("embedded_tok_s", "Embedded ingest", "tokens/s", None),
    ("node1_tok_s", "1-node ingest", "tokens/s", None),
    ("node3_tok_s", "3-node ingest", "tokens/s", None),
    ("node3_share", "3-node ingest share of embedded", "ratio", 0.5),
    ("q_worst_p95", "Worst query class p95", "ms", 100.0),
    ("snapshot_build_s", "Snapshot build", "s", None),
    ("learner_install_s", "Learner install vs log replay", "s", None),
    ("peak_ws_server_leader", "Peak working set, server leader", "bytes", None),
    ("peak_ws_readbench", "Peak working set, embedded readbench", "bytes", None),
    ("reopen_s", "Reopen", "s", None),
    ("transient_over_db", "Transient disk (leader + learner dirs) over DB", "ratio", 2.0),
    ("q_mixed_p95", "Mixed-workload warm p95", "ms", 100.0),
]


def svg_chart(rows, col, title, unit, limit, extra=None):
    pts = [(r["tokens"], r[col]) for r in rows if r.get(col) is not None]
    series = [(col, pts, "#2a6fdb")]
    if extra:
        series.append((extra, [(r["tokens"], r[extra]) for r in rows
                               if r.get(extra) is not None], "#d9822b"))
    W, H, L, R, T, B = 640, 360, 80, 20, 40, 50
    xs = [math.log10(x) for _, p, _ in series for x, _ in p]
    ys = [y for _, p, _ in series for _, y in p] + ([limit] if limit else [])
    if not xs:
        return None
    x0, x1 = math.floor(min(xs) * 2) / 2, math.ceil(max(xs) * 2) / 2
    if x1 <= x0:
        x1 = x0 + 0.5
    y1 = max(ys) * 1.1 or 1
    fx = lambda x: L + (math.log10(x) - x0) / (x1 - x0) * (W - L - R)
    fy = lambda y: H - B - y / y1 * (H - T - B)
    o = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" '
         f'font-family="sans-serif" font-size="11">',
         f'<rect width="{W}" height="{H}" fill="white"/>',
         f'<text x="{W/2}" y="20" text-anchor="middle" font-size="14">{title}</text>',
         f'<line x1="{L}" y1="{H-B}" x2="{W-R}" y2="{H-B}" stroke="#333"/>',
         f'<line x1="{L}" y1="{T}" x2="{L}" y2="{H-B}" stroke="#333"/>']
    e = x0
    while e <= x1 + 1e-9:
        for m in (1, 2, 5):
            v = m * 10 ** math.floor(e)
            if x0 <= math.log10(v) <= x1 and (m == 1 or e == math.floor(e)):
                x = fx(v)
                o.append(f'<line x1="{x:.1f}" y1="{T}" x2="{x:.1f}" y2="{H-B}" stroke="#eee"/>')
                lab = f"{v/1e9:g}B" if v >= 1e9 else f"{v/1e6:g}M"
                o.append(f'<text x="{x:.1f}" y="{H-B+15}" text-anchor="middle">{lab}</text>')
        e += 1
    for i in range(6):
        y = y1 * i / 5
        o.append(f'<line x1="{L}" y1="{fy(y):.1f}" x2="{W-R}" y2="{fy(y):.1f}" stroke="#eee"/>')
        o.append(f'<text x="{L-5}" y="{fy(y)+4:.1f}" text-anchor="end">{fmt(y)}</text>')
    o.append(f'<text x="{W/2}" y="{H-12}" text-anchor="middle">tokens (log scale)</text>')
    o.append(f'<text x="15" y="{H/2}" text-anchor="middle" transform="rotate(-90 15 {H/2})">{unit}</text>')
    if limit:
        o.append(f'<line x1="{L}" y1="{fy(limit):.1f}" x2="{W-R}" y2="{fy(limit):.1f}" '
                 f'stroke="#c00" stroke-dasharray="5,4"/>')
        o.append(f'<text x="{W-R-4}" y="{fy(limit)-4:.1f}" text-anchor="end" fill="#c00">limit {fmt(limit)}</text>')
    for i, (name, p, color) in enumerate(series):
        path = " ".join(f"{fx(x):.1f},{fy(y):.1f}" for x, y in p)
        o.append(f'<polyline points="{path}" fill="none" stroke="{color}" stroke-width="2"/>')
        for x, y in p:
            o.append(f'<circle cx="{fx(x):.1f}" cy="{fy(y):.1f}" r="3" fill="{color}"/>')
        if extra:
            o.append(f'<text x="{L+10}" y="{T+14+14*i}" fill="{color}">{name}</text>')
    o.append("</svg>")
    return "\n".join(o) + "\n"


def fmt(v):
    for div, suf in ((1e9, "G"), (1e6, "M"), (1e3, "k")):
        if abs(v) >= div:
            return f"{v/div:.3g}{suf}"
    return f"{v:.3g}"


# (column, test, description): the #108 limits.
LIMITS = [
    ("q_worst_p95", lambda v: v > 100, "worst query class p95 > 100 ms"),
    ("q_mixed_p95", lambda v: v > 100, "mixed-workload warm p95 > 100 ms"),
    ("node3_share", lambda v: v < 0.5, "3-node ingest < 50% of embedded"),
    ("install_over_replay", lambda v: v > 1, "snapshot install slower than log replay"),
    ("transient_over_db", lambda v: v > 2, "transient disk (leader + learner) > 2x DB"),
]
BEND_COLS = ["db_bytes", "bytes_per_token", "embedded_tok_s", "node1_tok_s", "node3_tok_s",
             "node3_share", "q_worst_p95", "q_mixed_p95", "snapshot_build_s",
             "learner_install_s", "log_replay_s", "peak_ws_server_leader",
             "peak_ws_readbench", "reopen_s", "transient_over_db"]
# A segment bends when its log-log slope departs from the slope fitted
# over the first three points by more than this (an exponent difference).
BEND_SLOPE = 0.25


def slope(p, q):
    return (math.log(q[1]) - math.log(p[1])) / (math.log(q[0]) - math.log(p[0]))


def analyse(rows):
    out = []
    for col, test, desc in LIMITS:
        hit = next((r for r in rows if r.get(col) is not None and test(r[col])), None)
        vals = [r[col] for r in rows if r.get(col) is not None]
        if hit:
            out.append(f"LIMIT {desc}: first crossed at {hit['tokens']/1e6:.0f} M tokens "
                       f"({col}={hit[col]:.3g})")
        else:
            out.append(f"LIMIT {desc}: not crossed up to {rows[-1]['tokens']/1e6:.0f} M "
                       f"(range {min(vals):.3g}..{max(vals):.3g})" if vals else
                       f"LIMIT {desc}: no data")
    for col in BEND_COLS:
        p = [(r["tokens"], r[col]) for r in rows if r.get(col)]
        if len(p) < 4:
            continue
        base = (slope(p[0], p[1]) + slope(p[1], p[2])) / 2
        bend = None
        for i in range(2, len(p) - 1):
            s = slope(p[i], p[i + 1])
            if abs(s - base) > BEND_SLOPE:
                bend = (p[i][0], p[i + 1][0], s)
                break
        segs = ", ".join(f"{slope(p[i], p[i+1]):+.2f}" for i in range(len(p) - 1))
        if bend:
            out.append(f"BEND {col}: base slope {base:+.2f}; bends between "
                       f"{bend[0]/1e6:.0f} M and {bend[1]/1e6:.0f} M (slope {bend[2]:+.2f}); "
                       f"segments {segs}")
        else:
            out.append(f"BEND {col}: none (base slope {base:+.2f}); segments {segs}")
    return out


def cmd_report(a):
    rows = []
    for work in a.work:
        pts = sorted(p for p in os.listdir(work) if re.fullmatch(r"[pg]\d+", p)
                     and os.path.exists(os.path.join(work, p, "scale.log")))
        for p in pts:
            try:
                rows.append(parse_point(os.path.join(work, p)))
            except Exception as e:  # an unfinished point
                print(f"skipping {work}/{p}: {e}", file=sys.stderr)
    rows.sort(key=lambda r: r["tokens"])
    cols = []
    for r in rows:
        cols += [k for k in r if k not in cols]
    with open(a.csv, "w", newline="", encoding="utf-8") as f:
        w = csv.DictWriter(f, fieldnames=cols)
        w.writeheader()
        for r in rows:
            w.writerow({k: ("" if r.get(k) is None else
                            (f"{r[k]:.6g}" if isinstance(r[k], float) else r[k]))
                        for k in cols})
    os.makedirs(a.svg_dir, exist_ok=True)
    for col, title, unit, limit in CHARTS:
        extra = "log_replay_s" if col == "learner_install_s" else None
        svg = svg_chart(rows, col, title, unit, limit, extra)
        if svg:
            with open(os.path.join(a.svg_dir, f"scale-curve-{col}.svg"), "w",
                      encoding="utf-8", newline="\n") as f:
                f.write(svg)
    print(f"{len(rows)} points -> {a.csv}")
    if rows:
        for line in analyse(rows):
            print(line)


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    u = sub.add_parser("units")
    u.add_argument("--corpus", required=True)
    r = sub.add_parser("report")
    r.add_argument("--work", required=True, action="append")
    r.add_argument("--csv", default="docs/spikes/scale-curve.csv")
    r.add_argument("--svg-dir", default="docs/spikes/scale-curve")
    g = sub.add_parser("grow-units")
    g.add_argument("--src", required=True)
    g.add_argument("--base-units", default="docs/spikes/scale-curve-units.tsv")
    g.add_argument("--copies", type=int, default=9)
    g.add_argument("--keep", help="an earlier list whose ext/ order to keep")
    a = ap.parse_args()
    {"units": cmd_units, "report": cmd_report, "grow-units": cmd_grow_units}[a.cmd](a)


if __name__ == "__main__":
    main()
