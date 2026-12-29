//! `/api/orchestrations/bots`: the named Bots any paired device may read and
//! change, and no other gateway may. A refused body leaves the store and the
//! revisions as they were; each stored change is announced once on the
//! orchestration subscription. Role text is never logged.

use axum::{
    body::Bytes,
    extract::{rejection::JsonRejection, DefaultBodyLimit, Multipart, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};

use super::internal;
use crate::orchestration::bots::{
    avatar::{prepare_avatar, AvatarCrop, AvatarError, MAX_AVATAR_BODY_BYTES},
    normalize_new, normalize_patch, store,
    store::Wrote,
    Bot, BotPatch, BotsChange, DeleteBody, Invalid, NewBot,
};
use crate::orchestration::events::OrchestrationEvent;
use crate::{api_error, require_device, ApiResult, AppState};

pub(super) fn mount(router: Router<AppState>) -> Router<AppState> {
    let avatar_upload = Router::new()
        .route(
            "/api/orchestrations/bots/{id}/avatar",
            get(get_avatar).put(put_avatar).delete(remove_avatar),
        )
        .layer(DefaultBodyLimit::max(MAX_AVATAR_BODY_BYTES));

    router
        .route("/api/orchestrations/bots", get(list).post(create))
        .route("/api/orchestrations/bots/{id}", put(update))
        .route("/api/orchestrations/bots/{id}/delete", post(delete))
        .route("/api/orchestrations/bots/{id}/open", post(open_home))
        .route("/api/orchestrations/bots/{id}/dispatch", post(dispatch))
        .route("/api/orchestrations/bots/{id}/start", post(start_flexible))
        .route(
            "/api/orchestrations/bots/{id}/avatar/crop",
            put(recrop_avatar),
        )
        .route(
            "/api/orchestrations/bots/{id}/avatar/delete",
            post(post_remove_avatar),
        )
        .route(
            "/api/orchestrations/bots/{id}/avatar/data",
            get(get_avatar_json),
        )
        .route(
            "/api/orchestrations/bots/{id}/avatar/original",
            get(get_avatar_original_json),
        )
        .merge(avatar_upload)
}

type Answer = (StatusCode, Json<Value>);

fn invalid_request() -> Answer {
    api_error(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "A Bot has a name, a role, a model and fallback models, and nothing else",
    )
}

fn invalid(rule: Invalid) -> Answer {
    api_error(StatusCode::BAD_REQUEST, rule.code(), rule.message())
}

fn not_found() -> Answer {
    api_error(StatusCode::NOT_FOUND, "bot_not_found", "No such Bot")
}

/// `409 name_taken` with the Bot that holds the name.
fn name_taken(holder: &Bot) -> Answer {
    let (status, Json(mut body)) = api_error(
        StatusCode::CONFLICT,
        "name_taken",
        "Another Bot already has this name",
    );
    body["bot"] = json!(holder);
    (status, Json(body))
}

fn publish(state: &AppState, change: BotsChange) {
    let _ = state
        .orchestration_events
        .send(OrchestrationEvent::Bots(change));
}

async fn list(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let bots = store::list(&state.db).await.map_err(internal)?;
    Ok(Json(json!({ "bots": bots })))
}

async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<NewBot>, JsonRejection>,
) -> ApiResult<Answer> {
    let caller = require_device(&state, &headers)?;
    let Ok(Json(new)) = body else {
        return Err(invalid_request());
    };
    let new = normalize_new(new).map_err(invalid)?;
    match store::create(&state.db, new, &caller)
        .await
        .map_err(internal)?
    {
        Wrote::Created(bot) => {
            publish(&state, BotsChange::Upsert(Box::new(bot.clone())));
            Ok((StatusCode::CREATED, Json(json!(bot))))
        }
        Wrote::NameTaken(holder) => Err(name_taken(&holder)),
        Wrote::TooMany => Err(api_error(
            StatusCode::CONFLICT,
            "too_many_bots",
            "A gateway keeps at most 32 Bots",
        )),
        other => Err(internal(format!(
            "unexpected answer to a create: {}",
            kind(&other)
        ))),
    }
}

