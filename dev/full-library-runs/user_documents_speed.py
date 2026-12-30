"""What thousands of user documents cost a search of the full library: Otzaria's app's searches
(exact mode, 100 results in pages of 50, with texts and snippets) through the Dart host, in every
state of the user index. Only our engine; ASCII output.

usage:
  python -I -X utf8 dev/full-library-runs/user_documents_speed.py --dart <otzaria_demo exe>
         --lib <native lib> --index <library index> --db <seforim.db> --user-index <dir, WIPED>
         --out <dir> [--docs 7300] [--runs 5]

The documents are generated (otzaria/demo/lib/user_docs_command.dart), written once and used for every
state, in this order:
  none      no user index
  many      in many pieces, as an indexing run leaves them (a commit each 64 MB of text, no merge);
            another process holds the index's update lock meanwhile, so that no open starts the merge
  merging   the same pieces while the background merge the open starts is at work
  one       after that merge: one piece
Rows are query/order/scope: `all` = the library and the documents, `user` = the documents alone.
Every row runs in a fresh process: cold = its first search, on Windows after the system's file cache
was emptied (the log says when that failed), then the median of the warm runs. In `merging` all rows share
one process (a new one would stop the merge): its cold column is a row's first search there.
Writes <out>/user-documents.json, user-documents.md and a log per process.
"""
import argparse
import ctypes as C
import json
import os
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from search_speed_by_type import median, t  # noqa: E402

QUERIES = ("w1-forms", "w3-forms", "w1-plain")
ORDERS = ("generation", "catalogue")
LIBRARY_ROWS = [f"{q}/{o}/all" for q in QUERIES for o in ORDERS]
ROWS = LIBRARY_ROWS + [f"{q}/generation/user" for q in QUERIES]
# a wait from here on is marked: a person feels hundreds of ms, not less
FELT_MS = 200.0
PROCESS_LIMIT_S = 90 * 60


def empty_file_cache():
    """Windows: the modified pages written, then the standby list (the file cache) dropped, so that the
    next reads come from the disk. False where that is not possible."""
    if sys.platform != "win32":
        return False

    class Privileges(C.Structure):
        _fields_ = [("count", C.c_uint32), ("low", C.c_uint32), ("high", C.c_int32), ("attributes", C.c_uint32)]

    advapi, kernel, ntdll = C.WinDLL("advapi32", use_last_error=True), C.WinDLL("kernel32"), C.WinDLL("ntdll")
    kernel.GetCurrentProcess.restype = C.c_void_p
    kernel.CloseHandle.argtypes = [C.c_void_p]
    advapi.OpenProcessToken.argtypes = [C.c_void_p, C.c_uint32, C.POINTER(C.c_void_p)]
    advapi.LookupPrivilegeValueW.argtypes = [C.c_wchar_p, C.c_wchar_p, C.c_void_p]
    advapi.AdjustTokenPrivileges.argtypes = [C.c_void_p, C.c_int32, C.c_void_p, C.c_uint32, C.c_void_p, C.c_void_p]
    ntdll.NtSetSystemInformation.argtypes = [C.c_int32, C.c_void_p, C.c_uint32]
    ntdll.NtSetSystemInformation.restype = C.c_int32
    token = C.c_void_p()
    if not advapi.OpenProcessToken(kernel.GetCurrentProcess(), 0x28, C.byref(token)):  # adjust | query
        return False
    try:
        luid = (C.c_uint32 * 2)()
        if not advapi.LookupPrivilegeValueW(None, "SeProfileSingleProcessPrivilege", luid):
            return False
        wanted = Privileges(1, luid[0], C.c_int32(luid[1]).value, 2)  # enabled
        if not advapi.AdjustTokenPrivileges(token, 0, C.byref(wanted), 0, None, None) or C.get_last_error():
            return False
    finally:
        kernel.CloseHandle(token)
    for command in (3, 4):  # SystemMemoryListInformation: flush the modified list, purge the standby list
        value = C.c_int32(command)
        if ntdll.NtSetSystemInformation(80, C.byref(value), C.sizeof(value)) != 0:
            return False
    return True


