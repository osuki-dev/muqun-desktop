//! Read-only projection of DeepSeek's public `/user/balance` API
//! (`https://api.deepseek.com/user/balance`).

use std::time::Duration;

use reqwest::{Client, StatusCode};
use serde_json::Value;

use super::auth;
use super::client::read_capped;
use crate::agents::domain::account_limits::{AccountLimit, AccountLimits, Credits};

const MAX_BALANCE_BODY_BYTES: usize = 64 * 1024;
const MAX_BUCKETS: usize = 8;

fn is_valid_decimal(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 256 {
        return false;
    }
    let unsigned = raw.strip_prefix('-').unwrap_or(raw);
    let mut dot = false;
    let mut digits = 0;
    for byte in unsigned.bytes() {
        if byte.is_ascii_digit() {
            digits += 1;
        } else if byte == b'.' && !dot {
            dot = true;
        } else {
            return false;
        }
    }
    digits > 0
}

fn positive_decimal(raw: &str) -> bool {
    !raw.starts_with('-') && raw.bytes().any(|b| matches!(b, b'1'..=b'9'))
}

fn valid_currency(v: &Value) -> Option<String> {
    let raw = v.as_str()?.trim();
    if raw.is_empty() || raw.len() > 16 || !raw.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(raw.to_ascii_uppercase())
}

pub(crate) fn map_balance_response(value: &Value) -> AccountLimits {
    let is_available = value.get("is_available").and_then(Value::as_bool);
    let Some(infos) = value.get("balance_infos").and_then(Value::as_array) else {
        return AccountLimits::unavailable("temporarily_unavailable");
    };

    let parsed: Vec<(Option<String>, String)> = infos
        .iter()
        .take(MAX_BUCKETS)
        .filter_map(|info| {
            let total = info
                .get("total_balance")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| is_valid_decimal(s))?
                .to_owned();
            let currency = info.get("currency").and_then(valid_currency);
            Some((currency, total))
        })
        .collect();

    if parsed.is_empty() {
        return AccountLimits::unavailable("temporarily_unavailable");
    }

    let multiple = parsed.len() > 1;
    let limits = parsed
        .into_iter()
        .map(|(currency, total_balance)| {
            let id = currency
                .as_ref()
                .map(|c| format!("deepseek-{}", c.to_ascii_lowercase()))
                .unwrap_or_else(|| "deepseek-balance".into());
            let name = if multiple { currency.clone() } else { None };
            let has_credits = is_available.or_else(|| Some(positive_decimal(&total_balance)));
            AccountLimit {
                id,
                name,
                provider_ids: Vec::new(),
                plan_type: None,
                model_id: None,
                credits: Some(Credits {
                    has_credits,
                    unlimited: Some(false),
                    balance: Some(total_balance),
                    currency,
                }),
                individual_limit: None,
                spend_control_reached: None,
                limit_reached_reason: (is_available == Some(false))
                    .then(|| "insufficient_balance".into()),
                windows: Vec::new(),
            }
        })
        .collect();

    AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: crate::tasks::domain::now_ms(),
        ordinary_usage_allowed: is_available,
        reset_credits: None,
        limits,
    }
}

pub(crate) async fn fetch_balance(http: &Client, url: &str, api_key: &str) -> AccountLimits {
    let resp = match http
        .get(url)
        .bearer_auth(api_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(_) => return AccountLimits::unavailable("temporarily_unavailable"),
    };
    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED {
        return AccountLimits::unavailable("not_authenticated");
    }
    if !status.is_success() {
        return AccountLimits::unavailable("temporarily_unavailable");
    }
    let Ok(bytes) = read_capped(resp, MAX_BALANCE_BODY_BYTES).await else {
        return AccountLimits::unavailable("temporarily_unavailable");
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return AccountLimits::unavailable("temporarily_unavailable");
    };
    map_balance_response(&value)
}

pub(crate) async fn read_account_limits(override_endpoint: Option<(&str, &str)>) -> AccountLimits {
    read_account_limits_with_overrides(override_endpoint, None).await
}

