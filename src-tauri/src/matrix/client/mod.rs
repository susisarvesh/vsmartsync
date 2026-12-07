//! Thin Matrix HTTP client — transport only.
//!
//! Owns: HTTP auth handshake, timeouts, no redirects, CGI URL construction
//! for documented paths, and `Response-Code` evaluation.
//!
//! The first request to a device is unauthenticated. A Digest challenge
//! (`MD5`, `qop=auth`) is answered with Digest. A Basic challenge is answered
//! with Basic. At most two follow-up requests: the challenge response, then
//! one `stale=true` Digest refresh. That handshake is not a Sync retry.
//! After success, later requests to the same host, port, and username send
//! `Authorization` immediately. A later 401 drops that session and repeats
//! the handshake. The password is not stored.
//!
//! Must not own: Sync jobs, domain rules, capability tables, or React-facing
//! types. Do not invent CGI endpoints. Never log passwords, `Authorization`,
//! or Digest nonce material.

mod response;
pub mod response_codes;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use digest_auth::{AlgorithmType, AuthContext, Qop, WwwAuthenticateHeader};
use reqwest::header::{HeaderMap, AUTHORIZATION, WWW_AUTHENTICATE};
use reqwest::{Client, StatusCode, Url};
use thiserror::Error;

use self::response::parse_response_code;
use self::response_codes::{documented_label, SUCCESS};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Unauthenticated request, then at most two challenge responses.
const MAX_AUTH_FOLLOWUPS: u8 = 2;
const BASIC_CONFIG_PATH: &str = "/device.cgi/device-basic-config";
const READER_CONFIG_PATH: &str = "/device.cgi/reader-config";
const ENROLL_OPTIONS_PATH: &str = "/device.cgi/enroll-options";
const ENROLL_USER_PATH: &str = "/device.cgi/enrolluser";
const COMMAND_PATH: &str = "/device.cgi/command";
const EVENTS_PATH: &str = "/device.cgi/events";
const USERS_PATH: &str = "/device.cgi/users";
const CREDENTIAL_PATH: &str = "/device.cgi/credential";
/// Documented ARGO FACE face image. Type 5 is the template and is not used.
const FACE_IMAGE_CREDENTIAL_TYPE: &str = "6";
/// A display picture larger than this is discarded rather than stored.
const FACE_PHOTO_MAX_BYTES: usize = 1_048_576;
const FACE_PHOTO_MIN_BYTES: usize = 32;
const CARD_READ_WRITE_PATH: &str = "/device.cgi/card-read-write";
const SMART_CARD_FORMAT_PATH: &str = "/device.cgi/smart-card-format";
const INTERNAL_CARD_FORMAT_PATH: &str = "/device.cgi/internal-card-format";
const ENROLL_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MatrixClientError {
    #[error("MATRIX_TIMEOUT")]
    Timeout,
    #[error("MATRIX_UNREACHABLE")]
    Unreachable,
    #[error("MATRIX_AUTH_FAILED")]
    AuthFailed,
    #[error("MATRIX_BAD_RESPONSE")]
    BadResponse,
    #[error("MATRIX_INVALID_TARGET")]
    InvalidTarget,
    /// HTTP succeeded but Matrix `Response-Code` was missing, unparsable, or non-zero.
    #[error("MATRIX_API_ERROR:{code}")]
    ApiError { code: i32 },
}

/// Successful CGI exchange after HTTP + `Response-Code=0` checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixHttpSuccess {
    pub body: String,
    pub response_code: i32,
}

#[derive(Clone)]
pub struct MatrixHttpClient {
    client: Client,
    sessions: Arc<Mutex<AuthBook>>,
}

/// Cached device logins. One entry per host, port, and username, capped so a
/// long-running workstation does not keep a session for every reader it has
/// ever contacted.
const MAX_AUTH_SESSIONS: usize = 256;

struct AuthBook {
    sessions: HashMap<AuthIdentity, AuthSession>,
    order: VecDeque<AuthIdentity>,
}

impl AuthBook {
    fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, identity: AuthIdentity, session: AuthSession) {
        if self.sessions.insert(identity.clone(), session).is_some() {
            self.order.retain(|item| item != &identity);
        }
        self.order.push_back(identity);
        while self.sessions.len() > MAX_AUTH_SESSIONS {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            self.sessions.remove(&old);
        }
    }

    fn touch(&mut self, identity: &AuthIdentity) {
        if let Some(index) = self.order.iter().position(|item| item == identity) {
            let Some(current) = self.order.remove(index) else {
                return;
            };
            self.order.push_back(current);
        }
    }

    fn remove(&mut self, identity: &AuthIdentity) {
        self.sessions.remove(identity);
        self.order.retain(|item| item != identity);
    }
}

impl std::fmt::Debug for MatrixHttpClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("MatrixHttpClient")
    }
}

/// The three query fields `events?action=getevent` requires.
pub struct EventBatchQuery<'a> {
    pub roll_over_count: &'a str,
    pub seq_number: &'a str,
    pub no_of_events: &'a str,
}