async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<BotPatch>, JsonRejection>,
) -> ApiResult<Answer> {
    let caller = require_device(&state, &headers)?;
    let Ok(Json(patch)) = body else {
        return Err(invalid_request());
    };
    let patch = normalize_patch(patch).map_err(invalid)?;
    match store::update(&state.db, &id, patch, &caller)
        .await
        .map_err(internal)?
    {
        Wrote::Changed(bot) => {
            crate::orchestration::bots::runtime::sync_renamed_bot(&state, &bot).await;
            publish(&state, BotsChange::Upsert(Box::new(bot.clone())));
            Ok((StatusCode::OK, Json(json!(bot))))
        }
        Wrote::Unchanged(bot) => Ok((StatusCode::OK, Json(json!(bot)))),
        // The bare stored Bot, as a stale `PUT …/settings` answers.
        Wrote::Conflict(stored) => Ok((StatusCode::CONFLICT, Json(json!(stored)))),
        Wrote::NameTaken(holder) => Err(name_taken(&holder)),
        Wrote::NotFound => Err(not_found()),
        other => Err(internal(format!(
            "unexpected answer to an update: {}",
            kind(&other)
        ))),
    }
}

/// The body may be empty or `{}`.
async fn delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Answer> {
    require_device(&state, &headers)?;
    let body: DeleteBody = if body.iter().all(u8::is_ascii_whitespace) {
        DeleteBody::default()
    } else {
        serde_json::from_slice(&body).map_err(|_| invalid_request())?
    };
    match store::delete(&state.db, &id, body.base_rev)
        .await
        .map_err(internal)?
    {
        Wrote::Deleted(bot) => {
            publish(
                &state,
                BotsChange::Deleted {
                    id: bot.id.clone(),
                    rev: bot.rev,
                },
            );
            Ok((
                StatusCode::OK,
                Json(json!({"deleted": bot.id, "rev": bot.rev})),
            ))
        }
        Wrote::Conflict(stored) => Ok((StatusCode::CONFLICT, Json(json!(stored)))),
        Wrote::NotFound => Err(not_found()),
        other => Err(internal(format!(
            "unexpected answer to a delete: {}",
            kind(&other)
        ))),
    }
}

async fn open_home(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let is_local_desktop = crate::platform::local_client::caller(&headers).is_some();
    let parsed: crate::orchestration::bots::runtime::OpenBotBody =
        if body.iter().all(u8::is_ascii_whitespace) {
            Default::default()
        } else {
            serde_json::from_slice(&body).map_err(|_| invalid_request())?
        };
    crate::orchestration::bots::runtime::open_bot(&state, is_local_desktop, &id, parsed).await
}

async fn dispatch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<crate::orchestration::bots::runtime::DispatchBotBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let caller = crate::platform::http::require_device_or_peer(&state, &headers)?;
    if caller.kind == crate::connectivity::authority::DeviceKind::Gateway {
        return Err(crate::platform::http::peer_forbidden());
    }
    let is_local_desktop = crate::platform::local_client::caller(&headers).is_some();
    let Ok(Json(parsed)) = body else {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Supply goal and optional source_asid, cwd, attachments, computer_ids, client_ref",
        ));
    };
    crate::orchestration::bots::runtime::dispatch_bot(&state, caller, is_local_desktop, &id, parsed)
        .await
}

async fn start_flexible(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<crate::orchestration::bots::runtime::StartBotBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let caller = crate::platform::http::require_device_or_peer(&state, &headers)?;
    if caller.kind == crate::connectivity::authority::DeviceKind::Gateway {
        return Err(crate::platform::http::peer_forbidden());
    }
    let is_local_desktop = crate::platform::local_client::caller(&headers).is_some();
    let Ok(Json(parsed)) = body else {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Supply goal and optional cwd, orchestrate, resident, model, variant, mode, attachments, computer_ids, client_ref",
        ));
    };
    crate::orchestration::bots::runtime::start_bot(
        &state,
        &headers,
        caller,
        is_local_desktop,
        &id,
        parsed,
    )
    .await
}

/// The name of an answer, never its Bot (whose role is not logged).
fn kind(wrote: &Wrote) -> &'static str {
    match wrote {
        Wrote::Created(_) => "created",
        Wrote::Changed(_) => "changed",
        Wrote::Unchanged(_) => "unchanged",
        Wrote::Deleted(_) => "deleted",
        Wrote::Conflict(_) => "conflict",
        Wrote::NameTaken(_) => "name_taken",
        Wrote::NotFound => "not_found",
        Wrote::TooMany => "too_many",
    }
}

fn avatar_err(error: AvatarError) -> Answer {
    let status = match error {
        AvatarError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        _ => StatusCode::BAD_REQUEST,
    };
    api_error(status, error.code(), error.message())
}

