"""Compare isolated 4K CPU and peak RSS samples on a single macOS runner."""
import argparse
import json
import os
from pathlib import Path
import re
import statistics
import subprocess


def sample(binary, profile, workload):
    proc = subprocess.run(
        ["/usr/bin/time", "-l", binary, "--profile", profile, "3840", "2160",
         "desktop", "60", workload],
        env=dict(os.environ, LC_ALL="C", RAYON_NUM_THREADS="3"),
        text=True, check=True, capture_output=True,
    )
    data = json.loads(proc.stdout)
    rss = re.search(r"(\d+)\s+maximum resident set size", proc.stderr)
    if not rss or data["warm_median_ms"] <= 0 or int(rss[1]) == 0:
        raise ValueError("Missing benchmark measurements")
    return data["warm_median_ms"], int(rss[1]) / 1048576


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate")
    parser.add_argument("--base")
    args = parser.parse_args()
    rows = ["| 4K workload | Revision | Median ms | Peak RSS MiB |",
            "|---|---|---:|---:|"]
    failed = []
    for profile in ("balanced", "chroma-detail"):
        for mode in ("damage-moving", "damage-hinted-moving", "damage-hinted-full-motion"):
            label = f"{profile} {mode}"
            runs = {"candidate": args.candidate}
            if args.base:
                runs["base"] = args.base
            results = {name: [] for name in runs}
            for i in range(3):
                for name in (list(runs) if i % 2 == 0 else list(reversed(runs))):
                    results[name].append(sample(runs[name], profile, mode))
            stats = {}
            for name, values in results.items():
                ms = statistics.median(v[0] for v in values)
                rss = max(v[1] for v in values)
                stats[name] = ms, rss
                rows.append(f"| {label} | {name} | {ms:.3f} | {rss:.1f} |")
            if args.base:
                old_ms, old_rss = stats["base"]
                ms, rss = stats["candidate"]
                if ms > old_ms * 1.75 + 0.35:
                    failed.append(f"{label} CPU time")
                if rss > old_rss * 1.30 + 16:
                    failed.append(f"{label} peak RSS")
    report = "\n".join(rows) + "\n"
    print(report)
    if "GITHUB_STEP_SUMMARY" in os.environ:
        with Path(os.environ["GITHUB_STEP_SUMMARY"]).open("a") as summary:
            summary.write(report)
    if failed:
        raise SystemExit("Regression detected in " + ", ".join(failed))


if __name__ == "__main__":
    main()
