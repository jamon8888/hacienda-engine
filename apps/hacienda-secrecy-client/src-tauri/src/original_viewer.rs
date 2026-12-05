use crate::vault_integration::VaultIntegration;
use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::http::{header, Method, Request, Response, StatusCode};
use tokio::sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore};
use zeroize::Zeroizing;

pub const ORIGINAL_VIEWER_TTL: Duration = Duration::from_secs(60);
const VIEWER_SCHEME: &str = "hacienda-viewer";
const MAX_VIEWER_REQUESTS: usize = 4;
const MAX_CACHED_ORIGINALS: usize = 4;

fn try_acquire_request_slot(slots: &Arc<Semaphore>) -> Option<OwnedSemaphorePermit> {
    Arc::clone(slots).try_acquire_owned().ok()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OriginalViewerSession {
    pub token: String,
    pub window_label: String,
    pub document_ref: String,
    pub version_ref: String,
    pub dossier_ref: Option<String>,
    pub mime_type: String,
    expires_at: Instant,
    pub expires_at_unix_ms: u64,
}

#[derive(Clone, Default)]
pub struct OriginalViewerSessionRegistry {
    sessions: Arc<Mutex<HashMap<String, OriginalViewerSession>>>,
}

impl OriginalViewerSessionRegistry {
    pub fn issue(
        &self,
        window_label: String,
        document_ref: String,
        version_ref: String,
        dossier_ref: Option<String>,
        mime_type: String,
    ) -> Result<OriginalViewerSession, String> {
        if !window_label.starts_with("original-viewer-")
            || !is_opaque_ref(&document_ref)
            || !is_opaque_ref(&version_ref)
            || dossier_ref
                .as_ref()
                .is_some_and(|value| !is_opaque_ref(value))
            || mime_type.is_empty()
            || mime_type.len() > 128
        {
            return Err("Invalid original viewer session metadata".into());
        }
        let expires_at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
            + ORIGINAL_VIEWER_TTL.as_millis() as u64;
        let session = OriginalViewerSession {
            token: uuid::Uuid::new_v4().to_string(),
            window_label,
            document_ref,
            version_ref,
            dossier_ref,
            mime_type,
            expires_at: Instant::now() + ORIGINAL_VIEWER_TTL,
            expires_at_unix_ms,
        };
        self.sessions
            .lock()
            .map_err(|_| "Original viewer sessions are unavailable".to_owned())?
            .insert(session.token.clone(), session.clone());
        Ok(session)
    }

    pub fn resolve(
        &self,
        window_label: &str,
        token: &str,
    ) -> Result<OriginalViewerSession, StatusCode> {
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let Some(session) = sessions.get(token) else {
            return Err(StatusCode::NOT_FOUND);
        };
        if session.expires_at <= Instant::now() {
            sessions.remove(token);
            return Err(StatusCode::GONE);
        }
        if session.window_label != window_label {
            return Err(StatusCode::NOT_FOUND);
        }
        Ok(session.clone())
    }

    pub fn revoke_window(&self, window_label: &str) {
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.retain(|_, session| session.window_label != window_label);
        }
    }

    #[cfg(test)]
    fn expire(&self, token: &str) {
        if let Ok(mut sessions) = self.sessions.lock() {
            if let Some(session) = sessions.get_mut(token) {
                session.expires_at = Instant::now() - Duration::from_secs(1);
            }
        }
    }
}

#[derive(Clone)]
pub struct OriginalViewerSessions {
    pub registry: OriginalViewerSessionRegistry,
    vault: Arc<AsyncMutex<VaultIntegration>>,
    request_slots: Arc<Semaphore>,
    originals: Arc<Mutex<HashMap<String, CachedOriginal>>>,
}

struct CachedOriginal {
    window_label: String,
    expires_at: Instant,
    bytes: Zeroizing<Vec<u8>>,
}

