#!/usr/bin/env bash
set -euo pipefail
umask 077
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
source /etc/sace-bench.conf

base=/opt/sace-bench
results=$base/results
source_tree=$base/src
isolated_driver=$source_tree/scripts/ab_eval/oracles/aws_runner.py
work=$base/work
oracles=$base/oracles
runner=mock
dry_run=false
options=()

die() {
    echo "$*" >&2
    exit 2
}

as_runner() {
    runuser -u bench-runner -- env -i HOME=/home/bench-runner PATH="$base/toolchain/cargo/bin:$PATH" \
        RUSTUP_HOME="$base/toolchain/rustup" PYTHONPATH="$source_tree/scripts" "$@"
}

export_results() {
    [[ -n "$RESULTS_URI" && -d "$results" ]] || return 0
    local machine
    machine=$(cat /etc/machine-id)
    aws s3 sync "$results/" "$RESULTS_URI/$machine/" --no-follow-symlinks --only-show-errors \
        --cli-connect-timeout 5 --cli-read-timeout 20 \
        --exclude '*' --include 'run-*/*' --include 'sys.jsonl' --include 'signing.pub'
}

[[ $(id -u) == 0 ]] || die "Run this command as an authorized SSM administrator."
if [[ $# == 1 && $1 == --export-only ]]; then
    export_results
    exit
fi

while (( $# )); do
    case $1 in
        --dry-run) dry_run=true; shift ;;
        --runner)
            [[ $# -ge 2 && ( $2 == mock || $2 == claude ) ]] || die "Use --runner mock or --runner claude."
            runner=$2
            shift 2
            ;;
        --tasks|--agents|--model|--timeout-s)
            [[ $# -ge 2 && $2 != --* ]] || die "$1 requires a value."
            options+=("$1" "$2")
            shift 2
            ;;
        --help)
            echo "run-benchmark [--dry-run] [--runner mock|claude] [--tasks TASKS] [--agents N] [--model ID] [--timeout-s SECONDS]"
            exit
            ;;
        *) die "Unknown option: $1" ;;
    esac
done

[[ -f /var/lib/sace-bench/ready ]] || die "Bootstrap incomplete. Check cloud-init status and logs."
exec 9>/run/lock/sace-bench-run.lock
flock -n 9 || die "A benchmark is already running."
for unit in sace-standalone.service sace-bench-boundary.service sace-bench-autoshutdown.timer; do
    systemctl is-active --quiet "$unit" || die "$unit is inactive"
done
for protected in "$oracles" "$work" "$results" "$source_tree"; do
    [[ $(stat -c '%a' "$protected") == 700 || "$protected" == "$source_tree" ]] ||
        die "Expected a private directory: $protected"
    for user in bench-agent bench-server; do
        if runuser -u "$user" -- test -x "$protected"; then
            die "$user can access $protected"
        fi
    done
done
for user in bench-agent bench-server; do
    if runuser -u "$user" -- curl --noproxy '*' -s --max-time 2 -o /dev/null http://169.254.169.254/; then
        die "$user can reach instance metadata"
    fi
done

cd "$source_tree"
if [[ -e scripts/ab_eval/oracles/preflight.py ]]; then
    as_runner env SACE_ORACLE_DIR="$oracles" python3 -m ab_eval.oracles.preflight
elif [[ "$runner" == claude ]]; then
    die "The pinned SACE ref does not supply ab_eval.oracles.preflight."
else
    echo "Oracle preflight is absent at this ref. Only the synthetic smoke test is available."
fi
if [[ "$runner" == claude ]]; then
    [[ -f "$isolated_driver" ]] || die "This ref lacks the isolated AWS benchmark driver."
    command -v claude >/dev/null || die "Pin claude_code_version in Terraform to install Claude Code."
fi
if "$dry_run"; then
    as_runner python3 scripts/ab_agent_eval.py --runner mock "${options[@]}" --list-tasks
    exit
fi

stage=$(mktemp -d "$work/run-XXXXXXXXXX")
runtime=
trap 'rm -rf -- "$stage"; if [[ -n "$runtime" ]]; then rm -rf -- "$runtime"; fi' EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
chown bench-runner:bench-runner "$stage"

status=0
if [[ "$runner" == mock ]]; then
    as_runner env TMPDIR="$stage" python3 scripts/ab_agent_eval.py --runner mock --out-dir "$stage/harness" "${options[@]}" || status=$?
else
    [[ $(findmnt -n -o FSTYPE -T /run) == tmpfs ]] || die "/run must be tmpfs."
    [[ -n $(find "$oracles" -type f -print -quit) ]] || die "Stage the held-out oracles first."
    runtime=$(mktemp -d /run/sace-bench-XXXXXXXXXX)
    export AWS_RETRY_MODE=standard AWS_MAX_ATTEMPTS=4
    aws ssm get-parameters --with-decryption --names \
        "/$SSM_SECRET_PREFIX/ANTHROPIC_API_KEY" "/$SSM_SECRET_PREFIX/OPENAI_API_KEY" \
        --output json >"$runtime/parameters.json"
    for name in ANTHROPIC_API_KEY OPENAI_API_KEY; do
        if ! jq -er --arg path "/$SSM_SECRET_PREFIX/$name" \
            '.Parameters[] | select(.Name == $path and .Type == "SecureString") | .Value' \
            "$runtime/parameters.json" >"$runtime/$name"; then
            rm -f "$runtime/$name"
        fi
    done
    rm -f "$runtime/parameters.json"
    [[ -s "$runtime/ANTHROPIC_API_KEY" ]] || die "The Anthropic SecureString is missing."
    # The trusted adapter keeps provider credentials out of agent code and runs grading as bench-runner.
    env SACE_SECRET_DIR="$runtime" SACE_ORACLE_DIR="$oracles" SACE_AGENT_USER=bench-agent \
        SACE_RUNNER_USER=bench-runner SACE_TOKEN_FILE="$work/sace.token" SACE_URL=http://127.0.0.1:8443 \
        python3 "$isolated_driver" --runner claude --out-dir "$stage/harness" "${options[@]}" || status=$?
fi

shopt -s nullglob
reports=("$stage"/harness/*/results.json)
[[ ${#reports[@]} == 1 ]] || die "Expected one harness result. Benchmark exit code: $status"
report_dir=${reports[0]%/*}

# Stage a small allowlisted bundle. Publish it atomically after all hashes and the signature exist.
as_runner bash -euo pipefail -c '
    stage=$1
    report_dir=$2
    base=$3
    umask 077
    bundle=$stage/bundle
    mkdir "$bundle"
    cp "$report_dir/report.md" "$bundle/scorecard.md"
    cp "$report_dir/results.json" "$bundle/results.json"
    cp "$base/results/signing.pub" "$bundle/signing.pub"
    cp "$base/results/sys.jsonl" "$bundle/sys.jsonl"
    (
        cd "$base/oracles"
        find . -type f -print0 | LC_ALL=C sort -z | xargs -0r sha256sum
    ) >"$bundle/oracles.sha256"
    (
        git -c safe.directory="$base/src" -C "$base/src" rev-parse HEAD
        rustc --version
        node --version
        python3 --version
        aws --version
        findmnt -n -o SOURCE,FSTYPE -T "$base"
        printf "harness_exit=%s\n" "$4"
    ) > "$bundle/provenance.txt"
    cd "$bundle"
    sha256sum scorecard.md results.json oracles.sha256 provenance.txt sys.jsonl signing.pub > bundle.sha256
    openssl pkeyutl -sign -rawin -inkey "$base/work/signing.key" -in bundle.sha256 -out bundle.sig
    mv -T "$bundle" "$base/results/${stage##*/}"
' benchmark "$stage" "$report_dir" "$base" "$status"

echo "Benchmark bundle: $results/${stage##*/}"
export_results
exit "$status"
