use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::Bytes;
use md5::{Digest, Md5};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use rosu_v2::prelude::BeatmapExtended;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tracing::info;
use zip::ZipArchive;

use super::AppState;
use super::API_BASE_PATH;
use crate::cache::BeatmapCacheEntry;
use crate::config::{ChartMatch, ServerConfig};
use crate::models::*;
use crate::osu_parser;
use crate::services::capacity;

// ---------------------------------------------------------------------------
// Internal: download
// ---------------------------------------------------------------------------

fn api_base_url(server: &ServerConfig) -> String {
    let base = server.public_base_url.trim().trim_end_matches('/');
    format!("{}/{}", base, API_BASE_PATH)
}

pub(super) async fn do_download_with_entry(
    state: &AppState,
    beatmap_entry: &BeatmapCacheEntry,
    uid: Option<i32>,
    key: Option<&str>,
    api: Option<i32>,
) -> anyhow::Result<Vec<DownloadItem>> {
    let mapset_id = beatmap_entry.mapset_id;
    let _lease = state.acquire_osz(mapset_id);

    let osz_filename = format!("{}.osz", mapset_id);
    let osz_path = Path::new(&state.config.malody.server.tmp).join(&osz_filename);

    ensure_osz_downloaded(state, mapset_id, &osz_path).await?;

    let base_url = api_base_url(&state.config.server);
    let osz_path_owned = osz_path.clone();
    let beatmap_owned = beatmap_entry.clone();
    let key_owned = key.map(str::to_owned);
    let chart_match = state.config.malody.server.chart_match.clone();

    tokio::task::spawn_blocking(move || {
        build_download_items(
            &osz_path_owned,
            &beatmap_owned,
            &base_url,
            uid,
            key_owned.as_deref(),
            api,
            &chart_match,
        )
    })
    .await
    .map_err(|e| anyhow::anyhow!("Build download items task failed: {e}"))?
}

/// Ensure the cached `.osz` exists and is not a stale JSON error file.
/// Downloads are serialized per mapset so concurrent requests share one fetch
/// and never race on the temp file.
pub(super) async fn ensure_osz_downloaded(
    state: &AppState,
    mapset_id: u32,
    osz_path: &Path,
) -> anyhow::Result<()> {
    if osz_path.exists() && is_valid_osz(osz_path) {
        capacity::touch_osz(osz_path);
        return Ok(());
    }

    let _guard = state.lock_osz_download(mapset_id).await;

    if osz_path.exists() {
        if !is_valid_osz(osz_path) {
            info!(
                "Removing invalid or stale corrupted .osz for mapset {}",
                mapset_id
            );
            tokio::fs::remove_file(osz_path).await?;
        } else {
            capacity::touch_osz(osz_path);
            return Ok(());
        }
    }

    download_osz(state, mapset_id, osz_path).await?;
    // Evict oldest .osz files once the cache exceeds the configured size.
    // The freshly written file has the newest mtime, so it is never evicted.
    capacity::enforce_osz_capacity(state);
    Ok(())
}

/// Validate that a cached/downloaded `.osz` is a readable zip with at least
/// one `.osu` chart entry. Rejects stale JSON error responses and truncated
/// or corrupt archives that were previously cached permanently.
fn validate_osz_file(path: &Path) -> anyhow::Result<()> {
    let file = fs::File::open(path)?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| anyhow::anyhow!("Invalid .osz archive '{}': {}", path.display(), e))?;
    let has_chart = (0..archive.len()).any(|i| {
        archive
            .by_index(i)
            .map(|entry| !entry.is_dir() && entry.name().to_ascii_lowercase().ends_with(".osu"))
            .unwrap_or(false)
    });
    if !has_chart {
        anyhow::bail!(
            "No .osu chart entry found in .osz archive '{}'",
            path.display()
        );
    }
    Ok(())
}

fn is_valid_osz(path: &Path) -> bool {
    validate_osz_file(path).is_ok()
}

