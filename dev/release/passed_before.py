"""Finds the full-library runs that already passed on this very commit, so that a publish does not
repeat them (release.yml, job `check`).

    python3 -I -X utf8 dev/release/passed_before.py <commit sha>

A publish needs full-library-correctness.yml and search-cold-start.yml to pass on its commit (issue
#55 item 185). Both build everything from the commit, so a result for the same full sha is the result
this run would produce. Prints `full_library=<url of the run that passed>` and `cold_start=<url>`
(empty: none, run it), and appends them to $GITHUB_OUTPUT.

What counts, for each of the two (anything else, and any doubt or API error, means: run it):
- a finished run on exactly this commit: an earlier release.yml run (or an earlier attempt of this
  run), or a manual run of the workflow itself;
- every one of its jobs succeeded, its last job (`report`) included;
- a manual run used the workflow's default inputs (read from its logs: the API does not give inputs);
- the newest finished result decides: a failure after a pass means it runs again;
- it is at most MAX_AGE_DAYS old (the runner images and their toolchain move on).

Only the test results are taken over, never a binary: every library of a release is built by the
release run itself.
"""
import datetime
import json
import os
import re
import sys
import time
import urllib.request

MAX_AGE_DAYS = 7
API = os.environ.get("GITHUB_API_URL", "https://api.github.com")
ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

# output name: (its job in release.yml, the workflow file, the job that ends it (None: a plain
# matrix), {workflow_call input: how a job's log shows its value})
CHECKS = {
    "full_library": ("full-library", "full-library-correctness.yml", "report", {
        "db_tag": r"^\S+\s+db_tag: (\S+)\s*$",
        "parity_sets": r'PARITY_SETS="([^"$]*)"',
        "speed_parts": r'SPEED_PART="([^"$]*)"',
    }),
    "cold_start": ("cold-start", "search-cold-start.yml", None, {
        "lines": r'search_cold_start build "\$RUNNER_TEMP/idx" "([^"$]*)"',
    }),
}


def fetch(path):
    req = urllib.request.Request(f"{API}/repos/{os.environ['GITHUB_REPOSITORY']}/{path}")
    # unredirected: a log's download address (another host) must not get the token
    req.add_unredirected_header("Authorization", f"Bearer {os.environ['GH_TOKEN']}")
    for attempt in range(3):
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                return r.read().decode("utf-8", "replace")
        except OSError:
            if attempt == 2:
                raise
            time.sleep(5 * (attempt + 1))


def pages(path, key):
    items, page = [], 1
    while True:
        got = json.loads(fetch(f"{path}{'&' if '?' in path else '?'}per_page=100&page={page}"))[key]
        items += got
        if len(got) < 100:
            return items
        page += 1


def default_inputs(workflow):
    """The defaults of `workflow_call` (what release.yml runs with), from this commit's file."""
    with open(os.path.join(ROOT, ".github", "workflows", workflow), encoding="utf-8") as f:
        call = re.search(r"^  workflow_call:\n((?:    .*\n|\s*\n)*)", f.read(), re.M).group(1)
    return {k: v.strip().strip("\"'") for k, v in
            re.findall(r"^      (\w+):\n(?:        (?!default:).*\n)*        default: (.*)$", call, re.M)}


def verdict(jobs, last_job):
    """(finished at, passed) of one set of jobs, or None when it does not decide (never ran, cancelled)."""
    results = [j["conclusion"] for j in jobs]
    if not jobs or any(j["status"] != "completed" for j in jobs):
        return None
    finished = max(j["completed_at"] for j in jobs)
    if any(r in ("failure", "timed_out", "startup_failure") for r in results):
        return finished, False
    if any(r != "success" for r in results) or (last_job and last_job not in [j["name"] for j in jobs]):
        return None
    return finished, True


def ran_with_defaults(jobs, workflow, shown):
    # as sets of words: a list input's sets may be spread over several jobs, in any order
    words = lambda text: set(re.findall(r"[\w./-]+", text))
    want = {name: words(default) for name, default in default_inputs(workflow).items()}
    if not want or set(want) - set(shown):
        print(f"{workflow}: inputs {sorted(want)}, known here {sorted(shown)}: a manual run cannot be judged")
        return False
    seen = {name: set() for name in want}
    for job in jobs:
        log = fetch(f"actions/jobs/{job['id']}/logs")
        for name in want:
            for value in re.findall(shown[name], log, re.M):
                seen[name] |= words(value)
    print(f"{workflow}: inputs {seen}")
    return seen == want


def passed(sha, check):
    caller, workflow, last_job, shown = CHECKS[check]
    this_run, this_attempt = int(os.environ["GITHUB_RUN_ID"]), int(os.environ["GITHUB_RUN_ATTEMPT"])
    found = []  # (finished at, passed, url)
    for run in pages(f"actions/workflows/release.yml/runs?head_sha={sha}", "workflow_runs"):
        mine = run["id"] == this_run
        if run["head_sha"] != sha or (run["status"] != "completed" and not mine):
            continue
        for attempt in range(1, this_attempt if mine else run["run_attempt"] + 1):
            jobs = [dict(j, name=j["name"].split(" / ", 1)[1])
                    for j in pages(f"actions/runs/{run['id']}/attempts/{attempt}/jobs", "jobs")
                    if j["name"].startswith(caller + " / ")]
            v = verdict(jobs, last_job)
            if v:
                found.append((*v, f"{run['html_url']}/attempts/{attempt}"))
    for run in pages(f"actions/workflows/{workflow}/runs?head_sha={sha}", "workflow_runs"):
        if run["head_sha"] != sha or run["status"] != "completed":
            continue
        jobs = pages(f"actions/runs/{run['id']}/jobs", "jobs")
        v = verdict(jobs, last_job)
        if v and (not v[1] or ran_with_defaults(jobs, workflow, shown)):
            found.append((*v, run["html_url"]))
    for f in sorted(found):
        print(f"{check}: {f[0]} {'passed' if f[1] else 'FAILED'} {f[2]}")
    if not found:
        return ""
    finished, ok, url = max(found)
    age = datetime.datetime.now(datetime.timezone.utc) - datetime.datetime.fromisoformat(finished.replace("Z", "+00:00"))
    return url if ok and age <= datetime.timedelta(days=MAX_AGE_DAYS) else ""


def main():
    sha = sys.argv[1]
    if not re.fullmatch(r"[0-9a-f]{40}", sha):
        sys.exit(f"a full commit sha, got {sha!r}")
    lines = []
    for check in CHECKS:
        try:
            url = passed(sha, check)
        except Exception as e:  # no evidence = run it
            print(f"::warning::{check}: earlier results could not be read ({type(e).__name__}: {e}); it runs")
            url = ""
        lines.append(f"{check}={url}")
        if url:
            print(f"::notice::{check}: passed on {sha} already, not repeated: {url}")
    print("\n".join(lines))
    if os.environ.get("GITHUB_OUTPUT"):
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as f:
            f.write("\n".join(lines) + "\n")


if __name__ == "__main__":
    main()
