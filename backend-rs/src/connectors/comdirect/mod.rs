//! Native comdirect depot sync. Pending authorization is process-local and member-scoped.

mod client;
mod portfolio;
mod store;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
#[cfg(feature = "testing")]
use std::sync::OnceLock;

use axum::{
    Json as Response,
    extract::{Request, State},
    http::StatusCode,
};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;
use zeroize::Zeroizing;

use self::client::{Access, Api, Credentials, Depot, Error, PendingTan, TanMethod};
use crate::AppState;
use crate::auth::Auth;
use crate::db::{self, AsDbHandle, DbHandle};
use crate::error::{AppError, AppResult};
use crate::http::client_ip::ClientIp;
use crate::http::json::read_json;
use crate::http::rate_limit::policies;
use crate::ledger::model::AccountType;
use crate::ledger::providers::{COMDIRECT, COMDIRECT_ID_PREFIX};
use crate::ledger::sidecar::{SourceSyncResult, SyncStatus};
use crate::ledger::{accounts, members};
use crate::routes::Routes;

use super::sidecar::{portfolio as writer, web::consume};

pub const SOURCE: &str = "comdirect";
const MAX_DEPOTS: usize = 20;

enum Step {
    Tan(PendingTan),
    Selection { access: Access, depots: Vec<Depot> },
}

struct Attempt {
    id: Uuid,
    expires_at: DateTime<Utc>,
    version: Option<i64>,
    step: Step,
}

pub struct Runtime {
    api: Api,
    #[cfg(feature = "testing")]
    mock_api: OnceLock<Api>,
    pending: Mutex<BTreeMap<i64, Attempt>>,
    locks: [AsyncMutex<()>; 32],
}

impl Runtime {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            api: Api::new()?,
            #[cfg(feature = "testing")]
            mock_api: OnceLock::new(),
            pending: Mutex::default(),
            locks: Default::default(),
        })
    }

    #[cfg(feature = "testing")]
    pub(crate) fn set_test_origin(&self, origin: &str) {
        assert!(self.mock_api.set(Api::local_test(origin)).is_ok());
    }

    fn api(&self) -> &Api {
        #[cfg(feature = "testing")]
        if let Some(api) = self.mock_api.get() {
            return api;
        }
        &self.api
    }

    fn member_lock(&self, member: i64) -> &AsyncMutex<()> {
        &self.locks[member.rem_euclid(self.locks.len() as i64) as usize]
    }

    pub fn evict_expired(&self, now: DateTime<Utc>) {
        self.pending
            .lock()
            .unwrap()
            .retain(|_, pending| pending.expires_at > now);
    }

    fn take(&self, member: i64, id: Uuid, now: DateTime<Utc>) -> Result<Attempt, Error> {
        let mut pending = self.pending.lock().unwrap();
        if pending.get(&member).is_some_and(|p| p.id == id) {
            let attempt = pending.remove(&member).ok_or(Error::ReauthRequired)?;
            if attempt.expires_at > now {
                return Ok(attempt);
            }
        }
        Err(Error::ReauthRequired)
    }
}

pub fn register(routes: &mut Routes) {
    routes
        .post("/api/comdirect/auth/initiate", initiate)
        .post("/api/comdirect/auth/complete", complete)
        .post("/api/comdirect/depots", select)
        .get("/api/comdirect/status", status)
        .post("/api/comdirect/sync", sync)
        .delete("/api/comdirect/session", disconnect);
}

