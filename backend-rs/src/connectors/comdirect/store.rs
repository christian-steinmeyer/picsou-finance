use chrono::{DateTime, Utc};

use super::client::Error;
use crate::AppState;
use crate::db::{self, DbFromRow, DbHandle, DbTx};
use crate::error::{AppError, AppResult};

#[derive(DbFromRow)]
pub(super) struct Connection {
    pub version: i64,
    pub encrypted_access: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub selected_depots: String,
    pub last_synced_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

impl Connection {
    pub fn selected(&self) -> AppResult<Vec<String>> {
        serde_json::from_str(&self.selected_depots)
            .map_err(|_| AppError::Internal("Invalid comdirect depot selection".into()))
    }
}

pub(super) async fn get(state: &AppState, member: i64) -> sqlx::Result<Option<Connection>> {
    db::query_as(
        "SELECT version, encrypted_access, expires_at, selected_depots, last_synced_at, last_error \
         FROM comdirect_connection WHERE member_id = $1",
    )
    .bind(member)
    .fetch_optional(&state.db)
    .await
}

pub(super) async fn save(
    tx: &mut DbTx<'_>,
    member: i64,
    version: Option<i64>,
    encrypted_access: &str,
    expires_at: DateTime<Utc>,
    selected: &[String],
    now: DateTime<Utc>,
) -> AppResult<()> {
    let selected = serde_json::to_string(selected)
        .map_err(|_| AppError::Internal("Invalid comdirect depot selection".into()))?;
    let result = if let Some(version) = version {
        db::query(
            "UPDATE comdirect_connection SET version = version + 1, encrypted_access = $2, \
             expires_at = $3, selected_depots = $4, last_synced_at = $5, last_error = NULL \
             WHERE member_id = $1 AND version = $6",
        )
        .bind(member)
        .bind(encrypted_access)
        .bind(expires_at)
        .bind(selected)
        .bind(now)
        .bind(version)
        .execute(tx)
        .await?
    } else {
        db::query(
            "INSERT INTO comdirect_connection \
             (member_id, encrypted_access, expires_at, selected_depots, last_synced_at) \
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (member_id) DO NOTHING",
        )
        .bind(member)
        .bind(encrypted_access)
        .bind(expires_at)
        .bind(selected)
        .bind(now)
        .execute(tx)
        .await?
    };
    if result.rows_affected() != 1 {
        return Err(Error::SelectionChanged.into());
    }
    Ok(())
}

pub(super) async fn failure(
    state: &AppState,
    member: i64,
    connection: &Connection,
    error: Error,
) -> sqlx::Result<()> {
    let clear = error == Error::ReauthRequired;
    db::query(
        "UPDATE comdirect_connection SET last_error = $3, \
         encrypted_access = CASE WHEN $4 THEN NULL ELSE encrypted_access END, \
         expires_at = CASE WHEN $4 THEN NULL ELSE expires_at END, version = version + 1 \
         WHERE member_id = $1 AND version = $2",
    )
    .bind(member)
    .bind(connection.version)
    .bind(error.code())
    .bind(clear)
    .execute(&state.db)
    .await?;
    Ok(())
}

pub(super) async fn disconnect(state: &AppState, member: i64) -> sqlx::Result<()> {
    // A row even before first import invalidates a concurrent first selection.
    db::query(
        "INSERT INTO comdirect_connection (member_id) VALUES ($1) \
         ON CONFLICT (member_id) DO UPDATE SET version = comdirect_connection.version + 1, \
         encrypted_access = NULL, expires_at = NULL, last_error = NULL",
    )
    .bind(member)
    .execute(&state.db)
    .await?;
    Ok(())
}

pub(super) async fn clear_for_account_deletion(
    conn: &mut DbHandle<'_>,
    member: i64,
) -> sqlx::Result<bool> {
    let result = db::query(
        "UPDATE comdirect_connection SET version = version + 1, encrypted_access = NULL, \
         expires_at = NULL, last_error = NULL, selected_depots = '[]' WHERE member_id = $1",
    )
    .bind(member)
    .execute(conn)
    .await?;
    Ok(result.rows_affected() > 0)
}
