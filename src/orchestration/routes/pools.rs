use super::{
    intake::{session_not_found, session_owner},
    internal, run_not_found, store,
};
use crate::orchestration::pools::{self, Patch, Pools};
use crate::tasks::service::valid_name;
use crate::{api_error, require_device, ApiResult, AppState};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};

fn invalid_pools_request() -> (StatusCode, Json<serde_json::Value>) {
    api_error(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "Supply a revision and valid model pools",
    )
}

pub(super) async fn read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Pools>> {
    require_device(&state, &headers)?;
    let run = store::read(&state.db, id)
        .await
        .map_err(internal)?
        .ok_or_else(run_not_found)?;
    Ok(Json(pools::read(&state.db, &run).await.map_err(internal)?))
}

pub(super) async fn write(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<Patch>, axum::extract::rejection::JsonRejection>,
) -> ApiResult<(StatusCode, Json<Pools>)> {
    require_device(&state, &headers)?;
    let patch = match body {
        Ok(Json(patch)) if patch.valid() => patch,
        _ => return Err(invalid_pools_request()),
    };
    let run = store::read(&state.db, id)
        .await
        .map_err(internal)?
        .ok_or_else(run_not_found)?;
    let changed = pools::write(&state.db, &run, patch)
        .await
        .map_err(internal)?;
    if changed {
        let _ =
            crate::orchestration::kernel::store::expedite_delayed_picks(&state.db, Some(&run.id))
                .await;
        state.orchestration_kernel.wake();
    }
    Ok((
        if changed {
            StatusCode::OK
        } else {
            StatusCode::CONFLICT
        },
        Json(pools::read(&state.db, &run).await.map_err(internal)?),
    ))
}

pub(super) async fn read_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(asid): Path<String>,
) -> ApiResult<Json<Pools>> {
    require_device(&state, &headers)?;
    if !valid_name(&asid) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Supply a valid session id",
        ));
    }
    let agent = session_owner(&state, &asid)
        .await
        .ok_or_else(session_not_found)?;
    Ok(Json(
        pools::read_for_session(&state.db, &agent, &asid)
            .await
            .map_err(internal)?,
    ))
}

pub(super) async fn write_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(asid): Path<String>,
    body: Result<Json<Patch>, axum::extract::rejection::JsonRejection>,
) -> ApiResult<(StatusCode, Json<Pools>)> {
    require_device(&state, &headers)?;
    if !valid_name(&asid) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Supply a valid session id",
        ));
    }
    let patch = match body {
        Ok(Json(patch)) if patch.valid() => patch,
        _ => return Err(invalid_pools_request()),
    };
    let agent = session_owner(&state, &asid)
        .await
        .ok_or_else(session_not_found)?;
    let changed = pools::write_for_session(&state.db, &agent, &asid, patch)
        .await
        .map_err(internal)?;
    if changed {
        if let Ok(runs) = store::list(&state.db).await {
            for run in runs {
                if crate::orchestration::attention::finished(&run) {
                    continue;
                }
                let bound = run.state.coder_asid.as_deref() == Some(asid.as_str())
                    || run.request.asid.as_deref() == Some(asid.as_str());
                if bound {
                    let _ = crate::orchestration::kernel::store::expedite_delayed_picks(
                        &state.db,
                        Some(&run.id),
                    )
                    .await;
                }
            }
        }
        state.orchestration_kernel.wake();
    }
    Ok((
        if changed {
            StatusCode::OK
        } else {
            StatusCode::CONFLICT
        },
        Json(
            pools::read_for_session(&state.db, &agent, &asid)
                .await
                .map_err(internal)?,
        ),
    ))
}
