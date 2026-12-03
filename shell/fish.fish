# termbrief (CLI: tbrief) Fish shell integration
status is-interactive; or exit 0
test "$TERM" != "dumb"; or exit 0
set -q __TBRIEF_INITIALIZED; and exit 0

if set -q TERMBRIEF_BIN; and test -x "$TERMBRIEF_BIN"
    set -g __TBRIEF_BIN "$TERMBRIEF_BIN"
else if command -sq tbrief
    set -g __TBRIEF_BIN (command -s tbrief)
else
    exit 0
end

set -g __TBRIEF_INITIALIZED 1
if not set -q TERMBRIEF_SESSION_ID; or test "$TERMBRIEF_SESSION_PID" != "$fish_pid"
    set -gx TERMBRIEF_SESSION_ID "tbrief-fish-$fish_pid-"(date +%s)
    set -gx TERMBRIEF_SESSION_PID "$fish_pid"
end

function tbr
    "$__TBRIEF_BIN" sum $argv
end

function _tbrief_fish_preexec --on-event fish_preexec
    "$__TBRIEF_BIN" hook preexec --session "$TERMBRIEF_SESSION_ID" --shell "fish" --pid "$fish_pid" --cwd "$PWD" --cmd "$argv[1]" >/dev/null 2>&1
end

function _tbrief_fish_postexec --on-event fish_postexec
    set -l code $status
    set -l dur $CMD_DURATION
    "$__TBRIEF_BIN" hook precmd --session "$TERMBRIEF_SESSION_ID" --exit-code "$code" --duration-ms "$dur" --cwd "$PWD" >/dev/null 2>&1
end

function _tbrief_fish_exit --on-event fish_exit
    "$__TBRIEF_BIN" hook exit --session "$TERMBRIEF_SESSION_ID" >/dev/null 2>&1
end