/// Remove path separators, control characters and other characters that
/// Android clients cannot use in a saved filename.
fn sanitize_filename(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// Build the chart download filename from osu! metadata.
fn chart_filename(version: &str, stars: f32) -> String {
    sanitize_filename(&format!("{} R.{}.osu", version, stars))
}

struct ChartAssets {
    content: Vec<u8>,
    audio_original: Option<String>,
    bg_original: Option<String>,
    audio_name: Option<String>,
    bg_name: Option<String>,
}

/// Sanitize audio/background filenames and, when changed, rewrite the .osu
/// references so the served chart and DownloadItem names stay consistent.
fn resolve_chart_assets(osu_content: &[u8]) -> ChartAssets {
    let osu_str = String::from_utf8_lossy(osu_content);
    let (audio_original, bg_original) = osu_parser::parse_audio_and_background(&osu_str);
    let audio_name = audio_original.as_deref().map(sanitize_filename);
    let bg_name = bg_original.as_deref().map(sanitize_filename);
    let audio_changed = matches!(
        (&audio_original, &audio_name),
        (Some(original), Some(name)) if original != name
    );
    let bg_changed = matches!(
        (&bg_original, &bg_name),
        (Some(original), Some(name)) if original != name
    );
    let content = if audio_changed || bg_changed {
        let audio_replacement = if audio_changed {
            audio_name.as_deref()
        } else {
            None
        };
        let bg_replacement = if bg_changed { bg_name.as_deref() } else { None };
        osu_parser::rewrite_asset_names(&osu_str, audio_replacement, bg_replacement).into_bytes()
    } else {
        osu_content.to_vec()
    };
    ChartAssets {
        content,
        audio_original,
        bg_original,
        audio_name,
        bg_name,
    }
}

pub(super) fn build_download_items(
    osz_path: &Path,
    beatmap: &BeatmapCacheEntry,
    base_url: &str,
    uid: Option<i32>,
    key: Option<&str>,
    api: Option<i32>,
    mode: &ChartMatch,
) -> anyhow::Result<Vec<DownloadItem>> {
    let file = fs::File::open(osz_path)?;
    let mut archive = ZipArchive::new(file)?;

    let osu_content = find_osu_chart(&mut archive, beatmap, mode)?;
    let assets = resolve_chart_assets(&osu_content);
    let audio_original = assets
        .audio_original
        .ok_or_else(|| anyhow::anyhow!("Audio filename not found"))?;
    let audio_name = assets
        .audio_name
        .ok_or_else(|| anyhow::anyhow!("Audio filename not found"))?;
    let bg_original = assets
        .bg_original
        .ok_or_else(|| anyhow::anyhow!("Background filename not found"))?;
    let bg_name = assets
        .bg_name
        .ok_or_else(|| anyhow::anyhow!("Background filename not found"))?;

    let audio_hash = md5_of_zip_entry(osz_path, &audio_original)?;
    let bg_hash = md5_of_zip_entry(osz_path, &bg_original)?;

    let auth = auth_suffix(uid, key, api);

    let chart_hash = format!("{:x}", Md5::digest(&assets.content));

    Ok(vec![
        DownloadItem {
            name: chart_filename(&beatmap.version, beatmap.stars),
            hash: chart_hash,
            file: format!("{}/{}?type=chart{}", base_url, beatmap.map_id, auth),
        },
        DownloadItem {
            name: audio_name,
            hash: audio_hash,
            file: format!("{}/{}?type=audio{}", base_url, beatmap.map_id, auth),
        },
        DownloadItem {
            name: bg_name,
            hash: bg_hash,
            file: format!("{}/{}?type=bg{}", base_url, beatmap.map_id, auth),
        },
    ])
}

/// Build the `&uid=..&key=..&api=..` suffix appended to file URLs so the
/// resource endpoint can verify the requesting client (when
/// `verify_client_auth` is enabled). Each param is included only if present;
/// returns an empty string when nothing is set.
fn auth_suffix(uid: Option<i32>, key: Option<&str>, api: Option<i32>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(u) = uid {
        parts.push(format!("uid={u}"));
    }
    if let Some(k) = key {
        parts.push(format!("key={}", encode_query_value(k)));
    }
    if let Some(a) = api {
        parts.push(format!("api={a}"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("&{}", parts.join("&"))
    }
}

/// RFC 3986 unreserved characters are left as-is; everything else is
/// percent-encoded for safe use in a query-string value.
const QUERY_VALUE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn encode_query_value(value: &str) -> String {
    utf8_percent_encode(value, QUERY_VALUE).to_string()
}

pub(super) fn find_osu_by_checksum<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    target_checksum: &str,
) -> anyhow::Result<(usize, Vec<u8>)> {
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name().to_lowercase();
        if name.ends_with(".osu") {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            let hash = format!("{:x}", Md5::digest(&buf));
            if hash == target_checksum {
                return Ok((i, buf));
            }
        }
    }
    anyhow::bail!("No .osu file matching checksum {}", target_checksum)
}

/// Locate the .osu file whose `[Metadata] BeatmapID` equals `target_map_id`.
pub(super) fn find_osu_by_beatmap_id<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    target_map_id: u32,
) -> anyhow::Result<(usize, Vec<u8>)> {
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name().to_lowercase();
        if name.ends_with(".osu") && !entry.is_dir() {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            let content = String::from_utf8_lossy(&buf);
            if osu_parser::parse_beatmap_id(&content) == Some(target_map_id as i32) {
                return Ok((i, buf));
            }
        }
    }
    anyhow::bail!("No .osu file with BeatmapID {} in archive", target_map_id)
}