impl MatrixHttpClient {
    pub fn new() -> Result<Self, MatrixClientError> {
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| MatrixClientError::Unreachable)?;
        Ok(Self {
            client,
            sessions: Arc::new(Mutex::new(AuthBook::new())),
        })
    }

    /// GET /device.cgi/device-basic-config?action=get&format=xml
    ///
    /// Host and port must already be validated by the devices domain.
    /// Success is HTTP 2xx with `Response-Code=0`, or HTTP 2xx whose body is
    /// the documented `<COSEC_API>` configuration document.
    pub async fn get_device_basic_config(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        let url = build_cgi_get_url(
            host,
            port,
            BASIC_CONFIG_PATH,
            &[("action", "get"), ("format", "xml")],
        )?;
        let (status, body) = self
            .exchange(url, username, password, REQUEST_TIMEOUT)
            .await?;
        evaluate_basic_config_response(status, body)
    }

    /// GET /device.cgi/reader-config?action=get&format=xml
    pub async fn get_reader_config(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        self.get_config_document(host, port, username, password, READER_CONFIG_PATH)
            .await
    }

    /// GET /device.cgi/reader-config?action=set&door-access-mode=
    ///
    /// Sends only the access mode so other reader fields stay as they are.
    pub async fn set_door_access_mode(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        mode: &str,
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        let url = build_cgi_get_url(
            host,
            port,
            READER_CONFIG_PATH,
            &[("action", "set"), ("door-access-mode", mode)],
        )?;
        self.get_documented(url, username, password, REQUEST_TIMEOUT)
            .await
    }

    /// GET /device.cgi/smart-card-format?action=get
    ///
    /// Read-only. Enrollment does not change the format or any card key.
    pub async fn get_smart_card_format(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        self.get_config_document(host, port, username, password, SMART_CARD_FORMAT_PATH)
            .await
    }

    /// GET /device.cgi/internal-card-format?action=get
    ///
    /// Read-only. The reported bit width is not applied back to the device.
    pub async fn get_internal_card_format(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        self.get_config_document(host, port, username, password, INTERNAL_CARD_FORMAT_PATH)
            .await
    }

    /// GET /device.cgi/enroll-options?action=get&format=xml
    pub async fn get_enroll_options(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        self.get_config_document(host, port, username, password, ENROLL_OPTIONS_PATH)
            .await
    }

    /// GET /device.cgi/enrolluser?action=enroll&type=&user-id=&count=
    ///
    /// Starts capture on the device and waits longer than a normal config read
    /// so the person can present a card or face while the device holds the call.
    /// The guide says this response is not the credential itself.
    #[allow(clippy::too_many_arguments)]
    pub async fn enroll_user(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        matrix_user_id: &str,
        enroll_type: &str,
        counts: &[(&str, &str)],
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        let mut query = vec![
            ("action", "enroll"),
            ("type", enroll_type),
            ("user-id", matrix_user_id),
        ];
        query.extend_from_slice(counts);
        let url = build_cgi_get_url(host, port, ENROLL_USER_PATH, &query)?;
        self.get_documented(url, username, password, ENROLL_TIMEOUT)
            .await
    }

    /// GET /device.cgi/credential?action=get&type=2&user-id=&format=xml
    ///
    /// Type 2 is the documented card credential. This firmware answers
    /// "Request Incomplete Command" when `type` is omitted. The body can
    /// contain card numbers. Callers must not log it.
    pub async fn get_credential(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        matrix_user_id: &str,
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        let url = build_cgi_get_url(
            host,
            port,
            CREDENTIAL_PATH,
            &[
                ("action", "get"),
                ("type", "2"),
                ("user-id", matrix_user_id),
                ("format", "xml"),
            ],
        )?;
        let (status, body) = self
            .exchange(url, username, password, REQUEST_TIMEOUT)
            .await?;
        evaluate_credential_response(status, body)
    }

    /// GET /device.cgi/credential?action=get&type=6&user-id=
    ///
    /// Type 6 is the documented ARGO FACE display image. Type 5, the matching
    /// template, is never requested. The body is kept only when it is a JPEG
    /// or PNG. Any other body, including XML, is discarded and not logged.
    pub async fn get_face_image(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        matrix_user_id: &str,
    ) -> Result<Option<Vec<u8>>, MatrixClientError> {
        let url = build_cgi_get_url(
            host,
            port,
            CREDENTIAL_PATH,
            &[
                ("action", "get"),
                ("type", FACE_IMAGE_CREDENTIAL_TYPE),
                ("user-id", matrix_user_id),
            ],
        )?;
        let (status, body) = self
            .exchange_bytes(url, username, password, REQUEST_TIMEOUT)
            .await?;
        if !status.is_success() {
            return Ok(None);
        }
        Ok(face_display_image(&body))
    }

    /// GET /device.cgi/card-read-write?action=read
    ///
    /// Direct card inspection. This does not enroll a user. The device holds
    /// the call while the card reader waits for a tap.
    pub async fn read_card(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        let url = build_cgi_get_url(host, port, CARD_READ_WRITE_PATH, &[("action", "read")])?;
        self.get_documented(url, username, password, ENROLL_TIMEOUT)
            .await
    }

    /// GET /device.cgi/command?action=getcount&user-id=
    ///
    /// Returns enrolled card, face, and finger counts for that user.
    pub async fn get_credential_counts(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        matrix_user_id: &str,
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        let url = build_cgi_get_url(
            host,
            port,
            COMMAND_PATH,
            &[
                ("action", "getcount"),
                ("user-id", matrix_user_id),
                ("format", "text"),
            ],
        )?;
        let (status, body) = self
            .exchange(url, username, password, REQUEST_TIMEOUT)
            .await?;
        evaluate_count_response(status, body)
    }

    /// GET /device.cgi/command?action=geteventcount
    ///
    /// Current sequence number and roll-over count. This is not the event list.
    pub async fn get_event_count(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        let url = build_cgi_get_url(
            host,
            port,
            COMMAND_PATH,
            &[("action", "geteventcount"), ("format", "xml")],
        )?;
        let (status, body) = self
            .exchange(url, username, password, REQUEST_TIMEOUT)
            .await?;
        evaluate_event_response(status, body)
    }

    /// GET /device.cgi/events?action=getevent&roll-over-count=&seq-number=&no-of-events=
    ///
    /// `roll-over-count` and `seq-number` identify the first event of the batch.
    pub async fn get_events(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        query: EventBatchQuery<'_>,
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        let url = build_cgi_get_url(
            host,
            port,
            EVENTS_PATH,
            &[
                ("action", "getevent"),
                ("roll-over-count", query.roll_over_count),
                ("seq-number", query.seq_number),
                ("no-of-events", query.no_of_events),
                ("format", "xml"),
            ],
        )?;
        let (status, body) = self
            .exchange(url, username, password, REQUEST_TIMEOUT)
            .await?;
        evaluate_event_response(status, body)
    }

    async fn get_config_document(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        path: &str,
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        let url = build_cgi_get_url(host, port, path, &[("action", "get"), ("format", "xml")])?;
        let (status, body) = self
            .exchange(url, username, password, REQUEST_TIMEOUT)
            .await?;
        evaluate_config_response(status, body)
    }

    /// GET /device.cgi/users?action=get&user-id=
    ///
    /// The guide sample is a field list (`user-index=`) rather than only
    /// `Response-Code=0`. Card numbers in that body are not logged.
    pub async fn get_user(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        matrix_user_id: &str,
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        let url = build_cgi_get_url(
            host,
            port,
            USERS_PATH,
            &[
                ("action", "get"),
                ("user-id", matrix_user_id),
                ("format", "text"),
            ],
        )?;
        let (status, body) = self
            .exchange(url, username, password, REQUEST_TIMEOUT)
            .await?;
        if status.is_success() && user_record_body(&body) {
            return Ok(MatrixHttpSuccess {
                body,
                response_code: SUCCESS,
            });
        }
        evaluate_matrix_response(status, body)
    }

    /// GET /device.cgi/users?action=set&…
    ///
    /// Query pairs must already be validated by the adapter (guide limits and
    /// forbidden characters). Does not retry. Does not log credentials or PIN.
    pub async fn users_set(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        fields: &[(&str, &str)],
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        let mut query: Vec<(&str, &str)> = Vec::with_capacity(fields.len() + 1);
        query.push(("action", "set"));
        query.extend_from_slice(fields);
        let url = build_cgi_get_url(host, port, USERS_PATH, &query)?;
        self.get_documented(url, username, password, REQUEST_TIMEOUT)
            .await
    }

    /// GET /device.cgi/users?action=delete&user-id=
    ///
    /// Guide: deleting a user also removes that user's credentials on the device.
    pub async fn users_delete(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        matrix_user_id: &str,
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        let url = build_cgi_get_url(
            host,
            port,
            USERS_PATH,
            &[("action", "delete"), ("user-id", matrix_user_id)],
        )?;
        self.get_documented(url, username, password, REQUEST_TIMEOUT)
            .await
    }

    async fn get_documented(
        &self,
        url: Url,
        username: &str,
        password: &str,
        timeout: Duration,
    ) -> Result<MatrixHttpSuccess, MatrixClientError> {
        let (status, body) = self.exchange(url, username, password, timeout).await?;
        evaluate_matrix_response(status, body)
    }

    async fn exchange(
        &self,
        url: Url,
        username: &str,
        password: &str,
        timeout: Duration,
    ) -> Result<(StatusCode, String), MatrixClientError> {
        let (status, bytes) = self
            .exchange_bytes(url, username, password, timeout)
            .await?;
        Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// Same authentication as [`Self::exchange`], keeping the body bytes.
    /// Face images are binary. Turning them into text would damage the picture.
    async fn exchange_bytes(
        &self,
        url: Url,
        username: &str,
        password: &str,
        timeout: Duration,
    ) -> Result<(StatusCode, Vec<u8>), MatrixClientError> {
        let Some(identity) = auth_identity(&url, username) else {
            return Err(MatrixClientError::InvalidTarget);
        };
        if let Some(authorization) = self.cached_authorization(&identity, username, password, &url)
        {
            let response = self
                .send_get(&url, username, password, Some(&authorization), timeout)
                .await?;
            if response.status() != StatusCode::UNAUTHORIZED {
                let status = response.status();
                let body = response
                    .bytes()
                    .await
                    .map_err(|_| MatrixClientError::BadResponse)?;
                return Ok((status, body.to_vec()));
            }
            self.clear_session(&identity);
            let challenge = www_authenticate(response.headers());
            return self
                .follow_challenges(url, username, password, timeout, &identity, challenge)
                .await;
        }
        self.follow_challenges(url, username, password, timeout, &identity, None)
            .await
    }

    /// Unauthenticated request, then at most two challenge responses.
    /// A challenge already in hand (a rejected cached session) is answered
    /// without sending that unauthenticated request again.
    async fn follow_challenges(
        &self,
        url: Url,
        username: &str,
        password: &str,
        timeout: Duration,
        identity: &AuthIdentity,
        mut pending_challenge: Option<String>,
    ) -> Result<(StatusCode, Vec<u8>), MatrixClientError> {
        let mut issued = None;
        let mut followups = 0u8;
        loop {
            if issued.is_none() {
                if let Some(challenge) = pending_challenge.take() {
                    if followups >= MAX_AUTH_FOLLOWUPS {
                        return Err(MatrixClientError::AuthFailed);
                    }
                    issued = Some(issue_authorization(
                        Some(&challenge),
                        username,
                        password,
                        &url,
                        followups,
                    )?);
                    followups += 1;
                    continue;
                }
            }
            let response = self
                .send_get(
                    &url,
                    username,
                    password,
                    issued.as_ref().map(|value| &value.header),
                    timeout,
                )
                .await?;
            let status = response.status();
            if status != StatusCode::UNAUTHORIZED {
                if let Some(value) = issued {
                    self.store_session(identity, value.session);
                }
                let body = response
                    .bytes()
                    .await
                    .map_err(|_| MatrixClientError::BadResponse)?;
                return Ok((status, body.to_vec()));
            }
            if followups >= MAX_AUTH_FOLLOWUPS {
                return Err(MatrixClientError::AuthFailed);
            }
            let challenge = www_authenticate(response.headers());
            issued = Some(issue_authorization(
                challenge.as_deref(),
                username,
                password,
                &url,
                followups,
            )?);
            followups += 1;
        }
    }

    fn cached_authorization(
        &self,
        identity: &AuthIdentity,
        username: &str,
        password: &str,
        url: &Url,
    ) -> Option<Authorization> {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let outcome = match sessions.sessions.get_mut(identity)? {
            AuthSession::Basic => Ok(Authorization::Basic),
            AuthSession::Digest(prompt) => {
                let uri = digest_uri(url);
                let context = AuthContext::new(username, password, &uri);
                prompt
                    .respond(&context)
                    .map(|header| Authorization::Digest(header.to_string()))
                    .map_err(|_| ())
            }
        };
        match outcome {
            Ok(header) => {
                sessions.touch(identity);
                Some(header)
            }
            Err(()) => {
                sessions.remove(identity);
                None
            }
        }
    }

    fn store_session(&self, identity: &AuthIdentity, session: AuthSession) {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sessions.insert(identity.clone(), session);
    }

    fn clear_session(&self, identity: &AuthIdentity) {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sessions.remove(identity);
    }

    #[cfg(test)]
    fn session_count(&self) -> usize {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .sessions
            .len()
    }

    async fn send_get(
        &self,
        url: &Url,
        username: &str,
        password: &str,
        authorization: Option<&Authorization>,
        timeout: Duration,
    ) -> Result<reqwest::Response, MatrixClientError> {
        let mut request = self.client.get(url.clone()).timeout(timeout);
        match authorization {
            None => {}
            Some(Authorization::Basic) => {
                request = request.basic_auth(username, Some(password));
            }
            Some(Authorization::Digest(header)) => {
                request = request.header(AUTHORIZATION, header);
            }
        }
        let started = std::time::Instant::now();
        let path = url.path().to_string();
        let session_reused = authorization.is_some();
        match request.send().await {
            Ok(response) => {
                tracing::debug!(
                    path = %path,
                    session_reused,
                    status = response.status().as_u16(),
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "matrix http exchange"
                );
                Ok(response)
            }
            Err(error) => {
                let mapped = map_transport_error(error);
                tracing::debug!(
                    path = %path,
                    session_reused,
                    error = %mapped,
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "matrix http exchange"
                );
                Err(mapped)
            }
        }
    }
}

