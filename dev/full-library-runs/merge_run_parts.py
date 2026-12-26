"""Joins the job results of a full-library-correctness.yml run into one OUT_DIR (its job `report`).

usage: python -X utf8 dev/full-library-runs/merge_run_parts.py <parts dir> <out dir>
<parts dir> holds the jobs' artifacts: part-tools, part-correctness, part-speed-0, part-speed-1, ...
- The index build logs and machine.txt of the result are part-speed-0's (they win over part-correctness);
  the other speed runners' logs are kept beside them as <name>-runner<n>.log, so a failed unit stays visible.
- Each speed runner timed its share of the queries (SPEED_PART) into sb-<set>-<engine>-part<I>of<K>: these
  become one sb-<set>-<engine> (search_report.merge), or one without a report when a query is missing.
Exit 1 when a report is not whole.
"""
import shutil
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import search_report


def main(parts, out):
    parts, out = Path(parts), Path(out)
    (out / "logs").mkdir(parents=True, exist_ok=True)
    for name in ("part-tools", "part-correctness"):
        if (parts / name).is_dir():
            shutil.copytree(parts / name, out, dirs_exist_ok=True)
    speed = sorted(parts.glob("part-speed-*"), key=lambda p: int(p.name.rsplit("-", 1)[1]))
    shares = {}  # sb-<set>-<engine> -> its directories, one per runner
    for p in reversed(speed):
        n = int(p.name.rsplit("-", 1)[1])
        for f in p.iterdir():
            if f.is_dir() and f.name.startswith("sb-"):
                shares.setdefault(f.name.split("-part")[0], []).append(f)
            elif f.is_dir() and f.name == "logs":
                for log in f.iterdir():
                    own = n == 0 or "-part" in log.stem
                    shutil.copy2(log, out / "logs" / (log.name if own else f"{log.stem}-runner{n + 1}{log.suffix}"))
            elif f.is_dir():
                shutil.copytree(f, out / f.name, dirs_exist_ok=True)
            else:
                shutil.copy2(f, out / f.name)
    rc = 0
    for name, dirs in sorted(shares.items()):
        shutil.rmtree(out / name, ignore_errors=True)  # part-correctness's: one run per query, for the hit counts
        (out / name).mkdir()
        for d in dirs:
            for log in d.glob("search-*.log"):
                shutil.copy2(log, out / name)
        rc |= search_report.merge(out / name, dirs)
    return rc


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:3]))
