//! comdirect's official API over synthetic HTTP fixtures.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use picsou::db;
use picsou::testing::{Client, Response, TestApp};
use reqwest::StatusCode;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use wiremock::matchers::{body_string_contains, header, header_exists, method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::support::{admin, d};

const SESSION: &str = "/api/session/clients/user/v1/sessions";
const DEPOTS: &str = "/api/brokerage/clients/user/v3/depots";
const ACCESS: &str = "synthetic-brokerage-token";
const BOOTSTRAP: &str = "synthetic-two-factor-token";

struct Fixture {
    server: MockServer,
    app: TestApp,
    client: Client,
    member: i64,
}

impl Fixture {
    async fn start() -> Self {
        let server = MockServer::start().await;
        let app = TestApp::builder()
            .comdirect_mock(server.uri())
            .env("YAHOO_FINANCE_BASE_URL", server.uri())
            .with_admin()
            .spawn()
            .await;
        let (client, member) = admin(&app).await;
        Self {
            server,
            app,
            client,
            member,
        }
    }

    async fn start_auth(&self, challenge: Value) {
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_string_contains("grant_type=password"))
            .and(body_string_contains("client_id=synthetic-client"))
            .and(body_string_contains("client_secret=synthetic-secret"))
            .and(body_string_contains("username=00000000"))
            .and(body_string_contains("password=000000"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"access_token": BOOTSTRAP, "expires_in": "599"})),
            )
            .mount(&self.server)
            .await;
        Mock::given(method("GET"))
            .and(path(SESSION))
            .and(header(
                "authorization",
                format!("Bearer {BOOTSTRAP}").as_str(),
            ))
            .and(header_exists("x-http-request-info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "identifier":"synthetic-session", "sessionTanActive":false, "activated2FA":false
            }])))
            .mount(&self.server)
            .await;
        let validate = format!("{SESSION}/synthetic-session/validate");
        Mock::given(method("POST"))
            .and(path(validate.as_str()))
            .and(body_string_contains("\"activated2FA\":true"))
            .respond_with(
                ResponseTemplate::new(201)
                    .insert_header("x-once-authentication-info", challenge.to_string().as_str()),
            )
            .mount(&self.server)
            .await;
    }

    async fn finish_auth(&self, code: Option<&str>, status: u16) {
        let active = format!("{SESSION}/synthetic-session");
        let patch = Mock::given(method("PATCH"))
            .and(path(active.as_str()))
            .and(header(
                "x-once-authentication-info",
                r#"{"id":"synthetic-challenge"}"#,
            ));
        let patch = if let Some(code) = code {
            patch.and(header("x-once-authentication", code))
        } else {
            patch.and(|request: &Request| !request.headers.contains_key("x-once-authentication"))
        };
        patch
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "identifier":"synthetic-session", "sessionTanActive":true, "activated2FA":true
            })))
            .mount(&self.server)
            .await;
        Mock::given(method("POST")).and(path("/oauth/token"))
            .and(body_string_contains("grant_type=cd_secondary"))
            .and(body_string_contains(format!("token={BOOTSTRAP}").as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"access_token": ACCESS, "refresh_token": "must-not-be-persisted", "expires_in": 599}),
            ))
            .mount(&self.server).await;
    }

    async fn depots(&self) {
        Mock::given(method("GET")).and(path(DEPOTS))
            .and(header("authorization", format!("Bearer {ACCESS}").as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(page(vec![
                json!({"depotId":"depot-a", "depotDisplayId":"0000001", "defaultSettlementAccountId":"synthetic-settlement"}),
                json!({"depotId":"depot-b", "depotDisplayId":"0000002", "settlementAccountIds":["synthetic-settlement"]}),
            ]))).mount(&self.server).await;
    }

    async fn positions(
        &self,
        depot: &str,
        first: ResponseTemplate,
    ) -> Arc<Mutex<ResponseTemplate>> {
        let response = Arc::new(Mutex::new(first));
        let upstream = Arc::clone(&response);
        let path_value = format!("/api/brokerage/v3/depots/{depot}/positions");
        Mock::given(method("GET"))
            .and(path(path_value.as_str()))
            .and(query_param("with-attr", "instrument"))
            .respond_with(move |_: &Request| upstream.lock().unwrap().clone())
            .mount(&self.server)
            .await;
        response
    }

    async fn authorize(&self) -> Value {
        let response = initiate(&self.client).await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.text());
        let challenge = response.json();
        assert_eq!(challenge["method"], "P_TAN_PUSH");
        assert!(!response.text().contains("synthetic-session"));
        assert!(!response.text().contains("synthetic-challenge"));
        let response = complete(&self.client, &challenge, None).await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.text());
        assert!(!response.text().contains(ACCESS));
        response.json()
    }

    async fn account_values(&self) -> Vec<(i64, String, Decimal, Option<Decimal>)> {
        db::query_as(
            "SELECT id, external_account_id, current_balance, cash_balance FROM account \
            WHERE member_id = $1 AND deleted_at IS NULL ORDER BY external_account_id",
        )
        .bind(self.member)
        .fetch_all(&self.app.state.db)
        .await
        .unwrap()
    }
}