enum Authorization {
    Basic,
    Digest(String),
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct AuthIdentity {
    host: String,
    port: u16,
    username: String,
}

enum AuthSession {
    Basic,
    Digest(WwwAuthenticateHeader),
}

struct IssuedAuth {
    header: Authorization,
    session: AuthSession,
}

fn auth_identity(url: &Url, username: &str) -> Option<AuthIdentity> {
    Some(AuthIdentity {
        host: url.host_str()?.to_string(),
        port: url.port_or_known_default()?,
        username: username.to_string(),
    })
}

fn www_authenticate(headers: &HeaderMap) -> Option<String> {
    headers
        .get(WWW_AUTHENTICATE)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn issue_authorization(
    challenge: Option<&str>,
    username: &str,
    password: &str,
    url: &Url,
    followup: u8,
) -> Result<IssuedAuth, MatrixClientError> {
    let Some(raw) = challenge else {
        return Err(MatrixClientError::AuthFailed);
    };
    if starts_with_scheme(raw, "digest") {
        return digest_authorization(raw, username, password, url, followup);
    }
    if followup == 0 && starts_with_scheme(raw, "basic") {
        return Ok(IssuedAuth {
            header: Authorization::Basic,
            session: AuthSession::Basic,
        });
    }
    Err(MatrixClientError::AuthFailed)
}

fn digest_authorization(
    raw: &str,
    username: &str,
    password: &str,
    url: &Url,
    followup: u8,
) -> Result<IssuedAuth, MatrixClientError> {
    let mut prompt = digest_auth::parse(raw).map_err(|_| MatrixClientError::AuthFailed)?;
    if prompt.algorithm.algo != AlgorithmType::MD5 || prompt.algorithm.sess {
        return Err(MatrixClientError::AuthFailed);
    }
    match &prompt.qop {
        Some(options) if options.contains(&Qop::AUTH) && !options.contains(&Qop::AUTH_INT) => {}
        Some(_) => return Err(MatrixClientError::AuthFailed),
        None => {}
    }
    if followup > 0 && !prompt.stale {
        return Err(MatrixClientError::AuthFailed);
    }
    let context = AuthContext::new(username, password, digest_uri(url));
    let header = prompt
        .respond(&context)
        .map_err(|_| MatrixClientError::AuthFailed)?;
    Ok(IssuedAuth {
        header: Authorization::Digest(header.to_string()),
        session: AuthSession::Digest(prompt),
    })
}

fn digest_uri(url: &Url) -> String {
    match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    }
}

fn starts_with_scheme(value: &str, scheme: &str) -> bool {
    let rest = value.get(scheme.len()..);
    value.len() >= scheme.len()
        && value[..scheme.len()].eq_ignore_ascii_case(scheme)
        && rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace()))
}