/// Locate the .osu chart file for `beatmap`, returning its zip entry index
/// and contents.
pub(super) fn find_osu_chart_entry<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    beatmap: &BeatmapCacheEntry,
    mode: &ChartMatch,
) -> anyhow::Result<(usize, Vec<u8>)> {
    match mode {
        ChartMatch::Md5 => find_osu_by_checksum(archive, &beatmap.checksum),
        ChartMatch::BeatmapId => find_osu_by_beatmap_id(archive, beatmap.map_id),
    }
}

/// Locate the .osu chart contents for `beatmap`, using the configured match mode.
pub(super) fn find_osu_chart<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    beatmap: &BeatmapCacheEntry,
    mode: &ChartMatch,
) -> anyhow::Result<Vec<u8>> {
    Ok(find_osu_chart_entry(archive, beatmap, mode)?.1)
}

pub(super) fn md5_of_zip_entry(zip_path: &Path, target_name: &str) -> anyhow::Result<String> {
    let file = fs::File::open(zip_path)?;
    let mut archive = ZipArchive::new(file)?;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        if entry.name().eq_ignore_ascii_case(target_name) && !entry.is_dir() {
            let mut hasher = Md5::new();
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = entry.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            return Ok(format!("{:x}", hasher.finalize()));
        }
    }
    anyhow::bail!("Entry '{}' not found in zip", target_name)
}

// ---------------------------------------------------------------------------
// Internal: send resource
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum ResourceType {
    Chart,
    Audio,
    Bg,
}

impl ResourceType {
    fn parse(value: &str) -> Result<Self, (u16, String)> {
        match value {
            "chart" => Ok(Self::Chart),
            "audio" => Ok(Self::Audio),
            "bg" => Ok(Self::Bg),
            _ => Err((400, "Invalid type parameter".into())),
        }
    }
}

struct PreparedResource {
    archive: Option<ZipArchive<fs::File>>,
    entry_index: Option<usize>,
    bytes: Option<Vec<u8>>,
    filename: String,
}

pub(super) type ResourceStream = mpsc::Receiver<Result<Bytes, io::Error>>;

