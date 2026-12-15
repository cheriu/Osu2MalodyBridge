use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use reqwest::Client as HttpClient;
use rosu_v2::Osu;
use rsa::pkcs1::DecodeRsaPublicKey;
use rsa::RsaPublicKey;
use sha2::{Digest, Sha256};
use tracing::{error, warn};

use crate::cache::{BeatmapCache, BeatmapsetCache, SearchChainCache};
use crate::config::Config;
use crate::keyed_lock::{KeyedLockGuard, KeyedLocks};
use crate::models::*;

mod capacity;
mod charts;
mod download;
mod search;
pub mod test_utils;

/// Malody RSA public key for verifying client `key` signatures (PKCS#1, base64-encoded DER).
const MALODY_RSA_PUBKEY: &str = "MIGJAoGBALIEG+2iLpMPDqsqr3onEUHu+QtdRANEC6TBl7UtEAm1WondcyAiXsiIYmAZgptOcoLBZH6IfqmoXsv/DbVOdTbyQcgRntwqYEk4mh/boQHbCyOC7bVaoVGEAyaSNDW0WeBaUzAHfa3D8Fe6eDdyvKB2imhS2338ndYvT5dNNUV5AgMBAAE=";

pub struct AppState {
    pub config: Config,
    osu: Option<Osu>,
    pub http_client: HttpClient,
    pub beatmap_cache: BeatmapCache,
    pub beatmapset_cache: BeatmapsetCache,
    pub list_chain: SearchChainCache,
    pub promote_chain: SearchChainCache,
    pub friend_chain: SearchChainCache,
    /// Parsed Malody RSA public key for uid/key verification.
    malody_pubkey: Option<RsaPublicKey>,
    /// Serializes .osz downloads per mapset so concurrent requests cannot
    /// race on the same temp file or duplicate the mirror request.
    osz_locks: KeyedLocks<u32>,
    /// Reference counts for .osz files currently being prepared or streamed,
    /// so capacity eviction does not delete them underneath an active request.
    active_oszs: Arc<Mutex<HashMap<u32, usize>>>,
}

pub(crate) struct OszLease {
    active_oszs: Arc<Mutex<HashMap<u32, usize>>>,
    mapset_id: u32,
}

impl Drop for OszLease {
    fn drop(&mut self) {
        let mut map = self.active_oszs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = map.get_mut(&self.mapset_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                map.remove(&self.mapset_id);
            }
        }
    }
}

impl AppState {
    pub fn new(config: Config, osu: Osu) -> Self {
        capacity::cleanup_stale_parts(&config.malody.server.tmp);
        let http_client = HttpClient::builder()
            .user_agent(concat!(
                "osu2malody-store/",
                env!("CARGO_PKG_VERSION"),
                " (+https://github.com/cheriu/Osu2MalodyBridge)",
            ))
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(60))
            .timeout(Duration::from_secs(300))
            .build()
            .expect("Failed to build HTTP client");

        let malody_pubkey = parse_malody_pubkey();

        Self {
            config,
            osu: Some(osu),
            http_client,
            beatmap_cache: BeatmapCache::new(),
            beatmapset_cache: BeatmapsetCache::new(),
            list_chain: SearchChainCache::new(),
            promote_chain: SearchChainCache::new(),
            friend_chain: SearchChainCache::new(),
            malody_pubkey,
            osz_locks: KeyedLocks::new(),
            active_oszs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(crate) async fn lock_osz_download(&self, mapset_id: u32) -> KeyedLockGuard<'_, u32> {
        self.osz_locks.lock(mapset_id).await
    }

    pub(crate) fn acquire_osz(&self, mapset_id: u32) -> OszLease {
        let mut map = self.active_oszs.lock().unwrap_or_else(|e| e.into_inner());
        *map.entry(mapset_id).or_insert(0) += 1;
        OszLease {
            active_oszs: Arc::clone(&self.active_oszs),
            mapset_id,
        }
    }

