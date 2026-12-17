#!/bin/sh
# patelebot hook dispatcher — V0.6.1 F139.
#
# Claude Code per-hook entry. Instead of paying the ~200 ms `patelebot`
# Rust binary startup per hook firing (4 hooks × ~1.5 turns/sec was a
# user-visible 1+ s of chat sluggishness), this script POSTs the hook
# payload to the long-running patelebot daemon's axum HTTP server. ~10 ms
# round-trip vs ~200 ms cold start ⇒ ~20× faster.
#
# Usage:
#   hook.sh <kind> [<action>]
#
# `<kind>` is the patelebot hook subcommand (`progress-append` /
# `load-context` / `intercept-ask` / `chat-progress`). `<action>` is the
# subcommand argument (`Stop`, `PostToolUse`, `user-prompt`, ...) when
# the hook takes one. `load-context` and `intercept-ask` take no
# argument; the script forwards whatever the call site passed verbatim.
#
# Fallback path: when the daemon is unreachable (token file missing,
# connection refused, HTTP error), the script execs the original
# `patelebot internal hook <kind> [<action>]` binary so behaviour is
# preserved while the user has no daemon running.

KIND="$1"
ACTION="$2"

if [ -z "$KIND" ]; then
    echo "hook.sh: missing <kind> argument" >&2
    exit 2
fi

# Hookless sessions (the stream-json protocol) read every event directly
# from the child's stdout and explicitly do NOT want patelebot's hook chain to
# fire. Firing it would (a) deadlock the spawn — the SessionStart hook POSTs
# back to the daemon while the daemon is synchronously spawning this very
# child — and (b) double-emit progress/turns the stdout pump already writes.
# The spawn injects PATELEBOT_HOOKLESS=1 into such a child's env; no-op fast so
# `initialize` is never blocked. (A no-op decision hook = "no opinion" → the
# tool proceeds; stream-json HITL runs over the `can_use_tool` RPC, not here.)
if [ -n "${PATELEBOT_HOOKLESS:-}" ]; then
    exit 0
fi

PATELEBOT_HOME="${PATELEBOT_HOME:-$HOME/.patelebot}"
TOKEN_FILE="$PATELEBOT_HOME/web-token"
PORT="${PATELEBOT_WEB_PORT:-7331}"

if [ -n "$ACTION" ]; then
    URL="http://127.0.0.1:${PORT}/internal/hook/${KIND}/${ACTION}"
else
    URL="http://127.0.0.1:${PORT}/internal/hook/${KIND}"
fi

# F186: forward PATELEBOT_CHAT_ROLE / PATELEBOT_CHAT_SLUG (set by tmux env
# injection in claude_tui.rs::start_thread) as HTTP request headers so
# the daemon process (which does not inherit claude's env) can derive
# the bot identity for chat-progress hooks. The fallback CLI exec path
# below still relies on env-var inheritance from claude's process tree
# (F175 covers that). POSIX `${VAR:-}` keeps `set -u` safe.
ROLE_HDR_ARGS=""
SLUG_HDR_ARGS=""
SID_HDR_ARGS=""
if [ -n "${PATELEBOT_CHAT_ROLE:-}" ]; then
    ROLE_HDR_ARGS="-H X-Patelebot-Role:${PATELEBOT_CHAT_ROLE}"
fi
if [ -n "${PATELEBOT_CHAT_SLUG:-}" ]; then
    SLUG_HDR_ARGS="-H X-Patelebot-Slug:${PATELEBOT_CHAT_SLUG}"
fi
# v0.8.8 F1: forward the patelebot session sid (s<N>) so the daemon can key
# marker / turns / HITL-label / reply-target by the SPECIFIC firing session
# (post-dedup (role,slug) is no longer unique). NOT the Anthropic session UUID.
if [ -n "${PATELEBOT_CHAT_SID:-}" ]; then
    SID_HDR_ARGS="-H X-Patelebot-Sid:${PATELEBOT_CHAT_SID}"
fi

# Try the daemon fast path when a token is on disk. Buffer stdin to a
# tempfile so the fallback can replay it if curl fails (stdin pipes are
# single-use).
if [ -r "$TOKEN_FILE" ]; then
    TOKEN=$(cat "$TOKEN_FILE" 2>/dev/null)
    if [ -n "$TOKEN" ]; then
        TMP=$(mktemp 2>/dev/null) || TMP="/tmp/patelebot-hook-$$"
        # shellcheck disable=SC2064  # we want $TMP expanded now
        trap "rm -f \"$TMP\"" EXIT INT TERM
        cat > "$TMP"
        # shellcheck disable=SC2086  # word-split $ROLE_HDR_ARGS / $SLUG_HDR_ARGS / $SID_HDR_ARGS so curl sees -H + value
        if curl -sS --max-time 5 --connect-timeout 1 -f \
                -H "Authorization: Bearer patelebot:${TOKEN}" \
                -H "Content-Type: application/json" \
                $ROLE_HDR_ARGS $SLUG_HDR_ARGS $SID_HDR_ARGS \
                --data-binary "@${TMP}" \
                "$URL" 2>/dev/null; then
            exit 0
        fi
        # Daemon unreachable / 4xx / 5xx — fall back through the CLI
        # with the buffered stdin so behaviour matches the pre-F139 path.
        if [ -n "$ACTION" ]; then
            patelebot internal hook "$KIND" "$ACTION" < "$TMP"
        else
            patelebot internal hook "$KIND" < "$TMP"
        fi
        exit $?
    fi
fi

# No token file ⇒ daemon not running with auth (or never started).
# Direct CLI dispatch is the legitimate slow path.
if [ -n "$ACTION" ]; then
    exec patelebot internal hook "$KIND" "$ACTION"
fi
exec patelebot internal hook "$KIND"
