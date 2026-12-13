use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use weld::Config;

#[derive(Default, Deserialize)]
pub struct FileConfig {
    #[serde(alias = "placeId")]
    pub place_id: Option<Value>,
    #[serde(alias = "jobId", alias = "gameInstanceId", alias = "game_instance_id")]
    pub job_id: Option<String>,
    #[serde(alias = "authCookie", alias = "cookie")]
    pub auth_cookie: Option<String>,
    #[serde(alias = "roblox_base_url", alias = "baseUrl")]
    pub base_url: Option<String>,
    #[serde(alias = "engineBase")]
    pub engine_base_url: Option<String>,
    pub channel: Option<String>,
    pub storage: Option<PathBuf>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub enable_webgpu: Option<bool>,
    #[serde(alias = "presentMode")]
    pub present_mode: Option<String>,
    #[serde(alias = "webgpuTimestampInterval")]
    pub webgpu_timestamp_interval: Option<u8>,
    #[serde(alias = "wasmInline")]
    pub wasm_inline: Option<bool>,
    pub verbose: Option<bool>,
    #[serde(alias = "audio")]
    pub enable_audio: Option<bool>,
    pub audio_worklet: Option<bool>,
    #[serde(alias = "audioFastpath", alias = "audio_fastpath")]
    pub audio_fastpath: Option<bool>,
    #[serde(alias = "volume")]
    pub audio_volume: Option<f32>,
    #[serde(alias = "mute")]
    pub audio_muted: Option<bool>,
}

impl FileConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let data = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_slice(&data).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn apply(self, cfg: &mut Config) -> Result<()> {
        if let Some(place) = self.place_id {
            if let Some(job) = place.as_str().and_then(parse_job_id) {
                cfg.job_id = Some(job);
            }
            let id = place
                .as_u64()
                .or_else(|| place.as_str().and_then(parse_place_id))
                .filter(|&id| id > 0 && i64::try_from(id).is_ok())
                .context("invalid Roblox place ID")?;
            cfg.place_id = Some(id);
        }
        if let Some(job) = self.job_id {
            let job = job.trim();
            ensure!(!job.is_empty(), "Roblox job ID is empty");
            cfg.job_id = Some(job.to_owned());
        }
        if let Some(cookie) = self.auth_cookie {
            cfg.set_auth_cookie(&cookie);
        }
        if let Some(url) = self.base_url {
            let url = url.trim().trim_end_matches('/');
            ensure!(!url.is_empty(), "Roblox base URL is empty");
            cfg.roblox_base_url = if url.contains("://") {
                format!("{url}/")
            } else {
                format!("https://{url}/")
            };
        }
        if let Some(url) = self.engine_base_url {
            cfg.engine_base_url = url.trim().trim_end_matches('/').into();
        }
        cfg.channel = self
            .channel
            .unwrap_or_else(|| std::mem::take(&mut cfg.channel));
        cfg.opfs_dir = self
            .storage
            .unwrap_or_else(|| std::mem::take(&mut cfg.opfs_dir));
        cfg.width = self.width.unwrap_or(cfg.width);
        cfg.height = self.height.unwrap_or(cfg.height);
        cfg.enable_webgpu = self.enable_webgpu.unwrap_or(cfg.enable_webgpu);
        if let Some(mode) = self.present_mode {
            cfg.present_mode = Some(mode.parse()?);
        }
        if let Some(interval) = self.webgpu_timestamp_interval {
            ensure!(
                (1..=120).contains(&interval),
                "WebGPU timestamp interval must be in 1..=120"
            );
            cfg.webgpu_timestamp_interval = interval;
        }
        cfg.wasm_inline = self.wasm_inline.unwrap_or(cfg.wasm_inline);
        cfg.verbose = self.verbose.unwrap_or(cfg.verbose);
        cfg.enable_audio = self.enable_audio.unwrap_or(cfg.enable_audio);
        cfg.audio_worklet = self.audio_worklet.unwrap_or(cfg.audio_worklet);
        cfg.audio_fastpath = self.audio_fastpath.unwrap_or(cfg.audio_fastpath);
        cfg.audio_volume = self.audio_volume.unwrap_or(cfg.audio_volume);
        cfg.audio_muted = self.audio_muted.unwrap_or(cfg.audio_muted);
        Ok(())
    }
}

