use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, ensure};
use reqwest::Url;
use reqwest::blocking::{Client, Response};
use serde::{Deserialize, Serialize};

pub(crate) const MANIFEST: &str = "weld-version.json";
pub(crate) const INDEX: &str = "WebClient.fsindex.txt";
pub(crate) const LEGACY_INDEX: &str = "WebClient.metadata.json";
const WASM: &str = "WebClient.wasm";

#[derive(Deserialize, Serialize)]
pub(crate) struct Release {
    pub version: String,
    pub channel: String,
}

impl Release {
    pub fn new(version: &str, channel: &str) -> Result<Self> {
        let version = version.to_ascii_lowercase();
        let hash = version.strip_prefix("version-").unwrap_or(&version);
        ensure!(
            hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "expected a 16-digit hexadecimal WebClient version, optionally prefixed with version-"
        );
        Ok(Self {
            version: format!("version-{hash}"),
            channel: normalize_channel(channel)?,
        })
    }

    pub fn cdn_url(&self) -> Result<Url> {
        let release = Self::new(&self.version, &self.channel)?;
        let channel = if release.channel == "live" {
            String::new()
        } else {
            format!("/channel/{}", release.channel)
        };
        Ok(Url::parse(&format!(
            "https://setup.rbxcdn.com{channel}/webclient/{}-RobloxWebClient",
            release.version
        ))?)
    }
}

fn normalize_channel(channel: &str) -> Result<String> {
    let channel = channel.trim().to_ascii_lowercase();
    if channel.is_empty() {
        return Ok("live".into());
    }
    ensure!(
        channel
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "channel names may contain letters, digits, hyphens and underscores"
    );
    Ok(channel)
}

/// Identifies the version and the directory that can be given to `Weld::new`.
pub struct InstalledVersion {
    pub version: String,
    pub directory: PathBuf,
}

/// Download a pinned WebClient build, or resolve the latest build for the channel.
///
/// When `output` is omitted, creates `versions/version-<hash>`. A completed
/// download is renamed into place after all indexed assets have been written.
pub fn download_version(
    version: Option<&str>,
    channel: &str,
    output: Option<&Path>,
) -> Result<InstalledVersion> {
    let channel = normalize_channel(channel)?;
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(300))
        .build()?;
    let release = match version {
        Some(version) => Release::new(version, &channel)?,
        None => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct ClientVersion {
                client_version_upload: String,
            }
            let mut url =
                Url::parse("https://clientsettingscdn.roblox.com/v2/client-version/WebClientApp")?;
            if channel != "live" {
                url.path_segments_mut()
                    .expect("HTTPS URL")
                    .extend(["channel", &channel]);
            }
            let version: ClientVersion = get(&client, url)?
                .json()
                .context("reading WebClient version")?;
            Release::new(&version.client_version_upload, &channel)?
        }
    };
    let output = output
        .map(Path::to_owned)
        .unwrap_or_else(|| Path::new("versions").join(&release.version));
    install(&client, &release.cdn_url()?, &release, &output)?;
    Ok(InstalledVersion {
        version: release.version,
        directory: output,
    })
}

fn install(client: &Client, base: &Url, release: &Release, output: &Path) -> Result<()> {
    ensure!(!output.try_exists()?, "{} already exists", output.display());
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let stage = StagingDirectory::new(parent)?;

    let response = request(client, asset_url(base, INDEX))?;
    let mut assets = match response.status() {
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::FORBIDDEN => {
            get(client, asset_url(base, LEGACY_INDEX))?.json()?
        }
        _ => {
            let bytes = response.error_for_status()?.bytes()?.to_vec();
            decode_index(&bytes)?
        }
    };

    assets.retain(|asset| !is_javascript(&asset.path));
    for asset in &assets {
        asset.local_path()?;
    }
    let index = encode_index(assets.iter().map(|asset| (asset.path.as_str(), asset.size)));
    fs::write(stage.0.join(INDEX), index)?;
    let mut wasm = get(client, asset_url(base, WASM))?;
    let mut header = [0; 8];
    wasm.read_exact(&mut header)?;
    ensure!(
        header == *b"\0asm\x01\0\0\0",
        "WebClient.wasm has an invalid header"
    );
    let mut file = File::create_new(stage.0.join(WASM))?;
    io::copy(&mut header.as_slice().chain(wasm), &mut file)?;
    drop(file);

    let next = AtomicUsize::new(0);
    let failed = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..8.min(assets.len()))
            .map(|_| {
                scope.spawn(|| -> Result<()> {
                    while !failed.load(Ordering::Relaxed) {
                        let Some(asset) = assets.get(next.fetch_add(1, Ordering::Relaxed)) else {
                            break;
                        };
                        if let Err(err) = fetch_asset(client, base, &stage.0, asset) {
                            failed.store(true, Ordering::Relaxed);
                            return Err(err).with_context(|| format!("downloading {}", asset.path));
                        }
                    }
                    Ok(())
                })
            })
            .collect();
        let mut result = Ok(());
        for worker in workers {
            if let Err(err) = worker
                .join()
                .map_err(|_| anyhow!("asset downloader panicked"))
                .and_then(|r| r)
            {
                result = Err(err);
            }
        }
        result
    })?;
    fs::write(stage.0.join(MANIFEST), serde_json::to_vec(release)?)?;
    ensure!(!output.try_exists()?, "{} already exists", output.display());
    fs::rename(&stage.0, output).with_context(|| format!("installing {}", output.display()))?;
    Ok(())
}