def records(cmd, log, env=None):
    """The JSON lines of a demo run; its whole output into `log`."""
    with open(str(log) + ".err", "wb") as err:
        p = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=err, env=env, timeout=PROCESS_LIMIT_S)
    out = p.stdout.decode("utf-8", "replace")
    log.write_text(f"$ {' '.join(map(str, cmd))}\nexit {p.returncode}\n{out}", encoding="utf-8")
    if p.returncode:
        tail = Path(str(log) + ".err").read_text("utf-8", "replace")[-2000:]
        raise SystemExit(f"{log.stem}: exit {p.returncode}\n{tail}".encode("ascii", "replace").decode())
    return [json.loads(x) for x in out.splitlines() if x.startswith("{")]


def summary(runs):
    """One row's runs: the first, and the medians of the others."""
    first, warm = runs[0], runs[1:]
    keys = [k for k in first if k.endswith("_ms")]
    return {"cold": {k: first[k] for k in keys},
            "warm": {k: median([w[k] for w in warm]) for k in keys},
            "warm_max_all_ms": max((w["all_ms"] for w in warm), default=None),
            **{k: first[k] for k in ("hits", "rows", "user_rows", "pdf_rows", "text_units", "truncated")}}


def mark(ms):
    return t(ms) + (" (!)" if ms is not None and ms >= FELT_MS else "")


def report(result):
    made = result["made"]
    lines = ["# Searches with user documents", "",
             f"{made['docs']:,} generated documents (every second one a PDF), {made['lines']:,} lines, {made['text_mb']:,.0f} MB of "
             f"text, {made['commits']} commits, {made['pieces']} pieces, written in {t(made['make_ms'])}; the background merge "
             f"took {t(result['merge_ms'])} beside the searches and left {result['pieces_after_merge']} piece(s). "
             f"Machine: {result['machine'] or 'n/a'}", "",
             "first 50 / all 100 = rows with texts and snippets in the caller's hands, from the call on; of all 100: search = "
             "waiting for hits, rows = reading them. Texts and snippets = the same rows' alone, read again afterwards. "
             "complete = the exact totals. Warm = medians. (!) = " f"{FELT_MS:.0f} ms or more. ", ""]
    if not result["file_cache_emptied"]:
        lines += ["The system's file cache was NOT emptied before the cold runs: cold = a fresh process only.", ""]
    for state, s in result["states"].items():
        lines += [f"## {state}: {s['pieces']} piece(s) of user documents", ""]
        if state == "merging":
            lines += [f"{s['runs_during_merge']} of {s['runs']} searches ran wholly during the merge; the others are left out.", ""]
        lines += ["| row | hits | user / PDF rows of the first 100 | cold: first 50 | cold: all 100 (search + rows) | warm: first 50 | "
                  "warm: all 100 (slowest) | warm: search | warm: rows | library texts / user texts / snippets | "
                  "warm: complete |", "|" + "---|" * 11]
        for name, r in s["rows"].items():
            c, w = r["cold"], r["warm"]
            search = {k: None if v["all_ms"] is None else v["all_ms"] - v["rows_ms"] for k, v in (("c", c), ("w", w))}
            lines.append(f"| {name} | {r['hits']:,}{' (cut)' if r['truncated'] else ''} | {r['user_rows']} / {r['pdf_rows']} | {mark(c['first_ms'])} | "
                         f"{mark(c['all_ms'])} ({t(search['c'])} + {t(c['rows_ms'])}) | {mark(w['first_ms'])} | "
                         f"{mark(w['all_ms'])} ({t(r['warm_max_all_ms'])}) | {t(search['w'])} | {t(w['rows_ms'])} | "
                         f"{t(w['library_texts_ms'])} / {t(w['user_texts_ms'])} / {t(w['snippets_ms'])} | {t(w['complete_ms'])} |")
        lines.append("")
    return "\n".join(lines)