    pub(crate) fn is_osz_active(&self, mapset_id: u32) -> bool {
        self.active_oszs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&mapset_id)
            .is_some_and(|&count| count > 0)
    }

    /// Get a reference to the osu! API client. Panics if not initialized (test builds).
    pub(crate) fn osu_client(&self) -> &Osu {
        self.osu.as_ref().expect("osu! API client not initialized")
    }

    /// Returns the osu! client if available; None in test builds without credentials.
    pub(crate) fn osu_opt(&self) -> Option<&Osu> {
        self.osu.as_ref()
    }

    /// Verify Malody client auth params (uid, key, api) when `verify_client_auth` is enabled.
    /// When enabled, validates that the `key` is a valid RSA-SHA256 signature of `uid`.
    /// Returns 0 on success, or an error code to use in the response.
    pub fn verify_client_auth(&self, uid: Option<i32>, key: Option<&str>, api: Option<i32>) -> i32 {
        if !self.config.malody.server.verify_client_auth {
            return 0;
        }
        let uid_val = match uid {
            Some(v) => v,
            None => {
                warn!("Client auth: missing uid");
                return -1;
            }
        };
        let key_str = match key {
            Some(v) => v,
            None => {
                warn!("Client auth: missing key");
                return -1;
            }
        };
        let api_val = match api {
            Some(v) => v,
            None => {
                warn!("Client auth: missing api");
                return -1;
            }
        };
        if api_val < self.config.malody.server.min {
            warn!(
                "Client auth: api version {} below minimum {}",
                api_val, self.config.malody.server.min
            );
            return -1;
        }

        // RSA signature verification of uid with the key parameter
        match &self.malody_pubkey {
            Some(pubkey) => {
                if !verify_uid_signature(pubkey, uid_val, key_str) {
                    warn!("Client auth: invalid key signature for uid={}", uid_val);
                    return -1;
                }
            }
            None => {
                error!("Client auth: Malody RSA public key unavailable; rejecting request");
                return -1;
            }
        }
        0
    }
}

/// Parse the hardcoded Malody RSA public key (PKCS#1 DER, base64-encoded).
fn parse_malody_pubkey() -> Option<RsaPublicKey> {
    let der = base64::engine::general_purpose::STANDARD
        .decode(MALODY_RSA_PUBKEY)
        .ok()?;
    RsaPublicKey::from_pkcs1_der(&der).ok()
}

/// Verify that `key` is a valid RSA-SHA256 (PKCS1v1.5) signature of `uid`.
fn verify_uid_signature(pubkey: &RsaPublicKey, uid: i32, key: &str) -> bool {
    let uid_str = uid.to_string();
    let digest = Sha256::digest(uid_str.as_bytes());

    // Malody uses URL-safe base64 for the signature ( - → + , _ → / ).
    // URL query params often drop trailing = padding, so try both.
    let key_standard = key.replace('-', "+").replace('_', "/");
    let sig_bytes = base64::engine::general_purpose::STANDARD
        .decode(&key_standard)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(&key_standard));

    let sig_bytes = match sig_bytes {
        Ok(b) => b,
        Err(_) => return false,
    };

    pubkey
        .verify(rsa::Pkcs1v15Sign::new::<Sha256>(), &digest, &sig_bytes)
        .is_ok()
}

const API_BASE_PATH: &str = "api/store";

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

pub fn server_info(state: &AppState) -> ServerInfoResponse {
    ServerInfoResponse {
        code: 0,
        api: state.config.malody.server.api,
        min: state.config.malody.server.min,
        welcome: state.config.malody.server.welcome.clone(),
    }
}

