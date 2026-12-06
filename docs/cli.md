# Command-line reference

Run `yoinker --help` for the command list or `yoinker <command> --help` for command-specific options.

## Commands

| Command | Description |
|---|---|
| `yoinker setup` | Check dependencies, identify phone/headset, probe Android capabilities, write `config.toml` |
| `yoinker pair [--endpoint IP:PORT] [--code 123456]` | Pair wireless TLS ADB via `_adb-tls-pairing._tcp` mDNS or explicit endpoint |
| `yoinker connect [PHONE]`, `yoinker disconnect`, `yoinker reconnect` | Manage the wireless ADB connection |
| `yoinker phones [--json]` | List phones known to Yoinker |
| `yoinker devices [--json]` | List configured and BlueZ-paired audio devices. JSON also includes the Android Bluetooth snapshot when available. |
| `yoinker select-phone <PHONE>` | Select default phone by ID, name, or hardware serial |
| `yoinker select-device <DEVICE> [--mac MAC] [--kind headphones\|earbuds\|speaker] [--multipoint]` | Select or register a Bluetooth audio device |
| `yoinker yoink [--device NAME_OR_MAC] [--json]` | Transfer device from phone to computer |
| `yoinker yeet [--device NAME_OR_MAC] [--json]` | Transfer device from computer back to phone |
| `yoinker toggle [--device NAME_OR_MAC] [--json]` | Toggle device between phone and computer |
| `yoinker status [--json] [--refresh]` | Show current status. Use `--json` for the full snapshot and `--refresh` to request fresh state. |
| `yoinker watch [--json]` | Stream real-time handoff and state-change events |
| `yoinker tui` | Launch the event-driven Ratatui terminal interface |
| `yoinker daemon start\|stop\|restart\|status [--json]` | Control the daemon or query its status. Only `status` accepts `--json`. |
| `yoinker autostart <enable\|disable\|status>` | Manage `yoinkerd.service` login startup |
| `yoinker config` | Inspect or update configuration using the subcommands below |
| `yoinker logs [--limit N] [--follow]` | Inspect daemon logs |
| `yoinker doctor [--json]` | Run end-to-end diagnostic checks |
| `yoinker completions <bash\|zsh\|fish>` | Print shell completions |
| `yoinker version` | Print version and host OS |

## Configuration

| Command | Description |
|---|---|
| `yoinker config [show]` | Print the current configuration |
| `yoinker config path` | Print the configuration file path |
| `yoinker config reload` | Ask the running daemon to reload its configuration |
| `yoinker config add-trusted-network <NAME>` | Add a NetworkManager connection name to the wireless ADB allowlist |
| `yoinker config remove-trusted-network <NAME>` | Remove a connection name from the allowlist |

The default configuration file is `~/.config/yoinker/config.toml`. To change default output selection or multipoint for an existing device, edit `audio.set_default_sink_on_yoink` or the `multipoint` field in the corresponding `[[devices]]` entry, then run `yoinker config reload`. The current CLI rejects explicit boolean values for the corresponding setter subcommands.

An empty trusted-network list allows connections on any active network. [Trusted-network policy](security.md#trusted-networks)

## Exit codes

| Code | Name | Meaning |
|---|---|---|
| `0` | `Success` | Operation succeeded |
| `1` | `GeneralError` | I/O, IPC, or unsupported platform error |
| `2` | `InvalidInput` | Bad CLI input, invalid MAC/endpoint, or config error |
| `3` | `DaemonUnavailable` | `yoinkerd` is not running |
| `4` | `PhoneDisconnected` | Phone unreachable or another ADB operation failed |
| `5` | `AdbUnauthorized` | Wireless ADB authorization revoked or pending |
| `6` | `BluetoothUnavailable` | Host BlueZ adapter missing/unpowered or BlueZ failure |
| `7` | `AudioRoutingError` | PipeWire / WirePlumber sink missing or routing failed |
| `8` | `AndroidUnsupported` | Android version/OEM/shell lacks per-device Bluetooth control |
| `9` | `HandoffFailed` | Handoff failed or a check in the daemon's diagnostic report failed |
| `10` | `HandoffBusy` | Another handoff is already executing |
| `11` | `UntrustedNetwork` | The active NetworkManager connections did not match `adb.trusted_networks` |