fn avatar_not_found() -> Answer {
    api_error(
        StatusCode::NOT_FOUND,
        "avatar_not_found",
        "This Bot has no custom avatar",
    )
}

#[derive(Debug, Default, Deserialize)]
struct AvatarReadQuery {
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    v: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct AvatarPutQuery {
    #[serde(default)]
    crop_x: Option<f32>,
    #[serde(default)]
    crop_y: Option<f32>,
    #[serde(default)]
    crop_size: Option<f32>,
    #[serde(default)]
    base_rev: Option<u64>,
}

impl AvatarPutQuery {
    fn crop(&self) -> Result<Option<AvatarCrop>, AvatarError> {
        match (self.crop_x, self.crop_y, self.crop_size) {
            (None, None, None) => Ok(None),
            (Some(x), Some(y), Some(size)) => AvatarCrop { x, y, size }.validate().map(Some),
            _ => Err(AvatarError::InvalidCrop),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AvatarJsonUpload {
    data_base64: String,
    #[serde(default)]
    crop: Option<AvatarCrop>,
    #[serde(default)]
    base_rev: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AvatarCropBody {
    #[serde(default)]
    crop: Option<AvatarCrop>,
    #[serde(default)]
    x: Option<f32>,
    #[serde(default)]
    y: Option<f32>,
    #[serde(default)]
    size: Option<f32>,
    #[serde(default)]
    base_rev: Option<u64>,
}

impl AvatarCropBody {
    fn into_crop(self) -> Result<(AvatarCrop, Option<u64>), AvatarError> {
        let crop = match (self.crop, self.x, self.y, self.size) {
            (Some(crop), None, None, None) => crop,
            (None, Some(x), Some(y), Some(size)) => AvatarCrop { x, y, size },
            _ => return Err(AvatarError::InvalidCrop),
        };
        Ok((crop.validate()?, self.base_rev))
    }
}

fn etag_matches(headers: &HeaderMap, sha256: &str) -> bool {
    let Some(raw) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let quoted = format!("\"{sha256}\"");
    raw.split(',').map(str::trim).any(|candidate| {
        candidate == "*"
            || candidate == quoted
            || candidate.strip_prefix("W/") == Some(quoted.as_str())
            || candidate == sha256
    })
}

async fn get_avatar(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<AvatarReadQuery>,
) -> ApiResult<Response> {
    require_device(&state, &headers)?;
    let original = match query.variant.as_deref() {
        None | Some("square") | Some("rendered") => false,
        Some("original") => true,
        Some(_) => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Avatar variant must be square or original",
            ))
        }
    };
    if store::get(&state.db, &id)
        .await
        .map_err(internal)?
        .is_none()
    {
        return Err(not_found());
    }
    let Some(stored) = store::get_avatar_bytes(&state.db, &id, original)
        .await
        .map_err(internal)?
    else {
        return Err(avatar_not_found());
    };
    let etag_val = HeaderValue::from_str(&format!("\"{}\"", stored.sha256))
        .unwrap_or_else(|_| HeaderValue::from_static("\"avatar\""));
    let cache_control = if query
        .v
        .as_deref()
        .is_some_and(|v| !v.is_empty() && stored.sha256.starts_with(v))
    {
        HeaderValue::from_static("private, max-age=31536000, immutable")
    } else {
        HeaderValue::from_static("private, no-cache")
    };
    if etag_matches(&headers, &stored.sha256) {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        resp.headers_mut().insert(header::ETAG, etag_val);
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, cache_control);
        return Ok(resp);
    }
    let content_type = HeaderValue::from_str(&stored.mime)
        .unwrap_or_else(|_| HeaderValue::from_static("image/png"));
    let mut resp = (StatusCode::OK, stored.bytes).into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, content_type);
    resp.headers_mut().insert(header::ETAG, etag_val);
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, cache_control);
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    Ok(resp)
}

async fn get_avatar_json(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    read_avatar_json_variant(&state, &headers, &id, false).await
}

async fn get_avatar_original_json(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    read_avatar_json_variant(&state, &headers, &id, true).await
}

