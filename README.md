# Weld

Weld runs Roblox WebClient WASM in a native Rust host with Wasmtime, wgpu and winit. The Cargo workspace contains the `weld` library and the `weld-cli` package, which builds the `weld` executable.

## Quick start

You need a recent stable Rust toolchain with Cargo and an internet connection to download the WebClient and join a place. A windowed session uses a graphics adapter supported by wgpu. The examples below use PowerShell from the repository root.

1. Build the CLI with the locked workspace dependencies.

   ```powershell
   cargo build --release --locked -p weld-cli
   ```

2. Download a supported WebClient build into a new directory.

   ```powershell
   .\target\release\weld.exe download version-a18da18acb61485c --out ./versions/current
   ```

3. Create `roblosecurity.txt` in the repository root and put the raw value of your `.ROBLOSECURITY` cookie on one line. Keep this file private. Use `--cookie-file` to read it from a different path.

4. Run the client. Replace the example place ID with the numeric ID or Roblox game URL you want to join. Add `--job-id` (or put `gameInstanceId=` in the URL) to join a specific server instance.

   ```powershell
   .\target\release\weld.exe run ./versions/current --place-id 88510061433282
   .\target\release\weld.exe run ./versions/current --place-id 88510061433282 --job-id 3f2a1b4c-5d6e-7f80-9a1b-2c3d4e5f6a7b
   ```

For the full CLI options, run `cargo run --locked -p weld-cli -- --help`.

## WebClient builds

Use `download latest` to resolve the current `WebClientApp` build through Roblox Client Settings. Add `--channel` for a specific deployment channel. Downloads come from the Roblox CDN and default to `versions/version-<hash>` when `--out` is omitted. The destination must be a new directory, and a pinned build must still be available on the CDN.

```powershell
.\target\release\weld.exe download latest
```

Weld implements WebGPU, FMOD audio and session callbacks in Rust for builds `version-a18da18acb61485c` and `version-1ef59424f70d4932`. Other builds may require a new callback table.

`weld run` accepts a directory containing `WebClient.wasm` or a legacy parent directory containing `resources/WebClient.wasm`. Downloads include `weld-version.json`, which sets the asset CDN and channel. For a manually copied build, use `--engine-base` if its indexed assets need to be fetched remotely. Weld looks for local assets under `fs/` and at the root of the version directory.

## Run settings

The first launch compiles the WASM module. Weld stores client data and Wasmtime's compilation cache in `./rbx-storage` by default. Use `--storage DIR` to choose a different writable directory and `--headless` to run without a window.

Weld reads `./weld.json` if present. Use `--config FILE` to select another JSON file. CLI options override corresponding file settings.

- Use `--present-mode Mailbox` or set `"present_mode": "Mailbox"` to request a WebGPU presentation mode. Supported values are `Fifo`, `FifoRelaxed`, `Immediate`, and `Mailbox`. Weld uses `Fifo` by default and falls back to it when the requested mode is unavailable.
- Use `--webgpu-timestamp-interval 16` or set `"webgpu_timestamp_interval": 16` to sample GPU timestamps every 16 frames. The default is 4 frames and the supported range is 1 to 120.
- Use `--wasm-inline` or set `"wasm_inline": true` to experiment with Cranelift function inlining. Inlining uses a separate cache entry. Its first launch can take several minutes and use substantially more RAM during compilation.
- Use `--verbose` for runtime timings, WebGPU surface capabilities, and WASM crash backtraces. The `[Perf]` lines report presentation rate and timings for WASM iterations, queued tasks, buffer mapping, and surface acquisition. On Windows, `CPU ms/s` reports CPU time for the main WASM thread and the whole process. A value of 1000 corresponds to one fully occupied logical CPU.
- Audio uses the FMOD AudioWorklet slowpath by default. `--audio-fastpath` (or `"audio_fastpath": true`) enables the low-latency SharedArrayBuffer fastpath. It activates only after the experience has joined, because the guest mixer panics if the fastpath is driven during startup.

## Rust library

If your Rust project is next to the `weld_runtime` checkout, add this dependency to your `Cargo.toml`.

```toml
[dependencies]
weld = { path = "../weld_runtime/crates/weld" }
```

Use the WebClient directory and cookie file from the quick start, adjusting the paths for your working directory.

```rust,no_run
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut game = weld::Weld::new("./versions/current")?.join(88510061433282);
    let cookie = std::fs::read_to_string("roblosecurity.txt")?;
    game.config_mut().set_auth_cookie(&cookie);
    game.run()?;
    Ok(())
}
```

Call `game.handle()` before `run()` to get a cloneable `WeldHandle` for another thread. The handle supports input events, volume, mute and cooperative shutdown. The GUI event loop must run on the main OS thread. `run_headless()` runs synchronously on the calling thread.

## Development

```powershell
cargo check --workspace --locked
cargo test --workspace --locked
```

## License

Weld is distributed under the [MIT License](LICENSE).
