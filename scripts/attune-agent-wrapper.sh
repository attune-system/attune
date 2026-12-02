#!/bin/sh
# attune-agent-wrapper.sh — Bootstrap the Attune agent in any container
#
# This script provides a simple way to start the Attune universal worker agent
# in containers where the agent binary isn't available via a shared volume.
# It first checks for a volume-mounted binary, then falls back to downloading
# a pinned copy from the Attune API.
#
# Usage:
#   As a container entrypoint:
#     entrypoint: ["/opt/attune/scripts/attune-agent-wrapper.sh"]
#
#   With Docker Compose volume mount:
#     volumes:
#       - ./scripts/attune-agent-wrapper.sh:/opt/attune/scripts/attune-agent-wrapper.sh:ro
#
# Environment Variables:
#   ATTUNE_AGENT_DIR   - Directory for the agent binary (default: /opt/attune/agent)
#   ATTUNE_AGENT_URL   - URL to download the agent binary from
#                        (default: http://attune-api:8080/api/v1/agent/binary)
#   ATTUNE_AGENT_TOKEN - Bootstrap token required by the Attune API.
#   ATTUNE_AGENT_SHA256 - Trusted SHA-256 of the exact binary, required for
#                         downloads. Obtain it independently of the download.
#   ATTUNE_AGENT_ARCH  - Target architecture (default: auto-detected via uname -m)
#
set -eu

AGENT_DIR="${ATTUNE_AGENT_DIR:-/opt/attune/agent}"
AGENT_BIN="$AGENT_DIR/attune-agent"
AGENT_URL="${ATTUNE_AGENT_URL:-http://attune-api:8080/api/v1/agent/binary}"
AGENT_TOKEN="${ATTUNE_AGENT_TOKEN:-}"
AGENT_SHA256="${ATTUNE_AGENT_SHA256:-}"

fail() {
    printf '[attune] ERROR: %s\n' "$1" >&2
    exit 1
}

