//! The ActiveSync HTTP endpoint (MS-ASHTTP).

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rustsync_eas::{Command, ProtocolVersion, RequestParams};

use crate::auth::{AuthResult, Authenticator};

/// The path every ActiveSync client uses.
pub const ACTIVESYNC_PATH: &str = "/Microsoft-Server-ActiveSync";
/// Largest request body accepted (SendMail with attachments).
const MAX_BODY: usize = 64 * 1024 * 1024;
/// Realm in the `WWW-Authenticate` challenge.
const REALM: &str = "Basic realm=\"ActiveSync\"";

/// Shared state for request handlers.
#[derive(Clone)]
pub struct AppState {
    /// Credential checker.
    pub auth: Arc<dyn Authenticator>,
}

/// Builds the HTTP router.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route(ACTIVESYNC_PATH, any(activesync))
        .route("/microsoft-server-activesync", any(activesync))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(state)
}

async fn activesync(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    method: Method,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    _body: Bytes,
) -> Response {
    let forwarded = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-");

    if method != Method::OPTIONS && method != Method::POST {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "OPTIONS, POST")],
        )
            .into_response();
    }

    let user = match authenticate(&state, &headers).await {
        Ok(user) => user,
        Err(resp) => {
            if let Some(user) = basic_credentials(&headers).map(|(u, _)| u) {
                // Stable format for a fail2ban filter.
                tracing::warn!(
                    target: "rustsync::auth",
                    "authentication failed for user={user:?} peer={peer} forwarded_for={forwarded}"
                );
            }
            return *resp;
        }
    };

    if method == Method::OPTIONS {
        return options_response();
    }

    let params = match RequestParams::parse(query.as_deref().unwrap_or("")) {
        Ok(p) => p,
        Err(e) => {
            tracing::info!(%user, "bad request: {e}");
            return StatusCode::BAD_REQUEST.into_response();
        }
    };
    let (Some(command), Some(device_id), Some(_device_type)) = (
        params.command,
        params.device_id.as_deref(),
        params.device_type.as_deref(),
    ) else {
        return StatusCode::BAD_REQUEST.into_response();
    };

    let Some(version) = params.protocol_version.or_else(|| header_version(&headers)) else {
        // Ask the client to re-probe with OPTIONS (Z-Push 2.7.7 index.php sends X-MS-RP).
        return (
            StatusCode::BAD_REQUEST,
            [("x-ms-rp", ProtocolVersion::header_value())],
        )
            .into_response();
    };

    tracing::info!(%user, device_id, %command, %version, "request");
    dispatch(command)
}

/// Placeholder until command handlers exist.
fn dispatch(command: Command) -> Response {
    tracing::debug!(%command, "command not implemented yet");
    StatusCode::NOT_IMPLEMENTED.into_response()
}

fn options_response() -> Response {
    let commands = Command::ALL.map(Command::as_str).join(",");
    let mut resp = StatusCode::OK.into_response();
    let h = resp.headers_mut();
    h.insert(
        "ms-server-activesync",
        HeaderValue::from_static(ProtocolVersion::LATEST.as_str()),
    );
    if let Ok(v) = HeaderValue::from_str(&ProtocolVersion::header_value()) {
        h.insert("ms-asprotocolversions", v);
    }
    if let Ok(v) = HeaderValue::from_str(&commands) {
        h.insert("ms-asprotocolcommands", v);
    }
    h.insert(header::ALLOW, HeaderValue::from_static("OPTIONS, POST"));
    h.insert("public", HeaderValue::from_static("OPTIONS, POST"));
    resp
}

fn header_version(headers: &HeaderMap) -> Option<ProtocolVersion> {
    headers
        .get("ms-asprotocolversion")?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

/// Returns the authenticated user name, or the response to send.
async fn authenticate(state: &AppState, headers: &HeaderMap) -> Result<String, Box<Response>> {
    let challenge = || {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, REALM)],
        )
            .into_response()
            .into()
    };
    let (user, password) = basic_credentials(headers).ok_or_else(challenge)?;
    match state.auth.verify(&user, &password).await {
        Ok(AuthResult::Accepted) => Ok(user),
        Ok(AuthResult::Rejected) => Err(challenge()),
        Err(e) => {
            tracing::error!("authentication backend error: {e}");
            Err(StatusCode::SERVICE_UNAVAILABLE.into_response().into())
        }
    }
}

