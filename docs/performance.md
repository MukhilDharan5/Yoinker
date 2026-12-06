# Performance and hardware verification

These measurements were collected on Fedora Linux 45 (kernel `7.3.6-300.fc45.x86_64`) with BlueZ and PipeWire 1.6.12. The connected tests used wireless TLS ADB with a Samsung Galaxy M35 5G running Android 17 and One UI 9.

## Live earbud handoff verification

On December 3, 2026, the `yoinker tui` log recorded a round-trip handoff of Airdopes 141 between the Galaxy M35 5G and the Linux computer. The TUI showed wireless ADB connected when the screenshot was captured.

| Logged outcome, in order | Handoff engine elapsed time |
|---|---:|
| Airdopes 141 was already connected to the phone | 3,174 ms |
| Transferred Airdopes 141 from the phone to the computer | 11,574 ms |
| Airdopes 141 was already active on the computer | 1,461 ms |
| Yeeted Airdopes 141 back to the phone | 11,429 ms |

Each time is one observation. The daemon logs the handoff engine's elapsed time, which covers the engine's prerequisite checks and routing work. [Handoff timing implementation](../src/handoff/mod.rs)

## Release binary sizes

| Binary | Size |
|---|---:|
| `yoinker` | 2,492,480 bytes |
| `yoinkerd` | 2,499,648 bytes |

The release profile enables size optimization, link-time optimization, symbol stripping, and a single codegen unit. [Release profile](../Cargo.toml)

## CLI latency

The benchmark used an isolated XDG environment and an unconfigured daemon. The measurements are wall-clock times that include starting the CLI process.

| Command | Elapsed time |
|---|---:|
| `yoinker version` | 2.89 ms, 1.53 ms, 1.52 ms |
| `yoinker daemon status` | 7.37 ms |
| `yoinker status --json` | 1.73 ms |

## Daemon resource use

| Metric | Unconfigured at startup | Unconfigured after 10 seconds | Connected to the phone |
|---|---:|---:|---:|
| Resident memory (VmRSS) | 4,400 kB | 4,464 kB | 9,836 kB |
| Peak resident memory (VmHWM) | 4,400 kB | 4,464 kB | 10,872 kB |
| Virtual memory (VmSize) | 208,256 kB | — | 281,872 kB |
| Threads | 4 | 1 | 3 |

The daemon accumulated zero CPU clock ticks over the 10-second unconfigured idle window and the 5-second connected idle window. The unconfigured run recorded 130 voluntary and 2 involuntary context switches by the end of the observation.

Run the isolated benchmark from the project directory with Python 3 and the release binaries available.

```bash
cargo build --release --locked
./scripts/measure_perf.sh
```

[Benchmark script](../scripts/measure_perf.sh)
