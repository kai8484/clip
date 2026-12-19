# clip

Lightweight Windows instant-replay recorder.

Captures in RAM on GPU (DXGI Desktop Duplication -> D3D11 NV12 -> Media Foundation H.264/HEVC) and saves the last seconds on hotkey press.

## Build

```bash
cargo +1.99.1 build --release -p clip-rune
```

The build produces `target/release/clip-rune.exe`, the tray recorder and Rune settings UI. Releases ship it as `clip.exe`.

Data, logs (`data/clip.log`), and saved clips live next to the executable.

## License

[GPL-3.0-or-later](LICENSE)
