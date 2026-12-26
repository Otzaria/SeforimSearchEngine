#!/usr/bin/env bash
# full-library-correctness.yml, job speed: waits for the artifact of this run's job `tools` (the engine
# library + the C# demo), which builds beside the first index builds, on its own runner.
#
#   dev/full-library-runs/wait_for_tools.sh <artifact name> <job name> [max wait seconds, default 900]
#
# Prints (and writes to $GITHUB_OUTPUT) ready=true: the artifact is there to download, or ready=false:
# build the tools on this runner. It waits only while the job is running; a job with no runner yet, or
# ended with no artifact, is never waited for, so a busy evening costs no more than building here.
# Needs gh with GH_TOKEN (actions: read), GITHUB_REPOSITORY and GITHUB_RUN_ID.
set -u
export MSYS_NO_PATHCONV=1 # Git Bash must not take the '/' in a jq filter for a path
artifact="$1"; job="$2"; max="${3:-900}"; poll="${WAIT_POLL_SECONDS:-10}"
api="repos/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID"
answer() { echo "$2 (waited $SECONDS s)"; echo "ready=$1" | tee -a "${GITHUB_OUTPUT:-/dev/null}"; exit 0; }
ended=0
while :; do
  # the job's state is read before the artifact list: a job that ends in between has its artifact listed
  # ("full-library / tools" when release.yml calls the workflow)
  state="$(gh api --paginate "$api/jobs?per_page=100" --jq ".jobs[] | select(.name == \"$job\" or (.name | endswith(\" / $job\"))) | .status" 2>&1)" || { echo "jobs: $state"; state=unknown; }
  found="$(gh api "$api/artifacts?name=$artifact" --jq '[.artifacts[] | select(.expired | not)] | length' 2>&1)" || { echo "artifacts: $found"; found=0; }
  [ "$found" -gt 0 ] 2>/dev/null && answer true "artifact $artifact: ready"
  case "$state" in
    in_progress|unknown) ;;
    completed) ended=$((ended + 1)); [ $ended -ge 3 ] && answer false "job $job ended without artifact $artifact";;
    *) answer false "job $job has no runner yet (${state:-not listed})";;
  esac
  [ $SECONDS -ge "$max" ] && answer false "no artifact $artifact after $max s"
  sleep "$poll"
done