struct StagingDirectory(PathBuf);

impl StagingDirectory {
    fn new(parent: &Path) -> io::Result<Self> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        for attempt in 0..10 {
            let path = parent.join(format!(
                ".weld-{}-{stamp}-{attempt}.partial",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "creating staging directory",
        ))
    }
}

impl Drop for StagingDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Deserialize)]
pub(crate) struct Asset {
    pub path: String,
    pub size: u64,
}

impl Asset {
    fn local_path(&self) -> Result<&str> {
        let path = self.path.strip_prefix('/').unwrap_or(&self.path);
        ensure!(
            path.split('/').all(valid_path_component),
            "invalid WebClient asset path {:?}",
            self.path
        );
        Ok(path)
    }
}

pub(crate) fn valid_path_component(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        matches!(
            stem.strip_prefix(prefix),
            Some("0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        )
    });
    !segment.is_empty()
        && !segment.ends_with(['.', ' '])
        && !segment
            .chars()
            .any(|c| c.is_control() || "\\:*?\"<>|".contains(c))
        && !reserved
}

fn is_javascript(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("js"))
}

fn asset_url(base: &Url, path: &str) -> Url {
    let mut url = base.clone();
    url.path_segments_mut()
        .expect("HTTPS URL")
        .extend(path.split('/'));
    url
}

fn get(client: &Client, url: Url) -> Result<Response> {
    Ok(request(client, url)?.error_for_status()?)
}

fn request(client: &Client, url: Url) -> Result<Response> {
    for delay in [200, 600, 1500] {
        match client.get(url.clone()).send() {
            Ok(response)
                if response.status().is_server_error()
                    || matches!(
                        response.status(),
                        reqwest::StatusCode::TOO_MANY_REQUESTS
                            | reqwest::StatusCode::REQUEST_TIMEOUT
                    ) => {}
            Err(err) if err.is_connect() || err.is_timeout() => {}
            result => return Ok(result?),
        }
        std::thread::sleep(Duration::from_millis(delay));
    }
    Ok(client.get(url).send()?)
}

fn fetch_asset(client: &Client, base: &Url, root: &Path, asset: &Asset) -> Result<()> {
    let path = asset.local_path()?;
    let file_path = root.join("fs").join(path);
    if let Some(parent) = file_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = File::create_new(file_path)?;
    let response = get(client, asset_url(base, path))?;
    let size = io::copy(&mut response.take(asset.size.saturating_add(1)), &mut file)?;
    ensure!(
        size == asset.size,
        "expected {} bytes, received {size}",
        asset.size
    );
    Ok(())
}

fn decode_index(input: &[u8]) -> Result<Vec<Asset>> {
    let input = input
        .strip_prefix(b"rbxfsindex 1\n")
        .context("unsupported WebClient file index header")?;
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let input = input
        .strip_suffix(b"\n")
        .context("truncated WebClient file index")?;
    let mut assets = Vec::new();
    let mut previous = Vec::new();
    for line in input.split(|&b| b == b'\n') {
        let mut fields = line.splitn(3, |&b| b == b'\t');
        let prefix: usize = std::str::from_utf8(fields.next().unwrap_or_default())?.parse()?;
        ensure!(
            prefix <= previous.len(),
            "invalid WebClient file index prefix"
        );
        let suffix = fields.next().context("missing WebClient file name")?;
        let size =
            std::str::from_utf8(fields.next().context("missing WebClient file size")?)?.parse()?;
        previous.truncate(prefix);
        previous.extend_from_slice(suffix);
        assets.push(Asset {
            path: String::from_utf8(previous.clone())?,
            size,
        });
    }
    Ok(assets)
}

pub(crate) fn encode_index<'a>(assets: impl IntoIterator<Item = (&'a str, u64)>) -> Vec<u8> {
    use std::fmt::Write;
    let mut index = String::from("rbxfsindex 1\n");
    for (path, size) in assets {
        let _ = writeln!(index, "0\t{path}\t{size}");
    }
    index.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_prefix_uses_bytes_instead_of_characters() {
        let index = "rbxfsindex 1\n0\t/é/one.png\t4\n4\ttwo.png\t9\n";
        let assets = decode_index(index.as_bytes()).unwrap();
        assert_eq!(assets[1].local_path().unwrap(), "é/two.png");
        assert_eq!(assets[1].size, 9);
        assert!(decode_index(index.trim_end().as_bytes()).is_err());
    }

    #[test]
    fn indexed_paths_cannot_escape_or_alias_windows_devices() {
        for path in [
            "/../outside",
            "//server/file",
            "/C:/outside",
            "/dir/file:stream",
            "/dir/CON.txt",
        ] {
            let asset = Asset {
                path: path.into(),
                size: 0,
            };
            assert!(asset.local_path().is_err(), "{path}");
        }
    }
}
