# Security

Yoinker uses Android's authorized TLS wireless debugging transport. A paired ADB host has shell access to the phone, and Yoinker runs its Bluetooth helper with that shell's existing permissions. The daemon runs as a normal Linux user and uses the system ADB server and its existing authorization keys.

## Phone identity and pairing

The daemon uses the configured phone's hardware serial and saved mDNS identity to rediscover wireless ADB endpoints when their addresses or ports change. Phone-specific ADB commands target a transport explicitly with `adb -s`. Android can revoke the computer's authorization from its Wireless debugging settings.

Yoinker validates the six-digit pairing code and passes it to `adb pair`. It keeps the code out of its configuration and log files. Use the interactive prompt to keep the code out of shell command history.

## Trusted networks

An optional allowlist restricts Yoinker's wireless ADB connections to named NetworkManager connections.

```bash
yoinker config add-trusted-network "Home Wi-Fi"
```

Yoinker permits any network when the list is empty. With a list configured, at least one active NetworkManager connection name must match, ignoring case. When the daemon detects an untrusted network, it disconnects its ADB transport, suppresses automatic reconnect, and blocks daemon handoff and connection requests with exit code 11. The allowlist applies to Yoinker's connection policy. Android TLS authorization authenticates the ADB peers.

## Local access

- The daemon listens on a Unix socket under `$XDG_RUNTIME_DIR/yoinker/` by default. The runtime directory is private (`0700`), and the socket has mode `0600`.
- On Linux, the daemon checks the peer UID using `SO_PEERCRED`. A process running as the daemon user can issue requests.
- The protocol uses a fixed set of typed requests and caps incoming JSON lines at 64 KiB.
- Configuration files have mode `0600` in a private directory and are replaced atomically.
- The provided systemd user service sets `NoNewPrivileges=yes` and `UMask=0077`.

[IPC implementation](../src/ipc/mod.rs) · [Configuration implementation](../src/config/mod.rs) · [Systemd unit](../systemd/yoinkerd.service)