impl Error {
    fn code(self) -> &'static str {
        match self {
            Self::InvalidCredentials => "INVALID_CREDENTIALS",
            Self::ReauthRequired => "SESSION_EXPIRED",
            Self::TanRejected => "TAN_REJECTED",
            Self::UnsupportedTan => "MFA_TYPE_UNSUPPORTED",
            Self::RateLimited => "RATE_LIMITED",
            Self::Unavailable => "UPSTREAM_UNAVAILABLE",
            Self::InvalidResponse => "UPSTREAM_FORMAT_CHANGED",
            Self::Incomplete => "PORTFOLIO_INCOMPLETE",
            Self::SelectionChanged => "SELECTION_CHANGED",
        }
    }

    fn detail(self) -> &'static str {
        match self {
            Self::InvalidCredentials => {
                "Check your comdirect API credentials, access number and PIN."
            }
            Self::ReauthRequired => "Authorize the comdirect connection again.",
            Self::TanRejected => {
                "comdirect did not accept the TAN authorization. Check the approval and try again."
            }
            Self::UnsupportedTan => "The selected comdirect TAN method is unsupported.",
            Self::RateLimited => "comdirect is rate limiting requests. Wait before trying again.",
            Self::Unavailable => "comdirect is temporarily unavailable.",
            Self::InvalidResponse => "comdirect returned an unexpected response.",
            Self::Incomplete => {
                "The comdirect portfolio could not be fully valued or verified. The last import was kept."
            }
            Self::SelectionChanged => {
                "The comdirect connection or depot selection changed. Reload and try again."
            }
        }
    }
}

impl From<Error> for AppError {
    fn from(error: Error) -> Self {
        let status = match error {
            Error::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Error::Unavailable => StatusCode::BAD_GATEWAY,
            Error::SelectionChanged => StatusCode::CONFLICT,
            _ => StatusCode::UNPROCESSABLE_ENTITY,
        };
        Self::Coded {
            status,
            code: error.code().into(),
            detail: error.detail().into(),
        }
    }
}

fn digits(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|b| b.is_ascii_digit())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TanResponse {
    attempt_id: Uuid,
    method: TanMethod,
    photo_png: Option<String>,
}

