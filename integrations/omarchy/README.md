# phone-cli for Omarchy

Native Omarchy 4.5 / 4.6+ bar widget and keyboard-driven panel for [`phone-cli`](https://github.com/lusor-ai/phone-cli), built for local iPhone and Android CLI workflows with an inline `phone doctor` strip, 1-click `phone live` browser control, interactive UI snapshots, screenshots, and an optional `--cloud` toggle.

![phone-cli Omarchy plugin preview](preview.png)

## Features

- **Local-first `phone-cli` control (zero account or LLM key required)**: Lists connected iPhones (iOS 27+ over Wi-Fi, Tailscale, or USB) and Android devices (Wireless Debugging over Wi-Fi, USB `adb`, Direct ADB, or emulators) using `phone devices --json`.
- **Inline `phone doctor` health strip**: Surfaces iOS, Android ADB, and optional Cloud transport readiness directly inside the panel.
- **CLI power actions**:
  - **Live View (`phone live --open`)**: Launches `phone-cli`'s interactive browser Live View overlay and cleanly stops it on re-click.
  - **Snapshot (`phone snapshot -i --json`)**: Captures interactive `{ ref, seq }` UI elements, writes only a minimized metadata summary (`mode`, `refCount`, `seq`, `capturedAt`, with zero raw screen text written to disk) to user-only `$XDG_RUNTIME_DIR/io.github.lusor-ai.phone-cli-snapshot.json` (or keeps it in memory when `XDG_RUNTIME_DIR` is unset), and reports status after the write succeeds.
  - **Screenshot (`phone screenshot`)**: Saves timestamped PNG screenshots to `~/Pictures/`.
  - **Home (`phone press home`)**: Sends the hardware Home key.
- **Optional `--cloud` toggle**: Flip between `Local` and `--cloud` (`phone --cloud devices --json`) right in the header or press `c` when `LUSOR_API_KEY` is exported in your session environment.
- **Native Omarchy 4.5 / 4.6+ bar support**: Supports horizontal, vertical, and transparent bars, all Omarchy themes via `Commons.Color`, keyboard navigation, and `omarchy-shell` IPC.

## Installation

Install directly through Omarchy's plugin manager:

```bash
omarchy plugin add https://github.com/lusor-ai/omarchy-phone-cli.git --enable
```

## External dependencies

- **`phone-cli` (`phone` binary on `PATH`)**: Follow the [phone-cli quick-start guide](https://github.com/lusor-ai/phone-cli#quick-start) to place the `phone` binary on your `PATH`.
- **Optional `--cloud` mode**: Export `LUSOR_API_KEY` (created at [app.lusor.ai](https://app.lusor.ai)) in your desktop session environment. The plugin delegates `--cloud` requests directly to `phone --cloud` and never stores credentials on disk.

## Usage

- Click the **phone-cli** widget in the bar (or toggle it with IPC):
  ```bash
  omarchy-shell ipc call io.github.lusor-ai.phone-cli toggle
  ```
- **Keyboard shortcuts inside the panel**:
  - `Up` / `Down` (or `k` / `j`): Select device
  - `Enter`: Launch or stop `phone live --open` for the selected device
  - `s`: Run `phone snapshot -i --json` and save a minimized summary (zero raw screen text) to user-only `$XDG_RUNTIME_DIR/io.github.lusor-ai.phone-cli-snapshot.json`
  - `c`: Toggle between `Local` and `--cloud` mode
  - `r`: Refresh devices and `phone doctor`
  - `Tab` / `Shift+Tab`: Switch to adjacent bar panels
  - `Esc`: Close the panel

## Configuration

Configure the widget in `~/.config/omarchy/shell.json` under `io.github.lusor-ai.phone-cli`:

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `pollSeconds` | integer (`5`-`300`) | `15` | Refresh interval in seconds while the panel is open and active. |
| `showCount` | boolean | `true` | Show the ready device count next to the bar icon on horizontal bars. |
| `defaultMode` | `local` or `cloud` | `local` | Initial discovery mode (`local` or `--cloud`). |

## Removal

Remove the plugin cleanly with Omarchy's plugin manager:

```bash
omarchy plugin remove io.github.lusor-ai.phone-cli
```

## License

MIT. See [LICENSE](LICENSE).
