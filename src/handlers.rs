use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_core::Stream;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::de::DeserializeOwned;

use crate::models::*;
use crate::services::{self, AppState};

pub struct ApiQuery<T>(T);

impl<T, S> FromRequestParts<S> for ApiQuery<T>
where
    T: DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = (StatusCode, Json<serde_json::Value>);

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(value)) => Ok(Self(value)),
            Err(err) => Err((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "code": -1,
                    "error": err.body_text(),
                })),
            )),
        }
    }
}

pub async fn server_info(State(state): State<Arc<AppState>>) -> Json<ServerInfoResponse> {
    Json(services::server_info(&state))
}

pub async fn song_list(
    State(state): State<Arc<AppState>>,
    ApiQuery(params): ApiQuery<ListQueryParams>,
) -> Json<PagedResponse<Song>> {
    if let Err(code) = check_list_auth(&state, &params) {
        return Json(PagedResponse {
            code,
            has_more: false,
            next: 0,
            data: vec![],
        });
    }
    Json(services::song_list(&state, &params).await)
}

pub async fn song_promote(
    State(state): State<Arc<AppState>>,
    ApiQuery(params): ApiQuery<PromoteQueryParams>,
) -> Json<PagedResponse<Song>> {
    if let Err(code) = check_auth(&state, params.uid(), params.key(), params.api()) {
        return Json(PagedResponse {
            code,
            has_more: false,
            next: 0,
            data: vec![],
        });
    }
    Json(services::song_promote(&state, &params).await)
}

pub async fn song_friend(
    State(state): State<Arc<AppState>>,
    ApiQuery(params): ApiQuery<FriendQueryParams>,
) -> Json<PagedResponse<Song>> {
    if let Err(code) = check_auth(&state, params.uid(), params.key(), params.api()) {
        return Json(PagedResponse {
            code,
            has_more: false,
            next: 0,
            data: vec![],
        });
    }
    Json(services::song_friend(&state, &params).await)
}

pub async fn charts_list(
    State(state): State<Arc<AppState>>,
    ApiQuery(params): ApiQuery<ChartsQueryParams>,
) -> Json<PagedResponse<Chart>> {
    if let Err(code) = check_auth(&state, params.uid(), params.key(), params.api()) {
        return Json(PagedResponse {
            code,
            has_more: false,
            next: 0,
            data: vec![],
        });
    }
    Json(services::charts_list(&state, params.sid, params.mode).await)
}

pub async fn download_chart(
    State(state): State<Arc<AppState>>,
    ApiQuery(params): ApiQuery<DownloadQueryParams>,
) -> Json<DownloadResponse> {
    if let Err(code) = check_auth(&state, params.uid(), params.key(), params.api()) {
        return Json(DownloadResponse {
            code,
            items: vec![],
            sid: 0,
            cid: params.cid,
        });
    }
    Json(
        services::download_chart(&state, params.cid, params.uid(), params.key(), params.api())
            .await,
    )
}

pub async fn song_query(
    State(state): State<Arc<AppState>>,
    ApiQuery(params): ApiQuery<SongQueryParams>,
) -> Json<PagedResponse<Song>> {
    if let Err(code) = check_auth(&state, params.uid(), params.key(), params.api()) {
        return Json(PagedResponse {
            code,
            has_more: false,
            next: 0,
            data: vec![],
        });
    }
    Json(services::song_query(&state, &params).await)
}

