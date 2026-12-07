//! The official comdirect protocol. Only OAuth, Session-TAN and read endpoints are exposed.

use std::{collections::HashSet, time::Duration};

use axum::http::StatusCode;
use chrono::{DateTime, TimeDelta, Utc};
use reqwest::{Client, Method, RequestBuilder, Response, Url};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;
use zeroize::Zeroizing;

const ORIGIN: &str = "https://api.comdirect.de";
const SESSIONS: &str = "/api/session/clients/user/v1/sessions";
const MAX_RESPONSE: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Error {
    InvalidCredentials,
    ReauthRequired,
    TanRejected,
    UnsupportedTan,
    RateLimited,
    Unavailable,
    InvalidResponse,
    Incomplete,
    SelectionChanged,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Credentials {
    #[serde(deserialize_with = "secret")]
    pub client_id: Zeroizing<String>,
    #[serde(deserialize_with = "secret")]
    pub client_secret: Zeroizing<String>,
    #[serde(deserialize_with = "secret")]
    pub access_number: Zeroizing<String>,
    #[serde(deserialize_with = "secret")]
    pub pin: Zeroizing<String>,
}

pub(super) fn secret<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Zeroizing<String>, D::Error> {
    String::deserialize(d).map(Zeroizing::new)
}

#[derive(Deserialize)]
struct Token {
    #[serde(deserialize_with = "secret")]
    access_token: Zeroizing<String>,
    #[serde(deserialize_with = "seconds")]
    expires_in: u32,
}

fn seconds<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Expiry {
        Number(u32),
        Text(String),
    }
    match Expiry::deserialize(d)? {
        Expiry::Number(n) => Ok(n),
        Expiry::Text(s) => s.parse().map_err(serde::de::Error::custom),
    }
}

pub(super) struct Access {
    pub token: Zeroizing<String>,
    pub request_id: String,
    pub expires_at: DateTime<Utc>,
}

