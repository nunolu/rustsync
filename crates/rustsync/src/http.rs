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
use crate::dav::DavStore;
use crate::handlers::{self, Backends, Context, Credentials, HandlerError, Reply};
use crate::imap::MailStore;
use crate::push::Push;
use crate::smtp::Submission;
use crate::state::{DeviceKey, StateStore};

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
    /// Device and sync state.
    pub state: StateStore,
    /// Mail backend.
    pub mail: Arc<dyn MailStore>,
    /// Mail submission.
    pub smtp: Arc<dyn Submission>,
    /// Waiting devices.
    pub push: Arc<Push>,
    /// Contacts and calendars, if configured.
    pub dav: Option<Arc<dyn DavStore>>,
    /// Address books held for GAL searches.
    pub gal: Arc<crate::gal::Cache>,
    /// The user's Sieve scripts, if `[sieve]` is set.
    pub sieve: Option<Arc<dyn crate::sieve::ScriptStore>>,
    /// The public ActiveSync URL for Autodiscover (`[autodiscover] url`).
    pub autodiscover_url: Option<String>,
}

/// Content type of ActiveSync request and response bodies.
const WBXML: &str = "application/vnd.ms-sync.wbxml";

/// Builds the HTTP router.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route(ACTIVESYNC_PATH, any(activesync))
        .route("/microsoft-server-activesync", any(activesync))
        // Autodiscover paths come in many spellings of case.
        .fallback(autodiscover)
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(state)
}