pub async fn song_list(state: &AppState, params: &ListQueryParams) -> PagedResponse<Song> {
    if !params.mode.is_osu_searchable() && params.mode != MalodyMode::Any {
        return PagedResponse {
            code: 0,
            has_more: false,
            next: 0,
            data: vec![],
        };
    }
    match search::do_song_list(state, params, params.mode).await {
        Ok(resp) => resp,
        Err(e) => {
            error!("List error for {:?}: {:?}", params, e);
            PagedResponse {
                code: -1,
                has_more: false,
                next: 0,
                data: vec![],
            }
        }
    }
}

pub async fn song_promote(state: &AppState, params: &PromoteQueryParams) -> PagedResponse<Song> {
    if !params.mode.is_osu_searchable() && params.mode != MalodyMode::Any {
        return PagedResponse {
            code: 0,
            has_more: false,
            next: 0,
            data: vec![],
        };
    }
    match search::do_song_promote(state, params, params.mode).await {
        Ok(resp) => resp,
        Err(e) => {
            error!("Promote error for {:?}: {:?}", params, e);
            PagedResponse {
                code: -1,
                has_more: false,
                next: 0,
                data: vec![],
            }
        }
    }
}

pub async fn song_friend(state: &AppState, params: &FriendQueryParams) -> PagedResponse<Song> {
    match search::do_song_friend(state, params).await {
        Ok(resp) => resp,
        Err(e) => {
            error!("Friend error for {:?}: {:?}", params, e);
            PagedResponse {
                code: -1,
                has_more: false,
                next: 0,
                data: vec![],
            }
        }
    }
}

pub async fn song_query(state: &AppState, params: &SongQueryParams) -> PagedResponse<Song> {
    let sid = params.sid;
    let cid = params.cid;
    let org = params.org.unwrap_or(0);

    if sid.is_none() && cid.is_none() {
        return PagedResponse {
            code: -1,
            has_more: false,
            next: 0,
            data: vec![],
        };
    }

    match search::do_song_query(state, sid, cid, org).await {
        Ok(resp) => resp,
        Err(e) => {
            error!("Query error for sid={:?} cid={:?}: {:?}", sid, cid, e);
            PagedResponse {
                code: -1,
                has_more: false,
                next: 0,
                data: vec![],
            }
        }
    }
}

pub async fn charts_list(state: &AppState, sid: i32, mode: MalodyMode) -> PagedResponse<Chart> {
    match charts::do_charts_list(state, sid, mode).await {
        Ok(resp) => resp,
        Err(e) => {
            error!("Charts error for sid={}: {:?}", sid, e);
            PagedResponse {
                code: -1,
                has_more: false,
                next: 0,
                data: vec![],
            }
        }
    }
}

pub async fn download_chart(
    state: &AppState,
    cid: i32,
    uid: Option<i32>,
    key: Option<&str>,
    api: Option<i32>,
) -> DownloadResponse {
    let beatmap_entry = match download::get_beatmap_entry(state, cid as u32).await {
        Ok(entry) => entry,
        Err(e) => {
            error!("Download: beatmap not found for cid={}: {:?}", cid, e);
            return DownloadResponse {
                code: -2,
                items: vec![],
                sid: 0,
                cid,
            };
        }
    };

    let mapset_id = beatmap_entry.mapset_id;

    match download::do_download_with_entry(state, &beatmap_entry, uid, key, api).await {
        Ok(items) => DownloadResponse {
            code: 0,
            items,
            sid: mapset_id as i32,
            cid,
        },
        Err(e) => {
            error!("Download error for cid={}: {:?}", cid, e);
            DownloadResponse {
                code: -2,
                items: vec![],
                sid: mapset_id as i32,
                cid,
            }
        }
    }
}

pub async fn send_resource(
    state: &AppState,
    cid: i32,
    resource_type: &str,
) -> Result<
    (
        tokio::sync::mpsc::Receiver<Result<axum::body::Bytes, std::io::Error>>,
        String,
    ),
    (u16, String),
> {
    download::do_send_resource(state, cid, resource_type).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardcoded_malody_pubkey_parses() {
        assert!(parse_malody_pubkey().is_some());
    }
}