fn page(positions: Vec<Value>) -> Value {
    json!({ "paging": { "index":0, "matches":positions.len() }, "values":positions })
}

fn success(positions: Vec<Value>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(page(positions))
}

fn holding(depot: &str, id: &str, quantity: &str, value: &str) -> Value {
    json!({
        "depotId": depot, "positionId": id, "wkn": "000AAA",
        "quantity": {"value":quantity,"unit":"XXX"},
        "instrument": {"isin":"ZZ0000000001","instrumentId":"synthetic-instrument","name":"Synthetic Equity"},
        "currentValue": {"value":value,"unit":"EUR"},
        "currentPrice": {"price":{"value":"12.5","unit":"EUR"},"priceDateTime":"2026-01-15T10:00:00+01"},
    })
}

async fn initiate(client: &Client) -> Response {
    client
        .post("/api/comdirect/auth/initiate")
        .json(&json!({
            "clientId":"synthetic-client", "clientSecret":"synthetic-secret",
            "accessNumber":"00000000", "pin":"000000"
        }))
        .send()
        .await
}

async fn complete(client: &Client, challenge: &Value, code: Option<&str>) -> Response {
    client
        .post("/api/comdirect/auth/complete")
        .json(&json!({
            "attemptId":challenge["attemptId"], "code":code,
        }))
        .send()
        .await
}

async fn select(client: &Client, discovery: &Value, ids: &[&str]) -> Response {
    client
        .post("/api/comdirect/depots")
        .json(&json!({
            "attemptId":discovery["attemptId"], "depotIds":ids
        }))
        .send()
        .await
}