impl OriginalViewerSessions {
    pub fn new(vault: Arc<AsyncMutex<VaultIntegration>>) -> Self {
        Self {
            registry: OriginalViewerSessionRegistry::default(),
            vault,
            request_slots: Arc::new(Semaphore::new(MAX_VIEWER_REQUESTS)),
            originals: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn try_admit_request(&self) -> Option<OwnedSemaphorePermit> {
        try_acquire_request_slot(&self.request_slots)
    }

    pub fn revoke_window(&self, window_label: &str) {
        self.registry.revoke_window(window_label);
        if let Ok(mut originals) = self.originals.lock() {
            originals.retain(|_, original| original.window_label != window_label);
        }
    }

    pub fn respond(
        &self,
        window_label: &str,
        request: Request<Vec<u8>>,
    ) -> Response<Cow<'static, [u8]>> {
        let Some(token) = session_token_from_path(request.uri().path()) else {
            return empty_response(StatusCode::NOT_FOUND);
        };
        let session = match self.registry.resolve(window_label, token) {
            Ok(session) => session,
            Err(status) => return empty_response(status),
        };
        if request.uri().path() != format!("/{token}/document") {
            return empty_response(StatusCode::NOT_FOUND);
        }
        let origin = request
            .headers()
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok());
        if origin.is_some() && !is_local_origin(origin) {
            return empty_response(StatusCode::FORBIDDEN);
        }
        if request.method() == Method::OPTIONS {
            let origin = request
                .headers()
                .get(header::ORIGIN)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            return response_builder(StatusCode::NO_CONTENT, &session.mime_type)
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin)
                .header(header::ACCESS_CONTROL_ALLOW_METHODS, "GET, HEAD, OPTIONS")
                .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "Range")
                .header(header::ACCESS_CONTROL_MAX_AGE, "60")
                .body(Cow::Borrowed(&[]))
                .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR));
        }
        if request.method() != Method::GET && request.method() != Method::HEAD {
            return empty_response(StatusCode::METHOD_NOT_ALLOWED);
        }
        if viewer_format(&session.mime_type).is_none() {
            return empty_response(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }

        let mut originals = match self.originals.lock() {
            Ok(originals) => originals,
            Err(_) => return empty_response(StatusCode::INTERNAL_SERVER_ERROR),
        };
        originals.retain(|_, original| original.expires_at > Instant::now());
        if request.method() == Method::HEAD && !originals.contains_key(token) {
            let vault = self.vault.blocking_lock();
            if let Err(status) = self.registry.resolve(window_label, token) {
                return empty_response(status);
            }
            let length = match vault.original_length(&session.version_ref) {
                Ok(length) => length,
                Err(_) => return empty_response(StatusCode::NOT_FOUND),
            };
            drop(vault);
            if let Err(status) = self.registry.resolve(window_label, token) {
                return empty_response(status);
            }
            return response_for_length(&session, &request, length);
        }
        if !originals.contains_key(token) {
            let mut bytes = Zeroizing::new(Vec::new());
            let vault = self.vault.blocking_lock();
            if let Err(status) = self.registry.resolve(window_label, token) {
                return empty_response(status);
            }
            if let Err(error) = vault.read_original(&session.version_ref, &mut bytes) {
                tracing::error!(%error, "Original viewer could not read the authorized vault version");
                return empty_response(StatusCode::NOT_FOUND);
            }
            drop(vault);
            if originals.len() >= MAX_CACHED_ORIGINALS {
                if let Some(oldest) = originals
                    .iter()
                    .min_by_key(|(_, original)| original.expires_at)
                    .map(|(token, _)| token.clone())
                {
                    originals.remove(&oldest);
                }
            }
            originals.insert(
                token.to_owned(),
                CachedOriginal {
                    window_label: window_label.to_owned(),
                    expires_at: session.expires_at,
                    bytes,
                },
            );
        }
        if let Err(status) = self.registry.resolve(window_label, token) {
            return empty_response(status);
        }
        let Some(original) = originals.get(token) else {
            return empty_response(StatusCode::NOT_FOUND);
        };
        response_for_bytes(&session, &request, &original.bytes)
    }
}