async fn read_avatar_json_variant(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    original: bool,
) -> ApiResult<Json<Value>> {
    require_device(state, headers)?;
    if store::get(&state.db, id).await.map_err(internal)?.is_none() {
        return Err(not_found());
    }
    let Some(stored) = store::get_avatar_bytes(&state.db, id, original)
        .await
        .map_err(internal)?
    else {
        return Err(avatar_not_found());
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(&stored.bytes);
    Ok(Json(json!({
        "sha256": stored.sha256,
        "mime": stored.mime,
        "data_base64": encoded,
    })))
}

async fn extract_avatar_upload(
    query: &AvatarPutQuery,
    req: Request,
) -> Result<(Vec<u8>, Option<AvatarCrop>, Option<u64>), Answer> {
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    if content_type.starts_with("multipart/form-data") {
        use axum::extract::FromRequest;
        let mut multipart = Multipart::from_request(req, &()).await.map_err(|_| {
            api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Invalid multipart avatar upload",
            )
        })?;
        let mut file_bytes: Option<Vec<u8>> = None;
        let mut crop_json: Option<AvatarCrop> = None;
        let mut crop_x = query.crop_x;
        let mut crop_y = query.crop_y;
        let mut crop_size = query.crop_size;
        let mut base_rev = query.base_rev;

        while let Some(field) = multipart.next_field().await.map_err(|_| {
            api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Could not read multipart field",
            )
        })? {
            let name = field.name().unwrap_or("").to_owned();
            match name.as_str() {
                "file" | "avatar" | "image" => {
                    let bytes = field
                        .bytes()
                        .await
                        .map_err(|_| avatar_err(AvatarError::TooLarge))?;
                    file_bytes = Some(bytes.to_vec());
                }
                "crop" => {
                    let txt = field
                        .text()
                        .await
                        .map_err(|_| avatar_err(AvatarError::InvalidCrop))?;
                    let parsed: AvatarCrop = serde_json::from_str(&txt)
                        .map_err(|_| avatar_err(AvatarError::InvalidCrop))?;
                    crop_json = Some(parsed.validate().map_err(avatar_err)?);
                }
                "crop_x" => {
                    let txt = field
                        .text()
                        .await
                        .map_err(|_| avatar_err(AvatarError::InvalidCrop))?;
                    crop_x = Some(
                        txt.trim()
                            .parse()
                            .map_err(|_| avatar_err(AvatarError::InvalidCrop))?,
                    );
                }
                "crop_y" => {
                    let txt = field
                        .text()
                        .await
                        .map_err(|_| avatar_err(AvatarError::InvalidCrop))?;
                    crop_y = Some(
                        txt.trim()
                            .parse()
                            .map_err(|_| avatar_err(AvatarError::InvalidCrop))?,
                    );
                }
                "crop_size" => {
                    let txt = field
                        .text()
                        .await
                        .map_err(|_| avatar_err(AvatarError::InvalidCrop))?;
                    crop_size = Some(
                        txt.trim()
                            .parse()
                            .map_err(|_| avatar_err(AvatarError::InvalidCrop))?,
                    );
                }
                "base_rev" => {
                    let txt = field.text().await.map_err(|_| invalid_request())?;
                    if !txt.trim().is_empty() {
                        base_rev = Some(txt.trim().parse().map_err(|_| invalid_request())?);
                    }
                }
                _ => {}
            }
        }
        let Some(bytes) = file_bytes else {
            return Err(avatar_err(AvatarError::Empty));
        };
        let crop = match crop_json {
            Some(c) => Some(c),
            None => (AvatarPutQuery {
                crop_x,
                crop_y,
                crop_size,
                base_rev,
            })
            .crop()
            .map_err(avatar_err)?,
        };
        return Ok((bytes, crop, base_rev));
    }

    let body = axum::body::to_bytes(req.into_body(), MAX_AVATAR_BODY_BYTES)
        .await
        .map_err(|_| avatar_err(AvatarError::TooLarge))?;

    if content_type.starts_with("application/json") {
        let parsed: AvatarJsonUpload = serde_json::from_slice(&body).map_err(|_| {
            api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Expected {data_base64, crop?, base_rev?}",
            )
        })?;
        let trimmed = parsed.data_base64.trim();
        let raw_b64 = trimmed
            .split_once(";base64,")
            .map(|(_, b64)| b64)
            .unwrap_or(trimmed);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(raw_b64)
            .map_err(|_| avatar_err(AvatarError::DecodeFailed))?;
        let crop = match parsed.crop {
            Some(c) => Some(c.validate().map_err(avatar_err)?),
            None => query.crop().map_err(avatar_err)?,
        };
        return Ok((bytes, crop, parsed.base_rev.or(query.base_rev)));
    }

    let crop = query.crop().map_err(avatar_err)?;
    Ok((body.to_vec(), crop, query.base_rev))
}

