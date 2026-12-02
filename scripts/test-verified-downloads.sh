#!/usr/bin/env bash
set -euo pipefail

repo_root=$(CDPATH= cd "$(dirname "$0")/.." && pwd)
test_dir=$(mktemp -d)
trap 'rm -rf -- "$test_dir"' EXIT
tools_dir="$test_dir/tools"
wget_dir="$test_dir/wget-tools"
mkdir -p "$tools_dir" "$wget_dir"
for tool in sha256sum tr mkdir mktemp chmod mv rmdir rm cp awk; do
    ln -s "$(command -v "$tool")" "$tools_dir/$tool"
done

cat > "$test_dir/downloader" <<'EOF'
#!/bin/bash
set -eu
if [[ ${1:-} == --no-config && ${3:-} == --version ]]; then
    exit 0
fi
printf '%s\n' "$@" > "$REQUEST_LOG"
while [[ $# -gt 0 ]]; do
    case "$1" in
        -o|-O|--output) cp "$FIXTURE" "$2"; shift 2 ;;
        -w) printf '%s' "${HTTP_STATUS:-200}"; shift 2 ;;
        *) shift ;;
    esac
done
exit "${DOWNLOAD_RESULT:-0}"
EOF
cat > "$tools_dir/uname" <<'EOF'
#!/bin/sh
printf '%s\n' "${HOST_ARCH:-x86_64}"
EOF
cat > "$tools_dir/tar" <<'EOF'
#!/bin/sh
: > "$TAR_LOG"
EOF
printf '#!/bin/sh\nexit 0\n' > "$tools_dir/sleep"
chmod +x "$test_dir/downloader" "$tools_dir/uname" "$tools_dir/tar" "$tools_dir/sleep"
ln -s "$test_dir/downloader" "$wget_dir/wget"
for tool in "$tools_dir"/*; do
    ln -s "$tool" "$wget_dir/"
done
ln -s "$test_dir/downloader" "$tools_dir/curl"

export REQUEST_LOG="$test_dir/request" TAR_LOG="$test_dir/tar-called"
export AGENT_EXEC_LOG="$test_dir/agent-called"
export FIXTURE="$test_dir/fixture"
cat > "$FIXTURE" <<'EOF'
#!/bin/sh
printf '%s\n' "$@" >> "$AGENT_EXEC_LOG"
EOF
pin=$(sha256sum < "$FIXTURE")
pin=${pin%% *}
other_pin=$(printf '%064d' 0)
agent_dir="$test_dir/agent files"
downloaded_agent="$agent_dir/attune-agent-sha256-$pin"

run_agent() {
    local digest=$1 tool_path=$2
    shift 2
    PATH="$tool_path" ATTUNE_AGENT_DIR="$agent_dir" ATTUNE_AGENT_SHA256="$digest" \
        ATTUNE_AGENT_ARCH=arm64 ATTUNE_AGENT_URL="${TEST_AGENT_URL:-}" ATTUNE_AGENT_TOKEN="${TEST_AGENT_TOKEN-fixture-token}" \
        "$repo_root/scripts/attune-agent-wrapper.sh" "$@"
}

reject_agent() {
    local reason=$1
    shift
    if run_agent "$@" > "$test_dir/agent-output" 2>&1; then
        printf 'Expected agent bootstrap to fail.\n' >&2
        exit 1
    fi
    grep -Fq "$reason" "$test_dir/agent-output"
    [[ ! -e "$AGENT_EXEC_LOG" ]]
    if compgen -G "$agent_dir/.attune-agent.*"; then
        printf 'Agent download staging was left behind.\n' >&2
        exit 1
    fi
}

reject_agent 'Set ATTUNE_AGENT_SHA256' '' "$tools_dir"
reject_agent '64 hexadecimal digits' short "$tools_dir"
reject_agent '64 hexadecimal digits' "${other_pin%?}g" "$tools_dir"
reject_agent 'sha256sum is required' "$pin" "$test_dir"
[[ ! -e "$REQUEST_LOG" && ! -e "$agent_dir" ]]

reject_agent 'does not match ATTUNE_AGENT_SHA256' "$other_pin" "$tools_dir"
grep -Fxq -- 'http://attune-api:8080/api/v1/agent/binary?arch=aarch64' "$REQUEST_LOG"
grep -Fxq -- 'X-Agent-Token: fixture-token' "$REQUEST_LOG"
[[ -z $(ls -A "$agent_dir") ]]

HTTP_STATUS=302 reject_agent 'Failed to download the agent binary' "$pin" "$tools_dir"
DOWNLOAD_RESULT=1 reject_agent 'Failed to download the agent binary' "$pin" "$tools_dir"
[[ -z $(ls -A "$agent_dir") ]]

TEST_AGENT_URL=https://api.example/agent run_agent "${pin^^}" "$tools_dir" '--fixture'
[[ $(< "$AGENT_EXEC_LOG") == --fixture ]]
[[ -x "$downloaded_agent" && $(ls -A "$agent_dir") == "${downloaded_agent##*/}" ]]
grep -Fxq 'https://api.example/agent?arch=aarch64' "$REQUEST_LOG"
rm -- "$REQUEST_LOG" "$AGENT_EXEC_LOG"

