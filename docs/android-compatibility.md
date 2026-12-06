# Android compatibility

Yoinker requires Android 12 (API 31) or later for per-device Bluetooth control. The phone's ADB shell must have `BLUETOOTH_CONNECT` and `BLUETOOTH_PRIVILEGED`, and the embedded Bluetooth bridge must pass its runtime probe. Firmware and device management policies can affect these capabilities.

| Environment | Expected behavior |
|---|---|
| Android 12 or later with both permissions and a working bridge | Yoinker enables per-device Bluetooth control |
| Android 11 or earlier | The capability check rejects per-device Bluetooth control |
| Restricted OEM build or managed phone | The capability check reports a missing permission or bridge error |
| Wireless debugging disabled or authorization revoked | Yoinker reports the ADB state. Restore wireless debugging or pairing on the phone. |

Run `yoinker doctor` with the daemon running to inspect the current phone and report capability failures. [CLI reference](cli.md)

## Verified device

The Samsung Galaxy M35 5G (`SM-M356B`) was tested with Android 17 (API 37) and One UI 9. The ADB shell ran as UID 2000 in the `u:r:shell:s0` SELinux domain. The probe confirmed both required permissions and reported device querying, connection, disconnection, and active-device selection as available.

On December 3, 2026, the TUI log recorded a successful handoff of Airdopes 141 to Linux and back to the phone. It also recorded successful requests when the earbuds were already at the requested destination. [Live handoff timings](performance.md#live-earbud-handoff-verification)

## How Android control works

On the verified phone, `cmd bluetooth_manager` exposed adapter-level commands only, and `dumpsys bluetooth_manager` provided profile state with masked Bluetooth addresses. Yoinker combines that diagnostic state with unmasked device records from an embedded DEX helper.

The Android backend starts the helper with `app_process` under the authorized ADB shell and uses the `com.android.shell` package context. The helper uses `BluetoothDevice` and `BluetoothAdapter` APIs to query bonded devices, connect or disconnect the selected device, and request active audio routing. The backend re-queries Bluetooth state after connect and disconnect operations to verify the target state and check that unrelated devices retained their bonded and connected status. [Android backend](../src/android/adb_backend.rs) · [Bridge generator](../scripts/gen_bt_bridge_dex.py)

The capability probe reports whether these operations are available on the current phone. A device query may still succeed through `dumpsys bluetooth_manager` when per-device control is unavailable.