impl Access {
    fn new(token: Token, request_id: String, issued_at: DateTime<Utc>) -> Result<Self, Error> {
        if token.access_token.is_empty() || token.expires_in <= 5 {
            return Err(Error::InvalidResponse);
        }
        Ok(Self {
            token: token.access_token,
            request_id,
            // The advertised TTL is counted from before the request. Allow for transit and skew.
            expires_at: issued_at + TimeDelta::seconds(i64::from(token.expires_in.min(600) - 5)),
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Session {
    identifier: String,
    session_tan_active: bool,
    #[serde(rename = "activated2FA")]
    activated2_fa: bool,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(super) enum TanMethod {
    #[serde(rename = "P_TAN_PUSH")]
    Push,
    #[serde(rename = "P_TAN")]
    Photo,
    #[serde(rename = "M_TAN")]
    Mobile,
    #[serde(other)]
    Unsupported,
}

#[derive(Deserialize)]
struct Challenge {
    id: String,
    typ: TanMethod,
    challenge: Option<String>,
}

pub(super) struct PendingTan {
    access: Access,
    session: Session,
    challenge_id: String,
    pub method: TanMethod,
    client_id: Zeroizing<String>,
    client_secret: Zeroizing<String>,
}

impl PendingTan {
    pub fn expires_at(&self) -> DateTime<Utc> {
        self.access.expires_at
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Depot {
    pub depot_id: String,
    pub depot_display_id: String,
}

#[derive(Deserialize)]
struct Page<T> {
    paging: Paging,
    values: Vec<T>,
    aggregated: Option<Aggregate>,
}

#[derive(Deserialize)]
struct Paging {
    index: usize,
    matches: usize,
}

impl<T> Page<T> {
    fn check_complete(&self) -> Result<(), Error> {
        // Section 5 reports a first index and match count but documents no continuation input.
        if self.paging.index != 0 || self.paging.matches != self.values.len() {
            return Err(Error::Incomplete);
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Aggregate {
    pub current_value: Option<Amount>,
    pub purchase_value: Option<Amount>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Position {
    depot_id: String,
    pub position_id: String,
    pub wkn: Option<String>,
    pub instrument: Option<Instrument>,
    pub quantity: Amount,
    pub current_price: Option<Price>,
    pub current_value: Option<Amount>,
    pub purchase_value: Option<Amount>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Instrument {
    pub instrument_id: Option<String>,
    pub isin: Option<String>,
    pub wkn: Option<String>,
    pub name: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Amount {
    #[serde(deserialize_with = "decimal")]
    pub value: rust_decimal::Decimal,
    pub unit: String,
}

fn decimal<'de, D: serde::Deserializer<'de>>(d: D) -> Result<rust_decimal::Decimal, D::Error> {
    let value = String::deserialize(d)?;
    rust_decimal::Decimal::from_str_exact(&value).map_err(serde::de::Error::custom)
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Price {
    pub price: Amount,
    pub price_date_time: Option<String>,
}

pub(super) struct Positions {
    pub lines: Vec<Position>,
    pub aggregate: Option<Aggregate>,
}

pub struct Api {
    http: Client,
    origin: Url,
}

impl Api {
    pub fn new() -> anyhow::Result<Self> {
        Self::at(Url::parse(ORIGIN)?)
    }

    fn at(origin: Url) -> anyhow::Result<Self> {
        Ok(Self {
            http: Client::builder()
                .https_only(origin.scheme() == "https")
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(15))
                .build()?,
            origin,
        })
    }

    #[cfg(feature = "testing")]
    pub(super) fn local_test(origin: &str) -> Self {
        let url = Url::parse(origin).expect("mock origin");
        assert!(url.scheme() == "http" && url.host_str() == Some("127.0.0.1"));
        Self::at(url).expect("local test client")
    }

    async fn oauth(&self, form: &[(&str, &str)], rejection: Error) -> Result<Token, Error> {
        let url = self
            .origin
            .join("/oauth/token")
            .map_err(|_| Error::InvalidResponse)?;
        decode(send(self.http.post(url).form(form), StatusCode::OK, rejection).await?).await
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        access: &Access,
    ) -> Result<RequestBuilder, Error> {
        let url = self.origin.join(path).map_err(|_| Error::InvalidResponse)?;
        let request_id = Uuid::new_v4().as_u128() % 1_000_000_000;
        let info = serde_json::json!({
            "clientRequestId": {
                "sessionId": access.request_id,
                "requestId": format!("{request_id:09}")
            }
        });
        Ok(self
            .http
            .request(method, url)
            .bearer_auth(access.token.as_str())
            .header("x-http-request-info", sensitive_header(&info.to_string())?))
    }

    pub(super) async fn start(
        &self,
        credentials: Credentials,
        now: DateTime<Utc>,
    ) -> Result<(PendingTan, Option<Zeroizing<String>>), Error> {
        let token = self
            .oauth(
                &[
                    ("grant_type", "password"),
                    ("client_id", credentials.client_id.as_str()),
                    ("client_secret", credentials.client_secret.as_str()),
                    ("username", credentials.access_number.as_str()),
                    ("password", credentials.pin.as_str()),
                ],
                Error::InvalidCredentials,
            )
            .await?;
        let access = Access::new(token, Uuid::new_v4().simple().to_string(), now)?;
        let response = send(
            self.request(Method::GET, SESSIONS, &access)?,
            StatusCode::OK,
            Error::ReauthRequired,
        )
        .await?;
        let mut sessions: Vec<Session> = decode(response).await?;
        let mut session = sessions
            .pop()
            .filter(|s| is_identifier(&s.identifier))
            .ok_or(Error::InvalidResponse)?;
        if !sessions.is_empty() {
            return Err(Error::InvalidResponse);
        }
        session.session_tan_active = true;
        session.activated2_fa = true;
        let path = format!("{SESSIONS}/{}/validate", session.identifier);
        let response = send(
            self.request(Method::POST, &path, &access)?.json(&session),
            StatusCode::CREATED,
            Error::TanRejected,
        )
        .await?;
        let header = response
            .headers()
            .get("x-once-authentication-info")
            .ok_or(Error::InvalidResponse)?;
        let challenge: Challenge =
            serde_json::from_slice(header.as_bytes()).map_err(|_| Error::InvalidResponse)?;
        let graphic = match challenge.typ {
            TanMethod::Push | TanMethod::Mobile => None,
            TanMethod::Photo => {
                let graphic = challenge
                    .challenge
                    .filter(|v| valid_png(v))
                    .ok_or(Error::InvalidResponse)?;
                Some(Zeroizing::new(graphic))
            }
            TanMethod::Unsupported => return Err(Error::UnsupportedTan),
        };
        if !is_identifier(&challenge.id) {
            return Err(Error::InvalidResponse);
        }
        Ok((
            PendingTan {
                access,
                session,
                challenge_id: challenge.id,
                method: challenge.typ,
                client_id: credentials.client_id,
                client_secret: credentials.client_secret,
            },
            graphic,
        ))
    }

    pub(super) async fn complete(
        &self,
        pending: PendingTan,
        code: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Access, Error> {
        let path = format!("{SESSIONS}/{}", pending.session.identifier);
        let info = serde_json::json!({ "id": pending.challenge_id });
        let mut request = self
            .request(Method::PATCH, &path, &pending.access)?
            .header(
                "x-once-authentication-info",
                sensitive_header(&info.to_string())?,
            )
            .json(&pending.session);
        if let Some(code) = code {
            let mut header =
                reqwest::header::HeaderValue::from_str(code).map_err(|_| Error::TanRejected)?;
            header.set_sensitive(true);
            request = request.header("x-once-authentication", header);
        }
        let response = send(request, StatusCode::OK, Error::TanRejected).await?;
        let active: Session = decode(response).await?;
        if active.identifier != pending.session.identifier
            || !active.session_tan_active
            || !active.activated2_fa
        {
            return Err(Error::TanRejected);
        }
        let token = self
            .oauth(
                &[
                    ("grant_type", "cd_secondary"),
                    ("client_id", pending.client_id.as_str()),
                    ("client_secret", pending.client_secret.as_str()),
                    ("token", pending.access.token.as_str()),
                ],
                Error::ReauthRequired,
            )
            .await?;
        Access::new(token, pending.access.request_id, now)
    }

    pub(super) async fn depots(&self, access: &Access) -> Result<Vec<Depot>, Error> {
        let path = "/api/brokerage/clients/user/v3/depots";
        let page: Page<Depot> = self.read(self.request(Method::GET, path, access)?).await?;
        page.check_complete()?;
        let mut ids = HashSet::new();
        if !page.values.iter().all(|d| {
            is_identifier(&d.depot_id)
                && ids.insert(&d.depot_id)
                && !d.depot_display_id.is_empty()
                && d.depot_display_id.len() <= 40
                && d.depot_display_id.bytes().all(|b| b.is_ascii_digit())
        }) {
            return Err(Error::InvalidResponse);
        }
        Ok(page.values)
    }

    pub(super) async fn positions(&self, access: &Access, id: &str) -> Result<Positions, Error> {
        if !is_identifier(id) {
            return Err(Error::InvalidResponse);
        }
        let path = format!("/api/brokerage/v3/depots/{id}/positions");
        let page: Page<Position> = self
            .read(
                self.request(Method::GET, &path, access)?
                    .query(&[("with-attr", "instrument")]),
            )
            .await?;
        page.check_complete()?;
        let mut ids = HashSet::new();
        if !page.values.iter().all(|p| {
            p.depot_id == id && is_identifier(&p.position_id) && ids.insert(&p.position_id)
        }) {
            return Err(Error::InvalidResponse);
        }
        Ok(Positions {
            lines: page.values,
            aggregate: page.aggregated,
        })
    }

    async fn read<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T, Error> {
        decode(send(request, StatusCode::OK, Error::ReauthRequired).await?).await
    }
}

pub(super) fn is_identifier(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn sensitive_header(value: &str) -> Result<reqwest::header::HeaderValue, Error> {
    let mut header =
        reqwest::header::HeaderValue::from_str(value).map_err(|_| Error::InvalidResponse)?;
    header.set_sensitive(true);
    Ok(header)
}

fn valid_png(value: &str) -> bool {
    use base64::{Engine, engine::general_purpose::STANDARD};
    value.len() <= 256 * 1024
        && STANDARD
            .decode(value)
            .is_ok_and(|bytes| bytes.starts_with(b"\x89PNG\r\n\x1a\n"))
}

async fn send(
    request: RequestBuilder,
    expected: StatusCode,
    rejection: Error,
) -> Result<Response, Error> {
    let resp = request
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|_| Error::Unavailable)?;
    match resp.status() {
        status if status == expected => Ok(resp),
        StatusCode::TOO_MANY_REQUESTS => Err(Error::RateLimited),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(rejection),
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
            if rejection != Error::ReauthRequired || resp.url().path() == "/oauth/token" =>
        {
            Err(rejection)
        }
        status if status.is_server_error() => Err(Error::Unavailable),
        _ => Err(Error::InvalidResponse),
    }
}

async fn decode<T: DeserializeOwned>(mut response: Response) -> Result<T, Error> {
    let mut buffer = Zeroizing::new(Vec::new());
    while let Some(chunk) = response.chunk().await.map_err(|_| Error::Unavailable)? {
        if buffer.len() + chunk.len() > MAX_RESPONSE {
            return Err(Error::InvalidResponse);
        }
        buffer.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buffer).map_err(|_| Error::InvalidResponse)
}