def main():
    ap = argparse.ArgumentParser()
    for a in ("--dart", "--lib", "--index", "--db", "--user-index", "--out"):
        ap.add_argument(a, required=True)
    ap.add_argument("--docs", type=int, default=7300)
    ap.add_argument("--runs", type=int, default=5)
    o = ap.parse_args()
    if o.docs < 1 or o.runs < 1:
        ap.error("--docs and --runs must be positive")
    out = Path(o.out)
    out.mkdir(parents=True, exist_ok=True)
    base = ["--native", o.lib, "--db", o.db, "--index", o.index]
    user = ["--user-index", o.user_index]

    def demo(command, *args):
        return [o.dart, "userdocs", command, *base, *args]

    result = {"machine": os.environ.get("TYPESPEED_MACHINE", ""), "file_cache_emptied": True, "states": {}}

    def fresh_processes(state, rows, index_args):
        """Every row in its own process, then once more with the engine's stage timings (into its log)."""
        done = {}
        for row in rows:
            name = row.replace("/", "-")
            if not empty_file_cache():
                result["file_cache_emptied"] = False
            recs = records(demo("time", *index_args, "--rows", row, "--runs", str(o.runs)), out / f"{state}-{name}.log")
            pieces = next(x["pieces"] for x in recs if "pieces" in x)
            done[row] = summary([x for x in recs if "run" in x])
            records(demo("time", *index_args, "--rows", row, "--runs", "1"), out / f"{state}-{name}-timing.log",
                    env=dict(os.environ, SEFORIM_ENGINE_TIMING="1", SEFORIM_LIBRARY_TIMING="1"))
            print(f"{state} {row}: cold {t(done[row]['cold']['all_ms'])}, warm {t(done[row]['warm']['all_ms'])}", flush=True)
        result["states"][state] = {"pieces": pieces, "rows": done}

    fresh_processes("none", LIBRARY_ROWS, [])
    result["made"] = next(x for x in records(demo("make", *user, "--docs", str(o.docs)), out / "make.log") if "make_ms" in x)
    print(f"documents: {json.dumps(result['made'])}", flush=True)
    if result["made"]["pieces"] < 2:
        raise SystemExit("the documents are in one piece already: too few of them for the states with several")

    holder = subprocess.Popen(demo("hold", *user), stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    try:
        if b"held" not in holder.stdout.readline():
            raise SystemExit("the update lock was not taken")
        fresh_processes("many", ROWS, user)
        if result["states"]["many"]["pieces"] != result["made"]["pieces"]:
            raise SystemExit("the pieces changed while the lock was held")
    finally:
        holder.stdin.close()
        holder.wait(60)

    recs = records(demo("time", *user, "--rows", ",".join(ROWS), "--runs", str(o.runs), "--merging"), out / "merging.log")
    end = next(x for x in recs if "merge_ms" in x)
    result.update(merge_ms=end["merge_ms"], pieces_after_merge=end["pieces_after"])
    runs = [x for x in recs if "run" in x]
    during = [x for x in runs if x["merging"]]
    by_row = {row: [x for x in during if x["row"] == row] for row in ROWS}
    result["states"]["merging"] = {
        "pieces": next(x["pieces"] for x in recs if "pieces" in x), "runs": len(runs), "runs_during_merge": len(during),
        "rows": {row: summary(x) for row, x in by_row.items() if x}}

    fresh_processes("one", ROWS, user)
    (out / "user-documents.json").write_text(json.dumps(result, indent=1), encoding="utf-8")
    text = report(result).encode("ascii", "replace").decode()
    (out / "user-documents.md").write_text(text + "\n", encoding="utf-8")
    print(text)


if __name__ == "__main__":
    main()