async fn put_avatar(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<AvatarPutQuery>,
    req: Request,
) -> ApiResult<Answer> {
    let caller = require_device(&state, req.headers())?;
    if store::get(&state.db, &id)
        .await
        .map_err(internal)?
        .is_none()
    {
        return Err(not_found());
    }
    let (bytes, crop, base_rev) = extract_avatar_upload(&query, req).await?;
    let prepared = tokio::task::spawn_blocking(move || prepare_avatar(bytes, crop))
        .await
        .map_err(|e| internal(format!("avatar worker failed: {e}")))?
        .map_err(avatar_err)?;

    match store::set_avatar(&state.db, &id, prepared, base_rev, &caller)
        .await
        .map_err(internal)?
    {
        Wrote::Changed(bot) => {
            publish(&state, BotsChange::Upsert(Box::new(bot.clone())));
            Ok((StatusCode::OK, Json(json!(bot))))
        }
        Wrote::Unchanged(bot) => Ok((StatusCode::OK, Json(json!(bot)))),
        Wrote::Conflict(stored) => Ok((StatusCode::CONFLICT, Json(json!(stored)))),
        Wrote::NotFound => Err(not_found()),
        other => Err(internal(format!(
            "unexpected answer to avatar upload: {}",
            kind(&other)
        ))),
    }
}

async fn recrop_avatar(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<AvatarCropBody>, JsonRejection>,
) -> ApiResult<Answer> {
    let caller = require_device(&state, &headers)?;
    let Ok(Json(body)) = body else {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_avatar_crop",
            "Supply crop: {x, y, size} and optional base_rev",
        ));
    };
    let (crop, base_rev) = body.into_crop().map_err(avatar_err)?;
    if store::get(&state.db, &id)
        .await
        .map_err(internal)?
        .is_none()
    {
        return Err(not_found());
    }
    let Some(original) = store::get_avatar_bytes(&state.db, &id, true)
        .await
        .map_err(internal)?
    else {
        return Err(avatar_not_found());
    };
    let prepared = tokio::task::spawn_blocking(move || prepare_avatar(original.bytes, Some(crop)))
        .await
        .map_err(|e| internal(format!("avatar crop worker failed: {e}")))?
        .map_err(avatar_err)?;

    match store::set_avatar(&state.db, &id, prepared, base_rev, &caller)
        .await
        .map_err(internal)?
    {
        Wrote::Changed(bot) => {
            publish(&state, BotsChange::Upsert(Box::new(bot.clone())));
            Ok((StatusCode::OK, Json(json!(bot))))
        }
        Wrote::Unchanged(bot) => Ok((StatusCode::OK, Json(json!(bot)))),
        Wrote::Conflict(stored) => Ok((StatusCode::CONFLICT, Json(json!(stored)))),
        Wrote::NotFound => Err(not_found()),
        other => Err(internal(format!(
            "unexpected answer to avatar recrop: {}",
            kind(&other)
        ))),
    }
}

async fn remove_avatar(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Answer> {
    remove_avatar_inner(&state, &headers, &id, body).await
}

async fn post_remove_avatar(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Answer> {
    remove_avatar_inner(&state, &headers, &id, body).await
}

async fn remove_avatar_inner(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    body: Bytes,
) -> ApiResult<Answer> {
    let caller = require_device(state, headers)?;
    let body: DeleteBody = if body.iter().all(u8::is_ascii_whitespace) {
        DeleteBody::default()
    } else {
        serde_json::from_slice(&body).map_err(|_| invalid_request())?
    };
    match store::delete_avatar(&state.db, id, body.base_rev, &caller)
        .await
        .map_err(internal)?
    {
        Wrote::Changed(bot) => {
            publish(state, BotsChange::Upsert(Box::new(bot.clone())));
            Ok((StatusCode::OK, Json(json!(bot))))
        }
        Wrote::Unchanged(bot) => Ok((StatusCode::OK, Json(json!(bot)))),
        Wrote::Conflict(stored) => Ok((StatusCode::CONFLICT, Json(json!(stored)))),
        Wrote::NotFound => Err(not_found()),
        other => Err(internal(format!(
            "unexpected answer to avatar delete: {}",
            kind(&other)
        ))),
    }
}