pub(crate) async fn read_account_limits_with_overrides(
    override_endpoint: Option<(&str, &str)>,
    nexus_ov: Option<&crate::agents::adapters::nexus_limits::TestOverrides>,
) -> AccountLimits {
    let nexus_active = crate::agents::adapters::nexus_limits::is_harness_active(
        crate::agents::adapters::nexus_limits::Harness::DeepSeek,
        nexus_ov,
    );
    let owned_url;
    let owned_key;
    let endpoint = match override_endpoint {
        Some((url, key)) => Some((url, key)),
        None => match (auth::official_balance_url(), auth::load_deepseek_api_key()) {
            (Some(u), Some(k)) => {
                owned_url = u;
                owned_key = k;
                Some((owned_url.as_str(), owned_key.as_str()))
            }
            _ => None,
        },
    };
    if endpoint.is_none() && !nexus_active {
        return AccountLimits::unavailable("temporarily_unavailable");
    }

    let http = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .ok();
    let deepseek_fut = async {
        let (url, key) = endpoint?;
        let Some(http) = http.as_ref() else {
            return Some(AccountLimits::unavailable("temporarily_unavailable"));
        };
        Some(fetch_balance(http, url, key).await)
    };
    let nexus_fut = async {
        if nexus_active {
            crate::agents::adapters::nexus_limits::read_account_limits(
                crate::agents::adapters::nexus_limits::Harness::DeepSeek,
                nexus_ov,
            )
            .await
        } else {
            None
        }
    };
    let (deepseek, nexus) = tokio::join!(deepseek_fut, nexus_fut);
    combine_limits(deepseek, nexus)
}