async fn initiate(
    State(state): State<AppState>,
    auth: Auth,
    ip: ClientIp,
    body: Request,
) -> AppResult<Response<TanResponse>> {
    let credentials: Credentials = read_json(body, &state).await?;
    let member = auth.member_id;
    if !digits(&credentials.access_number, 8)
        || !digits(&credentials.pin, 6)
        || [&credentials.client_id, &credentials.client_secret]
            .into_iter()
            .any(|value| value.trim().is_empty() || value.len() > 512)
    {
        return Err(Error::InvalidCredentials.into());
    }
    let runtime = &state.connectors.comdirect;
    let _guard = runtime.member_lock(member).lock().await;
    consume(
        &state,
        &policies::COMDIRECT_AUTH_IP,
        &ip,
        Error::RateLimited.detail(),
    )?;
    if !state
        .limits
        .try_consume(&policies::COMDIRECT_AUTH_MEMBER, &member.to_string())
    {
        return Err(Error::RateLimited.into());
    }
    runtime.pending.lock().unwrap().remove(&member);
    let version = store::get(&state, member).await?.map(|row| row.version);
    let now = state.clock.now();
    let (pending, graphic) = runtime.api().start(credentials, now).await?;
    let id = Uuid::new_v4();
    let method = pending.method;
    runtime.pending.lock().unwrap().insert(
        member,
        Attempt {
            id,
            expires_at: pending.expires_at().min(now + TimeDelta::minutes(5)),
            version,
            step: Step::Tan(pending),
        },
    );
    // The photoTAN graphic is the only provider challenge material needed by the browser.
    Ok(Response(TanResponse {
        attempt_id: id,
        method,
        photo_png: graphic.map(|png| png.to_string()),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TanRequest {
    attempt_id: Uuid,
    code: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Discovery {
    attempt_id: Uuid,
    depots: Vec<Depot>,
    selected_depots: Vec<String>,
}

async fn complete(
    State(state): State<AppState>,
    auth: Auth,
    body: Request,
) -> AppResult<Response<Discovery>> {
    let request: TanRequest = read_json(body, &state).await?;
    let member = auth.member_id;
    let runtime = &state.connectors.comdirect;
    let _guard = runtime.member_lock(member).lock().await;
    let now = state.clock.now();
    let attempt = runtime.take(member, request.attempt_id, now)?;
    let Step::Tan(pending) = attempt.step else {
        return Err(Error::ReauthRequired.into());
    };
    let code = request.code.map(Zeroizing::new);
    let code = match (pending.method, code.as_ref()) {
        (TanMethod::Push, None) => None,
        (TanMethod::Mobile | TanMethod::Photo, Some(code)) if digits(code, 6) => {
            Some(code.as_str())
        }
        _ => return Err(Error::TanRejected.into()),
    };
    // A proof is consumed on the first attempt, including an ambiguous upstream failure.
    let access = runtime.api().complete(pending, code, now).await?;
    let depots = runtime.api().depots(&access).await?;
    let row = store::get(&state, member).await?;
    if row.as_ref().map(|row| row.version) != attempt.version {
        return Err(Error::SelectionChanged.into());
    }
    let selected_depots = row
        .map(|row| row.selected())
        .transpose()?
        .unwrap_or_default();
    let id = Uuid::new_v4();
    runtime.pending.lock().unwrap().insert(
        member,
        Attempt {
            id,
            version: attempt.version,
            expires_at: access.expires_at,
            step: Step::Selection {
                access,
                depots: depots.clone(),
            },
        },
    );
    Ok(Response(Discovery {
        attempt_id: id,
        depots,
        selected_depots,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Selection {
    attempt_id: Uuid,
    depot_ids: Vec<String>,
}

async fn select(
    State(state): State<AppState>,
    auth: Auth,
    ip: ClientIp,
    body: Request,
) -> AppResult<Response<Status>> {
    let request: Selection = read_json(body, &state).await?;
    let member = auth.member_id;
    let runtime = &state.connectors.comdirect;
    let _guard = runtime.member_lock(member).lock().await;
    consume(
        &state,
        &policies::COMDIRECT_SYNC,
        &ip,
        Error::RateLimited.detail(),
    )?;
    let attempt = runtime.take(member, request.attempt_id, state.clock.now())?;
    let Step::Selection {
        ref access,
        ref depots,
    } = attempt.step
    else {
        return Err(Error::ReauthRequired.into());
    };
    let result = import(
        &state,
        member,
        attempt.version,
        access,
        depots,
        &request.depot_ids,
    )
    .await;
    if !matches!(result, Err(AppError::Coded { ref code, .. }) if code == Error::ReauthRequired.code())
    {
        runtime.pending.lock().unwrap().insert(member, attempt);
    }
    result?;
    runtime.pending.lock().unwrap().remove(&member);
    Ok(Response(get_status(&state, member).await?))
}

async fn import(
    state: &AppState,
    member: i64,
    version: Option<i64>,
    access: &Access,
    depots: &[Depot],
    selected: &[String],
) -> AppResult<()> {
    let unique: BTreeSet<_> = selected.iter().collect();
    if selected.is_empty() || selected.len() > MAX_DEPOTS || unique.len() != selected.len() {
        return Err(Error::SelectionChanged.into());
    }
    let chosen = unique
        .into_iter()
        .map(|id| {
            depots
                .iter()
                .find(|depot| depot.depot_id == *id)
                .cloned()
                .ok_or(Error::SelectionChanged)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let runtime = &state.connectors.comdirect;
    let mut raw = Vec::new();
    for depot in chosen {
        if access.expires_at <= state.clock.now() {
            return Err(Error::ReauthRequired.into());
        }
        let positions = runtime.api().positions(access, &depot.depot_id).await?;
        raw.push((depot, positions));
    }
    let now = state.clock.now();
    let portfolios = portfolio::prepare(state, raw, now).await?;
    let secret = Zeroizing::new(format!("{}:{}", access.request_id, access.token.as_str()));
    let encrypted = state.crypto.encrypt(&secret)?;
    let mut tx = state.db.begin().await?;
    members::lock_or_throw(&mut tx, member).await?;
    store::save(
        &mut tx,
        member,
        version,
        &encrypted,
        access.expires_at,
        selected,
        now,
    )
    .await?;
    let mut conn = tx.as_handle();
    for portfolio in portfolios {
        let account = writer::PortfolioAccount {
            external_id: &format!("{COMDIRECT_ID_PREFIX}{}", portfolio.depot.depot_id),
            name: &format!("comdirect · {}", portfolio.depot.depot_display_id),
            account_type: AccountType::Brokerage,
            provider: COMDIRECT,
            color: "#0b6b4f",
            balance_eur: portfolio.value,
            invested_eur: portfolio.invested,
            cash_balance: Some(rust_decimal::Decimal::ZERO),
        };
        let Some(account_id) = update_account(state, &mut conn, member, &account, now).await?
        else {
            continue;
        };
        writer::replace_holdings(
            state,
            &mut conn,
            account_id,
            &portfolio.holdings,
            portfolio.value,
            portfolio.invested,
        )
        .await
        .map_err(AppError::from)?;
        let metadata = serde_json::to_string(&portfolio.metadata)
            .map_err(|_| AppError::Internal("Invalid comdirect position metadata".into()))?;
        db::query(
            "INSERT INTO comdirect_depot (account_id, position_metadata) VALUES ($1, $2) \
             ON CONFLICT (account_id) DO UPDATE SET position_metadata = EXCLUDED.position_metadata",
        )
        .bind(account_id)
        .bind(metadata)
        .execute(&mut conn)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn update_account(
    state: &AppState,
    conn: &mut DbHandle<'_>,
    member: i64,
    account: &writer::PortfolioAccount<'_>,
    now: DateTime<Utc>,
) -> AppResult<Option<i64>> {
    // Update only sync-owned fields. A concurrent rename, visibility change or deletion
    // must not be overwritten by a stale account read.
    let updated = db::query_scalar(
        "UPDATE account SET current_balance = $3, cash_balance = $4, last_synced_at = $5, \
         updated_at = $5, currency = 'EUR' WHERE member_id = $1 AND external_account_id = $2 \
         AND deleted_at IS NULL AND requisition_id IS NULL AND NOT is_manual RETURNING id",
    )
    .bind(member)
    .bind(account.external_id)
    .bind(account.balance_eur)
    .bind(account.cash_balance)
    .bind(now)
    .fetch_optional(&mut *conn)
    .await?;
    if updated.is_some() {
        return Ok(updated);
    }
    if accounts::exists_soft_deleted_by_external_id(&mut *conn, account.external_id, member).await?
    {
        return Ok(None);
    }
    Ok(Some(
        writer::create(state, conn, member, account, now)
            .await
            .map_err(AppError::from)?
            .id,
    ))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Status {
    pub(crate) status: &'static str,
    expires_at: Option<DateTime<Utc>>,
    pub(crate) last_synced_at: Option<DateTime<Utc>>,
    pub(crate) last_error: Option<String>,
}

async fn status(State(state): State<AppState>, auth: Auth) -> AppResult<Response<Status>> {
    Ok(Response(get_status(&state, auth.member_id).await?))
}

pub(crate) async fn get_status(state: &AppState, member: i64) -> sqlx::Result<Status> {
    let row = store::get(state, member).await?;
    let expires_at = row.as_ref().and_then(|row| row.expires_at);
    let last_error = row.as_ref().and_then(|row| row.last_error.clone());
    let status = match expires_at {
        Some(expires) if expires > state.clock.now() => "ACTIVE",
        Some(_) => "REAUTH_REQUIRED",
        None if last_error.as_deref() == Some(Error::ReauthRequired.code()) => "REAUTH_REQUIRED",
        None => "DISCONNECTED",
    };
    Ok(Status {
        status,
        expires_at,
        last_error,
        last_synced_at: row.and_then(|row| row.last_synced_at),
    })
}

async fn sync(
    State(state): State<AppState>,
    auth: Auth,
    ip: ClientIp,
) -> AppResult<Response<Status>> {
    consume(
        &state,
        &policies::COMDIRECT_SYNC,
        &ip,
        Error::RateLimited.detail(),
    )?;
    refresh(&state, auth.member_id).await?;
    Ok(Response(get_status(&state, auth.member_id).await?))
}

async fn refresh(state: &AppState, member: i64) -> AppResult<()> {
    let runtime = &state.connectors.comdirect;
    let _guard = runtime.member_lock(member).lock().await;
    let Some(row) = store::get(state, member).await? else {
        return Err(Error::ReauthRequired.into());
    };
    let outcome = async {
        let expires_at = row
            .expires_at
            .filter(|date| *date > state.clock.now())
            .ok_or(Error::ReauthRequired)?;
        let ciphertext = row
            .encrypted_access
            .as_deref()
            .ok_or(Error::ReauthRequired)?;
        let secret = Zeroizing::new(
            state
                .crypto
                .decrypt(ciphertext)
                .map_err(|_| Error::ReauthRequired)?,
        );
        let (request_id, token) = secret.split_once(':').ok_or(Error::ReauthRequired)?;
        let access = Access {
            token: Zeroizing::new(token.to_owned()),
            request_id: request_id.to_owned(),
            expires_at,
        };
        let depots = runtime.api().depots(&access).await?;
        import(
            state,
            member,
            Some(row.version),
            &access,
            &depots,
            &row.selected()?,
        )
        .await
    }
    .await;
    if let Err(AppError::Coded { code, .. }) = &outcome {
        let error = match code.as_str() {
            "SESSION_EXPIRED" => Error::ReauthRequired,
            "RATE_LIMITED" => Error::RateLimited,
            "UPSTREAM_UNAVAILABLE" => Error::Unavailable,
            "UPSTREAM_FORMAT_CHANGED" => Error::InvalidResponse,
            "PORTFOLIO_INCOMPLETE" => Error::Incomplete,
            _ => return outcome,
        };
        store::failure(state, member, &row, error).await?;
    }
    outcome
}

pub(crate) async fn clear_account_connection(
    conn: &mut DbHandle<'_>,
    member: i64,
) -> sqlx::Result<bool> {
    store::clear_for_account_deletion(conn, member).await
}

async fn disconnect(State(state): State<AppState>, auth: Auth) -> AppResult<StatusCode> {
    let member = auth.member_id;
    let runtime = &state.connectors.comdirect;
    let _guard = runtime.member_lock(member).lock().await;
    runtime.pending.lock().unwrap().remove(&member);
    store::disconnect(&state, member).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn user_sync_reporting(state: &AppState, member: i64) -> SourceSyncResult {
    let result = |status, message: &str| SourceSyncResult {
        source: SOURCE.to_owned(),
        status,
        message: message.to_owned(),
    };
    match get_status(state, member).await.as_ref().map(|s| s.status) {
        Ok("DISCONNECTED") => {
            return result(SyncStatus::SkippedNotConnected, "No comdirect session");
        }
        Ok("REAUTH_REQUIRED") => {
            return result(SyncStatus::NeedsReauth, Error::ReauthRequired.detail());
        }
        Ok(_) => (),
        Err(_) => return result(SyncStatus::Failed, "Could not read comdirect status"),
    }
    match refresh(state, member).await {
        Ok(()) => result(SyncStatus::Synced, ""),
        Err(AppError::Coded { code, .. }) if code == Error::ReauthRequired.code() => {
            result(SyncStatus::NeedsReauth, Error::ReauthRequired.detail())
        }
        Err(_) => result(SyncStatus::Failed, "comdirect sync failed"),
    }
}
