# Oh-My-Zsh / Zinit / Zim / Antidote standard plugin entry for termbrief (`tbrief`)
typeset -g __TBRIEF_PLUGIN_DIR="${0:A:h}"

if [[ -z "${TERMBRIEF_BIN:-}" ]]; then
  if [[ -x "$__TBRIEF_PLUGIN_DIR/target/release/tbrief" ]]; then
    export TERMBRIEF_BIN="$__TBRIEF_PLUGIN_DIR/target/release/tbrief"
  elif (( ${+commands[tbrief]} )); then
    export TERMBRIEF_BIN="${commands[tbrief]}"
  elif [[ -x "$HOME/.cargo/bin/tbrief" ]]; then
    export TERMBRIEF_BIN="$HOME/.cargo/bin/tbrief"
  elif [[ -x "$__TBRIEF_PLUGIN_DIR/target/debug/tbrief" ]]; then
    export TERMBRIEF_BIN="$__TBRIEF_PLUGIN_DIR/target/debug/tbrief"
  else
    if [[ -o interactive && -z "${__TBRIEF_WARNED_MISSING_BIN:-}" ]]; then
      typeset -g __TBRIEF_WARNED_MISSING_BIN=1
      print -P "%F{yellow}[termbrief]%f 未检测到已编译的 tbrief 二进制，请运行: (cd $__TBRIEF_PLUGIN_DIR && cargo build --release)" >&2
    fi
    return 0
  fi
fi

source "$__TBRIEF_PLUGIN_DIR/shell/zsh.zsh"