fn combine_limits(deepseek: Option<AccountLimits>, nexus: Option<AccountLimits>) -> AccountLimits {
    let deepseek_available = deepseek.as_ref().filter(|l| l.status == "available");
    let nexus_available = nexus.as_ref().filter(|l| l.status == "available");
    match (deepseek_available, nexus_available) {
        (Some(ds), Some(nexus)) => {
            let mut buckets = ds.limits.clone();
            for bucket in &mut buckets {
                bucket.provider_ids = vec!["deepseek".into()];
            }
            let mut nexus_buckets: Vec<AccountLimit> = nexus
                .limits
                .iter()
                .cloned()
                .map(|mut bucket| {
                    bucket.id = "nexus-fireworks".into();
                    bucket.name = Some("Fireworks Nexus".into());
                    bucket
                })
                .collect();
            buckets.append(&mut nexus_buckets);
            let flags = [ds.ordinary_usage_allowed, nexus.ordinary_usage_allowed];
            let ordinary_usage_allowed = if flags.contains(&Some(true)) {
                Some(true)
            } else if flags.iter().all(|f| *f == Some(false)) {
                Some(false)
            } else {
                None
            };
            AccountLimits {
                status: "available",
                reason: None,
                observed_at_ms: ds.observed_at_ms.max(nexus.observed_at_ms),
                ordinary_usage_allowed,
                reset_credits: ds.reset_credits.clone(),
                limits: buckets,
            }
        }
        (Some(ds), None) => ds.clone(),
        (None, Some(nexus)) => {
            let mut out = nexus.clone();
            for bucket in &mut out.limits {
                bucket.id = "default".into();
                bucket.name = Some("Fireworks Nexus".into());
                bucket.provider_ids.clear();
            }
            out
        }
        (None, None) => match (deepseek, nexus) {
            (Some(ds), Some(nexus)) => {
                if ds.reason == Some("not_authenticated")
                    && nexus.reason != Some("not_authenticated")
                {
                    nexus
                } else {
                    ds
                }
            }
            (Some(ds), None) => ds,
            (None, Some(nexus)) => nexus,
            (None, None) => AccountLimits::unavailable("temporarily_unavailable"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::HeaderMap, routing::get, Json, Router};
    use serde_json::json;

    #[tokio::test]
    async fn fetches_multi_currency_balances_and_handles_auth_failures() {
        let app = Router::new()
            .route(
                "/ok",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer sk-test-key")
                    );
                    Json(json!({
                        "is_available": true,
                        "balance_infos": [
                            {
                                "currency": "CNY",
                                "total_balance": "11.50",
                                "granted_balance": "1.50",
                                "topped_up_balance": "10.00"
                            },
                            {
                                "currency": "USD",
                                "total_balance": "2.00"
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/empty",
                get(|| async {
                    Json(json!({
                        "is_available": false,
                        "balance_infos": [{ "currency": "CNY", "total_balance": "0.00" }]
                    }))
                }),
            )
            .route(
                "/unauth",
                get(|| async { (StatusCode::UNAUTHORIZED, Json(json!({"error": "invalid"}))) }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let no_nexus = crate::agents::adapters::nexus_limits::TestOverrides {
            isolate_env: true,
            ..Default::default()
        };
        let ok = read_account_limits_with_overrides(
            Some((&format!("{base}/ok"), "sk-test-key")),
            Some(&no_nexus),
        )
        .await;
        assert_eq!(ok.status, "available");
        assert_eq!(ok.ordinary_usage_allowed, Some(true));
        assert_eq!(ok.limits.len(), 2);
        assert_eq!(ok.limits[0].id, "deepseek-cny");
        assert_eq!(ok.limits[0].name.as_deref(), Some("CNY"));
        let cny = ok.limits[0].credits.as_ref().unwrap();
        assert_eq!(cny.balance.as_deref(), Some("11.50"));
        assert_eq!(cny.currency.as_deref(), Some("CNY"));
        assert_eq!(cny.unlimited, Some(false));
        assert!(ok.limits[0].windows.is_empty());
        assert!(crate::orchestration::is_account_limits_exhausted(&ok, None).is_none());

        let zero = read_account_limits_with_overrides(
            Some((&format!("{base}/empty"), "sk-test-key")),
            Some(&no_nexus),
        )
        .await;
        assert_eq!(zero.ordinary_usage_allowed, Some(false));
        assert!(crate::orchestration::is_account_limits_exhausted(&zero, None).is_some());

        let unauth = read_account_limits_with_overrides(
            Some((&format!("{base}/unauth"), "bad-key")),
            Some(&no_nexus),
        )
        .await;
        assert_eq!(unauth.status, "unavailable");
        assert_eq!(unauth.reason, Some("not_authenticated"));

        server.abort();
    }
    #[tokio::test]
    async fn includes_fireworks_nexus_when_dsh_harness_is_enabled() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".nexus")).unwrap();
        std::fs::write(
            home.path().join(".nexus/config.json"),
            serde_json::to_vec(&json!({
                "apiKey": "fw_ds_nexus_key",
                "harnesses": {"dsh": {"enabled": true, "provider": "fireworks"}}
            }))
            .unwrap(),
        )
        .unwrap();
        let app = Router::new()
            .route(
                "/verifyApiKey",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer fw_ds_nexus_key")
                    );
                    let mut out = HeaderMap::new();
                    out.insert("x-fireworks-account-id", "acct_ds".parse().unwrap());
                    out.insert(
                        "x-fireworks-developer-email",
                        "ds@example.com".parse().unwrap(),
                    );
                    (StatusCode::OK, out)
                }),
            )
            .route(
                "/v1/accounts/acct_ds/users",
                get(|| async {
                    Json(json!({"users": [{"name": "accounts/acct_ds/users/user_ds"}]}))
                }),
            )
            .route(
                "/v1/accounts/acct_ds/users/user_ds/nexusPlanUsage",
                get(|| async {
                    Json(json!({
                        "rollingWindow": {"usedPercent": 10.0},
                        "monthly": {"usedPercent": 20.0},
                        "overageStatus": "OVERAGE_STATUS_DISABLED"
                    }))
                }),
            )
            .route(
                "/v1/accounts/acct_ds/nexusPlans",
                get(|| async {
                    Json(json!({"nexusPlans": [{"state": "ACTIVE", "tier": "TEAMS"}]}))
                }),
            )
            .route(
                "/v1/accounts/acct_ds",
                get(|| async { Json(json!({"suspendState": "UNSUSPENDED"})) }),
            )
            .route(
                "/balance",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer sk-ds-test")
                    );
                    Json(json!({
                        "is_available": true,
                        "balance_infos": [{"currency": "CNY", "total_balance": "9.50"}]
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let nexus = crate::agents::adapters::nexus_limits::TestOverrides {
            base_url: Some(base.clone()),
            home_dir: Some(home.path().to_path_buf()),
            isolate_env: true,
            now_ms: Some(1_800_000_000_000),
            ..Default::default()
        };

        let nexus_only = read_account_limits_with_overrides(
            Some(("http://127.0.0.1:1/unreachable", "sk-ds-test")),
            Some(&nexus),
        )
        .await;
        assert_eq!(nexus_only.status, "available");
        assert_eq!(nexus_only.limits.len(), 1);
        assert_eq!(nexus_only.limits[0].id, "default");
        assert_eq!(
            nexus_only.limits[0].name.as_deref(),
            Some("Fireworks Nexus")
        );
        assert_eq!(
            nexus_only.limits[0].plan_type.as_deref(),
            Some("Nexus Team")
        );

        let both = read_account_limits_with_overrides(
            Some((&format!("{base}/balance"), "sk-ds-test")),
            Some(&nexus),
        )
        .await;
        assert_eq!(both.status, "available");
        let ids: Vec<&str> = both.limits.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(ids, vec!["deepseek-cny", "nexus-fireworks"]);
        assert_eq!(both.ordinary_usage_allowed, Some(true));

        server.abort();
    }
}
