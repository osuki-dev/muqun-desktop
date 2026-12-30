//! `GET /api/fleet/self`: this machine's manifest, for a paired device or
//! another of the owner's gateways.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};

use super::manifest::Manifest;
use crate::platform::http::require_device_or_peer;
use crate::{ApiResult, AppState};
use serde_json::{json, Value};

pub(crate) fn mount(router: Router<AppState>) -> Router<AppState> {
    super::simfarm::mount(router)
        .route("/api/fleet/self", get(fleet_self))
        .route("/api/fleet/ping", get(fleet_ping))
}

async fn fleet_self(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Manifest>> {
    // Read-only, and what another computer's `fleet.describe` shows of this one.
    require_device_or_peer(&state, &headers)?;
    Ok(Json(state.fleet.manifest(&state).await))
}

/// Zero-SQLite, zero-subprocess authenticated heartbeat for linked gateways so
/// health checks continue answering promptly even while the host is saturated
/// by heavy compilations or terminal scrollback writes.
async fn fleet_ping(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    require_device_or_peer(&state, &headers)?;
    Ok(Json(json!({
        "ok": true,
        "serverId": state.config.server_id,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bearer_headers;
    use crate::test_support::{output_state, FakeHerdr};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::Value;
    use tower::ServiceExt as _;

    async fn get_path(state: &AppState, uri: &str, bearer: Option<&str>) -> (StatusCode, Value) {
        let mut request = Request::builder().uri(uri);
        if let Some(token) = bearer {
            for (name, value) in bearer_headers(token) {
                request = request.header(name.unwrap(), value);
            }
        }
        let response = mount(Router::new())
            .with_state(state.clone())
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn a_device_reads_the_manifest_and_ping_while_a_stranger_gets_401() {
        let herdr = FakeHerdr::start(vec!["x"]);
        let state = output_state(&herdr);
        let (status, body) = get_path(&state, "/api/fleet/self", Some("token")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["machineId"], state.config.server_id.as_str());
        assert_eq!(body["terminal"][0]["connected"], true);
        assert_eq!(body["os"], std::env::consts::OS);
        assert_eq!(body["tasks"]["active"], 0);

        let (status, ping) = get_path(&state, "/api/fleet/ping", Some("token")).await;
        assert_eq!(status, StatusCode::OK, "{ping}");
        assert_eq!(ping["ok"], true);
        assert_eq!(ping["serverId"], state.config.server_id.as_str());

        let (status, _) = get_path(&state, "/api/fleet/self", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = get_path(&state, "/api/fleet/ping", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}