#[tokio::test]
async fn comdirect_import_refresh_and_reconnect_preserve_depot_identity_and_settlement_cash() {
    let f = Fixture::start().await;
    f.start_auth(json!({"id":"synthetic-challenge", "typ":"P_TAN_PUSH"}))
        .await;
    f.finish_auth(None, 200).await;
    f.depots().await;
    let first = f
        .positions(
            "depot-a",
            success(vec![
                holding("depot-a", "position-a", "1.25", "15.625"),
                holding("depot-a", "position-b", "0.75", "9.375"),
                holding("depot-a", "closed", "0", "0"),
            ]),
        )
        .await;
    f.positions("depot-b", success(vec![])).await;
    // Enable Banking has its own UID for the settlement account. Use the same provider label to
    // verify comdirect's brokerage-specific classification and writes follow external provenance.
    db::query("INSERT INTO account (member_id, name, type, provider, currency, current_balance, \
        is_manual, external_account_id, created_at, updated_at) VALUES \
        ($1, 'Settlement', 'CHECKING', 'comdirect', 'EUR', 100, FALSE, 'synthetic-settlement', $2, $2)")
        .bind(f.member).bind(picsou::testing::epoch()).execute(&f.app.state.db).await.unwrap();

    let discovery = f.authorize().await;
    assert_eq!(discovery["depots"].as_array().unwrap().len(), 2);
    let response = select(&f.client, &discovery, &["depot-a", "depot-b"]).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(response.json()["status"], "ACTIVE");
    assert!(!response.text().contains(ACCESS));
    let accounts = f.account_values().await;
    assert_eq!(accounts.len(), 3);
    assert_eq!(
        (&*accounts[0].1, accounts[0].2, accounts[0].3),
        ("comdirect_depot-a", d("25"), Some(d("0")))
    );
    assert_eq!(
        (&*accounts[1].1, accounts[1].2),
        ("comdirect_depot-b", d("0"))
    );
    assert_eq!(
        (&*accounts[2].1, accounts[2].2),
        ("synthetic-settlement", d("100"))
    );
    let stored_holding: (String, Decimal, Decimal) = db::query_as(
        "SELECT isin, quantity, provider_value_eur FROM account_holding WHERE account_id = $1",
    )
    .bind(accounts[0].0)
    .fetch_one(&f.app.state.db)
    .await
    .unwrap();
    assert_eq!(stored_holding, ("ZZ0000000001".into(), d("2"), d("25")));
    let metadata: String =
        db::query_scalar("SELECT position_metadata FROM comdirect_depot WHERE account_id = $1")
            .bind(accounts[0].0)
            .fetch_one(&f.app.state.db)
            .await
            .unwrap();
    assert!(
        metadata.contains("000AAA")
            && metadata.contains("position-b")
            && metadata.contains("synthetic-instrument")
    );

    let encrypted: String = db::query_scalar("SELECT encrypted_access FROM comdirect_connection")
        .fetch_one(&f.app.state.db)
        .await
        .unwrap();
    assert!(!encrypted.contains(ACCESS));
    assert!(
        f.app
            .state
            .crypto
            .decrypt(&encrypted)
            .unwrap()
            .ends_with(ACCESS)
    );

    let dashboard = f.client.get("/api/dashboard").send().await.json();
    assert_eq!(
        dashboard["totalNetWorth"].as_f64(),
        Some(125.0),
        "{dashboard}"
    );
    assert_eq!(
        f.client.post("/api/comdirect/sync").send().await.status,
        StatusCode::OK
    );
    let count: i64 = db::query_scalar("SELECT COUNT(*) FROM account_holding")
        .fetch_one(&f.app.state.db)
        .await
        .unwrap();
    assert_eq!(count, 1);

    *first.lock().unwrap() = success(vec![holding("depot-a", "position-a", "0.5", "6.25")]);
    let response = f.client.post("/api/comdirect/sync").send().await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(f.account_values().await[0].2, d("6.25"));

    *first.lock().unwrap() = success(vec![]);
    let response = f.client.post("/api/comdirect/sync").send().await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let count: i64 = db::query_scalar("SELECT COUNT(*) FROM account_holding")
        .fetch_one(&f.app.state.db)
        .await
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(f.account_values().await[0].2, Decimal::ZERO);
    let snapshots: Vec<Decimal> =
        db::query_scalar("SELECT balance FROM balance_snapshot WHERE account_id = $1")
            .bind(accounts[0].0)
            .fetch_all(&f.app.state.db)
            .await
            .unwrap();
    assert_eq!(snapshots, vec![Decimal::ZERO]);

    assert_eq!(
        f.client
            .delete("/api/comdirect/session")
            .send()
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        f.client.get("/api/comdirect/status").send().await.json()["status"],
        "DISCONNECTED"
    );
    let discovery = f.authorize().await;
    assert_eq!(discovery["selectedDepots"], json!(["depot-a", "depot-b"]));
    assert_eq!(
        select(&f.client, &discovery, &["depot-a", "depot-b"])
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(f.account_values().await[0].0, accounts[0].0);
    let delete = |id| format!("/api/accounts/{id}");
    assert_eq!(
        f.client.delete(&delete(accounts[0].0)).send().await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        f.client.get("/api/comdirect/status").send().await.json()["status"],
        "ACTIVE"
    );
    assert_eq!(
        f.client.delete(&delete(accounts[1].0)).send().await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        f.client.get("/api/comdirect/status").send().await.json()["status"],
        "DISCONNECTED"
    );
    assert_eq!(f.account_values().await, vec![accounts[2].clone()]);
}

#[tokio::test]
async fn comdirect_rejects_partial_or_failed_portfolio_reads_and_expires_authorization() {
    let f = Fixture::start().await;
    f.start_auth(json!({"id":"synthetic-challenge", "typ":"P_TAN_PUSH"}))
        .await;
    f.finish_auth(None, 200).await;
    f.depots().await;
    let first = f
        .positions(
            "depot-a",
            success(vec![holding("depot-a", "a", "1", "12.5")]),
        )
        .await;
    let second = f.positions("depot-b", success(vec![])).await;
    let discovery = f.authorize().await;
    assert_eq!(
        select(&f.client, &discovery, &["depot-a", "depot-b"])
            .await
            .status,
        StatusCode::OK
    );
    let previous = f.account_values().await;
    *first.lock().unwrap() = success(vec![]);
    for (reply, code) in [
        (ResponseTemplate::new(502), "UPSTREAM_UNAVAILABLE"),
        (ResponseTemplate::new(429), "RATE_LIMITED"),
        (
            ResponseTemplate::new(200).set_body_json(json!({})),
            "UPSTREAM_FORMAT_CHANGED",
        ),
        (
            ResponseTemplate::new(200)
                .set_body_json(json!({"paging":{"index":0,"matches":10},"values":[]})),
            "PORTFOLIO_INCOMPLETE",
        ),
        (ResponseTemplate::new(401), "SESSION_EXPIRED"),
    ] {
        *second.lock().unwrap() = reply;
        let response = f.client.post("/api/comdirect/sync").send().await;
        assert_eq!(response.json()["code"], code, "{}", response.text());
        assert_eq!(f.account_values().await, previous);
        assert_eq!(
            f.client.get("/api/comdirect/status").send().await.json()["lastError"],
            code
        );
    }
    assert_eq!(
        f.client.get("/api/comdirect/status").send().await.json()["status"],
        "REAUTH_REQUIRED"
    );
    let secret: Option<String> =
        db::query_scalar("SELECT encrypted_access FROM comdirect_connection")
            .fetch_one(&f.app.state.db)
            .await
            .unwrap();
    assert_eq!(secret, None);
}

#[tokio::test]
async fn comdirect_imports_fx_and_unknown_instruments_and_uses_verified_aggregate_if_unpriced() {
    let f = Fixture::start().await;
    f.start_auth(json!({"id":"synthetic-challenge", "typ":"M_TAN", "challenge":"synthetic"}))
        .await;
    f.finish_auth(Some("000000"), 200).await;
    f.depots().await;
    Mock::given(method("GET"))
        .and(path("/v8/finance/chart/USDEUR=X"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "chart":{"result":[{"meta":{"currency":"EUR","regularMarketPrice":0.8},
            "timestamp":[1768471200],"indicators":{"quote":[{"close":[0.8]}]}}],"error":null}
        })))
        .mount(&f.server)
        .await;
    let mut usd = holding("depot-a", "dollar", "0.125", "50");
    usd["currentValue"]["unit"] = json!("USD");
    usd["currentPrice"]["price"]["unit"] = json!("USD");
    usd["instrument"]["isin"] = Value::Null;
    let nominal = json!({
        "depotId":"depot-a","positionId":"bond","wkn":"000BBB",
        "instrument":{"isin":"ZZ0000000002"}, "quantity":{"value":"1000","unit":"XXC"},
        "currentPrice":{"price":{"value":"99","unit":"XXC"}},
        "currentValue":{"value":"990","unit":"EUR"}
    });
    let missing = json!({
        "depotId":"depot-a","positionId":"unpriced","wkn":"000CCC","quantity":{"value":"1","unit":"XXX"}
    });
    let mut body = page(vec![usd, nominal, missing]);
    body["aggregated"] = json!({"currentValue":{"value":"1030.55","unit":"EUR"}});
    f.positions("depot-a", ResponseTemplate::new(200).set_body_json(body))
        .await;
    let challenge = initiate(&f.client).await.json();
    assert_eq!(challenge["method"], "M_TAN");
    let discovery = complete(&f.client, &challenge, Some("000000")).await.json();
    let result = select(&f.client, &discovery, &["depot-a"]).await;
    assert_eq!(result.status, StatusCode::OK, "{}", result.text());
    let rows: Vec<(String, Option<String>, Decimal, Option<Decimal>)> = db::query_as(
        "SELECT ticker, isin, quantity, provider_value_eur FROM account_holding ORDER BY ticker",
    )
    .fetch_all(&f.app.state.db)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            ("COMDIRECT-000AAA".into(), None, d("0.125"), Some(d("40"))),
            ("COMDIRECT-000CCC".into(), None, d("1"), None),
            (
                "COMDIRECT-ZZ0000000002".into(),
                Some("ZZ0000000002".into()),
                d("1000"),
                Some(d("990"))
            ),
        ]
    );
    assert_eq!(f.account_values().await[0].2, d("1030.55"));
    let depot_id = f.account_values().await[0].0;
    let intraday = f
        .client
        .get(&format!(
            "/api/history/net-worth/intraday?accountIds={depot_id}"
        ))
        .send()
        .await
        .json();
    let points = intraday.as_array().unwrap();
    assert!(!points.is_empty());
    assert!(
        points.iter().all(|p| p["total"].as_f64() == Some(1030.55)),
        "{intraday}"
    );
    f.app.clock.advance(Duration::from_secs(600));
    assert_eq!(
        f.client.get("/api/comdirect/status").send().await.json()["status"],
        "REAUTH_REQUIRED"
    );
    assert_eq!(
        f.client.post("/api/comdirect/sync").send().await.json()["code"],
        "SESSION_EXPIRED"
    );
}

