mod config;

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use weld::{Config, Weld};

const HELP: &str = "Usage:
  weld download [latest|version-HASH] [--channel CHANNEL] [--out DIR]
  weld run DIR [--place-id ID|URL] [--job-id ID] [--cookie-file FILE] [OPTIONS]

Run options:
  -p, --place-id ID|URL   Roblox place to join (ROBLOX_PLACE_ID)
  -j, --job-id ID        Server instance (job) ID to join (ROBLOX_JOB_ID)
  -c, --cookie VALUE     .ROBLOSECURITY cookie (ROBLOX_COOKIE)
      --cookie-file FILE Read the raw session token (default ./roblosecurity.txt)
      --config FILE      JSON configuration (default looks for ./weld.json)
      --storage DIR      Writable client storage (default ./rbx-storage)
      --base-url URL     Roblox site URL (ROBLOX_BASE_URL)
      --engine-base URL  Override the version's asset CDN (ROBLOX_ENGINE_BASE_URL)
      --channel NAME     Override the engine channel (ROBLOX_CHANNEL)
      --headless         Run without a window
      --no-webgpu        Select the headless WebGL compatibility backend
      --present-mode MODE WebGPU presentation mode (Fifo, FifoRelaxed, Immediate, Mailbox)
      --webgpu-timestamp-interval N  Sample GPU timestamps every N frames (1 to 120, default 4)
      --wasm-inline      Enable Cranelift function inlining for the WASM client
  -v, --verbose          Show runtime timings, diagnostics and WASM crash backtraces
      --no-audio         Disable audio output
      --mute             Start muted
      --volume NUMBER    Master volume, 0 to 2
      --audio-fastpath  Use the FMOD SharedArrayBuffer fastpath (experimental)
  -h, --help             Show this help
  -V, --version          Show the Weld CLI version";

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let command = args.next();
    let args: Vec<_> = args.collect();
    match command.as_deref().and_then(|arg| arg.to_str()) {
        None if command.is_none() => println!("{HELP}"),
        Some("-h" | "--help" | "help") => println!("{HELP}"),
        Some("-V" | "--version") => println!("weld {}", env!("CARGO_PKG_VERSION")),
        Some("download" | "run") if args.first().is_some_and(|a| a == "-h" || a == "--help") => {
            println!("{HELP}")
        }
        Some("download") => download(&args)?,
        Some("run") => run(&args)?,
        _ => bail!(
            "unknown command {:?}; see weld --help",
            command.unwrap_or_default()
        ),
    }
    Ok(())
}

fn download(args: &[OsString]) -> Result<()> {
    let mut args = args.iter();
    let mut channel = None;
    let mut output = None;
    let mut version = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("-h" | "--help") => {
                println!("{HELP}");
                return Ok(());
            }
            Some("--channel") => channel = Some(string_value(args.next(), "--channel")?),
            Some("-o" | "--out") => output = Some(Path::new(value(args.next(), "--out")?)),
            Some(pin) if !pin.starts_with('-') && version.is_none() => version = Some(pin),
            _ => bail!("unexpected download argument {arg:?}"),
        }
    }
    let installed = weld::download_version(
        version.filter(|version| *version != "latest"),
        channel.unwrap_or("live"),
        output,
    )?;
    println!(
        "Downloaded {} to {}",
        installed.version,
        installed.directory.display()
    );
    Ok(())
}

