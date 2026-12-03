# termbrief (CLI: tbrief) Zsh / Oh-My-Zsh integration
[[ -o interactive ]] || return 0
[[ "${TERM:-}" != "dumb" ]] || return 0
(( ${+__TBRIEF_INITIALIZED} )) && return 0

# Resolve `tbrief` binary path
if [[ -n "${TERMBRIEF_BIN:-}" && -x "${TERMBRIEF_BIN}" ]]; then
  typeset -g __TBRIEF_BIN="${TERMBRIEF_BIN}"
elif (( ${+commands[tbrief]} )); then
  typeset -g __TBRIEF_BIN="${commands[tbrief]}"
else
  return 0
fi

# Auto PTY wrap mode (`capture.mode = "pty"` or `TERMBRIEF_CAPTURE_MODE=pty`)
if [[ "${TERMBRIEF_WRAPPED:-}" != "1" ]] \
  && [[ -z "${TMUX_PANE:-}${WEZTERM_PANE:-}${KITTY_WINDOW_ID:-}${ZELLIJ_PANE_ID:-}" ]] \
  && [[ -z "${ZSH_EXECUTION_STRING:-}" ]] \
  && [[ -z "${VSCODE_RESOLVING_ENVIRONMENT:-}" ]] \
  && [[ -z "${INSIDE_EMACS:-}" ]] \
  && [[ -t 0 && -t 1 ]]; then
  if "$__TBRIEF_BIN" check-auto-pty >/dev/null 2>&1; then
    export TERMBRIEF_WRAPPED=1
    exec "$__TBRIEF_BIN" wrap --shell "${SHELL:-zsh}"
  fi
fi

typeset -g __TBRIEF_INITIALIZED=1

# Cooperate cleanly with Oh-My-Zsh lib/termsupport.zsh:
# Prevent OMZ from overwriting smart titles on every prompt while keeping OSC 7 cwd tracking intact.
export DISABLE_AUTO_TITLE="true"

zmodload zsh/datetime 2>/dev/null
zmodload zsh/mathfunc 2>/dev/null

if [[ -z "${TERMBRIEF_SESSION_ID:-}" || "${TERMBRIEF_SESSION_PID:-}" != "$$" ]]; then
  export TERMBRIEF_SESSION_ID="tbrief-zsh-$$-${EPOCHSECONDS:-$(date +%s)}"
  export TERMBRIEF_SESSION_PID="$$"
fi
typeset -g __TBRIEF_TITLE_FILE="$("$__TBRIEF_BIN" title-cache-path "$TERMBRIEF_SESSION_ID" 2>/dev/null)"
typeset -gi __TBRIEF_CMD_ACTIVE=0
typeset -gF __TBRIEF_CMD_START=0

# Expose `tbrief` and short alias `tbr` even when binary resides only inside the plugin repo
if ! (( ${+commands[tbrief]} )); then
  function tbrief() {
    "$__TBRIEF_BIN" "$@"
  }
fi

function tbr() {
  "$__TBRIEF_BIN" sum "$@"
}

function _tbrief_restore_cached_title() {
  [[ -z "${TMUX_PANE:-}" ]] || return 0
  if [[ -n "${__TBRIEF_TITLE_FILE:-}" && -r "$__TBRIEF_TITLE_FILE" ]]; then
    local cached_title
    cached_title="$(<"$__TBRIEF_TITLE_FILE")"
    if [[ -n "$cached_title" ]]; then
      printf '\033]0;%s\007\033]1;%s\007\033]2;%s\007' "$cached_title" "$cached_title" "$cached_title"
      return 0
    fi
  fi
  local fallback_dir="${PWD:t}"
  [[ -z "$fallback_dir" ]] && fallback_dir="/"
  printf '\033]0;%s\007\033]1;%s\007\033]2;%s\007' "$fallback_dir" "$fallback_dir" "$fallback_dir"
}

function _tbrief_preexec() {
  emulate -L zsh
  local raw_cmd="$1"
  __TBRIEF_CMD_ACTIVE=1
  __TBRIEF_CMD_START="${EPOCHREALTIME:-0}"
  "$__TBRIEF_BIN" hook preexec \
    --session "$TERMBRIEF_SESSION_ID" \
    --shell "zsh" \
    --pid "$$" \
    --cwd "$PWD" \
    --cmd "$raw_cmd" >/dev/null 2>&1
}

function _tbrief_precmd() {
  local exit_code=$?
  emulate -L zsh

  _tbrief_restore_cached_title

  if (( __TBRIEF_CMD_ACTIVE )); then
    __TBRIEF_CMD_ACTIVE=0
    local -i dur_ms=0
    if (( ${+EPOCHREALTIME} )) && (( __TBRIEF_CMD_START > 0 )); then
      (( dur_ms = int((EPOCHREALTIME - __TBRIEF_CMD_START) * 1000.0) ))
      (( dur_ms < 0 )) && dur_ms=0
    fi
    "$__TBRIEF_BIN" hook precmd \
      --session "$TERMBRIEF_SESSION_ID" \
      --exit-code "$exit_code" \
      --duration-ms "$dur_ms" \
      --cwd "$PWD" >/dev/null 2>&1
  fi
}

function _tbrief_zshexit() {
  "$__TBRIEF_BIN" hook exit --session "$TERMBRIEF_SESSION_ID" >/dev/null 2>&1
}

autoload -Uz add-zsh-hook
add-zsh-hook preexec _tbrief_preexec
add-zsh-hook precmd _tbrief_precmd
add-zsh-hook zshexit _tbrief_zshexit

# ZLE hotkey widget (default Alt+s, disable with TERMBRIEF_HOTKEY="none")
function _tbrief_summary_widget() {
  local saved_buf="$BUFFER"
  local saved_cur="$CURSOR"
  zle -I
  echo ""
  "$__TBRIEF_BIN" sum
  BUFFER="$saved_buf"
  CURSOR="$saved_cur"
  zle reset-prompt
}

if [[ "${TERMBRIEF_HOTKEY:-^[s}" != "none" ]]; then
  zle -N _tbrief_summary_widget
  bindkey "${TERMBRIEF_HOTKEY:-^[s}" _tbrief_summary_widget
fi