/// Extracts `(user, password)` from a Basic `Authorization` header.
/// A `DOMAIN\user` login is reduced to `user`, as in Z-Push 2.7.7
/// `Utils::SplitDomainUser`.
fn basic_credentials(headers: &HeaderMap) -> Option<(String, String)> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, encoded) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = String::from_utf8(STANDARD.decode(encoded.trim()).ok()?).ok()?;
    let (user, password) = decoded.split_once(':')?;
    let user = user.rsplit_once('\\').map_or(user, |(_, u)| u);
    if user.is_empty() {
        return None;
    }
    Some((user.to_owned(), password.to_owned()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::net::SocketAddr;
    use std::sync::Arc;

    use axum::body::Body;
    use axum::extract::connect_info::MockConnectInfo;
    use axum::http::{Request, StatusCode};
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use tower::ServiceExt as _;

    use super::{ACTIVESYNC_PATH, AppState, router};
    use crate::auth::{AuthFuture, AuthResult, Authenticator};

    struct OnePassword;

    impl Authenticator for OnePassword {
        fn verify<'a>(&'a self, user: &'a str, password: &'a str) -> AuthFuture<'a> {
            let ok = user == "nuno@example.org" && password == "pw";
            Box::pin(async move {
                Ok(if ok {
                    AuthResult::Accepted
                } else {
                    AuthResult::Rejected
                })
            })
        }
    }

    fn app() -> axum::Router {
        router(AppState {
            auth: Arc::new(OnePassword),
        })
        .layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))))
    }

    fn basic(user: &str, pw: &str) -> String {
        format!("Basic {}", STANDARD.encode(format!("{user}:{pw}")))
    }

    async fn send(req: Request<Body>) -> axum::response::Response {
        app().oneshot(req).await.unwrap()
    }

    #[tokio::test]
    async fn options_requires_auth() {
        let resp = send(
            Request::options(ACTIVESYNC_PATH)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(resp.headers().contains_key("www-authenticate"));
    }

    #[tokio::test]
    async fn options_advertises_versions_and_commands() {
        let req = Request::options(ACTIVESYNC_PATH)
            .header("authorization", basic("nuno@example.org", "pw"))
            .body(Body::empty())
            .unwrap();
        let resp = send(req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let h = resp.headers();
        assert_eq!(h["ms-asprotocolversions"], "14.0,14.1,16.0,16.1");
        assert!(
            h["ms-asprotocolcommands"]
                .to_str()
                .unwrap()
                .contains("FolderSync")
        );
        assert_eq!(h["ms-server-activesync"], "16.1");
    }

    #[tokio::test]
    async fn strips_windows_domain_from_user() {
        let req = Request::options(ACTIVESYNC_PATH)
            .header("authorization", basic("EXAMPLE\\nuno@example.org", "pw"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(req).await.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn wrong_password_is_challenged() {
        let req = Request::post(format!(
            "{ACTIVESYNC_PATH}?Cmd=FolderSync&DeviceId=abc&DeviceType=iPhone"
        ))
        .header("authorization", basic("nuno@example.org", "nope"))
        .body(Body::empty())
        .unwrap();
        assert_eq!(send(req).await.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn post_without_version_asks_for_reprobe() {
        let req = Request::post(format!(
            "{ACTIVESYNC_PATH}?Cmd=FolderSync&DeviceId=abc&DeviceType=iPhone"
        ))
        .header("authorization", basic("nuno@example.org", "pw"))
        .body(Body::empty())
        .unwrap();
        let resp = send(req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(resp.headers()["x-ms-rp"], "14.0,14.1,16.0,16.1");
    }

    #[tokio::test]
    async fn valid_post_reaches_dispatch() {
        let req = Request::post(format!(
            "{ACTIVESYNC_PATH}?Cmd=FolderSync&DeviceId=abc&DeviceType=iPhone"
        ))
        .header("authorization", basic("nuno@example.org", "pw"))
        .header("ms-asprotocolversion", "16.1")
        .body(Body::empty())
        .unwrap();
        assert_eq!(send(req).await.status(), StatusCode::NOT_IMPLEMENTED);
    }

    #[tokio::test]
    async fn get_is_not_allowed() {
        let resp = send(Request::get(ACTIVESYNC_PATH).body(Body::empty()).unwrap()).await;
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    }
}
