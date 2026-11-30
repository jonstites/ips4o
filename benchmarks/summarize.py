#!/usr/bin/env python3
"""Summarize benchmark CSVs as GitHub-Flavored Markdown tables.

Reads one or more CSV files written by the `benchmarks` runner and prints a
concise Markdown summary suitable for `$GITHUB_STEP_SUMMARY` or terminal view.
Focuses on the primary sorters (`ips4o`, `std_unstable`, `cpp_ips4o` and their
`_par` counterparts); other sorters in full-sweep CSVs are ignored. Per-size
rows show selected key sizes (geomean across distributions), while the bold
`geomean` row aggregates over all sizes present in the CSV.

    python3 benchmarks/summarize.py results/*.csv
"""

import argparse
import csv
import math
import sys
from collections import defaultdict
from pathlib import Path

TYPE_ORDER = ["u64", "f64", "pair", "record100", "string", "proto"]
DIST_ORDER = [
    "uniform",
    "exponential",
    "almost_sorted",
    "root_dup",
    "two_dup",
    "eight_dup",
    "sorted",
    "reverse_sorted",
    "all_equal",
]
BUILD_ORDER = ["generic", "native"]

SEQ_SORTERS = ("ips4o", "std_unstable", "cpp_ips4o")
PAR_SORTERS = ("ips4o_par", "rayon_par", "cpp_ips4o_par")
KEY_SIZES = {1 << 16, 1 << 20, 1 << 24, 1 << 26, 1 << 28}


def ordered(items, preferred):
    seen = set(items)
    return [x for x in preferred if x in seen] + sorted(seen - set(preferred))


def fmt_size(n):
    if n > 0 and (n & (n - 1)) == 0:
        return f"2^{n.bit_length() - 1}"
    return str(n)


def fmt_val(v):
    return f"{v:.3f}" if v is not None else "—"


def fmt_ratio(r):
    return f"{r:.2f}x" if r is not None else "—"


def geomean(values):
    positive = [v for v in values if v is not None and v > 0]
    if not positive:
        return None
    return math.exp(sum(math.log(v) for v in positive) / len(positive))


def paired_geomean_ratio(rows, num_key, den_key):
    ratios = []
    for row in rows:
        a = row.get(num_key)
        b = row.get(den_key)
        if a is not None and b is not None and a > 0 and b > 0:
            ratios.append(a / b)
    return geomean(ratios)


def pick_sizes(sizes):
    if len(sizes) <= 4:
        return list(sizes)
    picked = [n for n in sizes if n in KEY_SIZES]
    if sizes[-1] not in picked:
        picked.append(sizes[-1])
    return picked or list(sizes)


def load(paths):
    # seq[build][elem_type][(dist, n)][sorter] = ns_per_n_log_n
    # par[(build, threads)][elem_type][(dist, n)][sorter] = ns_per_n_log_n
    seq = defaultdict(lambda: defaultdict(lambda: defaultdict(dict)))
    par = defaultdict(lambda: defaultdict(lambda: defaultdict(dict)))
    row_count = 0

    for path in paths:
        with open(path, newline="") as f:
            for row in csv.DictReader(f):
                build = row.get("build") or "unknown"
                elem_type = row["type"]
                dist = row["distribution"]
                n = int(row["n"])
                sorter = row["sorter"]
                threads = int(row.get("threads", 1))
                val = float(row["ns_per_n_log_n"])
                row_count += 1
                if sorter in PAR_SORTERS or sorter.endswith("_par"):
                    par[(build, threads)][elem_type][(dist, n)][sorter] = val
                else:
                    seq[build][elem_type][(dist, n)][sorter] = val

    return seq, par, row_count


def render_table(headers, rows, right_align_from=2):
    lines = []
    lines.append("| " + " | ".join(headers) + " |")
    seps = [
        "---:" if i >= right_align_from else ":---"
        for i in range(len(headers))
    ]
    lines.append("| " + " | ".join(seps) + " |")
    for r in rows:
        lines.append("| " + " | ".join(r) + " |")
    return "\n".join(lines)


def summarize_group(title, by_type, sorters, ratio_labels):
    """Emit overview (geomean over dists per size + overall) and largest-n breakdown."""
    primary, baseline, cpp = sorters
    r1_label, r2_label = ratio_labels
    out = [f"## {title}", ""]

    overview_rows = []
    detail_rows = []

    for elem_type in ordered(by_type.keys(), TYPE_ORDER):
        points = by_type[elem_type]
        sizes = sorted({n for (_, n) in points})
        selected = pick_sizes(sizes)

        for n in selected:
            group = [vals for (_, sz), vals in points.items() if sz == n]
            overview_rows.append([
                elem_type,
                f"`{fmt_size(n)}`",
                fmt_val(geomean(g.get(primary) for g in group)),
                fmt_val(geomean(g.get(baseline) for g in group)),
                fmt_val(geomean(g.get(cpp) for g in group)),
                fmt_ratio(paired_geomean_ratio(group, primary, baseline)),
                fmt_ratio(paired_geomean_ratio(group, primary, cpp)),
            ])

        if len(sizes) > 1:
            all_groups = list(points.values())
            overview_rows.append([
                f"**{elem_type}**",
                "**geomean**",
                f"**{fmt_val(geomean(g.get(primary) for g in all_groups))}**",
                f"**{fmt_val(geomean(g.get(baseline) for g in all_groups))}**",
                f"**{fmt_val(geomean(g.get(cpp) for g in all_groups))}**",
                f"**{fmt_ratio(paired_geomean_ratio(all_groups, primary, baseline))}**",
                f"**{fmt_ratio(paired_geomean_ratio(all_groups, primary, cpp))}**",
            ])

        # Per-distribution breakdown at the largest available size for each dist.
        dists = ordered({d for (d, _) in points}, DIST_ORDER)
        for dist in dists:
            max_n = max(n for (d, n) in points if d == dist)
            vals = points[(dist, max_n)]
            p_val = vals.get(primary)
            b_val = vals.get(baseline)
            c_val = vals.get(cpp)
            r1 = (p_val / b_val) if (p_val and b_val) else None
            r2 = (p_val / c_val) if (p_val and c_val) else None
            detail_rows.append([
                elem_type,
                dist,
                f"`{fmt_size(max_n)}`",
                fmt_val(p_val),
                fmt_val(b_val),
                fmt_val(c_val),
                fmt_ratio(r1),
                fmt_ratio(r2),
            ])

    out.append(
        render_table(
            ["Type", "Size", primary, baseline, cpp, r1_label, r2_label],
            overview_rows,
            right_align_from=2,
        )
    )
    out.append("")

    if detail_rows:
        out.append("<details>")
        out.append("<summary>Per-distribution breakdown (largest size per type)</summary>")
        out.append("")
        out.append(
            render_table(
                ["Type", "Distribution", "Size", primary, baseline, cpp, r1_label, r2_label],
                detail_rows,
                right_align_from=3,
            )
        )
        out.append("")
        out.append("</details>")
        out.append("")

    return "\n".join(out)


