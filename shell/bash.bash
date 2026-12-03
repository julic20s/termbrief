# shellcheck shell=bash
# termbrief (CLI: tbrief) Bash integration (requires Bash 4.4+ for PS0 preexec support)
[[ $- == *i* ]] || return 0
[[ "${TERM:-}" != "dumb" ]] || return 0
[[ -z "${__TBRIEF_INITIALIZED:-}" ]] || return 0

if [[ -n "${TERMBRIEF_BIN:-}" && -x "${TERMBRIEF_BIN}" ]]; then
  __TBRIEF_BIN="${TERMBRIEF_BIN}"
elif command -v tbrief >/dev/null 2>&1; then
  __TBRIEF_BIN="$(command -v tbrief)"
else
  return 0
fi

if [[ "${TERMBRIEF_WRAPPED:-}" != "1" ]] &&
  [[ -z "${TMUX_PANE:-}${WEZTERM_PANE:-}${KITTY_WINDOW_ID:-}${ZELLIJ_PANE_ID:-}" ]] &&
  [[ -t 0 && -t 1 ]]; then
  if "$__TBRIEF_BIN" check-auto-pty >/dev/null 2>&1; then
    export TERMBRIEF_WRAPPED=1
    exec "$__TBRIEF_BIN" wrap --shell "${SHELL:-bash}"
  fi
fi

__TBRIEF_INITIALIZED=1
if [[ -z "${TERMBRIEF_SESSION_ID:-}" || "${TERMBRIEF_SESSION_PID:-}" != "$$" ]]; then
  export TERMBRIEF_SESSION_ID="tbrief-bash-$$-$(date +%s)"
  export TERMBRIEF_SESSION_PID="$$"
fi
__TBRIEF_TITLE_PATH="$("$__TBRIEF_BIN" title-cache-path "$TERMBRIEF_SESSION_ID" 2>/dev/null)"
if [[ -n "$__TBRIEF_TITLE_PATH" ]]; then
  __TBRIEF_CMD_MARKER_FILE="${__TBRIEF_TITLE_PATH}.cmd"
else
  __TBRIEF_CMD_MARKER_FILE="${TMPDIR:-/tmp}/tbrief-${TERMBRIEF_SESSION_ID}.cmd"
fi
mkdir -p "${__TBRIEF_CMD_MARKER_FILE%/*}" 2>/dev/null || true
unset __TBRIEF_TITLE_PATH

tbr() {
  "$__TBRIEF_BIN" sum "$@"
}

_tbrief_now_ms() {
  if [[ -n "${EPOCHREALTIME:-}" ]]; then
    local sec="${EPOCHREALTIME%.*}"
    local frac="${EPOCHREALTIME#*.}000"
    printf '%s%s\n' "$sec" "${frac:0:3}"
  else
    local ts
    ts="$(date +%s%3N 2>/dev/null || true)"
    if [[ "$ts" =~ ^[0-9]+$ ]]; then
      printf '%s\n' "$ts"
    else
      printf '%s000\n' "$(date +%s)"
    fi
  fi
}

_tbrief_bash_ps0() {
  local last_cmd
  last_cmd="$(HISTTIMEFORMAT='' history 1 | sed 's/^[ ]*[0-9]*[ ]*//')"
  _tbrief_now_ms >"$__TBRIEF_CMD_MARKER_FILE" 2>/dev/null || true
  "$__TBRIEF_BIN" hook preexec \
    --session "$TERMBRIEF_SESSION_ID" \
    --shell "bash" \
    --pid "$$" \
    --cwd "$PWD" \
    --cmd "$last_cmd" >/dev/null 2>&1
}

_tbrief_bash_prompt_cmd() {
  local exit_code=$?
  if [[ -f "$__TBRIEF_CMD_MARKER_FILE" ]]; then
    local start_ms now_ms dur_ms=0
    start_ms="$(cat "$__TBRIEF_CMD_MARKER_FILE" 2>/dev/null || echo 0)"
    rm -f "$__TBRIEF_CMD_MARKER_FILE"
    now_ms="$(_tbrief_now_ms)"
    if [[ "$start_ms" =~ ^[0-9]+$ && "$now_ms" =~ ^[0-9]+$ && "$start_ms" -gt 0 && "$now_ms" -ge "$start_ms" ]]; then
      dur_ms=$((now_ms - start_ms))
    fi
    "$__TBRIEF_BIN" hook precmd \
      --session "$TERMBRIEF_SESSION_ID" \
      --exit-code "$exit_code" \
      --duration-ms "$dur_ms" \
      --cwd "$PWD" >/dev/null 2>&1
  fi
}

_tbrief_bash_exit() {
  [[ -z "${__TBRIEF_EXITED:-}" ]] || return 0
  __TBRIEF_EXITED=1
  "$__TBRIEF_BIN" hook exit --session "$TERMBRIEF_SESSION_ID" >/dev/null 2>&1
  rm -f "$__TBRIEF_CMD_MARKER_FILE"
}

PS0="${PS0:-}\$(_tbrief_bash_ps0)"
PROMPT_COMMAND="_tbrief_bash_prompt_cmd${PROMPT_COMMAND:+;$PROMPT_COMMAND}"
trap _tbrief_bash_exit EXIT HUP TERM