pub fn load_environment(cfg: &mut Config) -> Result<()> {
    let get = |name| env::var(name).ok().filter(|value| !value.trim().is_empty());
    FileConfig {
        place_id: get("ROBLOX_PLACE_ID").map(Value::String),
        job_id: get("ROBLOX_JOB_ID"),
        auth_cookie: get("ROBLOX_COOKIE"),
        base_url: get("ROBLOX_BASE_URL"),
        engine_base_url: get("ROBLOX_ENGINE_BASE_URL"),
        channel: get("ROBLOX_CHANNEL"),
        ..FileConfig::default()
    }
    .apply(cfg)
}

fn parse_place_id(value: &str) -> Option<u64> {
    let value = value.trim();
    if let Ok(id) = value.parse() {
        return Some(id);
    }
    let rest = value
        .split_once("/games/")
        .or_else(|| value.split_once("placeId="))?
        .1;
    let end = rest
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

fn parse_job_id(value: &str) -> Option<String> {
    let rest = value
        .trim()
        .split_once("gameInstanceId=")
        .or_else(|| value.split_once("jobId="))?
        .1;
    let end = rest
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'))
        .unwrap_or(rest.len());
    let id = &rest[..end];
    (!id.is_empty()).then(|| id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use weld::PresentMode;

    #[test]
    fn loads_graphics_and_runtime_options_from_json() -> Result<()> {
        let mut cfg = Config::default();
        assert!(!cfg.wasm_inline);
        serde_json::from_str::<FileConfig>(
            r#"{"present_mode":"mailbox","verbose":true,"wasm_inline":true}"#,
        )?
        .apply(&mut cfg)?;
        assert_eq!(cfg.present_mode, Some(PresentMode::Mailbox));
        assert!(cfg.verbose);
        assert!(cfg.wasm_inline);
        FileConfig {
            present_mode: Some("FifoRelaxed".into()),
            ..FileConfig::default()
        }
        .apply(&mut cfg)?;
        assert_eq!(cfg.present_mode, Some(PresentMode::FifoRelaxed));
        assert!(cfg.verbose);
        assert!(cfg.wasm_inline);
        assert!("unsupported".parse::<PresentMode>().is_err());
        Ok(())
    }

    #[test]
    fn parses_job_id_from_launch_url() -> Result<()> {
        let mut cfg = Config::default();
        assert_eq!(cfg.job_id, None);
        serde_json::from_str::<FileConfig>(
            r#"{"place_id":"https://www.roblox.com/games/88510061433282/Game?gameInstanceId=3f2a1b4c-5d6e-7f80-9a1b-2c3d4e5f6a7b"}"#,
        )?
        .apply(&mut cfg)?;
        assert_eq!(cfg.place_id, Some(88510061433282));
        assert_eq!(
            cfg.job_id.as_deref(),
            Some("3f2a1b4c-5d6e-7f80-9a1b-2c3d4e5f6a7b")
        );

        FileConfig {
            job_id: Some("  abc-123  ".into()),
            ..FileConfig::default()
        }
        .apply(&mut cfg)?;
        assert_eq!(cfg.job_id.as_deref(), Some("abc-123"));
        Ok(())
    }

    #[test]
    fn validates_webgpu_timestamp_interval() -> Result<()> {
        let mut cfg = Config::default();
        assert_eq!(cfg.webgpu_timestamp_interval, 4);
        serde_json::from_str::<FileConfig>(r#"{"webgpu_timestamp_interval":16}"#)?
            .apply(&mut cfg)?;
        assert_eq!(cfg.webgpu_timestamp_interval, 16);
        for interval in [0, 121] {
            assert!(
                FileConfig {
                    webgpu_timestamp_interval: Some(interval),
                    ..FileConfig::default()
                }
                .apply(&mut cfg)
                .is_err()
            );
        }
        Ok(())
    }
}