run_agent "$pin" "$tools_dir" '--cached'
[[ $(< "$AGENT_EXEC_LOG") == --cached && ! -e "$REQUEST_LOG" ]]
rm -- "$AGENT_EXEC_LOG"
reject_agent 'Set ATTUNE_AGENT_SHA256' '' "$tools_dir"
[[ ! -e "$REQUEST_LOG" ]]

printf '# changed\n' >> "$downloaded_agent"
FIXTURE="$downloaded_agent" reject_agent 'Downloaded agent binary does not match' "$pin" "$tools_dir"
grep -Fxq '# changed' "$downloaded_agent"
[[ -e "$REQUEST_LOG" ]]
rm -- "$REQUEST_LOG"
run_agent "$pin" "$tools_dir" '--repaired-cache'
[[ $(< "$AGENT_EXEC_LOG") == --repaired-cache && -e "$REQUEST_LOG" ]]
cmp "$FIXTURE" "$downloaded_agent"
rm -- "$downloaded_agent" "$REQUEST_LOG" "$AGENT_EXEC_LOG"

TEST_AGENT_URL=https://api.example/agent run_agent "$pin" "$wget_dir" '--wget'
[[ $(< "$AGENT_EXEC_LOG") == --wget ]]
grep -Fxq -- '--max-redirect=0' "$REQUEST_LOG"
rm -- "$downloaded_agent" "$REQUEST_LOG" "$AGENT_EXEC_LOG"

cp "$FIXTURE" "$agent_dir/attune-agent"
chmod +x "$agent_dir/attune-agent"
reject_agent 'Set ATTUNE_AGENT_SHA256 when configuring network bootstrap' '' "$tools_dir"
TEST_AGENT_TOKEN='' run_agent '' "$test_dir" '--mounted'
[[ $(< "$AGENT_EXEC_LOG") == --mounted && ! -e "$REQUEST_LOG" ]]
rm -- "$AGENT_EXEC_LOG"
run_agent "$pin" "$tools_dir" '--existing-verified'
[[ $(< "$AGENT_EXEC_LOG") == --existing-verified && ! -e "$REQUEST_LOG" ]]
rm -- "$AGENT_EXEC_LOG"