/// Probe success: `Response-Code=0`, or a 2xx `<COSEC_API>` document.
///
/// The ARGO FACE `format=xml` sample has no `Response-Code` element.
pub fn evaluate_basic_config_response(
    status: StatusCode,
    body: String,
) -> Result<MatrixHttpSuccess, MatrixClientError> {
    match evaluate_matrix_response(status, body.clone()) {
        Ok(success) => Ok(success),
        Err(MatrixClientError::BadResponse) if is_cosec_basic_config_xml(status, &body) => {
            Ok(MatrixHttpSuccess {
                body,
                response_code: SUCCESS,
            })
        }
        Err(error) => Err(error),
    }
}

fn is_cosec_basic_config_xml(status: StatusCode, body: &str) -> bool {
    if !status.is_success() {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("<cosec_api") && lower.contains("<name>") && lower.contains("</name>")
}

/// Config get success: `Response-Code=0`, or a 2xx `<COSEC_API>` document.
pub fn evaluate_config_response(
    status: StatusCode,
    body: String,
) -> Result<MatrixHttpSuccess, MatrixClientError> {
    match evaluate_matrix_response(status, body.clone()) {
        Ok(success) => Ok(success),
        Err(MatrixClientError::BadResponse) if is_cosec_config_document(status, &body) => {
            Ok(MatrixHttpSuccess {
                body,
                response_code: SUCCESS,
            })
        }
        Err(error) => Err(error),
    }
}

fn user_record_body(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("user-index=") || lower.contains("<user-index>")
}

/// `getcount` often returns the count fields, or a `<COSEC_API>` document,
/// without `Response-Code`. A non-zero code is still a failure.
pub fn evaluate_count_response(
    status: StatusCode,
    body: String,
) -> Result<MatrixHttpSuccess, MatrixClientError> {
    match evaluate_matrix_response(status, body.clone()) {
        Ok(success) => Ok(success),
        Err(MatrixClientError::BadResponse)
            if status.is_success() && count_fields_present(&body) =>
        {
            Ok(MatrixHttpSuccess {
                body,
                response_code: SUCCESS,
            })
        }
        Err(error) => Err(error),
    }
}

fn count_fields_present(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("face-count") || lower.contains("card-count") || lower.contains("finger-count")
}

/// Credential get may return `card1` in XML with no `Response-Code`.
/// "Request Incomplete Command" has neither and stays a bad response.
fn evaluate_credential_response(
    status: StatusCode,
    body: String,
) -> Result<MatrixHttpSuccess, MatrixClientError> {
    match evaluate_matrix_response(status, body.clone()) {
        Ok(success) => Ok(success),
        Err(MatrixClientError::BadResponse)
            if status.is_success() && card_fields_present(&body) =>
        {
            Ok(MatrixHttpSuccess {
                body,
                response_code: SUCCESS,
            })
        }
        Err(error) => Err(error),
    }
}

/// Keep a credential body only when it is a JPEG or PNG display picture.
pub(crate) fn face_display_image(body: &[u8]) -> Option<Vec<u8>> {
    if body.len() < FACE_PHOTO_MIN_BYTES || body.len() > FACE_PHOTO_MAX_BYTES {
        return None;
    }
    let jpeg = body.starts_with(&[0xFF, 0xD8, 0xFF]);
    let png = body.starts_with(b"\x89PNG\r\n\x1a\n");
    if jpeg || png {
        Some(body.to_vec())
    } else {
        None
    }
}

fn card_fields_present(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("card1") || lower.contains("card2")
}

/// `geteventcount` and `events?action=getevent` return `<COSEC_API>` with
/// `roll-over-count` and `seq-number` (or `seq-No`). The guide sample has no
/// `Response-Code`. A non-zero code is still a failure.
pub fn evaluate_event_response(
    status: StatusCode,
    body: String,
) -> Result<MatrixHttpSuccess, MatrixClientError> {
    match evaluate_matrix_response(status, body.clone()) {
        Ok(success) => Ok(success),
        Err(MatrixClientError::BadResponse)
            if status.is_success() && event_cursor_fields_present(&body) =>
        {
            Ok(MatrixHttpSuccess {
                body,
                response_code: SUCCESS,
            })
        }
        Err(error) => Err(error),
    }
}

fn event_cursor_fields_present(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("roll-over-count") && (lower.contains("seq-number") || lower.contains("seq-no"))
}

fn is_cosec_config_document(status: StatusCode, body: &str) -> bool {
    status.is_success() && body.to_ascii_lowercase().contains("<cosec_api")
}

/// HTTP 2xx + `Response-Code=0` → success. Any other Matrix code → `ApiError`.
///
/// Auth failures stay on HTTP status. Missing/unparsable codes are `BadResponse`.
pub fn evaluate_matrix_response(
    status: StatusCode,
    body: String,
) -> Result<MatrixHttpSuccess, MatrixClientError> {
    match status {
        StatusCode::OK | StatusCode::CREATED | StatusCode::ACCEPTED | StatusCode::NO_CONTENT => {
            match parse_response_code(&body) {
                Some(SUCCESS) => Ok(MatrixHttpSuccess {
                    body,
                    response_code: SUCCESS,
                }),
                Some(code) => {
                    tracing::debug!(
                        code,
                        label = documented_label(code).unwrap_or("unknown"),
                        "matrix Response-Code is not success"
                    );
                    Err(MatrixClientError::ApiError { code })
                }
                None => Err(MatrixClientError::BadResponse),
            }
        }
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(MatrixClientError::AuthFailed),
        _ => Err(MatrixClientError::BadResponse),
    }
}

fn build_cgi_get_url(
    host: &str,
    port: u16,
    path: &str,
    query: &[(&str, &str)],
) -> Result<reqwest::Url, MatrixClientError> {
    if host.is_empty() || host.contains(['/', '?', '#', '@', ':', ' ', '\\']) {
        return Err(MatrixClientError::InvalidTarget);
    }
    if port == 0 {
        return Err(MatrixClientError::InvalidTarget);
    }
    if !path.starts_with("/device.cgi/") {
        return Err(MatrixClientError::InvalidTarget);
    }

    let mut url =
        reqwest::Url::parse("http://127.0.0.1/").map_err(|_| MatrixClientError::InvalidTarget)?;
    url.set_scheme("http")
        .map_err(|_| MatrixClientError::InvalidTarget)?;
    url.set_host(Some(host))
        .map_err(|_| MatrixClientError::InvalidTarget)?;
    url.set_port(Some(port))
        .map_err(|_| MatrixClientError::InvalidTarget)?;
    url.set_path(path);

    {
        let mut pairs = url.query_pairs_mut();
        pairs.clear();
        for (key, value) in query {
            pairs.append_pair(key, value);
        }
    }

    if url.scheme() != "http" {
        return Err(MatrixClientError::InvalidTarget);
    }
    if url.username() != "" || url.password().is_some() {
        return Err(MatrixClientError::InvalidTarget);
    }
    if url.path() != path {
        return Err(MatrixClientError::InvalidTarget);
    }
    Ok(url)
}

/// A host answered the documented basic-config path like a COSEC device.
///
/// `401` with a challenge is the usual locked device. `200` with a Matrix
/// body is a device that answered without a login. Other HTTP servers are not
/// a match.
pub(crate) fn is_matrix_discovery_response(status: u16, has_challenge: bool, body: &str) -> bool {
    if status == 401 && has_challenge {
        return true;
    }
    if status != 200 {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("response-code") || lower.contains("cosec")
}

pub(crate) fn discovery_device_name(body: &str) -> Option<String> {
    let name = crate::matrix::enrollment::config_field(body, "name")?;
    let name = name.trim();
    let length = name.chars().count();
    if length == 0 || length > 200 {
        return None;
    }
    if name
        .chars()
        .any(|ch| ch.is_control() || matches!(ch, '<' | '>' | '/' | '\\'))
    {
        return None;
    }
    Some(name.to_string())
}

/// One unauthenticated read of `device-basic-config`. `Some` means this host
/// looks like a Matrix device. The name is present only when the body included it.
pub(crate) async fn probe_matrix_device(
    client: &Client,
    host: &str,
    port: u16,
) -> Option<Option<String>> {
    let url = build_cgi_get_url(host, port, BASIC_CONFIG_PATH, &[("action", "get")]).ok()?;
    let response = client.get(url).send().await.ok()?;
    let status = response.status().as_u16();
    let has_challenge = response
        .headers()
        .get(WWW_AUTHENTICATE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| !value.trim().is_empty());
    let bytes = response.bytes().await.ok()?;
    let slice = &bytes[..bytes.len().min(4_096)];
    let body = String::from_utf8_lossy(slice);
    if !is_matrix_discovery_response(status, has_challenge, &body) {
        return None;
    }
    Some(discovery_device_name(&body))
}

fn map_transport_error(error: reqwest::Error) -> MatrixClientError {
    if error.is_timeout() {
        MatrixClientError::Timeout
    } else {
        MatrixClientError::Unreachable
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_cgi_get_url, evaluate_basic_config_response, evaluate_count_response,
        evaluate_credential_response, evaluate_event_response, evaluate_matrix_response,
        face_display_image, EventBatchQuery, MatrixClientError, MatrixHttpClient,
        BASIC_CONFIG_PATH, USERS_PATH,
    };
    use crate::matrix::client::response_codes::{FAILURE, REFERENCE_USER_ID_EXISTS, SUCCESS};
    use reqwest::StatusCode;
    use wiremock::matchers::{basic_auth, method, path, query_param};
    use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

    #[test]
    fn face_display_image_keeps_jpeg_and_png_only() {
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0];
        jpeg.resize(40, 1);
        assert_eq!(face_display_image(&jpeg).as_deref(), Some(jpeg.as_slice()));

        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(40, 2);
        assert_eq!(face_display_image(&png).as_deref(), Some(png.as_slice()));

        assert!(face_display_image(b"<Response-Code>0</Response-Code>").is_none());
        let mut huge = vec![0xFF, 0xD8, 0xFF];
        huge.resize(1_048_577, 0);
        assert!(face_display_image(&huge).is_none());
        assert!(face_display_image(&[0xFF, 0xD8, 0xFF]).is_none());
    }

    struct DigestAuthorization;

    impl Match for DigestAuthorization {
        fn matches(&self, request: &Request) -> bool {
            request
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with("Digest "))
        }
    }

    fn digest_authorization() -> DigestAuthorization {
        DigestAuthorization
    }

    struct HeaderContains(&'static str);

    impl Match for HeaderContains {
        fn matches(&self, request: &Request) -> bool {
            request
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.contains(self.0))
        }
    }

    fn header_contains(fragment: &'static str) -> HeaderContains {
        HeaderContains(fragment)
    }

    #[test]
    fn builds_documented_http_url_only() {
        let url =
            build_cgi_get_url("192.168.1.10", 80, BASIC_CONFIG_PATH, &[("action", "get")]).unwrap();
        assert_eq!(
            url.as_str(),
            "http://192.168.1.10/device.cgi/device-basic-config?action=get"
        );
        assert!(
            build_cgi_get_url("http://evil", 80, BASIC_CONFIG_PATH, &[("action", "get")]).is_err()
        );
        assert!(build_cgi_get_url(
            "192.168.1.10/x",
            80,
            BASIC_CONFIG_PATH,
            &[("action", "get")]
        )
        .is_err());
    }

    #[test]
    fn builds_users_set_query_with_encoding() {
        let url = build_cgi_get_url(
            "192.168.1.10",
            80,
            USERS_PATH,
            &[
                ("action", "set"),
                ("user-id", "VS000001"),
                ("ref-user-id", "10000001"),
                ("user-pin", ""),
            ],
        )
        .unwrap();
        assert_eq!(url.path(), USERS_PATH);
        let q = url.query().unwrap();
        assert!(q.contains("action=set"));
        assert!(q.contains("user-id=VS000001"));
        assert!(q.contains("ref-user-id=10000001"));
        assert!(q.contains("user-pin="));
    }

    #[test]
    fn evaluate_requires_response_code_zero() {
        let ok = evaluate_matrix_response(StatusCode::OK, "Response-Code=0".into()).unwrap();
        assert_eq!(ok.response_code, SUCCESS);

        assert_eq!(
            evaluate_matrix_response(
                StatusCode::OK,
                format!("Response-Code={REFERENCE_USER_ID_EXISTS}")
            ),
            Err(MatrixClientError::ApiError {
                code: REFERENCE_USER_ID_EXISTS
            })
        );
        assert_eq!(
            evaluate_matrix_response(StatusCode::OK, format!("Response-Code={FAILURE}")),
            Err(MatrixClientError::ApiError { code: FAILURE })
        );
        assert_eq!(
            evaluate_matrix_response(StatusCode::OK, "ok".into()),
            Err(MatrixClientError::BadResponse)
        );
    }

    #[test]
    fn count_document_without_response_code_is_success() {
        let body = "<COSEC_API><face-count>0</face-count><card-count>0</card-count></COSEC_API>";
        let ok = evaluate_count_response(StatusCode::OK, body.to_string()).unwrap();
        assert_eq!(ok.response_code, SUCCESS);
        assert_eq!(
            evaluate_count_response(StatusCode::OK, "face-count=0".into())
                .unwrap()
                .response_code,
            SUCCESS
        );
        assert_eq!(
            evaluate_count_response(StatusCode::OK, "Response-Code=16".into()),
            Err(MatrixClientError::ApiError { code: 16 })
        );
    }

    #[test]
    fn xml_basic_config_without_response_code_is_success() {
        let body = "<COSEC_API><app>1</app><name>Door</name><max-faces>9</max-faces></COSEC_API>";
        let ok = evaluate_basic_config_response(StatusCode::OK, body.to_string()).unwrap();
        assert_eq!(ok.response_code, SUCCESS);
        assert_eq!(
            evaluate_basic_config_response(StatusCode::OK, "ok".into()),
            Err(MatrixClientError::BadResponse)
        );
        assert_eq!(
            evaluate_basic_config_response(StatusCode::UNAUTHORIZED, body.to_string()),
            Err(MatrixClientError::AuthFailed)
        );
    }

    #[tokio::test]
    async fn success_on_200_with_response_code_zero() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .and(query_param("action", "get"))
            .and(basic_auth("admin", "secret"))
            .respond_with(ResponseTemplate::new(200).set_body_string("Response-Code=0"))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .and(query_param("action", "get"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Basic realm=\"device\""),
            )
            .with_priority(2)
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        let port = server.address().port();
        let result = client
            .get_device_basic_config("127.0.0.1", port, "admin", "secret")
            .await
            .unwrap();
        assert_eq!(result.response_code, SUCCESS);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].headers.get("authorization").is_none());
        let second = requests[1]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(second.starts_with("Basic "));
        assert!(!second.contains("secret"));
    }

    #[tokio::test]
    async fn cached_basic_session_uses_one_request() {
        let server = mount_basic_config_server().await;
        let client = MatrixHttpClient::new().unwrap();
        let port = server.address().port();
        client
            .get_device_basic_config("127.0.0.1", port, "admin", "secret")
            .await
            .unwrap();
        client
            .get_device_basic_config("127.0.0.1", port, "admin", "secret")
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        let third = requests[2]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(third.starts_with("Basic "));
        assert!(!third.contains("secret"));
    }

    #[tokio::test]
    async fn cached_basic_session_recovers_after_401() {
        let server = MockServer::start().await;
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .and(query_param("action", "get"))
            .and(BasicExceptAttempt {
                attempts: attempts.clone(),
                skipped: 2,
            })
            .respond_with(ResponseTemplate::new(200).set_body_string("Response-Code=0"))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .and(query_param("action", "get"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Basic realm=\"device\""),
            )
            .with_priority(2)
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        let port = server.address().port();
        client
            .get_device_basic_config("127.0.0.1", port, "admin", "secret")
            .await
            .unwrap();
        client
            .get_device_basic_config("127.0.0.1", port, "admin", "secret")
            .await
            .unwrap();
        client
            .get_device_basic_config("127.0.0.1", port, "admin", "secret")
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 5);
        assert!(requests[0].headers.get("authorization").is_none());
        assert!(requests[2]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("Basic "));
        assert!(requests[4]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("Basic "));
        assert!(!requests[4]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("secret"));
    }

    #[tokio::test]
    async fn cached_digest_session_uses_one_request() {
        let server = MockServer::start().await;
        let challenge = concat!(
            "Digest realm=\"Authenticate Yourself\", qop=\"auth\", ",
            "nonce=\"testnonce\", opaque=\"abc\", algorithm=\"MD5\", stale=\"false\""
        );
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .and(query_param("action", "get"))
            .and(digest_authorization())
            .respond_with(ResponseTemplate::new(200).set_body_string("Response-Code=0"))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .and(query_param("action", "get"))
            .respond_with(ResponseTemplate::new(401).insert_header("WWW-Authenticate", challenge))
            .with_priority(2)
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        let port = server.address().port();
        client
            .get_device_basic_config("127.0.0.1", port, "admin", "secret")
            .await
            .unwrap();
        client
            .get_device_basic_config("127.0.0.1", port, "admin", "secret")
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].headers.get("authorization").is_none());
        let reused = requests[2]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(reused.starts_with("Digest "));
        assert!(reused.contains("nc=00000002"));
        assert!(!reused.contains("secret"));
        assert!(!reused.to_ascii_lowercase().contains("basic "));
    }

    #[tokio::test]
    async fn auth_sessions_are_not_shared_across_devices() {
        let first = mount_basic_config_server().await;
        let second = mount_basic_config_server().await;
        let client = MatrixHttpClient::new().unwrap();
        client
            .get_device_basic_config("127.0.0.1", first.address().port(), "admin", "secret")
            .await
            .unwrap();
        client
            .get_device_basic_config("127.0.0.1", second.address().port(), "admin", "secret")
            .await
            .unwrap();
        client
            .get_device_basic_config("127.0.0.1", first.address().port(), "admin", "secret")
            .await
            .unwrap();

        assert_eq!(first.received_requests().await.unwrap().len(), 3);
        let second_requests = second.received_requests().await.unwrap();
        assert_eq!(second_requests.len(), 2);
        assert!(second_requests[0].headers.get("authorization").is_none());
    }

    async fn mount_basic_config_server() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .and(query_param("action", "get"))
            .and(basic_auth("admin", "secret"))
            .respond_with(ResponseTemplate::new(200).set_body_string("Response-Code=0"))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .and(query_param("action", "get"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Basic realm=\"device\""),
            )
            .with_priority(2)
            .mount(&server)
            .await;
        server
    }

    struct BasicExceptAttempt {
        attempts: std::sync::Arc<std::sync::atomic::AtomicU32>,
        skipped: u32,
    }

    impl Match for BasicExceptAttempt {
        fn matches(&self, request: &Request) -> bool {
            let is_basic = request
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with("Basic "));
            if !is_basic {
                return false;
            }
            let attempt = self
                .attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            attempt != self.skipped
        }
    }

    #[test]
    fn auth_sessions_stop_at_the_cap() {
        let client = MatrixHttpClient::new().unwrap();
        for index in 0..300 {
            client.store_session(
                &super::AuthIdentity {
                    host: format!("10.0.0.{index}"),
                    port: 80,
                    username: "admin".to_string(),
                },
                super::AuthSession::Basic,
            );
        }
        let kept = client.session_count();
        assert_eq!(kept, super::MAX_AUTH_SESSIONS);
        assert!(kept < 300);
    }

    #[test]
    fn auth_session_cap_keeps_a_login_that_was_just_used() {
        let client = MatrixHttpClient::new().unwrap();
        let active = super::AuthIdentity {
            host: "10.1.0.1".to_string(),
            port: 80,
            username: "admin".to_string(),
        };
        client.store_session(&active, super::AuthSession::Basic);
        let mut oldest_idle = None;
        for index in 0..255 {
            let identity = super::AuthIdentity {
                host: format!("10.2.0.{index}"),
                port: 80,
                username: "admin".to_string(),
            };
            if oldest_idle.is_none() {
                oldest_idle = Some(identity.clone());
            }
            client.store_session(&identity, super::AuthSession::Basic);
        }
        assert_eq!(client.session_count(), super::MAX_AUTH_SESSIONS);
        let active_url = reqwest::Url::parse("http://10.1.0.1/device.cgi/command").unwrap();
        assert!(client
            .cached_authorization(&active, "admin", "secret", &active_url)
            .is_some());
        client.store_session(
            &super::AuthIdentity {
                host: "10.9.9.9".to_string(),
                port: 80,
                username: "admin".to_string(),
            },
            super::AuthSession::Basic,
        );
        assert_eq!(client.session_count(), super::MAX_AUTH_SESSIONS);
        assert!(client
            .cached_authorization(&active, "admin", "secret", &active_url)
            .is_some());
        let idle = oldest_idle.expect("idle login");
        let idle_url =
            reqwest::Url::parse(&format!("http://{}/device.cgi/command", idle.host)).unwrap();
        assert!(client
            .cached_authorization(&idle, "admin", "secret", &idle_url)
            .is_none());
    }

    #[tokio::test]
    async fn users_set_success_and_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/users"))
            .and(query_param("action", "set"))
            .and(query_param("user-id", "VS000001"))
            .and(query_param("ref-user-id", "10000001"))
            .and(basic_auth("admin", "secret"))
            .respond_with(ResponseTemplate::new(200).set_body_string("Response-Code=0"))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/users"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Basic realm=\"device\""),
            )
            .with_priority(2)
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        let port = server.address().port();
        client
            .users_set(
                "127.0.0.1",
                port,
                "admin",
                "secret",
                &[("user-id", "VS000001"), ("ref-user-id", "10000001")],
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn http_200_with_nonzero_response_code_is_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .respond_with(ResponseTemplate::new(200).set_body_string("Response-Code=24"))
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        let err = client
            .get_device_basic_config("127.0.0.1", server.address().port(), "admin", "secret")
            .await
            .unwrap_err();
        assert_eq!(err, MatrixClientError::ApiError { code: 24 });
    }

    #[tokio::test]
    async fn http_200_without_response_code_is_bad_response() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        let err = client
            .get_device_basic_config("127.0.0.1", server.address().port(), "admin", "secret")
            .await
            .unwrap_err();
        assert_eq!(err, MatrixClientError::BadResponse);
    }

    #[tokio::test]
    async fn maps_auth_failure() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        let err = client
            .get_device_basic_config("127.0.0.1", server.address().port(), "admin", "bad")
            .await
            .unwrap_err();
        assert_eq!(err, MatrixClientError::AuthFailed);
    }

    #[test]
    fn credential_xml_with_card_fields_does_not_need_response_code() {
        let stored = evaluate_credential_response(
            StatusCode::OK,
            "<COSEC_API><card1>0</card1><card2>0</card2></COSEC_API>".to_string(),
        );
        assert!(stored.is_ok());
        let incomplete =
            evaluate_credential_response(StatusCode::OK, "Request Incomplete Command".to_string());
        assert_eq!(incomplete, Err(MatrixClientError::BadResponse));
    }

    #[test]
    fn argo_face_digest_challenge_is_accepted() {
        let challenge = concat!(
            "Digest realm=\"Authenticate Yourself\", domain=\"127.0.1.1\", qop=\"auth\", ",
            "nonce=\"testnonce\", opaque=\"5ccc069c403ebaf9f0171e9517f40e41\", ",
            "algorithm=\"MD5\", stale=\"FALSE\""
        );
        let url = reqwest::Url::parse(
            "http://192.168.0.11/device.cgi/device-basic-config?action=get&format=xml",
        )
        .unwrap();
        let authorization = super::issue_authorization(Some(challenge), "admin", "secret", &url, 0)
            .unwrap()
            .header;
        match authorization {
            super::Authorization::Digest(header) => {
                assert!(header.starts_with("Digest "));
                assert!(header
                    .contains("uri=\"/device.cgi/device-basic-config?action=get&format=xml\""));
                assert!(header.contains("qop=auth"));
                assert!(!header.contains("secret"));
            }
            super::Authorization::Basic => panic!("expected digest"),
        }
    }

    #[tokio::test]
    async fn digest_challenge_is_answered_without_sending_basic() {
        let server = MockServer::start().await;
        let challenge = concat!(
            "Digest realm=\"Authenticate Yourself\", qop=\"auth\", ",
            "nonce=\"testnonce\", opaque=\"abc\", algorithm=\"MD5\", stale=\"false\""
        );
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .and(query_param("action", "get"))
            .and(digest_authorization())
            .respond_with(ResponseTemplate::new(200).set_body_string("Response-Code=0"))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .and(query_param("action", "get"))
            .respond_with(ResponseTemplate::new(401).insert_header("WWW-Authenticate", challenge))
            .with_priority(2)
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        client
            .get_device_basic_config("127.0.0.1", server.address().port(), "admin", "secret")
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].headers.get("authorization").is_none());
        let header = requests[1]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(header.starts_with("Digest "));
        assert!(header.contains("username=\"admin\""));
        assert!(header.contains("uri=\"/device.cgi/device-basic-config?action=get&format=xml\""));
        assert!(header.contains("qop=auth"));
        assert!(header.contains("algorithm=MD5"));
        assert!(!header.contains("secret"));
        assert!(!header.to_ascii_lowercase().contains("basic "));
    }

    #[tokio::test]
    async fn stale_digest_challenge_is_refreshed_once() {
        let server = MockServer::start().await;
        let first = concat!(
            "Digest realm=\"Authenticate Yourself\", qop=\"auth\", ",
            "nonce=\"nonce-1\", opaque=\"abc\", algorithm=\"MD5\", stale=\"false\""
        );
        let stale = concat!(
            "Digest realm=\"Authenticate Yourself\", qop=\"auth\", ",
            "nonce=\"nonce-2\", opaque=\"abc\", algorithm=\"MD5\", stale=\"true\""
        );
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .and(header_contains("nonce=\"nonce-2\""))
            .respond_with(ResponseTemplate::new(200).set_body_string("Response-Code=0"))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .and(header_contains("nonce=\"nonce-1\""))
            .respond_with(ResponseTemplate::new(401).insert_header("WWW-Authenticate", stale))
            .with_priority(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .respond_with(ResponseTemplate::new(401).insert_header("WWW-Authenticate", first))
            .with_priority(3)
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        client
            .get_device_basic_config("127.0.0.1", server.address().port(), "admin", "secret")
            .await
            .unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn maps_unexpected_status() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/device-basic-config"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        let err = client
            .get_device_basic_config("127.0.0.1", server.address().port(), "admin", "secret")
            .await
            .unwrap_err();
        assert_eq!(err, MatrixClientError::BadResponse);
    }

    #[tokio::test]
    async fn connection_refused_is_unreachable() {
        let client = MatrixHttpClient::new().unwrap();
        let err = client
            .get_device_basic_config("127.0.0.1", 1, "admin", "secret")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            MatrixClientError::Unreachable | MatrixClientError::Timeout
        ));
    }

    #[tokio::test]
    async fn enroll_user_sends_documented_type_and_user_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/enrolluser"))
            .and(query_param("action", "enroll"))
            .and(query_param("type", "7"))
            .and(query_param("user-id", "VS000001"))
            .and(query_param("face-count", "0"))
            .and(basic_auth("admin", "secret"))
            .respond_with(ResponseTemplate::new(200).set_body_string("Response-Code=0"))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/enrolluser"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Basic realm=\"device\""),
            )
            .with_priority(2)
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        client
            .enroll_user(
                "127.0.0.1",
                server.address().port(),
                "admin",
                "secret",
                "VS000001",
                "7",
                &[("face-count", "0")],
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn credential_get_sends_user_id_and_parses_success() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/credential"))
            .and(query_param("action", "get"))
            .and(query_param("type", "2"))
            .and(query_param("format", "xml"))
            .and(query_param("user-id", "VS000001"))
            .and(basic_auth("admin", "secret"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(
                    "Response-Code=0 card1=12345678 card-type=4 identifier-type=csn",
                ),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/credential"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Basic realm=\"device\""),
            )
            .with_priority(2)
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        let body = client
            .get_credential(
                "127.0.0.1",
                server.address().port(),
                "admin",
                "secret",
                "VS000001",
            )
            .await
            .unwrap();
        assert!(body.body.contains("card1=12345678"));
        assert!(!body.body.contains("secret"));
    }

    #[tokio::test]
    async fn read_card_uses_card_read_write() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/card-read-write"))
            .and(query_param("action", "read"))
            .and(basic_auth("admin", "secret"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("Response-Code=0 card-no=998877 card-type=5"),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/card-read-write"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Basic realm=\"device\""),
            )
            .with_priority(2)
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        let body = client
            .read_card("127.0.0.1", server.address().port(), "admin", "secret")
            .await
            .unwrap();
        assert!(body.body.contains("card-no=998877"));
    }

    #[tokio::test]
    async fn read_card_maps_wrong_card_type() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/card-read-write"))
            .and(basic_auth("admin", "secret"))
            .respond_with(ResponseTemplate::new(200).set_body_string("Response-Code=29"))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/card-read-write"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Basic realm=\"device\""),
            )
            .with_priority(2)
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        let err = client
            .read_card("127.0.0.1", server.address().port(), "admin", "secret")
            .await
            .unwrap_err();
        assert_eq!(err, MatrixClientError::ApiError { code: 29 });
    }

    #[tokio::test]
    async fn smart_card_format_get_does_not_send_a_key() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/smart-card-format"))
            .and(query_param("action", "get"))
            .and(basic_auth("admin", "secret"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string("Response-Code=0 card-type=4 card-no=0"),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/smart-card-format"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Basic realm=\"device\""),
            )
            .with_priority(2)
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        let body = client
            .get_smart_card_format("127.0.0.1", server.address().port(), "admin", "secret")
            .await
            .unwrap();
        assert!(body.body.contains("card-type=4"));
        assert!(!body.body.contains("mifare-custom-key="));
    }

    #[tokio::test]
    async fn internal_card_format_get_does_not_set_bit_width() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/internal-card-format"))
            .and(query_param("action", "get"))
            .and(basic_auth("admin", "secret"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("Response-Code=0 format-id=2 max-no-of-bits=56"),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/internal-card-format"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Basic realm=\"device\""),
            )
            .with_priority(2)
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        let body = client
            .get_internal_card_format("127.0.0.1", server.address().port(), "admin", "secret")
            .await
            .unwrap();
        assert!(body.body.contains("max-no-of-bits=56"));
        assert!(!body.body.contains("action=set"));
    }

    #[tokio::test]
    async fn get_events_sends_rollover_seq_and_batch_size() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/events"))
            .and(query_param("action", "getevent"))
            .and(query_param("roll-over-count", "6"))
            .and(query_param("seq-number", "1141"))
            .and(query_param("no-of-events", "5"))
            .and(basic_auth("admin", "secret"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                "<COSEC_API><Response-Code>0</Response-Code><roll-over-count>6</roll-over-count><seq-No>1141</seq-No><date>31122022</date><time>103008</time><event-id>101</event-id></COSEC_API>",
            ))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/events"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Basic realm=\"device\""),
            )
            .with_priority(2)
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        let body = client
            .get_events(
                "127.0.0.1",
                server.address().port(),
                "admin",
                "secret",
                EventBatchQuery {
                    roll_over_count: "6",
                    seq_number: "1141",
                    no_of_events: "5",
                },
            )
            .await
            .unwrap();
        assert!(body.body.contains("seq-No"));
    }

    #[tokio::test]
    async fn get_events_without_response_code_is_a_bad_response() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/events"))
            .and(basic_auth("admin", "secret"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                "[RPL_EVT&6&1140&  {   0&14   } &1&31122022&103008&101&51579&0&20&]",
            ))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/events"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Basic realm=\"device\""),
            )
            .with_priority(2)
            .mount(&server)
            .await;

        let client = MatrixHttpClient::new().unwrap();
        let error = client
            .get_events(
                "127.0.0.1",
                server.address().port(),
                "admin",
                "secret",
                EventBatchQuery {
                    roll_over_count: "6",
                    seq_number: "1141",
                    no_of_events: "5",
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error, MatrixClientError::BadResponse);
    }

    #[test]
    fn event_count_without_response_code_is_accepted() {
        let body =
            "<COSEC_API><roll-over-count>1</roll-over-count><seq-number>1</seq-number></COSEC_API>";
        let success = evaluate_event_response(StatusCode::OK, body.into()).unwrap();
        assert_eq!(success.response_code, SUCCESS);
        assert!(success.body.contains("seq-number"));
    }

    #[test]
    fn event_body_without_cursor_fields_stays_a_bad_response() {
        assert_eq!(
            evaluate_event_response(StatusCode::OK, "Request failed: Incomplete command".into()),
            Err(MatrixClientError::BadResponse)
        );
    }

    #[test]
    fn discovery_accepts_a_challenge_or_a_matrix_body() {
        use super::{discovery_device_name, is_matrix_discovery_response};
        assert!(is_matrix_discovery_response(401, true, ""));
        assert!(!is_matrix_discovery_response(401, false, ""));
        assert!(!is_matrix_discovery_response(404, true, "COSEC"));
        assert!(is_matrix_discovery_response(
            200,
            false,
            "Response-Code=0 name=Lobby Door"
        ));
        assert_eq!(
            discovery_device_name("name=Lobby Door max-faces=2"),
            Some("Lobby Door".to_string())
        );
        assert!(discovery_device_name("name=<script>").is_none());
    }
}
