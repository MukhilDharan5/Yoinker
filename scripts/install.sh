#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DIR="${HOME}/.local/bin"
SYSTEMD_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/systemd/user"
BASH_COMP_DIR="${XDG_DATA_HOME:-${HOME}/.local/share}/bash-completion/completions"
ZSH_COMP_DIR="${XDG_DATA_HOME:-${HOME}/.local/share}/zsh/site-functions"
FISH_COMP_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/fish/completions"

echo "Checking host dependencies..."
missing=0
for tool in cargo rustc adb wpctl pw-dump avahi-browse systemctl; do
  if command -v "$tool" >/dev/null 2>&1; then
    printf "  [OK]   %s -> %s\n" "$tool" "$(command -v "$tool")"
  else
    printf "  [MISS] %s\n" "$tool"
    missing=1
  fi
done

if [ "$missing" -ne 0 ]; then
  echo ""
  echo "Missing required Fedora tools. Install them with:"
  echo "  sudo dnf install rust cargo android-tools wireplumber pipewire-utils avahi-tools"
  exit 1
fi

echo ""
echo "Building native release binaries..."
cargo build --manifest-path "${ROOT_DIR}/Cargo.toml" --release --locked

mkdir -p "${BIN_DIR}" "${SYSTEMD_DIR}" "${BASH_COMP_DIR}" "${ZSH_COMP_DIR}" "${FISH_COMP_DIR}"
install -m 0755 "${ROOT_DIR}/target/release/yoinker" "${BIN_DIR}/yoinker"
install -m 0755 "${ROOT_DIR}/target/release/yoinkerd" "${BIN_DIR}/yoinkerd"
install -m 0644 "${ROOT_DIR}/systemd/yoinkerd.service" "${SYSTEMD_DIR}/yoinkerd.service"

"${BIN_DIR}/yoinker" completions bash > "${BASH_COMP_DIR}/yoinker"
"${BIN_DIR}/yoinker" completions zsh  > "${ZSH_COMP_DIR}/_yoinker"
"${BIN_DIR}/yoinker" completions fish > "${FISH_COMP_DIR}/yoinker.fish"

systemctl --user daemon-reload >/dev/null 2>&1 || true

echo ""
echo "Installed binaries:"
echo "  ${BIN_DIR}/yoinker"
echo "  ${BIN_DIR}/yoinkerd"
echo "Installed systemd user unit (not automatically enabled):"
echo "  ${SYSTEMD_DIR}/yoinkerd.service"
echo "Installed shell completions for bash, zsh, and fish."
echo ""
echo "Next steps:"
echo "  1. Ensure ~/.local/bin is in your PATH"
echo "  2. Run: yoinker setup"
echo "  3. Start daemon: yoinker daemon start"
echo "  4. Optional login autostart: yoinker autostart enable"