pub fn viewer_format(mime: &str) -> Option<&'static str> {
    match mime {
        "application/pdf" => Some("pdf"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some("docx"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
        _ => None,
    }
}

pub fn source_uri(token: &str, windows: bool) -> String {
    if windows {
        format!("http://{VIEWER_SCHEME}.localhost/{token}/document")
    } else {
        format!("{VIEWER_SCHEME}://localhost/{token}/document")
    }
}

pub fn permits_viewer_navigation(value: &str, dev_url: Option<&str>) -> bool {
    let Ok(url) = tauri::Url::parse(value) else {
        return false;
    };
    let path_is_viewer = url.path() == "/original-viewer.html";
    if !path_is_viewer || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    if (url.scheme() == "tauri" && url.host_str() == Some("localhost"))
        || (url.scheme() == "http" && url.host_str() == Some("tauri.localhost"))
    {
        return url.port().is_none();
    }
    dev_url.is_some_and(|origin| {
        tauri::Url::parse(origin).ok().is_some_and(|allowed| {
            url.scheme() == allowed.scheme()
                && url.host_str() == allowed.host_str()
                && url.port() == allowed.port()
                && path_is_viewer
        })
    })
}

fn response_for_bytes(
    session: &OriginalViewerSession,
    request: &Request<Vec<u8>>,
    bytes: &[u8],
) -> Response<Cow<'static, [u8]>> {
    let range = if request.method() == Method::HEAD {
        None
    } else {
        request
            .headers()
            .get(header::RANGE)
            .and_then(|value| value.to_str().ok())
            .filter(|value| value.starts_with("bytes="))
    };
    let (status, body, content_range) = match range {
        Some(value) => match parse_byte_range(value, bytes.len()) {
            Some((start, end)) => (
                StatusCode::PARTIAL_CONTENT,
                &bytes[start..=end],
                Some(format!("bytes {start}-{end}/{}", bytes.len())),
            ),
            None => {
                let builder =
                    response_builder(StatusCode::RANGE_NOT_SATISFIABLE, &session.mime_type)
                        .header(header::CONTENT_RANGE, format!("bytes */{}", bytes.len()));
                return with_cors_headers(builder, request)
                    .body(Cow::Borrowed(&[]))
                    .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR));
            }
        },
        None => (StatusCode::OK, bytes, None),
    };
    let selected_length = body.len();
    let body = if request.method() == Method::HEAD {
        &[]
    } else {
        body
    };
    let mut builder = response_builder(status, &session.mime_type)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, selected_length);
    builder = with_cors_headers(builder, request);
    if let Some(content_range) = content_range {
        builder = builder.header(header::CONTENT_RANGE, content_range);
    }
    builder
        .body(Cow::Owned(body.to_vec()))
        .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
}

fn response_for_length(
    session: &OriginalViewerSession,
    request: &Request<Vec<u8>>,
    length: usize,
) -> Response<Cow<'static, [u8]>> {
    let builder = response_builder(StatusCode::OK, &session.mime_type)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, length);
    with_cors_headers(builder, request)
        .body(Cow::Borrowed(&[]))
        .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
}

fn with_cors_headers(
    mut builder: tauri::http::response::Builder,
    request: &Request<Vec<u8>>,
) -> tauri::http::response::Builder {
    if let Some(origin) = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    {
        builder = builder
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin)
            .header(header::ACCESS_CONTROL_ALLOW_METHODS, "GET, HEAD, OPTIONS")
            .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "Range")
            .header(
                header::ACCESS_CONTROL_EXPOSE_HEADERS,
                "Accept-Ranges, Content-Length, Content-Range, Content-Type",
            );
    }
    builder
}

fn response_builder(status: StatusCode, mime: &str) -> tauri::http::response::Builder {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "no-store, no-cache, must-revalidate")
        .header(header::PRAGMA, "no-cache")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::REFERRER_POLICY, "no-referrer")
}

fn empty_response(status: StatusCode) -> Response<Cow<'static, [u8]>> {
    Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Cow::Borrowed(&[]))
        .unwrap_or_else(|_| Response::new(Cow::Borrowed(&[])))
}

fn parse_byte_range(value: &str, length: usize) -> Option<(usize, usize)> {
    let range = value.strip_prefix("bytes=")?;
    if range.contains(',') || length == 0 {
        return None;
    }
    let (start, end) = range.split_once('-')?;
    let (start, end) = if start.is_empty() {
        let suffix = end.parse::<usize>().ok()?.min(length);
        (length - suffix, length - 1)
    } else {
        let start = start.parse::<usize>().ok()?;
        let end = if end.is_empty() {
            length - 1
        } else {
            end.parse::<usize>().ok()?.min(length - 1)
        };
        (start, end)
    };
    (start <= end && start < length).then_some((start, end))
}