def summarize_native_vs_generic(seq):
    if "generic" not in seq or "native" not in seq:
        return ""
    gen_types = seq["generic"]
    nat_types = seq["native"]
    common_types = ordered(set(gen_types) & set(nat_types), TYPE_ORDER)
    if not common_types:
        return ""

    rows = []
    for elem_type in common_types:
        gen_pts = gen_types[elem_type]
        nat_pts = nat_types[elem_type]
        common_keys = sorted(set(gen_pts) & set(nat_pts), key=lambda k: (k[1], k[0]))
        if not common_keys:
            continue
        sizes = sorted({n for (_, n) in common_keys})
        selected = pick_sizes(sizes)

        def make_row(label_type, label_size, keys, bold=False):
            gen_ips = geomean(gen_pts[k].get("ips4o") for k in keys)
            nat_ips = geomean(nat_pts[k].get("ips4o") for k in keys)
            ips_r = geomean(
                nat_pts[k]["ips4o"] / gen_pts[k]["ips4o"]
                for k in keys
                if gen_pts[k].get("ips4o") and nat_pts[k].get("ips4o")
            )
            std_r = geomean(
                nat_pts[k]["std_unstable"] / gen_pts[k]["std_unstable"]
                for k in keys
                if gen_pts[k].get("std_unstable") and nat_pts[k].get("std_unstable")
            )
            cpp_r = geomean(
                nat_pts[k]["cpp_ips4o"] / gen_pts[k]["cpp_ips4o"]
                for k in keys
                if gen_pts[k].get("cpp_ips4o") and nat_pts[k].get("cpp_ips4o")
            )
            cells = [
                label_type,
                label_size,
                fmt_val(gen_ips),
                fmt_val(nat_ips),
                fmt_ratio(ips_r),
                fmt_ratio(std_r),
                fmt_ratio(cpp_r),
            ]
            if bold:
                return [f"**{c}**" for c in cells]
            return cells

        for n in selected:
            keys_n = [k for k in common_keys if k[1] == n]
            rows.append(make_row(elem_type, f"`{fmt_size(n)}`", keys_n))

        if len(sizes) > 1:
            rows.append(make_row(elem_type, "geomean", common_keys, bold=True))

    if not rows:
        return ""

    out = [
        "## Native vs Generic (sequential)",
        "",
        "Ratios are `native / generic` (< `1.00x` means native is faster).",
        "",
        render_table(
            [
                "Type",
                "Size",
                "ips4o (generic)",
                "ips4o (native)",
                "ips4o nat/gen",
                "std nat/gen",
                "cpp nat/gen",
            ],
            rows,
            right_align_from=2,
        ),
        "",
    ]
    return "\n".join(out)


def main():
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("csv", nargs="+", type=Path, help="benchmark CSV file(s)")
    args = parser.parse_args()

    existing = [p for p in args.csv if p.is_file()]
    if not existing:
        print("error: no readable CSV files provided", file=sys.stderr)
        return 1

    seq, par, row_count = load(existing)
    if row_count == 0:
        print("No benchmark rows found.")
        return 0

    sections = [
        "_Metric: median `ns / (n log₂ n)` (lower is better). Ratios `< 1.00x` mean `ips4o` is faster._",
        "",
    ]

    for build in ordered(seq.keys(), BUILD_ORDER):
        sections.append(
            summarize_group(
                f"Sequential ({build})",
                seq[build],
                SEQ_SORTERS,
                ("ips4o / std", "ips4o / cpp"),
            )
        )

    nat_vs_gen = summarize_native_vs_generic(seq)
    if nat_vs_gen:
        sections.append(nat_vs_gen)

    par_keys = sorted(
        par.keys(),
        key=lambda bt: (
            BUILD_ORDER.index(bt[0]) if bt[0] in BUILD_ORDER else len(BUILD_ORDER),
            bt[0],
            -bt[1],
        ),
    )
    for build, threads in par_keys:
        unit = "thread" if threads == 1 else "threads"
        sections.append(
            summarize_group(
                f"Parallel ({build}, {threads} {unit})",
                par[(build, threads)],
                PAR_SORTERS,
                ("ips4o / rayon", "ips4o / cpp"),
            )
        )

    print("\n".join(sections).rstrip())
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