#[tokio::test]
async fn comdirect_tan_is_member_scoped_and_single_use() {
    let f = Fixture::start().await;
    f.start_auth(json!({"id":"synthetic-challenge", "typ":"P_TAN", "challenge":"iVBORw0KGgo="}))
        .await;
    f.finish_auth(Some("000000"), 422).await;
    let challenge = initiate(&f.client).await.json();
    assert_eq!(challenge["photoPng"], "iVBORw0KGgo=");
    let password = "test-password-123";
    f.app.create_member("other", password).await;
    let other = f.app.login("other", password).await;
    assert_eq!(
        complete(&other, &challenge, Some("000000")).await.json()["code"],
        "SESSION_EXPIRED"
    );
    assert_eq!(
        complete(&f.client, &challenge, Some("000000")).await.json()["code"],
        "TAN_REJECTED"
    );
    assert_eq!(
        complete(&f.client, &challenge, Some("000000")).await.json()["code"],
        "SESSION_EXPIRED"
    );
    let requests = f.server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.method.as_str() == "PATCH")
            .count(),
        1
    );
}

#[tokio::test]
async fn comdirect_invalid_credentials_are_sanitized_and_authentication_is_rate_limited() {
    let f = Fixture::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error":"invalid_grant", "error_description":"synthetic-secret",
        })))
        .expect(2)
        .mount(&f.server)
        .await;
    for _ in 0..2 {
        let response = initiate(&f.client).await;
        assert_eq!(response.json()["code"], "INVALID_CREDENTIALS");
        assert!(!response.text().contains("synthetic-secret"));
    }
    assert_eq!(
        initiate(&f.client).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
}