fn run(args: &[OsString]) -> Result<()> {
    let mut args = args.iter();
    let directory = args
        .next()
        .context("expected a version directory; see weld --help")?;
    let mut weld = Weld::new(directory)?;
    let config = weld.config_mut();
    config::load_environment(config)?;
    let mut settings = None;
    let mut overrides = config::FileConfig::default();
    let mut cookie_file = None;
    let mut headless = false;

    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("-h" | "--help") => {
                println!("{HELP}");
                return Ok(());
            }
            Some("--config") => settings = Some(Path::new(value(args.next(), "--config")?)),
            Some("--headless") => headless = true,
            Some("--no-webgpu") => overrides.enable_webgpu = Some(false),
            Some("--present-mode") => {
                overrides.present_mode = Some(string_value(args.next(), "--present-mode")?.into());
            }
            Some("--webgpu-timestamp-interval") => {
                overrides.webgpu_timestamp_interval = Some(
                    string_value(args.next(), "--webgpu-timestamp-interval")?
                        .parse()
                        .context("invalid WebGPU timestamp interval")?,
                );
            }
            Some("--wasm-inline") => overrides.wasm_inline = Some(true),
            Some("-v" | "--verbose") => overrides.verbose = Some(true),
            Some("--no-audio") => overrides.enable_audio = Some(false),
            Some("--mute") => overrides.audio_muted = Some(true),
            Some("--volume") => {
                overrides.audio_volume = Some(
                    string_value(args.next(), "--volume")?
                        .parse()
                        .context("invalid volume")?,
                );
            }
            Some("--audio-fastpath") => overrides.audio_fastpath = Some(true),
            Some("-p" | "--place-id") => {
                let place = string_value(args.next(), "--place-id")?;
                overrides.place_id = Some(serde_json::Value::String(place.into()));
            }
            Some("-j" | "--job-id") => {
                overrides.job_id = Some(string_value(args.next(), "--job-id")?.into());
            }
            Some("--base-url") => {
                overrides.base_url = Some(string_value(args.next(), "--base-url")?.into())
            }
            Some("--engine-base") => {
                overrides.engine_base_url = Some(string_value(args.next(), "--engine-base")?.into())
            }
            Some("--channel") => {
                overrides.channel = Some(string_value(args.next(), "--channel")?.into())
            }
            Some("--storage") => {
                overrides.storage = Some(PathBuf::from(value(args.next(), "--storage")?))
            }
            Some("-c" | "--cookie") => {
                overrides.auth_cookie = Some(string_value(args.next(), "--cookie")?.into());
                cookie_file = None;
            }
            Some("--cookie-file") => {
                cookie_file = Some(Path::new(value(args.next(), "--cookie-file")?))
            }
            Some(place) if !place.starts_with('-') && overrides.place_id.is_none() => {
                overrides.place_id = Some(serde_json::Value::String(place.into()));
            }
            _ => bail!("unexpected run argument {arg:?}"),
        }
    }

    if let Some(path) = settings.or_else(|| {
        Path::new("weld.json")
            .is_file()
            .then_some(Path::new("weld.json"))
    }) {
        config::FileConfig::load(path)?.apply(config)?;
    }
    overrides.apply(config)?;
    if let Some(path) = cookie_file {
        let cookie = fs::read_to_string(path)
            .with_context(|| format!("reading cookie file {}", path.display()))?;
        config.set_auth_cookie(&cookie);
        ensure!(
            config.auth_cookie.is_some(),
            "{} does not contain a valid .ROBLOSECURITY value",
            path.display()
        );
    } else if config.auth_cookie.is_none() {
        load_default_cookie(config);
    }

    if headless {
        weld.run_headless()
    } else {
        weld.run()
    }
}

fn load_default_cookie(config: &mut Config) {
    for path in [
        PathBuf::from("roblosecurity.txt"),
        PathBuf::from("cookie.txt"),
        PathBuf::from(".roblosecurity"),
        config.opfs_dir.join("auth_cookie.txt"),
    ] {
        if let Ok(cookie) = fs::read_to_string(path) {
            config.set_auth_cookie(&cookie);
            if config.auth_cookie.is_some() {
                break;
            }
        }
    }
}

fn value<'a>(arg: Option<&'a OsString>, option: &str) -> Result<&'a OsString> {
    arg.with_context(|| format!("{option} requires a value"))
}

fn string_value<'a>(arg: Option<&'a OsString>, option: &str) -> Result<&'a str> {
    value(arg, option)?
        .to_str()
        .with_context(|| format!("{option} requires UTF-8 text"))
}