async fn activesync(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    method: Method,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> Response {
    if method != Method::OPTIONS && method != Method::POST {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "OPTIONS, POST")],
        )
            .into_response();
    }

    let credentials = match authenticate(&state, &headers).await {
        Ok(c) => c,
        Err(resp) => {
            log_auth_failure(&headers, peer);
            return *resp;
        }
    };

    if method == Method::OPTIONS {
        return options_response();
    }
    let user = credentials.user.clone();

    let params = match RequestParams::parse(query.as_deref().unwrap_or("")) {
        Ok(p) => p,
        Err(e) => {
            tracing::info!(%user, "bad request: {e}");
            return StatusCode::BAD_REQUEST.into_response();
        }
    };
    let (Some(command), Some(device_id), Some(device_type)) = (
        params.command,
        params.device_id.clone(),
        params.device_type.clone(),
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

    let device = DeviceKey {
        user: user.to_lowercase(),
        device_id,
    };
    if let Err(e) = state.state.touch_device(&device, &device_type).await {
        tracing::error!("{e}");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    if !command.allowed_unprovisioned()
        && let Some(resp) = check_provisioning(&state.state, &device, &params, &headers).await
    {
        return resp;
    }
    let request = match decode_body(&body) {
        Ok(doc) => doc,
        Err(e) => {
            tracing::info!(%user, %command, "undecodable WBXML body: {e}");
            return StatusCode::BAD_REQUEST.into_response();
        }
    };

    tracing::info!(%user, device_id = %device.device_id, %command, %version, "request");
    let ctx = Context {
        device,
        credentials,
        device_type,
        version,
        command,
    };
    let backends = Backends {
        state: &state.state,
        mail: state.mail.as_ref(),
        smtp: state.smtp.as_ref(),
        push: &state.push,
        dav: state.dav.as_deref(),
        gal: &state.gal,
        sieve: state.sieve.as_deref(),
    };
    reply_response(
        command,
        handlers::dispatch(&ctx, backends, request.as_ref()).await,
    )
}

/// Logs a rejected login, in the stable format the fail2ban filter in
/// `deploy/fail2ban` reads.
fn log_auth_failure(headers: &HeaderMap, peer: SocketAddr) {
    let forwarded = forwarded_for(headers);
    if let Some(user) = basic_credentials(headers).map(|(u, _)| u) {
        tracing::warn!(
            target: "rustsync::auth",
            "authentication failed for user={user:?} peer={peer} forwarded_for={forwarded}"
        );
    }
}

/// Autodiscover, POX (`/autodiscover/autodiscover.xml`) and v2
/// (`/autodiscover/autodiscover.json/...`), matched without regard to
/// case; anything else is 404. Ported from Z-Push 2.7.7
/// `src/autodiscover/autodiscover.php`.
async fn autodiscover(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: axum::extract::Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let path = parts.uri.path().to_ascii_lowercase();
    if path == "/autodiscover/autodiscover.xml" {
        return autodiscover_pox(&state, peer, &parts.method, &parts.headers, body).await;
    }
    if path == "/autodiscover/autodiscover.json"
        || path.starts_with("/autodiscover/autodiscover.json/")
    {
        return autodiscover_v2(&state, &parts.method, parts.uri.query(), &parts.headers);
    }
    StatusCode::NOT_FOUND.into_response()
}

async fn autodiscover_pox(
    state: &AppState,
    peer: SocketAddr,
    method: &Method,
    headers: &HeaderMap,
    body: axum::body::Body,
) -> Response {
    use crate::autodiscover::{AutodiscoverError, MAX_REQUEST, mobilesync_response, parse_request};
    if method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response();
    }
    let credentials = match authenticate(state, headers).await {
        Ok(c) => c,
        Err(resp) => {
            log_auth_failure(headers, peer);
            return *resp;
        }
    };
    // Read the body only once the login is good, and no more of it than
    // a request can need.
    let Ok(body) = axum::body::to_bytes(body, MAX_REQUEST + 1).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let request = match parse_request(&body) {
        Ok(r) => r,
        Err(e @ AutodiscoverError::TooLarge) => {
            tracing::info!(user = %credentials.user, "{e}");
            return StatusCode::PAYLOAD_TOO_LARGE.into_response();
        }
        Err(e) => {
            tracing::info!(user = %credentials.user, "{e}");
            return StatusCode::BAD_REQUEST.into_response();
        }
    };
    if !local_part(&request.email).eq_ignore_ascii_case(local_part(&credentials.user)) {
        // Z-Push 2.7.7 only warns about this, too.
        tracing::warn!(
            user = %credentials.user,
            "autodiscover for {:?} by a different login",
            request.email
        );
    }
    let Some(url) = public_url(state, headers) else {
        tracing::error!("autodiscover: no [autodiscover] url and no Host header");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    tracing::info!(user = %credentials.user, %url, "autodiscover");
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/xml; charset=utf-8")],
        mobilesync_response(&request.email, &url),
    )
        .into_response()
}

/// Autodiscover v2: `GET .../autodiscover.json/v1.0/<address>?Protocol=ActiveSync`
/// (or `?Email=<address>&Protocol=ActiveSync`). It is unauthenticated, as
/// Exchange's is, and tells nothing but the public URL.
fn autodiscover_v2(
    state: &AppState,
    method: &Method,
    query: Option<&str>,
    headers: &HeaderMap,
) -> Response {
    use crate::autodiscover::{v2_response, v2_unsupported};
    if method != Method::GET {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")]).into_response();
    }
    let protocol = query
        .unwrap_or("")
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| k.eq_ignore_ascii_case("protocol"))
        .map_or("", |(_, v)| v);
    let Some(url) = public_url(state, headers) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let json = [(header::CONTENT_TYPE, "application/json; charset=utf-8")];
    match v2_response(protocol, &url) {
        Some(body) => (StatusCode::OK, json, body).into_response(),
        None => (StatusCode::BAD_REQUEST, json, v2_unsupported(protocol)).into_response(),
    }
}

/// The public ActiveSync URL: `[autodiscover] url`, else built from the
/// proxy's `X-Forwarded-Host` or the `Host` header, as Z-Push 2.7.7 does
/// without `ZPUSH_HOST`.
fn public_url(state: &AppState, headers: &HeaderMap) -> Option<String> {
    if let Some(url) = &state.autodiscover_url {
        return Some(url.clone());
    }
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))?
        .to_str()
        .ok()?
        .split(',')
        .next()?
        .trim();
    let valid = !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b));
    valid.then(|| format!("https://{host}{ACTIVESYNC_PATH}"))
}