pub(super) async fn do_send_resource(
    state: &AppState,
    cid: i32,
    resource_type: &str,
) -> Result<(ResourceStream, String), (u16, String)> {
    let kind = ResourceType::parse(resource_type)?;

    let beatmap_entry = get_beatmap_entry(state, cid as u32)
        .await
        .map_err(|e| (500, format!("Beatmap not found: {:?}", e)))?;
    let lease = state.acquire_osz(beatmap_entry.mapset_id);

    let osz_path =
        Path::new(&state.config.malody.server.tmp).join(format!("{}.osz", beatmap_entry.mapset_id));

    ensure_osz_downloaded(state, beatmap_entry.mapset_id, &osz_path)
        .await
        .map_err(|e| (500, format!("Failed to fetch osz: {:?}", e)))?;

    let chart_match = state.config.malody.server.chart_match.clone();
    let osz_path_owned = osz_path.clone();
    let beatmap_owned = beatmap_entry.clone();

    let PreparedResource {
        archive,
        entry_index,
        bytes,
        filename,
    } = tokio::task::spawn_blocking(move || {
        prepare_resource(&osz_path_owned, &beatmap_owned, &chart_match, kind)
    })
    .await
    .map_err(|e| (500, format!("Resource task failed: {:?}", e)))??;

    let (tx, rx) = mpsc::channel(8);
    tokio::task::spawn_blocking(move || {
        let _lease = lease;
        if let Some(bytes) = bytes {
            let _ = tx.blocking_send(Ok(Bytes::from(bytes)));
            return;
        }
        let result = (|| -> io::Result<()> {
            let mut archive = archive.ok_or_else(|| io::Error::other("missing archive"))?;
            let entry_index = entry_index.ok_or_else(|| io::Error::other("missing entry index"))?;
            let mut entry = archive.by_index(entry_index).map_err(zip_io_error)?;
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = entry.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                if tx
                    .blocking_send(Ok(Bytes::copy_from_slice(&buf[..n])))
                    .is_err()
                {
                    break;
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            let _ = tx.blocking_send(Err(e));
        }
    });

    Ok((rx, filename))
}

fn prepare_resource(
    osz_path: &Path,
    beatmap_entry: &BeatmapCacheEntry,
    mode: &ChartMatch,
    kind: ResourceType,
) -> Result<PreparedResource, (u16, String)> {
    let file = fs::File::open(osz_path).map_err(|e| (500, format!("Cannot open osz: {:?}", e)))?;
    let mut archive =
        ZipArchive::new(file).map_err(|e| (500, format!("Cannot read zip: {:?}", e)))?;

    let (_, osu_content) = find_osu_chart_entry(&mut archive, beatmap_entry, mode)
        .map_err(|e| (404, format!("Chart file not found: {:?}", e)))?;
    let assets = resolve_chart_assets(&osu_content);

    match kind {
        ResourceType::Chart => Ok(PreparedResource {
            archive: None,
            entry_index: None,
            bytes: Some(assets.content),
            filename: chart_filename(&beatmap_entry.version, beatmap_entry.stars),
        }),
        ResourceType::Audio => {
            let original = assets
                .audio_original
                .ok_or_else(|| (404, "Audio filename not found".to_string()))?;
            let name = assets
                .audio_name
                .ok_or_else(|| (404, "Audio filename not found".to_string()))?;
            let index = find_unique_entry(
                &mut archive,
                &original,
                "audio file not found",
                "multiple audio file candidates",
            )?;
            Ok(PreparedResource {
                archive: Some(archive),
                entry_index: Some(index),
                bytes: None,
                filename: name,
            })
        }
        ResourceType::Bg => {
            let original = assets
                .bg_original
                .ok_or_else(|| (404, "Background filename not found".to_string()))?;
            let name = assets
                .bg_name
                .ok_or_else(|| (404, "Background filename not found".to_string()))?;
            let index = find_unique_entry(
                &mut archive,
                &original,
                "bg file not found",
                "multiple bg file candidates",
            )?;
            Ok(PreparedResource {
                archive: Some(archive),
                entry_index: Some(index),
                bytes: None,
                filename: name,
            })
        }
    }
}

fn find_unique_entry(
    archive: &mut ZipArchive<fs::File>,
    target_name: &str,
    missing_message: &str,
    multiple_message: &str,
) -> Result<usize, (u16, String)> {
    let mut found = None;
    let mut count = 0usize;
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| (500, format!("Cannot read zip entry: {:?}", e)))?;
        if entry.name().eq_ignore_ascii_case(target_name) && !entry.is_dir() {
            count += 1;
            found = Some(i);
        }
    }
    match count {
        0 => Err((404, missing_message.to_string())),
        1 => Ok(found.unwrap()),
        _ => Err((409, multiple_message.to_string())),
    }
}