pub async fn send_chart_resource(
    State(state): State<Arc<AppState>>,
    Path(cid): Path<i32>,
    ApiQuery(params): ApiQuery<ResourceQueryParams>,
) -> Response {
    // When `verify_client_auth` is enabled, enforce the same uid/key/api
    // signature on file fetches. The download endpoint forwards its auth
    // params into the returned file URLs so the client can replay them.
    if let Err(code) = check_auth(&state, params.uid(), params.key(), params.api()) {
        return (StatusCode::FORBIDDEN, format!("auth failed: code {code}")).into_response();
    }

    match services::send_resource(&state, cid, &params.resource_type).await {
        Ok((rx, filename)) => {
            let content_type = content_type_for(&params.resource_type, &filename);
            let body = Body::from_stream(ChannelStream { rx });
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, content_type.to_string()),
                    (header::CONTENT_DISPOSITION, content_disposition(&filename)),
                ],
                body,
            )
                .into_response()
        }
        Err((status_code, message)) => (
            StatusCode::from_u16(status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            message,
        )
            .into_response(),
    }
}

struct ChannelStream {
    rx: tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>,
}

impl Stream for ChannelStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// RFC 5987 attr-char: visible ASCII except delimiters; unreserved subset is
/// left unencoded and everything else is percent-encoded.
const ATTR_CHAR: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Build a safe Content-Disposition header: ASCII fallback for old clients plus
/// RFC 5987 `filename*` for the exact (possibly non-ASCII) filename.
fn content_disposition(filename: &str) -> String {
    let fallback: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && !matches!(c, '"' | '\\' | ';') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let fallback = if fallback.chars().all(|c| c == '_') {
        "file".to_string()
    } else {
        fallback
    };
    let encoded = utf8_percent_encode(filename, ATTR_CHAR);
    format!(
        "attachment; filename=\"{}\"; filename*=UTF-8''{}",
        fallback, encoded
    )
}

fn check_auth(
    state: &AppState,
    uid: Option<i32>,
    key: Option<&str>,
    api: Option<i32>,
) -> Result<(), i32> {
    let code = state.verify_client_auth(uid, key, api);
    if code == 0 {
        Ok(())
    } else {
        Err(code)
    }
}

fn check_list_auth(state: &AppState, params: &ListQueryParams) -> Result<(), i32> {
    check_auth(state, params.uid(), params.key(), params.api())
}

fn content_type_for(resource_type: &str, filename: &str) -> &'static str {
    let ext = filename
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    match resource_type {
        "chart" => "text/plain; charset=utf-8",
        "audio" => match ext.as_deref() {
            Some("ogg" | "oga") => "audio/ogg",
            Some("wav") => "audio/wav",
            Some("flac") => "audio/flac",
            Some("m4a") => "audio/mp4",
            _ => "audio/mpeg",
        },
        "bg" => match ext.as_deref() {
            Some("png") => "image/png",
            Some("gif") => "image/gif",
            Some("bmp") => "image/bmp",
            Some("webp") => "image/webp",
            _ => "image/jpeg",
        },
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::{content_disposition, content_type_for};

    #[test]
    fn content_type_uses_resource_filename_extension() {
        assert_eq!(content_type_for("audio", "audio.mp3"), "audio/mpeg");
        assert_eq!(content_type_for("audio", "audio.OGG"), "audio/ogg");
        assert_eq!(content_type_for("bg", "bg.jpg"), "image/jpeg");
        assert_eq!(content_type_for("bg", "bg.png"), "image/png");
        assert_eq!(
            content_type_for("chart", "4K Normal R.2.5.osu"),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            content_type_for("other", "x.bin"),
            "application/octet-stream"
        );
    }

    #[test]
    fn content_disposition_escapes_header_dangerous_chars() {
        let value = content_disposition("a\"b\r\n;c.osu");
        assert!(!value.contains('\r'));
        assert!(!value.contains('\n'));
        assert!(value.contains("filename=\"a_b___c.osu\""));
        assert!(value.contains("filename*=UTF-8''a%22b%0D%0A%3Bc.osu"));
    }

    #[test]
    fn content_disposition_encodes_non_ascii_filename() {
        let value = content_disposition("歌曲.mp3");
        assert!(value.starts_with("attachment; filename=\"__.mp3\""));
        assert!(value.contains("filename*=UTF-8''%E6%AD%8C%E6%9B%B2.mp3"));
    }
}
