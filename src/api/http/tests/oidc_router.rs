// Copyright 2026 OpenObserve Inc.
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.

//! Own test binary: it turns OIDC on through the environment and points the meta store at a
//! private sqlite directory, then drives the production `auth_middleware` under the `/api` nest.

#![cfg(not(feature = "enterprise"))]

use axum::{
    Router,
    body::Body,
    extract::MatchedPath,
    http::{Method, Request, StatusCode, header},
    middleware,
    routing::post,
};
use config::meta::{
    organization::OrganizationType,
    user::{UserRole, UserType},
};
use infra::table::{
    entity::oidc_records::Model as OidcRecord, oidc_records, org_users, organizations, users,
    users::UserRecord,
};
use openobserve_api_common::auth::oidc::{self, Session};
use openobserve_api_http::handler::http::router::auth_middleware;
use tower::ServiceExt;

const ORG: &str = "default";
const EMAIL: &str = "analyst@sso.io";
const USER_ID: &str = "sso-analyst";
const ISSUER: &str = "http://127.0.0.1:5080/oidc";
const PUBLIC_URL: &str = "http://127.0.0.1:5080";
const CLIENT_ID: &str = "client";

fn set_env(key: &str, value: &str) {
    // SAFETY: this binary runs one test, which sets every variable before anything reads them.
    unsafe { std::env::set_var(key, value) };
}

fn configure() {
    let dir = std::env::temp_dir().join(format!("o2-oidc-router-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("db")).unwrap();
    let settings = dir.join("oidc.json");
    std::fs::write(
        &settings,
        serde_json::json!({
            "issuer": ISSUER,
            "client_id": CLIENT_ID,
            "client_secret_file": dir.join("client-secret"),
            "public_url": PUBLIC_URL,
            "allow_insecure_loopback": true,
            "idle_seconds": 60,
            "absolute_seconds": 300,
            "bindings": [{
                "issuer": ISSUER,
                "subject": "analyst",
                "email": EMAIL,
                "user_id": USER_ID,
                "allow_oss_admin": true,
                "organizations": [ORG],
            }],
        })
        .to_string(),
    )
    .unwrap();
    // An explicit config file stops config loading from finding a developer `.env` up the tree.
    let env_file = dir.join("empty.env");
    std::fs::write(&env_file, "").unwrap();
    config::config_path_manager::set_config_file_path(env_file).unwrap();
    set_env("ZO_LOCAL_MODE", "true");
    set_env("ZO_META_STORE", "sqlite");
    set_env("ZO_DATA_DIR", &format!("{}/", dir.display()));
    set_env("ZO_DATA_DB_DIR", &format!("{}/", dir.join("db").display()));
    set_env("ZO_BASE_URI", "");
    set_env("ZO_OIDC_ENABLED", "true");
    set_env("ZO_OIDC_CONFIG_FILE", settings.to_str().unwrap());
}

async fn seed() -> (String, String) {
    infra::db::create_table().await.unwrap();
    infra::db_init().await.unwrap();
    infra::table::migrate().await.unwrap();
    organizations::add(ORG, "SSO router test", OrganizationType::Default)
        .await
        .unwrap();
    users::add_new(
        UserRecord {
            email: EMAIL.into(),
            first_name: "S".into(),
            last_name: "A".into(),
            password: String::new(),
            salt: String::new(),
            is_root: false,
            password_ext: None,
            user_type: UserType::Internal,
            created_at: 0,
            updated_at: 0,
            must_reset_password: false,
            password_reset_reason: None,
            flagged_at: None,
            password_updated_at: None,
        },
        Some(USER_ID.into()),
    )
    .await
    .unwrap();
    org_users::add(ORG, EMAIL, UserRole::Admin, "sso-analyst-token", None)
        .await
        .unwrap();

    let session = Session {
        client_id: CLIENT_ID.into(),
        issuer: ISSUER.into(),
        subject: "analyst".into(),
        email: EMAIL.into(),
        user_id: None,
        csrf: oidc::random(),
    };
    let handle = oidc::random();
    let now = oidc::now();
    oidc_records::insert(OidcRecord {
        handle: oidc::digest(&handle),
        kind: "session".into(),
        browser: String::new(),
        payload: serde_json::to_string(&session).unwrap(),
        expires_at: now + 300,
        touched_at: now,
        consumed: false,
    })
    .await
    .unwrap();
    (handle, session.csrf)
}

fn app() -> Router {
    let routes = Router::new()
        .route("/{org_id}/v1/logs", post(|| async { "accepted" }))
        .route(
            "/{org_id}/notes",
            post(|matched: MatchedPath| async move {
                assert_eq!(matched.as_str(), "/api/{org_id}/notes");
                "accepted"
            }),
        )
        .layer(middleware::from_fn(auth_middleware));
    Router::new().nest("/api", routes)
}

async fn answer(handle: &str, csrf: &str, path: &str) -> StatusCode {
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::COOKIE, format!("{}={handle}", oidc::SESSION_COOKIE))
        .header(header::ORIGIN, PUBLIC_URL)
        .header("x-o2-csrf", csrf)
        .body(Body::empty())
        .unwrap();
    app().oneshot(request).await.unwrap().status()
}

#[tokio::test]
async fn a_browser_sso_session_cannot_ingest_through_the_nested_api_router() {
    configure();
    let (handle, csrf) = seed().await;

    let control = answer(&handle, &csrf, "/api/default/notes").await;
    let logs = answer(&handle, &csrf, "/api/default/v1/logs").await;

    assert_eq!(
        control,
        StatusCode::OK,
        "the session, its CSRF proof and its membership are accepted"
    );
    assert_eq!(logs, StatusCode::UNAUTHORIZED, "ingestion is refused");
}
