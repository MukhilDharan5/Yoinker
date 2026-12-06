#!/usr/bin/env bash
set -euo pipefail

BIN_DIR="${HOME}/.local/bin"
SYSTEMD_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/systemd/user"
BASH_COMP_DIR="${XDG_DATA_HOME:-${HOME}/.local/share}/bash-completion/completions"
ZSH_COMP_DIR="${XDG_DATA_HOME:-${HOME}/.local/share}/zsh/site-functions"
FISH_COMP_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/fish/completions"

if command -v systemctl >/dev/null 2>&1; then
  systemctl --user stop yoinkerd.service >/dev/null 2>&1 || true
  systemctl --user disable yoinkerd.service >/dev/null 2>&1 || true
fi

if command -v yoinker >/dev/null 2>&1; then
  yoinker daemon stop >/dev/null 2>&1 || true
fi

rm -f "${BIN_DIR}/yoinker" "${BIN_DIR}/yoinkerd"
rm -f "${SYSTEMD_DIR}/yoinkerd.service"
rm -f "${BASH_COMP_DIR}/yoinker" "${ZSH_COMP_DIR}/_yoinker" "${FISH_COMP_DIR}/yoinker.fish"

if command -v systemctl >/dev/null 2>&1; then
  systemctl --user daemon-reload >/dev/null 2>&1 || true
fi

echo "Removed Yoinker binaries, systemd user service, and shell completions."
echo "Preserved user config/state under:"
echo "  ${XDG_CONFIG_HOME:-${HOME}/.config}/yoinker"
echo "  ${XDG_STATE_HOME:-${HOME}/.local/state}/yoinker"