fn session_token_from_path(path: &str) -> Option<&str> {
    let token = path.strip_prefix('/')?.strip_suffix("/document")?;
    (token.len() == 36
        && token
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-'))
    .then_some(token)
}

fn is_opaque_ref(value: &str) -> bool {
    !value.is_empty() && !value.contains('/') && !value.contains('\\') && !value.contains("file:")
}

fn is_local_origin(origin: Option<&str>) -> bool {
    match origin {
        None | Some("tauri://localhost") | Some("http://tauri.localhost") => true,
        #[cfg(debug_assertions)]
        Some("http://127.0.0.1:1420") | Some("http://localhost:1420") => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(registry: &OriginalViewerSessionRegistry) -> OriginalViewerSession {
        registry
            .issue(
                "original-viewer-test".into(),
                "doc_123".into(),
                "ver_456".into(),
                Some("dossier_789".into()),
                "application/pdf".into(),
            )
            .expect("session")
    }

    #[test]
    fn session_is_window_bound_expires_and_revokes_on_close() {
        let registry = OriginalViewerSessionRegistry::default();
        let created = session(&registry);
        assert_eq!(
            registry.resolve("main", &created.token),
            Err(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            registry
                .resolve(&created.window_label, &created.token)
                .unwrap(),
            created
        );
        registry.expire(&created.token);
        assert_eq!(
            registry.resolve(&created.window_label, &created.token),
            Err(StatusCode::GONE)
        );

        let reopened = session(&registry);
        registry.revoke_window(&reopened.window_label);
        assert_eq!(
            registry.resolve(&reopened.window_label, &reopened.token),
            Err(StatusCode::NOT_FOUND)
        );
    }

    #[test]
    fn viewer_request_admission_is_bounded_and_reusable() {
        let slots = Arc::new(Semaphore::new(MAX_VIEWER_REQUESTS));
        let permits = (0..MAX_VIEWER_REQUESTS)
            .map(|_| try_acquire_request_slot(&slots).expect("admitted request"))
            .collect::<Vec<_>>();
        assert!(try_acquire_request_slot(&slots).is_none());
        drop(permits);
        assert!(try_acquire_request_slot(&slots).is_some());
    }

    #[test]
    fn mime_routing_is_allowlisted_until_unvalidated_viewers_pass_their_proof_matrix() {
        assert_eq!(viewer_format("application/pdf"), Some("pdf"));
        assert_eq!(
            viewer_format(
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            ),
            Some("docx")
        );
        assert_eq!(
            viewer_format("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
            Some("xlsx")
        );
        assert_eq!(
            viewer_format(
                "application/vnd.openxmlformats-officedocument.presentationml.presentation"
            ),
            None
        );
        assert_eq!(viewer_format("image/jpeg"), None);
        assert_eq!(viewer_format("image/png"), None);
        assert_eq!(viewer_format("image/gif"), None);
        assert_eq!(viewer_format("message/rfc822"), None);
        assert_eq!(viewer_format("image/svg+xml"), None);
    }

    #[test]
    fn synthetic_response_routes_only_local_session_and_returns_metadata_and_ranges() {
        let registry = OriginalViewerSessionRegistry::default();
        let session = session(&registry);
        let request = Request::builder()
            .method(Method::GET)
            .uri(format!("/{}/document", session.token))
            .header(header::ORIGIN, "tauri://localhost")
            .header(header::RANGE, "bytes=1-2")
            .body(Vec::new())
            .unwrap();
        assert!(parse_byte_range(
            request
                .headers()
                .get(header::RANGE)
                .unwrap()
                .to_str()
                .unwrap(),
            4
        )
        .is_some());
        let body = b"%PDF";
        let response = response_for_bytes(&session, &request, body);
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/pdf");
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 1-2/4");
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "no-store, no-cache, must-revalidate"
        );
        assert_eq!(response.body().as_ref(), b"PD");

        let head = Request::builder()
            .method(Method::HEAD)
            .uri(format!("/{}/document", session.token))
            .header(header::ORIGIN, "tauri://localhost")
            .header(header::RANGE, "bytes=1-2")
            .body(Vec::new())
            .unwrap();
        let response = response_for_bytes(&session, &head, body);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_LENGTH], "4");
        assert!(response.body().is_empty());
        assert!(is_local_origin(None));
        assert!(!is_local_origin(Some("https://attacker.invalid")));
        assert_eq!(
            source_uri(&session.token, false),
            format!("hacienda-viewer://localhost/{}/document", session.token)
        );
        assert_eq!(
            source_uri(&session.token, true),
            format!(
                "http://hacienda-viewer.localhost/{}/document",
                session.token
            )
        );
    }

    #[test]
    fn viewer_navigation_only_allows_its_local_page_origin() {
        assert!(permits_viewer_navigation(
            "tauri://localhost/original-viewer.html?session=x",
            None
        ));
        assert!(permits_viewer_navigation(
            "http://127.0.0.1:1420/original-viewer.html",
            Some("http://127.0.0.1:1420")
        ));
        assert!(!permits_viewer_navigation(
            "https://example.com/original-viewer.html",
            None
        ));
        assert!(!permits_viewer_navigation(
            "tauri://localhost/index.html",
            None
        ));
    }

    #[test]
    fn viewer_has_no_capability_or_general_command_permission() {
        let local: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/local-viewer.json")).unwrap();
        let default: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/default.json")).unwrap();
        assert_eq!(local["windows"], serde_json::json!(["local-viewer-*"]));
        assert!(local["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|permission| permission != "core:default"));
        assert_eq!(default["windows"], serde_json::json!(["main"]));
        assert!(local["windows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|window| window != "original-viewer-*"));
    }
}