# Feed synthetic mount records keyed to the real descriptor opened by the
# wrapper. Other mounts' read-only flags must have no effect.
mount_tools="$test_dir/mount-tools"
mkdir "$mount_tools"
export REAL_AWK
REAL_AWK=$(command -v awk)
export MOUNT_INFO_FIXTURE="$test_dir/mountinfo"
cat > "$mount_tools/awk" <<'EOF'
#!/bin/sh
exec "$REAL_AWK" "$1" "$2" "$MOUNT_INFO_FIXTURE"
EOF
chmod +x "$mount_tools/awk"
mount_id=$(awk '$1 == "mnt_id:" { print $2 }' /proc/self/fdinfo/3 3< "$agent_dir/attune-agent")
[[ -n "$mount_id" ]]
printf '%s 1 0:1 / /agent ro,relatime - tmpfs tmpfs rw\n' "$mount_id" > "$MOUNT_INFO_FIXTURE"
TEST_AGENT_URL=https://api.example/agent run_agent '' "$mount_tools:$tools_dir" '--mounted-with-network-settings'
[[ $(< "$AGENT_EXEC_LOG") == --mounted-with-network-settings && ! -e "$REQUEST_LOG" ]]
rm -- "$AGENT_EXEC_LOG"
printf '%s 1 0:1 / /agent ro - tmpfs tmpfs rw\n' "$((mount_id + 1))" > "$MOUNT_INFO_FIXTURE"
printf '%s 1 0:1 / /agent/nested rw - tmpfs tmpfs rw\n' "$mount_id" >> "$MOUNT_INFO_FIXTURE"
reject_agent 'Set ATTUNE_AGENT_SHA256 when configuring network bootstrap' '' "$mount_tools:$tools_dir"
[[ ! -e "$REQUEST_LOG" ]]

cat > "$agent_dir/attune-agent" <<'EOF'
#!/bin/sh
printf 'older fixture\n' > "$AGENT_EXEC_LOG"
EOF
run_agent "$pin" "$tools_dir" '--replacement-download'
[[ $(< "$AGENT_EXEC_LOG") == --replacement-download && -e "$REQUEST_LOG" ]]
cmp "$FIXTURE" "$downloaded_agent"
grep -Fq 'older fixture' "$agent_dir/attune-agent"
rm -- "$REQUEST_LOG" "$AGENT_EXEC_LOG"
run_agent "$pin" "$tools_dir" '--replacement-cache'
[[ $(< "$AGENT_EXEC_LOG") == --replacement-cache && ! -e "$REQUEST_LOG" ]]

nfpm_dir="$test_dir/nfpm files"
mkdir "$nfpm_dir"
printf 'existing nfpm fixture\n' > "$nfpm_dir/nfpm"
printf 'inert archive fixture\n' > "$FIXTURE"
for host_arch in x86_64 aarch64; do
    archive_arch=$host_arch
    if [[ $host_arch == aarch64 ]]; then archive_arch=arm64; fi
    if HOST_ARCH="$host_arch" PATH="$tools_dir" /bin/bash "$repo_root/scripts/install-nfpm.sh" "$nfpm_dir" \
        > "$test_dir/nfpm-output" 2>&1; then
        printf 'Expected nfpm verification to fail.\n' >&2
        exit 1
    fi
    archive="nfpm_2.41.1_Linux_${archive_arch}.tar.gz"
    grep -Fxq "https://github.com/goreleaser/nfpm/releases/download/v2.41.1/$archive" "$REQUEST_LOG"
    grep -Fq "SHA-256 verification failed for $archive" "$test_dir/nfpm-output"
    [[ ! -e "$TAR_LOG" && $(ls -A "$nfpm_dir") == nfpm ]]
    [[ $(< "$nfpm_dir/nfpm") == 'existing nfpm fixture' ]]
done
rm -- "$REQUEST_LOG"
if HOST_ARCH=unsupported PATH="$tools_dir" /bin/bash "$repo_root/scripts/install-nfpm.sh" "$nfpm_dir" \
    > "$test_dir/nfpm-output" 2>&1; then
    printf 'Expected unsupported nfpm host architecture to fail.\n' >&2
    exit 1
fi
grep -Fq 'Unsupported host architecture' "$test_dir/nfpm-output"
[[ ! -e "$REQUEST_LOG" && ! -e "$TAR_LOG" ]]

printf 'Verified download checks passed.\n'
