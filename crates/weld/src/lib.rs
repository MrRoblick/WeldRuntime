//! Native host for a local Roblox WebClient WASM build.
mod app;
mod audio;
mod backends;
mod em_asm;
mod embind;
mod fibers;
mod gfx;
mod memory;
mod network;
mod opfs;
mod platform;
mod rna;
mod runtime;
mod text_input;
mod threads;
mod version;
mod wasi;
mod wgpu_backend;
#[cfg(windows)]
mod windows_text;

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use anyhow::{Context, Result, ensure};
use runtime::{MainThreadTask, RuntimeState};

pub use runtime::{PlatformInputEvent as InputEvent, PresentMode, RuntimeConfig as Config};
pub use version::{InstalledVersion, download_version};

/// A single client session backed by the files in a version directory.
pub struct Weld {
    config: Config,
    handle: WeldHandle,
}

impl Weld {
    /// Open a directory containing WebClient.wasm, or the parent of a legacy
    /// resources directory. This checks the files without starting the game.
    pub fn new(version_dir: impl AsRef<Path>) -> Result<Self> {
        let directory = version_dir.as_ref();
        let resources = if directory.join("WebClient.wasm").is_file() {
            directory.to_owned()
        } else {
            directory.join("resources")
        };
        ensure!(
            resources.join("WebClient.wasm").is_file(),
            "WebClient.wasm is missing in {} or its resources directory",
            directory.display()
        );
        let resources_dir = resources
            .canonicalize()
            .with_context(|| format!("opening {}", resources.display()))?;
        let mut config = Config {
            fs_dir: resources_dir.join("fs"),
            resources_dir,
            ..Config::default()
        };
        let metadata = config.resources_dir.join(version::MANIFEST);
        match fs::read(&metadata) {
            Ok(data) => {
                let release: version::Release = serde_json::from_slice(&data)
                    .with_context(|| format!("reading {}", metadata.display()))?;
                config.engine_base_url = release.cdn_url()?.to_string();
                if !release.channel.eq_ignore_ascii_case("live") {
                    config.channel = release.channel;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if let Some(name) = directory.file_name().and_then(|name| name.to_str()) {
                    if let Ok(release) =
                        version::Release::new(name.trim_end_matches("-RobloxWebClient"), "live")
                    {
                        config.engine_base_url = release.cdn_url()?.to_string();
                    }
                }
            }
            Err(err) => return Err(err).with_context(|| format!("reading {}", metadata.display())),
        }
        Ok(Self {
            config,
            handle: WeldHandle::default(),
        })
    }

    pub fn config_mut(&mut self) -> &mut Config {
        &mut self.config
    }

    /// Select the Roblox place to join at startup.
    pub fn join(mut self, place_id: u64) -> Self {
        self.config.place_id = Some(place_id);
        self
    }

    /// Join a specific server instance of a place.
    pub fn join_instance(mut self, place_id: u64, job_id: impl Into<String>) -> Self {
        self.config.place_id = Some(place_id);
        self.config.job_id = Some(job_id.into());
        self
    }

    /// Obtain a thread-safe controller before transferring control to the event loop.
    pub fn handle(&self) -> WeldHandle {
        self.handle.clone()
    }

    /// Run the desktop window on the main OS thread until the session exits.
    pub fn run(self) -> Result<()> {
        self.run_mode(false)
    }

    /// Run the client on the calling thread with the headless graphics backend.
    pub fn run_headless(self) -> Result<()> {
        self.run_mode(true)
    }

    fn run_mode(mut self, headless: bool) -> Result<()> {
        ensure!(
            self.config
                .place_id
                .is_none_or(|id| id > 0 && i64::try_from(id).is_ok()),
            "place ID must be a positive 64-bit signed integer"
        );
        ensure!(
            self.config
                .job_id
                .as_deref()
                .is_none_or(|job| !job.trim().is_empty()),
            "job ID must not be empty"
        );
        ensure!(
            self.config.audio_volume.is_finite(),
            "audio volume must be finite"
        );
        self.config.width = self.config.width.max(1);
        self.config.height = self.config.height.max(1);
        self.config.audio_volume = self.config.audio_volume.clamp(0.0, 2.0);
        if let Some(cookie) = self.config.auth_cookie.take() {
            self.config.set_auth_cookie(&cookie);
        }
        app::run(self.config, self.handle, headless)
    }
}

#[derive(Default)]
struct Session {
    runtime: Mutex<Weak<RuntimeState>>,
    stopping: AtomicBool,
}

/// Controls a running session from another thread.
#[derive(Clone, Default)]
pub struct WeldHandle(Arc<Session>);

impl WeldHandle {
    /// Request shutdown, including before the client has started.
    pub fn shutdown(&self) {
        self.0.stopping.store(true, Ordering::SeqCst);
        if let Some(rt) = self.runtime() {
            rt.stop();
        }
    }

    /// Whether the WASM runtime is available for input and audio commands.
    pub fn is_running(&self) -> bool {
        self.running_runtime().is_some()
    }

    /// Queue a client input event. Returns false before startup or after shutdown.
    pub fn send_input(&self, event: InputEvent) -> bool {
        let Some(rt) = self.running_runtime() else {
            return false;
        };
        rt.push_main_task(MainThreadTask::InputEvent(event));
        true
    }

    /// Set the master volume in the range 0 to 2.
    pub fn set_volume(&self, volume: f32) -> bool {
        let Some(rt) = self.running_runtime() else {
            return false;
        };
        if !volume.is_finite() {
            return false;
        }
        rt.audio_backend.set_volume(volume.clamp(0.0, 2.0));
        true
    }

    pub fn set_muted(&self, muted: bool) -> bool {
        let Some(rt) = self.running_runtime() else {
            return false;
        };
        rt.audio_backend.set_muted(muted);
        true
    }

    fn runtime(&self) -> Option<Arc<RuntimeState>> {
        self.0.runtime.lock().unwrap().upgrade()
    }

    fn running_runtime(&self) -> Option<Arc<RuntimeState>> {
        self.runtime()
            .filter(|rt| !rt.should_exit.load(Ordering::SeqCst))
    }

    fn is_stopping(&self) -> bool {
        self.0.stopping.load(Ordering::SeqCst)
    }

    fn attach(&self, rt: &Arc<RuntimeState>) {
        *self.0.runtime.lock().unwrap() = Arc::downgrade(rt);
        if self.is_stopping() {
            rt.stop();
        }
    }

    fn finish(&self) {
        if let Some(rt) = std::mem::take(&mut *self.0.runtime.lock().unwrap()).upgrade() {
            rt.stop();
        }
    }
}
