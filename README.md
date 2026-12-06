# Yoinker

Yoinker switches Bluetooth headphones, earbuds, and speakers between an Android phone and a Linux computer. Pair the audio device with both hosts once, then use a command, terminal dashboard, or desktop shortcut to move the connection without opening either host's Bluetooth settings.

`yoinker yoink` moves the device from Android to Linux. `yoinker yeet` sends it back to the phone. On Linux, Yoinker can also make the device the default PipeWire audio output. For devices configured with multipoint, Yoinker tries to preserve both host connections when possible.

The `yoinkerd` user daemon tracks device state and coordinates each handoff over wireless Android Debug Bridge (ADB) and Linux BlueZ. Android control runs through the authorized ADB shell, with no companion app or root access required. [Architecture](docs/architecture.md) · [Security](docs/security.md)

## Compatibility

The verified setup is Fedora Linux 45 with BlueZ and PipeWire/WirePlumber, a Samsung Galaxy M35 5G running Android 17 with One UI 9, and Airdopes 141 earbuds. The December 3, 2026 TUI log recorded the transfer to Linux in 11.574 seconds and the return to Android in 11.429 seconds. [Live verification and performance](docs/performance.md#live-earbud-handoff-verification)

Other Android devices require Android 12 or later, working wireless debugging, and an ADB shell that can control individual Bluetooth devices. Yoinker checks these capabilities during setup and diagnostics. [Android compatibility](docs/android-compatibility.md)

## Everyday use

| Command | Action |
|---|---|
| `yoinker yoink` | Move the selected audio device to Linux |
| `yoinker yeet` | Move it back to Android |
| `yoinker toggle` | Switch the destination based on the current device state |
| `yoinker status` | Show the selected phone and audio device, ADB status, and last handoff |
| `yoinker tui` | Open the dashboard |
| `yoinker doctor` | Check ADB, discovery, Android permissions, BlueZ, and PipeWire |

Handoff commands use the selected audio device by default. Use `--device` to target another configured device, for example `yoinker yoink --device "Airdopes 141"`. [Command and exit-code reference](docs/cli.md)

In the dashboard, press **Y** to yoink, **R** to yeet back, **T** to toggle, **D** to select a device, **C** to reconnect ADB, or **L** to view logs. **Q** or **Esc** closes the dashboard from the main view and leaves the daemon running.

## License

Yoinker is released under the [MIT License](LICENSE).

## Setup on Fedora Linux

### 1. Install the host tools

Run these commands from the project directory. The install script builds the release binaries, installs them in `~/.local/bin`, and installs a systemd user unit and Bash, Zsh, and Fish completions.

```bash
sudo dnf install rust cargo android-tools wireplumber pipewire-utils avahi-tools
systemctl is-active bluetooth avahi-daemon NetworkManager
systemctl --user is-active pipewire wireplumber
./scripts/install.sh
```

Make sure `~/.local/bin` is on your `PATH`.

### 2. Pair the audio device and authorize wireless ADB

Pair the audio device in the Bluetooth settings of both Android and Linux. Connect the phone and computer to the same local network.

On the phone, open **Developer options → Wireless debugging → Pair device with pairing code**. Keep the dialog open and run the following command on Linux. Enter the six-digit code when prompted.

```bash
yoinker pair
```

If discovery fails, use `yoinker pair --endpoint <IP:PORT>` with the address and port shown in the pairing dialog. Yoinker prompts for the code.

### 3. Configure Yoinker and start the daemon

```bash
yoinker setup
yoinker daemon start
yoinker doctor
yoinker status
```

Setup identifies the phone, checks its Bluetooth capabilities, and imports audio devices already paired in BlueZ. It writes `config.toml` in the Yoinker configuration directory. If the wrong audio device is selected, run `yoinker devices` and then `yoinker select-device <DEVICE>`.

### Optional login startup and keyboard shortcuts

Run `yoinker autostart enable` to start the daemon at login. To bind a command in GNOME, open **Settings → Keyboard → Custom Shortcuts** and enter the full path to the command, such as `/home/YOUR_USER/.local/bin/yoinker toggle`.

### Uninstall

Run `./scripts/uninstall.sh` from the project directory to remove the binaries, service, and completions. The script preserves configuration and state.