fn zip_io_error(error: zip::result::ZipError) -> io::Error {
    io::Error::other(error)
}

// ---------------------------------------------------------------------------
// .osz download helper
// ---------------------------------------------------------------------------

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempFileGuard<'a> {
    path: &'a Path,
}

impl Drop for TempFileGuard<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.path);
    }
}

pub(super) async fn download_osz(
    state: &AppState,
    mapset_id: u32,
    osz_path: &Path,
) -> anyhow::Result<()> {
    let url = state.config.malody.server.mirror.url_for(mapset_id);
    info!("Downloading .osz from {}", url);

    let mut response = state.http_client.get(&url).send().await?;

    if !response.status().is_success() {
        anyhow::bail!(
            "Download failed with status {} for mapset {}",
            response.status(),
            mapset_id
        );
    }

    let parent = osz_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Invalid tmp path"))?;
    tokio::fs::create_dir_all(parent).await?;

    // Unique temp file per attempt; serialized by the per-mapset lock and
    // atomically renamed into place only after full validation/write.
    let tmp_path = parent.join(format!(
        "{}.{}.{}.part",
        mapset_id,
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _tmp_guard = TempFileGuard { path: &tmp_path };

    let result = stream_download_to_file(&mut response, &tmp_path, mapset_id).await;
    match result {
        Ok(total) => {
            validate_osz_file(&tmp_path)?;
            match tokio::fs::rename(&tmp_path, osz_path).await {
                Ok(()) => {
                    info!("Downloaded .osz for mapset {} ({} bytes)", mapset_id, total);
                    Ok(())
                }
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    Err(e.into())
                }
            }
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            Err(e)
        }
    }
}

async fn stream_download_to_file(
    response: &mut reqwest::Response,
    tmp_path: &Path,
    mapset_id: u32,
) -> anyhow::Result<u64> {
    let mut file: Option<tokio::fs::File> = None;
    let mut prefix: Vec<u8> = Vec::with_capacity(2);
    let mut total: u64 = 0;

    while let Some(chunk) = response.chunk().await? {
        if chunk.is_empty() {
            continue;
        }
        total = total.saturating_add(chunk.len() as u64);

        if let Some(f) = file.as_mut() {
            f.write_all(&chunk).await?;
            continue;
        }

        {
            let needed = 2usize.saturating_sub(prefix.len());
            let take = needed.min(chunk.len());
            prefix.extend_from_slice(&chunk[..take]);

            // Detect JSON error responses from mirrors (returned instead of binary .osz)
            if prefix.first() == Some(&b'{') {
                let preview = String::from_utf8_lossy(&chunk[..chunk.len().min(200)]);
                anyhow::bail!(
                    "Mirror returned error for mapset {}: {}",
                    mapset_id,
                    preview
                );
            }
            if prefix.len() < 2 {
                continue;
            }
            if &prefix[..2] != b"PK" {
                anyhow::bail!(
                    "Downloaded file for mapset {} is not a valid .osz (starts with 0x{:02x}{:02x})",
                    mapset_id,
                    prefix[0],
                    prefix[1],
                );
            }

            let mut f = tokio::fs::File::create(tmp_path).await?;
            f.write_all(&prefix).await?;
            if take < chunk.len() {
                f.write_all(&chunk[take..]).await?;
            }
            file = Some(f);
        }
    }

    let Some(mut file) = file else {
        anyhow::bail!(
            "Downloaded file for mapset {} is empty or truncated",
            mapset_id
        );
    };
    file.flush().await?;
    Ok(total)
}

// ---------------------------------------------------------------------------
// Beatmap cache
// ---------------------------------------------------------------------------

pub(super) async fn get_beatmap_entry(
    state: &AppState,
    beatmap_id: u32,
) -> anyhow::Result<BeatmapCacheEntry> {
    if let Some(entry) = state.beatmap_cache.get(beatmap_id) {
        return Ok(entry);
    }

    let osu = state
        .osu_opt()
        .ok_or_else(|| anyhow::anyhow!("osu! API client not available"))?;
    let beatmap: BeatmapExtended = osu.beatmap().map_id(beatmap_id).await?;

    let checksum = beatmap.checksum.clone().unwrap_or_default();

    let entry = BeatmapCacheEntry {
        map_id: beatmap.map_id,
        mapset_id: beatmap.mapset_id,
        checksum,
        version: beatmap.version.clone(),
        stars: beatmap.stars,
        seconds_total: beatmap.seconds_total,
        creator_id: beatmap.creator_id,
    };

    state.beatmap_cache.put(beatmap_id, entry.clone());
    Ok(entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn server_config(yaml: &str) -> ServerConfig {
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        config.server
    }

    fn config_with_server(server: &str) -> ServerConfig {
        let yaml = format!(
            "{}\nmalody:\n  server:\n    tmp: /tmp\n  osu:\n    clientID: 0\n    clientSecret: \"\"\n",
            server
        );
        server_config(&yaml)
    }

    #[test]
    fn public_base_url_builds_api_base() {
        let server = config_with_server(
            "server:\n  listen_addr: 127.0.0.1\n  port: 8081\n  public_base_url: https://o2m.1000255.xyz/",
        );
        assert_eq!(api_base_url(&server), "https://o2m.1000255.xyz/api/store");
    }

    #[test]
    fn public_base_url_ignores_port_and_tls_settings() {
        let server = config_with_server(
            "server:\n  listen_addr: 127.0.0.1\n  port: 8081\n  public_base_url: http://example.com:9000\n  tls_cert: cert.pem\n  tls_key: key.pem\n",
        );
        assert_eq!(api_base_url(&server), "http://example.com:9000/api/store");
    }

    #[test]
    fn listen_socket_addr_uses_listen_addr_and_port() {
        let server = config_with_server(
            "server:\n  listen_addr: 127.0.0.1\n  port: 8081\n  public_base_url: http://localhost:8081\n",
        );
        assert_eq!(
            server.listen_socket_addr().unwrap(),
            "127.0.0.1:8081".parse::<std::net::SocketAddr>().unwrap()
        );

        let default = config_with_server("server:\n  public_base_url: http://localhost:8081\n");
        assert_eq!(
            default.listen_socket_addr().unwrap(),
            "[::]:8081".parse::<std::net::SocketAddr>().unwrap()
        );
    }

    #[test]
    fn chart_filename_removes_path_and_reserved_chars() {
        let name = chart_filename("Art of Life // 5K+1 Hard", 2.83245);
        assert_eq!(name, "Art of Life __ 5K+1 Hard R.2.83245.osu");
        assert!(!name.contains('/'));

        let name = chart_filename("a/b\\c:d*e?f\"g<h>i|j\nk", 1.0);
        assert_eq!(name, "a_b_c_d_e_f_g_h_i_j_k R.1.osu");
    }

    #[test]
    fn auth_suffix_percent_encodes_key() {
        assert_eq!(
            auth_suffix(Some(1), Some("a+b/c=d&e"), Some(202310)),
            "&uid=1&key=a%2Bb%2Fc%3Dd%26e&api=202310"
        );
        assert_eq!(auth_suffix(None, None, None), "");
    }

    #[tokio::test]
    async fn send_resource_streams_audio_bg_and_chart_from_osz() {
        use crate::config::Config;
        use crate::services::test_utils;
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!(
            "malody-stream-test-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let osu_content = "osu file format v14\n[General]\nAudioFilename: audio.mp3\n[Events]\n0,0,\"bg.jpg\",0,0\n";
        let map_id = 910_001u32;
        let mapset_id = 910_002u32;
        let osz_path = dir.join(format!("{}.osz", mapset_id));

        {
            let file = fs::File::create(&osz_path).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("chart.osu", opts).unwrap();
            zip.write_all(osu_content.as_bytes()).unwrap();
            zip.start_file("audio.mp3", opts).unwrap();
            zip.write_all(b"FAKE-AUDIO-BYTES").unwrap();
            zip.start_file("bg.jpg", opts).unwrap();
            zip.write_all(b"FAKE-BG-BYTES").unwrap();
            zip.finish().unwrap();
        }

        let yaml = format!(
            "server:\n  port: 0\n  public_base_url: http://localhost:8081\nmalody:\n  server:\n    api: 202310\n    min: 202310\n    welcome: \"\"\n    tmp: \"{}\"\n  osu:\n    clientID: 0\n    clientSecret: \"\"\n",
            dir.display()
        );
        let config: Config = serde_yaml::from_str(&yaml).unwrap();
        let state = test_utils::dummy_state_with_config(config);
        state.beatmap_cache.put(
            map_id,
            BeatmapCacheEntry {
                map_id,
                mapset_id,
                checksum: format!("{:x}", Md5::digest(osu_content.as_bytes())),
                version: "4K Normal".into(),
                stars: 2.5,
                seconds_total: 60,
                creator_id: 1,
            },
        );

        let expected = [
            ("audio", "audio.mp3", b"FAKE-AUDIO-BYTES".as_slice()),
            ("bg", "bg.jpg", b"FAKE-BG-BYTES".as_slice()),
            ("chart", "4K Normal R.2.5.osu", osu_content.as_bytes()),
        ];
        for (resource, expected_name, expected_bytes) in expected {
            let (mut rx, filename) = do_send_resource(&state, map_id as i32, resource)
                .await
                .unwrap();
            assert_eq!(filename, expected_name);
            let mut data = Vec::new();
            while let Some(chunk) = rx.recv().await {
                data.extend_from_slice(&chunk.unwrap());
            }
            assert_eq!(data, expected_bytes, "resource {}", resource);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    async fn spawn_raw_http_response(raw: Vec<u8>) -> reqwest::Response {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 2048];
            let _ = socket.read(&mut request).await;
            socket.write_all(&raw).await.unwrap();
            let _ = socket.shutdown().await;
        });
        let response = reqwest::Client::new()
            .get(format!("http://{}/file", addr))
            .send()
            .await
            .unwrap();
        server.await.unwrap();
        response
    }

    #[tokio::test]
    async fn stream_download_handles_split_prefix_and_rejects_errors() {
        let dir = std::env::temp_dir().join(format!(
            "malody-dl-test-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let tmp_path = dir.join("out.part");

        // Chunked response whose first HTTP chunk is just "P".
        let mut raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        for part in [b"P".as_slice(), b"Kfake-zip-data".as_slice()] {
            raw.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
            raw.extend_from_slice(part);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(b"0\r\n\r\n");
        let mut response = spawn_raw_http_response(raw).await;
        let total = stream_download_to_file(&mut response, &tmp_path, 1)
            .await
            .unwrap();
        assert_eq!(total, 15);
        assert_eq!(fs::read(&tmp_path).unwrap(), b"PKfake-zip-data");
        let _ = fs::remove_file(&tmp_path);

        let json = b"{\"error\":\"not found\"}".to_vec();
        let mut raw =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", json.len()).into_bytes();
        raw.extend_from_slice(&json);
        let mut response = spawn_raw_http_response(raw).await;
        let err = stream_download_to_file(&mut response, &tmp_path, 1)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Mirror returned error"));
        assert!(!tmp_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_items_use_actual_chart_content_hash() {
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!(
            "malody-hash-test-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let osz_path = dir.join("1.osz");
        let osu_content = "osu file format v14\n[General]\nAudioFilename: audio.mp3\n[Events]\n0,0,\"bg.jpg\",0,0\n[Metadata]\nBeatmapID:123\n";
        {
            let mut zip = zip::ZipWriter::new(fs::File::create(&osz_path).unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("chart.osu", opts).unwrap();
            zip.write_all(osu_content.as_bytes()).unwrap();
            zip.start_file("audio.mp3", opts).unwrap();
            zip.write_all(b"audio").unwrap();
            zip.start_file("bg.jpg", opts).unwrap();
            zip.write_all(b"bg").unwrap();
            zip.finish().unwrap();
        }
        let beatmap = BeatmapCacheEntry {
            map_id: 123,
            mapset_id: 1,
            checksum: "mirror-checksum-differs".into(),
            version: "4K Normal".into(),
            stars: 2.5,
            seconds_total: 60,
            creator_id: 1,
        };
        let items = build_download_items(
            &osz_path,
            &beatmap,
            "http://localhost:8081/api/store",
            None,
            None,
            None,
            &ChartMatch::BeatmapId,
        )
        .unwrap();
        assert_eq!(
            items[0].hash,
            format!("{:x}", Md5::digest(osu_content.as_bytes()))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_osz_validation_rejects_truncated_and_non_chart_zips() {
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!(
            "malody-validate-test-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let fake = dir.join("fake.osz");
        fs::write(&fake, b"PK-not-a-real-zip").unwrap();
        assert!(validate_osz_file(&fake).is_err());

        let empty = dir.join("empty.osz");
        {
            let mut zip = zip::ZipWriter::new(fs::File::create(&empty).unwrap());
            zip.start_file("readme.txt", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"no chart").unwrap();
            zip.finish().unwrap();
        }
        assert!(validate_osz_file(&empty).is_err());

        let valid = dir.join("valid.osz");
        {
            let mut zip = zip::ZipWriter::new(fs::File::create(&valid).unwrap());
            zip.start_file("chart.osu", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"osu file format v14").unwrap();
            zip.finish().unwrap();
        }
        validate_osz_file(&valid).unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_items_sanitize_audio_bg_and_rewrite_chart() {
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!(
            "malody-asset-test-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let osz_path = dir.join("1.osz");
        let osu_content = "osu file format v14\n[General]\nAudioFilename: audio/evil.mp3\n[Events]\n0,0,\"bg/evil.jpg\",0,0\n[Metadata]\nBeatmapID:123\n";
        {
            let mut zip = zip::ZipWriter::new(fs::File::create(&osz_path).unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("chart.osu", opts).unwrap();
            zip.write_all(osu_content.as_bytes()).unwrap();
            zip.start_file("audio/evil.mp3", opts).unwrap();
            zip.write_all(b"audio").unwrap();
            zip.start_file("bg/evil.jpg", opts).unwrap();
            zip.write_all(b"bg").unwrap();
            zip.finish().unwrap();
        }
        let beatmap = BeatmapCacheEntry {
            map_id: 123,
            mapset_id: 1,
            checksum: "ignored".into(),
            version: "4K Normal".into(),
            stars: 2.5,
            seconds_total: 60,
            creator_id: 1,
        };
        let items = build_download_items(
            &osz_path,
            &beatmap,
            "http://localhost:8081/api/store",
            None,
            None,
            None,
            &ChartMatch::BeatmapId,
        )
        .unwrap();
        assert_eq!(items[1].name, "audio_evil.mp3");
        assert_eq!(items[2].name, "bg_evil.jpg");
        let rewritten = osu_parser::rewrite_asset_names(
            osu_content,
            Some("audio_evil.mp3"),
            Some("bg_evil.jpg"),
        );
        assert_eq!(
            items[0].hash,
            format!("{:x}", Md5::digest(rewritten.as_bytes()))
        );
        assert!(rewritten.contains("AudioFilename: audio_evil.mp3"));
        assert!(rewritten.contains("0,0,\"bg_evil.jpg\",0,0"));
        let _ = fs::remove_dir_all(&dir);
    }
}