fn local_part(address: &str) -> &str {
    address.split_once('@').map_or(address, |(l, _)| l)
}

/// Turns a handler's result into the HTTP response.
fn reply_response(command: Command, result: Result<Reply, HandlerError>) -> Response {
    match result {
        Ok(Reply::Wbxml(doc)) => wbxml_response(&doc),
        Ok(Reply::WbxmlWithProtocolHeaders(doc)) => {
            let mut resp = wbxml_response(&doc);
            add_protocol_headers(resp.headers_mut());
            resp
        }
        Ok(Reply::Empty) => StatusCode::OK.into_response(),
        Ok(Reply::NotImplemented) => {
            tracing::debug!(%command, "command not implemented yet");
            StatusCode::NOT_IMPLEMENTED.into_response()
        }
        Err(HandlerError::BadRequest(m)) => {
            tracing::info!(%command, "bad request: {m}");
            StatusCode::BAD_REQUEST.into_response()
        }
        Err(e) => {
            tracing::error!(%command, "{e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Returns a response if the device must (re-)provision first.
async fn check_provisioning(
    state: &StateStore,
    device: &DeviceKey,
    params: &RequestParams,
    headers: &HeaderMap,
) -> Option<Response> {
    let sent = params.policy_key.or_else(|| header_policy_key(headers));
    match state.policy_key(device).await {
        Ok(stored) if provisioning_required(sent, stored) => {
            tracing::info!(user = %device.user, device_id = %device.device_id, "provisioning required");
            Some(retry_after_provision())
        }
        Ok(_) => None,
        Err(e) => {
            tracing::error!("{e}");
            Some(StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

fn decode_body(body: &[u8]) -> Result<Option<rustsync_wbxml::Element>, rustsync_wbxml::Error> {
    if body.is_empty() {
        Ok(None)
    } else {
        rustsync_wbxml::decode(body).map(Some)
    }
}

/// Z-Push 2.7.7 index.php: provisioning is required when the device sent
/// policy key 0, or its key does not match the stored one (including when
/// none is stored). LOOSE_PROVISIONING is not supported.
fn provisioning_required(sent: Option<u32>, stored: Option<u32>) -> bool {
    match (sent, stored) {
        (Some(0), _) | (_, None) => true,
        (sent, Some(stored)) => sent != Some(stored),
    }
}

/// HTTP 449, as Z-Push 2.7.7 sends for every protocol version.
fn retry_after_provision() -> Response {
    StatusCode::from_u16(449)
        .unwrap_or(StatusCode::FORBIDDEN)
        .into_response()
}

fn header_policy_key(headers: &HeaderMap) -> Option<u32> {
    headers
        .get("x-ms-policykey")?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn wbxml_response(doc: &rustsync_wbxml::Element) -> Response {
    match rustsync_wbxml::encode(doc) {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, WBXML),
                (
                    header::HeaderName::from_static("ms-server-activesync"),
                    ProtocolVersion::LATEST.as_str(),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => {
            tracing::error!("cannot encode response: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn options_response() -> Response {
    let mut resp = StatusCode::OK.into_response();
    let h = resp.headers_mut();
    h.insert(
        "ms-server-activesync",
        HeaderValue::from_static(ProtocolVersion::LATEST.as_str()),
    );
    add_protocol_headers(h);
    h.insert(header::ALLOW, HeaderValue::from_static("OPTIONS, POST"));
    h.insert("public", HeaderValue::from_static("OPTIONS, POST"));
    resp
}

/// Adds `MS-ASProtocolVersions` and `MS-ASProtocolCommands`.
fn add_protocol_headers(h: &mut HeaderMap) {
    let commands = Command::ALL.map(Command::as_str).join(",");
    if let Ok(v) = HeaderValue::from_str(&ProtocolVersion::header_value()) {
        h.insert("ms-asprotocolversions", v);
    }
    if let Ok(v) = HeaderValue::from_str(&commands) {
        h.insert("ms-asprotocolcommands", v);
    }
}

fn header_version(headers: &HeaderMap) -> Option<ProtocolVersion> {
    headers
        .get("ms-asprotocolversion")?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

/// All `X-Forwarded-For` values, for the log. Bytes a client may have sent
/// that are not plain ASCII are escaped rather than dropping the header,
/// so the address the proxy appended always ends the list; "-" only when
/// there is no such header (no proxy in front).
fn forwarded_for(headers: &HeaderMap) -> String {
    let values: Vec<String> = headers
        .get_all("x-forwarded-for")
        .iter()
        .map(|v| {
            String::from_utf8_lossy(v.as_bytes())
                .chars()
                .flat_map(|c| {
                    let printable = c.is_ascii_graphic() || c == ' ';
                    let escaped: Vec<char> = if printable {
                        vec![c]
                    } else {
                        c.escape_unicode().collect()
                    };
                    escaped
                })
                .collect()
        })
        .collect();
    if values.is_empty() {
        "-".to_owned()
    } else {
        values.join(", ")
    }
}

/// Returns the verified credentials, or the response to send.
async fn authenticate(state: &AppState, headers: &HeaderMap) -> Result<Credentials, Box<Response>> {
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
        Ok(AuthResult::Accepted) => Ok(Credentials { user, password }),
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
    use crate::imap::fake::FakeMail;
    use crate::state::StateStore;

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
        app_with(app_state())
    }

    fn app_with(state: AppState) -> axum::Router {
        router(state).layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))))
    }

    fn app_state() -> AppState {
        AppState {
            auth: Arc::new(OnePassword),
            state: StateStore::in_memory().unwrap(),
            mail: Arc::new(FakeMail::with_mailboxes(&[("INBOX", None)])),
            smtp: Arc::new(crate::smtp::fake::NoSubmission),
            push: Arc::new(crate::push::Push::new(crate::config::PushConfig::default())),
            dav: None,
            gal: Arc::default(),
            sieve: None,
            autodiscover_url: None,
        }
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

    fn post(app_query: &str, policy_key: Option<&str>, body: Vec<u8>) -> Request<Body> {
        let mut req = Request::post(format!("{ACTIVESYNC_PATH}?{app_query}"))
            .header("authorization", basic("nuno@example.org", "pw"))
            .header("ms-asprotocolversion", "16.1")
            .header("content-type", "application/vnd.ms-sync.wbxml");
        if let Some(k) = policy_key {
            req = req.header("x-ms-policykey", k);
        }
        req.body(Body::from(body)).unwrap()
    }

    const FOLDERSYNC: &str = "Cmd=FolderSync&DeviceId=abc&DeviceType=iPhone";
    const PROVISION: &str = "Cmd=Provision&DeviceId=abc&DeviceType=iPhone";

    #[tokio::test]
    async fn unprovisioned_device_gets_449() {
        let resp = send(post(FOLDERSYNC, None, Vec::new())).await;
        assert_eq!(resp.status().as_u16(), 449);
    }

    fn provision_body(ack_key: Option<&str>) -> Vec<u8> {
        use rustsync_eas::codepage::provision as p;
        use rustsync_wbxml::Element;
        let mut policy = Element::new(p::PAGE, p::POLICY)
            .with(Element::new(p::PAGE, p::POLICY_TYPE).with("MS-EAS-Provisioning-WBXML"));
        if let Some(k) = ack_key {
            policy = policy
                .with(Element::new(p::PAGE, p::POLICY_KEY).with(k))
                .with(Element::new(p::PAGE, p::STATUS).with("1"));
        }
        let doc = Element::new(p::PAGE, p::PROVISION)
            .with(Element::new(p::PAGE, p::POLICIES).with(policy));
        rustsync_wbxml::encode(&doc).unwrap()
    }

    fn foldersync_body(key: &str) -> Vec<u8> {
        use rustsync_eas::codepage::folder_hierarchy as fh;
        use rustsync_wbxml::Element;
        let doc = Element::new(fh::PAGE, fh::FOLDER_SYNC)
            .with(Element::new(fh::PAGE, fh::SYNC_KEY).with(key));
        rustsync_wbxml::encode(&doc).unwrap()
    }

    async fn policy_key_from(resp: axum::response::Response) -> String {
        use http_body_util::BodyExt as _;
        use rustsync_eas::codepage::provision as p;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()["content-type"],
            "application/vnd.ms-sync.wbxml"
        );
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let doc = rustsync_wbxml::decode(&bytes).unwrap();
        doc.child(p::PAGE, p::POLICIES)
            .and_then(|e| e.child(p::PAGE, p::POLICY))
            .and_then(|e| e.child(p::PAGE, p::POLICY_KEY))
            .and_then(rustsync_wbxml::Element::text)
            .unwrap()
    }

    #[tokio::test]
    async fn provisioning_unlocks_commands() {
        let app = app();
        let call = |req| app.clone().oneshot(req);

        let temp = policy_key_from(
            call(post(PROVISION, Some("0"), provision_body(None)))
                .await
                .unwrap(),
        )
        .await;
        // The temporary key does not unlock commands.
        let resp = call(post(FOLDERSYNC, Some(&temp), Vec::new()))
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 449);

        let key = policy_key_from(
            call(post(PROVISION, Some(&temp), provision_body(Some(&temp))))
                .await
                .unwrap(),
        )
        .await;
        let resp = call(post(FOLDERSYNC, Some(&key), foldersync_body("0")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()["ms-asprotocolversions"],
            "14.0,14.1,16.0,16.1",
            "FolderSync with SyncKey 0 announces versions"
        );
        let resp = call(post(
            "Cmd=ValidateCert&DeviceId=abc&DeviceType=iPhone",
            Some(&key),
            Vec::new(),
        ))
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);

        let resp = call(post(FOLDERSYNC, Some("0"), Vec::new())).await.unwrap();
        assert_eq!(
            resp.status().as_u16(),
            449,
            "policy key 0 always forces provisioning"
        );
    }

    #[tokio::test]
    async fn garbage_body_is_bad_request() {
        let resp = send(post(PROVISION, None, b"not wbxml".to_vec())).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn provisioning_rules_match_z_push() {
        use super::provisioning_required as req;
        assert!(req(None, None));
        assert!(req(Some(5), None));
        assert!(req(Some(0), Some(0)));
        assert!(req(None, Some(5)));
        assert!(req(Some(4), Some(5)));
        assert!(!req(Some(5), Some(5)));
    }

    #[test]
    fn forwarded_for_keeps_the_proxy_address() {
        use axum::http::{HeaderMap, HeaderValue};
        let mut h = HeaderMap::new();
        assert_eq!(super::forwarded_for(&h), "-");
        h.append(
            "x-forwarded-for",
            HeaderValue::from_bytes(b"6.6.6.6\xff\t, 203.0.113.5").unwrap(),
        );
        let f = super::forwarded_for(&h);
        assert!(f.ends_with(", 203.0.113.5"), "{f}");
        assert!(f.chars().all(|c| c.is_ascii_graphic() || c == ' '), "{f}");
        h.append("x-forwarded-for", HeaderValue::from_static("198.51.100.1"));
        assert!(super::forwarded_for(&h).ends_with(", 198.51.100.1"));
    }

    #[tokio::test]
    async fn get_is_not_allowed() {
        let resp = send(Request::get(ACTIVESYNC_PATH).body(Body::empty()).unwrap()).await;
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    const AUTODISCOVER_REQUEST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/mobilesync/requestschema/2006">
<Request><EMailAddress>nuno@example.org</EMailAddress>
<AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006</AcceptableResponseSchema>
</Request></Autodiscover>"#;

    async fn body_text(resp: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn autodiscover_post(path: &str, auth: Option<&str>, body: &str) -> Request<Body> {
        let mut req = Request::post(path)
            .header("host", "autodiscover.example.org")
            .header("content-type", "text/xml");
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }
        req.body(Body::from(body.to_owned())).unwrap()
    }

    #[tokio::test]
    async fn autodiscover_answers_with_the_activesync_url() {
        for path in [
            "/autodiscover/autodiscover.xml",
            "/Autodiscover/Autodiscover.xml",
            "/AutoDiscover/AutoDiscover.xml",
        ] {
            let resp = send(autodiscover_post(
                path,
                Some(&basic("nuno@example.org", "pw")),
                AUTODISCOVER_REQUEST,
            ))
            .await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            let xml = body_text(resp).await;
            assert!(xml.contains(
                "<Url>https://autodiscover.example.org/Microsoft-Server-ActiveSync</Url>"
            ));
            assert!(xml.contains("<EMailAddress>nuno@example.org</EMailAddress>"));
        }
    }

    #[tokio::test]
    async fn autodiscover_prefers_configured_url_and_forwarded_host() {
        let mut state = app_state();
        state.autodiscover_url =
            Some("https://mail.example.org/Microsoft-Server-ActiveSync".to_owned());
        let req = autodiscover_post(
            "/autodiscover/autodiscover.xml",
            Some(&basic("nuno@example.org", "pw")),
            AUTODISCOVER_REQUEST,
        );
        let resp = app_with(state).oneshot(req).await.unwrap();
        assert!(body_text(resp).await.contains("https://mail.example.org/"));

        let mut req = autodiscover_post(
            "/autodiscover/autodiscover.xml",
            Some(&basic("nuno@example.org", "pw")),
            AUTODISCOVER_REQUEST,
        );
        req.headers_mut()
            .insert("x-forwarded-host", "mail.example.net".parse().unwrap());
        let resp = send(req).await;
        assert!(body_text(resp).await.contains("https://mail.example.net/"));
    }

    #[tokio::test]
    async fn autodiscover_requires_auth_and_mobilesync() {
        let resp = send(autodiscover_post(
            "/autodiscover/autodiscover.xml",
            None,
            AUTODISCOVER_REQUEST,
        ))
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(resp.headers().contains_key("www-authenticate"));

        let resp = send(autodiscover_post(
            "/autodiscover/autodiscover.xml",
            Some(&basic("nuno@example.org", "nope")),
            AUTODISCOVER_REQUEST,
        ))
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let outlook =
            AUTODISCOVER_REQUEST.replace("mobilesync/responseschema", "outlook/responseschema");
        let resp = send(autodiscover_post(
            "/autodiscover/autodiscover.xml",
            Some(&basic("nuno@example.org", "pw")),
            &outlook,
        ))
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let big = "x".repeat(crate::autodiscover::MAX_REQUEST + 10);
        let resp = send(autodiscover_post(
            "/autodiscover/autodiscover.xml",
            Some(&basic("nuno@example.org", "pw")),
            &big,
        ))
        .await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let resp = send(
            Request::get("/autodiscover/autodiscover.xml")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn autodiscover_v2_json() {
        let resp = send(
            Request::get(
                "/autodiscover/autodiscover.json/v1.0/nuno@example.org?Protocol=ActiveSync&RedirectCount=1",
            )
            .header("host", "mail.example.org")
            .body(Body::empty())
            .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
        assert_eq!(
            v["Url"],
            "https://mail.example.org/Microsoft-Server-ActiveSync"
        );

        let resp = send(
            Request::get("/autodiscover/autodiscover.json?Email=nuno@example.org&Protocol=Ews")
                .header("host", "mail.example.org")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn unknown_paths_are_not_found() {
        let resp = send(Request::get("/elsewhere").body(Body::empty()).unwrap()).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }
}