sanitize_url_origin() {
    url=$1
    case "$url" in
        http://*) scheme=http; authority=${url#http://} ;;
        https://*) scheme=https; authority=${url#https://} ;;
        *) printf '%s\n' '<url configured>'; return ;;
    esac
    authority=${authority%%/*}
    authority=${authority%%\?*}
    authority=${authority%%\#*}
    case "$authority" in
        *@*@*|'') printf '%s\n' '<url configured>'; return ;;
        *@*) authority=${authority#*@} ;;
    esac
    case "$authority" in
        ''|*[[:space:]]*|*\\*) printf '%s\n' '<url configured>'; return ;;
    esac
    case "$authority" in
        \[*\])
            display_host=${authority#\[}; display_host=${display_host%\]}
            case "$display_host" in ''|*[!0-9A-Fa-f:.]*) printf '%s\n' '<url configured>'; return ;; esac
            ;;
        \[*\]:*)
            display_host=${authority#\[}; display_port=${display_host#*\]}; display_host=${display_host%%\]*}; display_port=${display_port#:}
            case "$display_host" in ''|*[!0-9A-Fa-f:.]*) printf '%s\n' '<url configured>'; return ;; esac
            case "$display_port" in ''|*[!0-9]*) printf '%s\n' '<url configured>'; return ;; esac
            ;;
        *:*)
            display_host=${authority%:*}; display_port=${authority##*:}
            case "$display_host" in ''|*:*|*[!A-Za-z0-9._~-]*) printf '%s\n' '<url configured>'; return ;; esac
            case "$display_port" in ''|*[!0-9]*) printf '%s\n' '<url configured>'; return ;; esac
            ;;
        *) case "$authority" in *[!A-Za-z0-9._~-]*) printf '%s\n' '<url configured>'; return ;; esac ;;
    esac
    printf '%s://%s\n' "$scheme" "$authority"
}

matches_agent_digest() {
    [ -s "$1" ] || return 1
    actual=$(sha256sum < "$1") || return 1
    [ "${actual%% *}" = "$AGENT_SHA256" ]
}

on_read_only_mount() {
    # Check the mount of the opened file, including file bind mounts and
    # writable submounts. File permissions alone cannot identify a mount.
    awk '
        NR == FNR && $1 == "mnt_id:" { mount_id = $2 }
        NR != FNR && $1 == mount_id && $5 != "/" && $6 ~ /(^|,)ro(,|$)/ {
            read_only = 1
            exit
        }
        END { exit !read_only }
    ' /proc/self/fdinfo/3 /proc/self/mountinfo 3< "$1"
}

if [ -n "$AGENT_SHA256" ]; then
    case "$AGENT_SHA256" in
        *[!0123456789abcdefABCDEF]*) fail "ATTUNE_AGENT_SHA256 must contain 64 hexadecimal digits." ;;
    esac
    [ "${#AGENT_SHA256}" -eq 64 ] || fail "ATTUNE_AGENT_SHA256 must contain 64 hexadecimal digits."
    command -v sha256sum >/dev/null 2>&1 || fail "sha256sum is required to verify the agent binary."
    AGENT_SHA256=$(printf '%s' "$AGENT_SHA256" | tr 'A-F' 'a-f')
fi

# Reserve this path for the operator-supplied binary. Downloaded copies use
# digest-specific paths so a restart cannot treat them as pre-mounted binaries.
if [ -f "$AGENT_BIN" ] && [ -x "$AGENT_BIN" ]; then
    if [ -z "$AGENT_SHA256" ]; then
        if { [ -n "$AGENT_TOKEN" ] || [ -n "${ATTUNE_AGENT_URL:-}" ]; } &&
            ! on_read_only_mount "$AGENT_BIN" 2>/dev/null; then
            # Older wrappers cached network downloads at the pre-mounted path.
            fail "Set ATTUNE_AGENT_SHA256 when configuring network bootstrap."
        fi
        echo "[attune] Agent binary found at $AGENT_BIN"
        exec "$AGENT_BIN" "$@"
    fi
    if matches_agent_digest "$AGENT_BIN"; then
        echo "[attune] Verified existing agent binary."
        exec "$AGENT_BIN" "$@"
    fi
    echo "[attune] Existing agent binary does not match ATTUNE_AGENT_SHA256. Checking the pinned cache or download." >&2
fi

[ -n "$AGENT_SHA256" ] || fail "Set ATTUNE_AGENT_SHA256 to a trusted digest or mount the agent binary at $AGENT_BIN."
AGENT_BIN="$AGENT_DIR/attune-agent-sha256-$AGENT_SHA256"
if [ -f "$AGENT_BIN" ] && [ -x "$AGENT_BIN" ]; then
    if matches_agent_digest "$AGENT_BIN"; then
        echo "[attune] Verified cached agent binary."
        exec "$AGENT_BIN" "$@"
    fi
    echo "[attune] Cached agent binary does not match ATTUNE_AGENT_SHA256. Downloading a verified replacement." >&2
fi

case "${ATTUNE_AGENT_ARCH:-$(uname -m)}" in
    x86_64|amd64)  AGENT_ARCH=x86_64 ;;
    aarch64|arm64) AGENT_ARCH=aarch64 ;;
    *) fail "Unsupported agent architecture. Use x86_64 or aarch64." ;;
esac

case "$AGENT_URL" in
    http://*|https://*) ;;
    *) fail "ATTUNE_AGENT_URL must use HTTP or HTTPS." ;;
esac
AGENT_URL_ORIGIN=$(sanitize_url_origin "$AGENT_URL")
download_base=${AGENT_URL%%\#*}
case "$download_base" in
    *\?*) DOWNLOAD_URL="${download_base}&arch=$AGENT_ARCH" ;;
    *) DOWNLOAD_URL="${download_base}?arch=$AGENT_ARCH" ;;
esac

if command -v curl >/dev/null 2>&1; then
    downloader=curl
elif wget --no-config --max-redirect=0 --version >/dev/null 2>&1; then
    downloader=wget
else
    fail "Install curl or GNU wget, or mount the agent binary via volume."
fi

mkdir -p -- "$AGENT_DIR"
stage_dir=$(mktemp -d "$AGENT_DIR/.attune-agent.XXXXXX")
trap 'rm -rf -- "$stage_dir"' EXIT
trap 'exit 1' HUP INT TERM
staged_agent="$stage_dir/attune-agent"

download_agent() {
    # Use the configured origin directly so the bootstrap token is never sent
    # to a redirect destination. The digest check is required on either scheme.
    if [ "$downloader" = curl ]; then
        set -- -q -fsS --globoff --proto '=http,https' --retry 3 --retry-delay 2
        if [ -n "$AGENT_TOKEN" ]; then
            set -- "$@" -H "X-Agent-Token: $AGENT_TOKEN"
        fi
        status=$(curl "$@" -w '%{http_code}' -o "$staged_agent" -- "$DOWNLOAD_URL") || return 1
        [ "$status" = 200 ]
    else
        set -- --no-config --max-redirect=0 --tries=1 -q
        if [ -n "$AGENT_TOKEN" ]; then
            set -- "$@" --header="X-Agent-Token: $AGENT_TOKEN"
        fi
        wget "$@" -O "$staged_agent" -- "$DOWNLOAD_URL"
    fi
}

echo "[attune] Downloading pinned agent binary..."
echo "[attune]   URL origin: $AGENT_URL_ORIGIN"
echo "[attune]   Architecture: $AGENT_ARCH"
if [ -z "$AGENT_TOKEN" ]; then
    echo "[attune] WARNING: The Attune API requires ATTUNE_AGENT_TOKEN for downloads." >&2
fi

# Download with retries (agent might start before API is ready)
MAX_RETRIES=10
RETRY_DELAY=5
ATTEMPT=0

until download_agent 2>/dev/null; do
    ATTEMPT=$((ATTEMPT + 1))
    if [ "$ATTEMPT" -ge "$MAX_RETRIES" ]; then
        fail "Failed to download the agent binary after $MAX_RETRIES attempts. Check the API URL and bootstrap token."
    fi
    rm -f -- "$staged_agent"
    echo "[attune] Download attempt $ATTEMPT/$MAX_RETRIES failed, retrying in ${RETRY_DELAY}s..."
    sleep "$RETRY_DELAY"
done

matches_agent_digest "$staged_agent" || fail "Downloaded agent binary does not match ATTUNE_AGENT_SHA256."
chmod 0755 "$staged_agent"
mv -fT -- "$staged_agent" "$AGENT_BIN"
rmdir -- "$stage_dir"
trap - EXIT HUP INT TERM
echo "[attune] Verified and installed agent binary. Starting agent..."
exec "$AGENT_BIN" "$@"
