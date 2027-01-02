use reqwest::{Client, Response, StatusCode};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Duration;

use super::discovery::OpencodeEndpoint;
use super::shell_kill;
use crate::agents::domain::SessionCursor;
use crate::agents::ports::agent::AgentError;

/// The optional filters `GET /api/session` accepts.
#[derive(Debug, Default, Clone)]
pub struct SessionListFilter<'a> {
    /// A session id to list the children of, or the literal `"null"` for
    /// top-level sessions only.
    pub parent_id: Option<&'a str>,
    pub limit: Option<usize>,
    /// `asc` or `desc`.
    pub order: Option<&'a str>,
    pub search: Option<&'a str>,
    pub cursor: Option<&'a str>,
}

const SESSION_PAGE_LIMIT: usize = 100;
const SESSION_LIST_MAX_REQUESTS: usize = 20;
const SESSION_LIST_MAX_RECORDS: usize = 1_000;
const SESSION_LIST_MAX_BYTES: usize = 4 * 1024 * 1024;
/// The most one earlier-history read of a session's messages may weigh.
const HISTORY_READ_MAX_BYTES: usize = 32 * 1024 * 1024;

/// The messages of a `GET /session/{id}/message?order=desc` answer, oldest
/// first: the page is reversed here, so callers always receive oldest-first.
fn message_list(res: Value) -> Vec<Value> {
    let mut items = match res {
        Value::Array(arr) => arr,
        Value::Object(mut map) => match map.remove("data") {
            Some(Value::Array(arr)) => arr,
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    items.reverse();
    items
}
const SESSION_LIST_TIMEOUT: Duration = Duration::from_secs(60);

/// OpenCode's cursor is opaque. Neither page order nor cursor values are
/// reconstructed locally; absent and null cursor fields both mean no cursor.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct SessionListPage {
    pub data: Vec<Value>,
    pub cursor: SessionCursor,
}

#[derive(Clone)]
pub struct OpencodeClient {
    pub endpoint: OpencodeEndpoint,
    http: Client,
}

impl OpencodeClient {
    pub fn new(endpoint: OpencodeEndpoint) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap_or_default();
        Self { endpoint, http }
    }

    pub fn http(&self) -> &Client {
        &self.http
    }

    fn authed_req(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(ref pwd) = self.endpoint.password {
            req = req.basic_auth("opencode", Some(pwd));
        }
        req
    }

    async fn handle_resp(
        &self,
        resp: Response,
        method: &str,
        path: &str,
    ) -> Result<Value, AgentError> {
        let status = resp.status();
        if !status.is_success() {
            let err_text = resp.text().await.unwrap_or_default();
            let err_text = err_text.trim();
            // OpenCode answers some failures with a status and nothing else --
            // a directory that has been deleted is a bare 500 with an empty
            // body -- and relaying that produced `HTTP 500 Internal Server
            // Error: ` with nothing after the colon. A 502 must never be
            // blank: if OpenCode will not say what went wrong, the gateway at
            // least says what it asked and what came back.
            if err_text.is_empty() {
                return Err(AgentError::RequestFailed(empty_body_failure(
                    status.as_u16(),
                    method,
                    path,
                )));
            }
            return Err(AgentError::RequestFailed(format!(
                "HTTP {status}: {err_text}"
            )));
        }
        if status == StatusCode::NO_CONTENT {
            return Ok(json!({ "success": true }));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| AgentError::Network(e.to_string()))?;
        if bytes.is_empty() {
            return Ok(json!({ "success": true }));
        }
        serde_json::from_slice::<Value>(&bytes).map_err(|e| AgentError::Protocol(e.to_string()))
    }

    pub async fn get<K, V>(&self, path: &str, query: &[(K, V)]) -> Result<Value, AgentError>
    where
        K: AsRef<str> + serde::Serialize,
        V: AsRef<str> + serde::Serialize,
    {
        let url = format!("{}{path}", self.endpoint.url);
        let req = self.authed_req(self.http.get(&url).query(query));
        let resp = req
            .send()
            .await
            .map_err(|e| AgentError::Network(e.to_string()))?;
        self.handle_resp(resp, "GET", path).await
    }

    pub async fn delete(&self, path: &str) -> Result<Value, AgentError> {
        self.delete_with_query(path, &[]).await
    }

    pub async fn delete_with_query(
        &self,
        path: &str,
        query: &[(String, String)],
    ) -> Result<Value, AgentError> {
        let url = format!("{}{path}", self.endpoint.url);
        let req = self.authed_req(self.http.delete(&url).query(query));
        let resp = req
            .send()
            .await
            .map_err(|e| AgentError::Network(e.to_string()))?;
        self.handle_resp(resp, "DELETE", path).await
    }

    pub async fn delete_json(&self, path: &str, body: &Value) -> Result<Value, AgentError> {
        let url = format!("{}{path}", self.endpoint.url);
        let req = self.authed_req(self.http.delete(&url).json(body));
        let resp = req
            .send()
            .await
            .map_err(|e| AgentError::Network(e.to_string()))?;
        self.handle_resp(resp, "DELETE", path).await
    }

    /// `get` with no query parameters.
    pub async fn get_plain(&self, path: &str) -> Result<Value, AgentError> {
        self.get(path, &[] as &[(&str, &str)]).await
    }

    pub async fn post(&self, path: &str, body: &Value) -> Result<Value, AgentError> {
        let url = format!("{}{path}", self.endpoint.url);
        let req = self.authed_req(self.http.post(&url).json(body));
        let resp = req
            .send()
            .await
            .map_err(|e| AgentError::Network(e.to_string()))?;
        self.handle_resp(resp, "POST", path).await
    }

    pub async fn put_with_query(
        &self,
        path: &str,
        query: &[(String, String)],
        body: &Value,
    ) -> Result<Value, AgentError> {
        let url = format!("{}{path}", self.endpoint.url);
        let req = self.authed_req(self.http.put(&url).query(query).json(body));
        let resp = req
            .send()
            .await
            .map_err(|e| AgentError::Network(e.to_string()))?;
        self.handle_resp(resp, "PUT", path).await
    }

    /// `PUT /api/experimental/session/{id}/instructions/entries/{key}`: a
    /// durable per-session instruction. `Ok(false)` when this OpenCode has
    /// no such route (404).
    pub async fn set_session_instruction(
        &self,
        session_id: &str,
        key: &str,
        text: &str,
    ) -> Result<bool, AgentError> {
        let path = format!("/api/experimental/session/{session_id}/instructions/entries/{key}");
        let url = format!("{}{path}", self.endpoint.url);
        let req = self.authed_req(self.http.put(&url).json(&json!({ "value": text })));
        let resp = req
            .send()
            .await
            .map_err(|e| AgentError::Network(e.to_string()))?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        self.handle_resp(resp, "PUT", &path).await?;
        Ok(true)
    }

    /// Removing an entry that is not there (404) is done too.
    pub async fn remove_session_instruction(
        &self,
        session_id: &str,
        key: &str,
    ) -> Result<(), AgentError> {
        let path = format!("/api/experimental/session/{session_id}/instructions/entries/{key}");
        let url = format!("{}{path}", self.endpoint.url);
        let resp = self
            .authed_req(self.http.delete(&url))
            .send()
            .await
            .map_err(|e| AgentError::Network(e.to_string()))?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        self.handle_resp(resp, "DELETE", &path).await?;
        Ok(())
    }

    /// `PUT /api/experimental/mcp/{name}`: add (or replace) an MCP server
    /// for `directory` and connect it, until the service restarts.
    pub async fn add_mcp_server(
        &self,
        name: &str,
        config: &Value,
        directory: Option<&str>,
    ) -> Result<Value, AgentError> {
        self.put_with_query(
            &format!("/api/experimental/mcp/{name}"),
            &location_query(directory),
            &json!({ "config": config }),
        )
        .await
    }

    pub async fn patch(&self, path: &str, body: &Value) -> Result<Value, AgentError> {
        let url = format!("{}{path}", self.endpoint.url);
        let req = self.authed_req(self.http.patch(&url).json(body));
        let resp = req
            .send()
            .await
            .map_err(|e| AgentError::Network(e.to_string()))?;
        self.handle_resp(resp, "PATCH", path).await
    }

    pub async fn list_projects(&self) -> Result<Vec<Value>, AgentError> {
        let res = self.get_plain("/api/project").await?;
        if let Some(arr) = res.as_array() {
            return Ok(arr.clone());
        }
        Ok(res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// `GET /api/project?archived=true` (OpenCode 2.5+), falling back to
    /// `GET /api/project` on older servers that do not declare `archived`.
    pub async fn list_projects_including_archived(&self) -> Result<Vec<Value>, AgentError> {
        match self.get("/api/project", &[("archived", "true")]).await {
            Ok(res) => {
                if let Some(arr) = res.as_array() {
                    return Ok(arr.clone());
                }
                Ok(res
                    .get("data")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default())
            }
            Err(AgentError::RequestFailed(msg)) if msg.starts_with("HTTP 400") => {
                self.list_projects().await
            }
            Err(err) => Err(err),
        }
    }

    /// `GET /api/session`. Unlike the catalog endpoints this one takes a flat
    /// `directory`. `parentID` filters to one session's children; the literal
    /// string `null` filters to roots only.
    pub async fn list_sessions(
        &self,
        directory: Option<&str>,
        filter: &SessionListFilter<'_>,
    ) -> Result<Vec<Value>, AgentError> {
        if filter
            .limit
            .is_some_and(|limit| limit > SESSION_LIST_MAX_RECORDS)
        {
            return Err(AgentError::Protocol(
                "Session list exceeds record budget".into(),
            ));
        }
        if filter.limit == Some(0) {
            return Ok(Vec::new());
        }
        tokio::time::timeout(SESSION_LIST_TIMEOUT, async {
            let target = filter.limit.unwrap_or(SESSION_LIST_MAX_RECORDS);
            let mut sessions = Vec::new();
            let mut cursor = filter.cursor.map(str::to_string);
            let mut seen = HashSet::new();
            let mut remaining_bytes = SESSION_LIST_MAX_BYTES;
            for _ in 0..SESSION_LIST_MAX_REQUESTS {
                if let Some(ref cursor) = cursor {
                    if !seen.insert(cursor.clone()) {
                        return Err(AgentError::Protocol("Session list cursor cycle".into()));
                    }
                }
                let page_filter = SessionListFilter {
                    limit: Some((target - sessions.len()).min(SESSION_PAGE_LIMIT)),
                    cursor: cursor.as_deref(),
                    ..filter.clone()
                };
                let (page, bytes) = self
                    .read_session_page(directory, &page_filter, remaining_bytes)
                    .await?;
                remaining_bytes -= bytes;
                sessions.extend(page.data);
                if page.cursor.next.is_none() || filter.limit == Some(sessions.len()) {
                    return Ok(sessions);
                }
                if sessions.len() == target || remaining_bytes == 0 {
                    return Err(AgentError::Protocol(
                        "Session list exhausted its budget before completion".into(),
                    ));
                }
                cursor = page.cursor.next;
            }
            Err(AgentError::Protocol(
                "Session list exceeds request budget".into(),
            ))
        })
        .await
        .map_err(|_| AgentError::Protocol("Session list exceeds total time budget".into()))?
    }

    /// Fetch exactly one bounded page, preserving both upstream cursors.
    pub(crate) async fn list_sessions_page(
        &self,
        directory: Option<&str>,
        filter: &SessionListFilter<'_>,
    ) -> Result<SessionListPage, AgentError> {
        self.read_session_page(directory, filter, SESSION_LIST_MAX_BYTES)
            .await
            .map(|(page, _)| page)
    }

    async fn read_session_page(
        &self,
        directory: Option<&str>,
        filter: &SessionListFilter<'_>,
        byte_limit: usize,
    ) -> Result<(SessionListPage, usize), AgentError> {
        let limit = filter.limit.unwrap_or(50);
        if !(1..=SESSION_PAGE_LIMIT).contains(&limit) {
            return Err(AgentError::InvalidRequest(
                "Session page limit must be between 1 and 100".into(),
            ));
        }
        let mut query: Vec<(String, String)> = Vec::new();
        if let Some(d) = directory {
            query.push(("directory".to_string(), d.to_string()));
        }
        if let Some(parent) = filter.parent_id {
            query.push(("parentID".to_string(), parent.to_string()));
        }
        query.push(("limit".to_string(), limit.to_string()));
        if let Some(order) = filter.order {
            query.push(("order".to_string(), order.to_string()));
        }
        if let Some(search) = filter.search {
            query.push(("search".to_string(), search.to_string()));
        }
        if let Some(cursor) = filter.cursor {
            query.push(("cursor".to_string(), cursor.to_string()));
        }
        let mut response = self
            .authed_req(
                self.http
                    .get(format!("{}/api/session", self.endpoint.url))
                    .query(&query),
            )
            .send()
            .await
            .map_err(|err| AgentError::Network(err.to_string()))?;
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|err| AgentError::Network(err.to_string()))?
        {
            if chunk.len() > byte_limit - bytes.len() {
                return Err(AgentError::Protocol(
                    "Session list exceeds response byte budget".into(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            return Err(AgentError::RequestFailed(empty_body_failure(
                status.as_u16(),
                "GET",
                "/api/session",
            )));
        }
        let page: SessionListPage = serde_json::from_slice(&bytes)
            .map_err(|err| AgentError::Protocol(format!("Invalid session page: {err}")))?;
        if page.data.len() > limit {
            return Err(AgentError::Protocol(
                "Session page exceeds requested record limit".into(),
            ));
        }
        Ok((page, bytes.len()))
    }

    pub async fn create_session(
        &self,
        directory: Option<&str>,
        model: Option<&crate::agents::domain::ModelRef>,
        agent: Option<&str>,
    ) -> Result<Value, AgentError> {
        let mut body = json!({});
        if let Some(d) = directory {
            body["location"] = json!({ "directory": d });
        }
        // The `model` field is omitted when the caller did not pick one, so
        // OpenCode resolves the user's configured default itself. `Model.Ref`
        // declares `additionalProperties: false` with `variant` as a plain
        // string, so an explicit `variant: null` is never sent either.
        if let Some(m) = model {
            body["model"] = model_ref_json(m);
        }
        if let Some(a) = agent {
            body["agent"] = json!(a);
        }
        self.post("/api/session", &body).await
    }

    pub async fn get_session(&self, id: &str) -> Result<Value, AgentError> {
        self.get_plain(&format!("/api/session/{id}")).await
    }

    /// `GET /api/session/active`: sessions whose agent fiber is currently
    /// running in OpenCode (`{"data": {"ses_...": {"type": "running"}}}`).
    /// Returns `None` on older OpenCode builds or mock servers without this route.
    pub async fn active_sessions(&self) -> Option<std::collections::HashSet<String>> {
        let val = self.get_plain("/api/session/active").await.ok()?;
        let map = val.get("data").unwrap_or(&val).as_object()?;
        Some(
            map.iter()
                .filter(|(_, entry)| !entry.is_null())
                .map(|(id, _)| id.clone())
                .collect(),
        )
    }

    /// V2 delivered inbox IDs are the projected message IDs. This global
    /// Session-ID route takes no location: native Session.message compares the
    /// stored owning sessionID before returning data. Never use a queue preview.
    pub async fn get_message(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Value, AgentError> {
        let response = self
            .get_plain(&format!("/api/session/{session_id}/message/{message_id}"))
            .await?;
        response
            .get("data")
            .filter(|message| message.get("id").and_then(Value::as_str) == Some(message_id))
            .cloned()
            .ok_or_else(|| AgentError::Protocol("Delivered message identity mismatch".into()))
    }

    /// `get_messages` for the growing reads of `load_earlier_timeline`,
    /// refusing an answer over [`HISTORY_READ_MAX_BYTES`] instead of
    /// buffering it whole: the route has no cursor, so each older page is
    /// read as the newest `limit` messages again, and that read must stay
    /// bounded like the session list is.
    pub async fn get_messages_capped(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<Value>, AgentError> {
        let query = [("limit", limit.to_string()), ("order", "desc".to_owned())];
        let mut response = self
            .authed_req(
                self.http
                    .get(format!(
                        "{}/api/session/{session_id}/message",
                        self.endpoint.url
                    ))
                    .query(&query),
            )
            .send()
            .await
            .map_err(|err| AgentError::Network(err.to_string()))?;
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|err| AgentError::Network(err.to_string()))?
        {
            if chunk.len() > HISTORY_READ_MAX_BYTES - bytes.len() {
                return Err(AgentError::Protocol(
                    "History read exceeds response byte budget".into(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            return Err(AgentError::RequestFailed(empty_body_failure(
                status.as_u16(),
                "GET",
                "/api/session/{id}/message",
            )));
        }
        let res: Value =
            serde_json::from_slice(&bytes).map_err(|err| AgentError::Protocol(err.to_string()))?;
        Ok(message_list(res))
    }

    pub async fn get_messages(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<Value>, AgentError> {
        let limit_str = limit.to_string();
        // `order` is sent explicitly rather than inferred from two timestamps.
        // It has to be `desc`: verified against 2.0.1, `limit` is applied from
        // the *start* of the requested order, so `order=asc&limit=100` returns
        // the first hundred messages of a long session instead of the hundred
        // the reader is looking at. The page is reversed here, so callers
        // always receive oldest-first.
        let res = self
            .get(
                &format!("/api/session/{session_id}/message"),
                &[("limit", limit_str.as_str()), ("order", "desc")],
            )
            .await?;
        Ok(message_list(res))
    }

    pub async fn send_prompt(
        &self,
        session_id: &str,
        text: &str,
        attachments: &[String],
        delivery: Option<&str>,
    ) -> Result<Value, AgentError> {
        let mut body = json!({ "text": text });
        if !attachments.is_empty() {
            let files: Vec<Value> = attachments
                .iter()
                .map(|att| {
                    let remembered =
                        crate::platform::uploads::display_name_for_path(std::path::Path::new(att));
                    let name = remembered
                        .as_deref()
                        .or_else(|| {
                            std::path::Path::new(att)
                                .file_name()
                                .and_then(|n| n.to_str())
                        })
                        .unwrap_or("attachment");
                    let uri = if att.starts_with("file://")
                        || att.starts_with("http://")
                        || att.starts_with("https://")
                        || att.starts_with("data:")
                    {
                        att.clone()
                    } else {
                        format!("file://{att}")
                    };
                    json!({
                        "uri": uri,
                        "name": name,
                    })
                })
                .collect();
            body["files"] = json!(files);
        }
        if let Some(del) = delivery {
            if del == "steer" || del == "queue" {
                body["delivery"] = json!(del);
            }
        }
        self.post(&format!("/api/session/{session_id}/prompt"), &body)
            .await
    }

    /// Stage and commit in one call. Kept for the one-shot `POST …/revert`
    /// the app has always had; the two halves below are the separate steps.
    pub async fn revert_session(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Value, AgentError> {
        self.stage_revert(session_id, message_id, Some(true))
            .await?;
        self.commit_revert(session_id).await
    }

    /// `POST /api/session/{id}/revert/stage`: move the reversible boundary to
    /// a message without applying it. Answers `Session.Revert`. `files` asks
    /// OpenCode to work out the file changes the rollback would undo and
    /// return them with it, which is what the app draws in the confirmation.
    pub async fn stage_revert(
        &self,
        session_id: &str,
        message_id: &str,
        files: Option<bool>,
    ) -> Result<Value, AgentError> {
        let mut body = json!({ "messageID": message_id });
        if let Some(files) = files {
            body["files"] = json!(files);
        }
        self.post(&format!("/api/session/{session_id}/revert/stage"), &body)
            .await
    }

    /// `POST /api/session/{id}/revert/commit`: apply the staged rollback.
    pub async fn commit_revert(&self, session_id: &str) -> Result<Value, AgentError> {
        self.post(
            &format!("/api/session/{session_id}/revert/commit"),
            &json!({}),
        )
        .await
    }

    pub async fn interrupt(&self, session_id: &str) -> Result<Value, AgentError> {
        self.post(&format!("/api/session/{session_id}/interrupt"), &json!({}))
            .await
    }

    pub async fn switch_model(
        &self,
        session_id: &str,
        model: &crate::agents::domain::ModelRef,
    ) -> Result<Value, AgentError> {
        let body = json!({
            "model": model_ref_json(model),
        });
        self.post(&format!("/api/session/{session_id}/model"), &body)
            .await
    }

    pub async fn switch_mode(&self, session_id: &str, agent: &str) -> Result<Value, AgentError> {
        let body = json!({
            "agent": agent,
        });
        self.post(&format!("/api/session/{session_id}/agent"), &body)
            .await
    }

    pub async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        decision: &str,
        message: Option<&str>,
    ) -> Result<Value, AgentError> {
        let mut body = json!({
            "decision": decision,
        });
        if let Some(msg) = message.filter(|m| !m.trim().is_empty()) {
            body["message"] = json!(msg);
        }
        self.post(
            &format!("/api/session/{session_id}/permission/{request_id}/reply"),
            &body,
        )
        .await
    }

    /// The three catalog lists that settle, each as "whatever came back", so
    /// the driver can retry one without also having to decide what a failure
    /// means. A failed call and an unsettled one look the same here on
    /// purpose: both are "nothing yet", and both are worth asking again.
    pub async fn agents_or_empty(&self, directory: Option<&str>) -> Vec<Value> {
        self.get_agents(directory)
            .await
            .inspect_err(|e| tracing::warn!(surface = "agent", %e, "catalog fan-out arm failed"))
            .unwrap_or_default()
    }

    pub async fn skills_or_empty(&self, directory: Option<&str>) -> Vec<Value> {
        self.get_skills(directory)
            .await
            .inspect_err(|e| tracing::warn!(surface = "skill", %e, "catalog fan-out arm failed"))
            .unwrap_or_default()
    }

    pub async fn models_or_empty(&self, directory: Option<&str>) -> Vec<Value> {
        self.get_models(directory)
            .await
            .inspect_err(|e| tracing::warn!(surface = "model", %e, "catalog fan-out arm failed"))
            .unwrap_or_default()
    }

    pub async fn providers_or_empty(&self, directory: Option<&str>) -> Vec<Value> {
        self.get_providers(directory)
            .await
            .inspect_err(|e| tracing::warn!(surface = "provider", %e, "catalog fan-out arm failed"))
            .unwrap_or_default()
    }

    pub async fn commands_or_empty(&self, directory: Option<&str>) -> Vec<Value> {
        self.get_commands(directory)
            .await
            .inspect_err(|e| tracing::warn!(surface = "command", %e, "catalog fan-out arm failed"))
            .unwrap_or_default()
    }

    // -----------------------------------------------------------------
    // Worktrees
    // -----------------------------------------------------------------

    /// OpenCode 2.5+ `GET /api/worktree?projectID=...`.
    pub async fn list_worktrees_by_project(
        &self,
        project_id: &str,
    ) -> Result<Vec<Value>, AgentError> {
        let res = self
            .get("/api/worktree", &[("projectID", project_id)])
            .await?;
        if let Some(arr) = res.as_array() {
            return Ok(arr.clone());
        }
        Ok(res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// OpenCode 2.5+ `POST /api/worktree` (`Worktree.CreateInput`:
    /// `{projectID, name?, branch?, from?, directory?}`).
    pub async fn create_worktree_by_project(
        &self,
        project_id: &str,
        input: &Value,
    ) -> Result<Value, AgentError> {
        let mut payload = json!({ "projectID": project_id });
        if let Some(obj) = input.as_object() {
            for key in ["name", "branch", "from"] {
                if let Some(val) = obj
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    payload[key] = json!(val);
                }
            }
        }
        self.post("/api/worktree", &payload).await
    }

    /// OpenCode 2.5+ `DELETE /api/worktree` (`Worktree.RemoveInput`:
    /// `{projectID, directory, force}`).
    pub async fn remove_worktree_by_project(
        &self,
        project_id: &str,
        worktree_directory: &str,
        force: bool,
    ) -> Result<Value, AgentError> {
        self.delete_json(
            "/api/worktree",
            &json!({
                "projectID": project_id,
                "directory": worktree_directory,
                "force": force,
            }),
        )
        .await
    }

    /// OpenCode 2.5+ `POST /api/worktree/refresh` (`{projectID}`).
    pub async fn refresh_worktrees_by_project(
        &self,
        project_id: &str,
    ) -> Result<Value, AgentError> {
        self.post("/api/worktree/refresh", &json!({ "projectID": project_id }))
            .await
    }

    /// Legacy OpenCode 2.0.x `GET /api/worktree` scoped by `location[directory]`.
    pub async fn list_worktrees(&self, directory: Option<&str>) -> Result<Vec<Value>, AgentError> {
        let res = self
            .get("/api/worktree", &location_query(directory))
            .await?;
        if let Some(arr) = res.as_array() {
            return Ok(arr.clone());
        }
        Ok(res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// `POST /api/worktree`: create one under the location's strategy.
    ///
    /// Every field of `Worktree.CreateInput` is optional and an empty body
    /// works -- 2.0.1 then names the directory itself. Measured against the
    /// live service: `name` is the directory's name, and `branch` is an
    /// **existing ref to branch from**, not a name to create; `{"branch":
    /// "probe-branch"}` on a repo without that ref is
    /// `fatal: invalid reference: probe-branch`.
    pub async fn create_worktree(
        &self,
        directory: Option<&str>,
        input: &Value,
    ) -> Result<Value, AgentError> {
        let url = format!("{}/api/worktree", self.endpoint.url);
        let req = self.authed_req(
            self.http
                .post(&url)
                .query(&location_query(directory))
                .json(input),
        );
        let resp = req
            .send()
            .await
            .map_err(|e| AgentError::Network(e.to_string()))?;
        self.handle_resp(resp, "POST", "/api/worktree").await
    }

    /// `DELETE /api/worktree`: remove one, by its own directory.
    ///
    /// `force` is required by `Worktree.RemoveInput` -- omitting it is a 400
    /// `Missing key at ["force"]`, not a default -- so it is always sent.
    pub async fn remove_worktree(
        &self,
        directory: Option<&str>,
        worktree_directory: &str,
        force: bool,
    ) -> Result<Value, AgentError> {
        let url = format!("{}/api/worktree", self.endpoint.url);
        let req = self.authed_req(
            self.http
                .delete(&url)
                .query(&location_query(directory))
                .json(&json!({ "directory": worktree_directory, "force": force })),
        );
        let resp = req
            .send()
            .await
            .map_err(|e| AgentError::Network(e.to_string()))?;
        self.handle_resp(resp, "DELETE", "/api/worktree").await
    }

    /// `POST /api/worktree/refresh`: rediscover and reconcile the inventory.
    pub async fn refresh_worktrees(&self, directory: Option<&str>) -> Result<Value, AgentError> {
        let url = format!("{}/api/worktree/refresh", self.endpoint.url);
        let req = self.authed_req(
            self.http
                .post(&url)
                .query(&location_query(directory))
                .json(&json!({})),
        );
        let resp = req
            .send()
            .await
            .map_err(|e| AgentError::Network(e.to_string()))?;
        self.handle_resp(resp, "POST", "/api/worktree/refresh")
            .await
    }

    /// `POST /api/session/{id}/move`: move a session to another directory.
    ///
    /// `directory` is the only required field. The directory must exist -- a
    /// missing one is a 400 -- and that is the whole of the rule: 2.0.1
    /// accepts any existing directory, including one outside the session's
    /// current project, and the session joins whatever project that directory
    /// belongs to.
    pub async fn move_session(
        &self,
        session_id: &str,
        directory: &str,
    ) -> Result<Value, AgentError> {
        self.post(
            &format!("/api/session/{session_id}/move"),
            &json!({ "directory": directory }),
        )
        .await
    }

    /// `GET /api/permission/saved`: the "always allow" decisions OpenCode has
    /// remembered. Scoped to one project when a `projectID` is given; without
    /// one OpenCode answers with every project's.
    pub async fn list_saved_permissions(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<Value>, AgentError> {
        let res = self
            .get("/api/permission/saved", &saved_permission_query(project_id))
            .await?;
        Ok(res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// `DELETE /api/permission/saved/{id}`: forget one remembered decision.
    /// Answers `204`.
    pub async fn delete_saved_permission(&self, id: &str) -> Result<Value, AgentError> {
        self.delete(&format!("/api/permission/saved/{id}")).await
    }

    pub async fn reply_form(
        &self,
        session_id: &str,
        form_id: &str,
        answers: &Value,
    ) -> Result<Value, AgentError> {
        let body = json!({
            "answer": answers,
        });
        self.post(
            &format!("/api/session/{session_id}/form/{form_id}/reply"),
            &body,
        )
        .await
    }

    pub async fn get_models(&self, directory: Option<&str>) -> Result<Vec<Value>, AgentError> {
        let res = self.get("/api/model", &location_query(directory)).await?;
        Ok(res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub async fn get_agents(&self, directory: Option<&str>) -> Result<Vec<Value>, AgentError> {
        let res = self.get("/api/agent", &location_query(directory)).await?;
        Ok(res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub async fn get_mcp(&self, directory: Option<&str>) -> Result<Vec<Value>, AgentError> {
        let res = self.get("/api/mcp", &location_query(directory)).await?;
        Ok(res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// `GET /api/vcs/diff`. `mode` is a required parameter on this endpoint --
    /// omitting it is a 400, which is how this call used to come back empty.
    pub async fn get_vcs_diff(
        &self,
        directory: Option<&str>,
        mode: &str,
        base: Option<&str>,
    ) -> Result<Vec<Value>, AgentError> {
        let mut query = location_query(directory);
        query.push(("mode".to_string(), mode.to_string()));
        if let Some(b) = base {
            query.push(("base".to_string(), b.to_string()));
        }
        let res = self.get("/api/vcs/diff", &query).await?;
        Ok(res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub async fn get_skills(&self, directory: Option<&str>) -> Result<Vec<Value>, AgentError> {
        let res = self.get("/api/skill", &location_query(directory)).await?;
        Ok(res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// `POST /api/experimental/session/{id}/skill`: append a skill message
    /// and resume execution. `id` is a `Skill.Info.id`; `resume` is left
    /// out unless the caller asked for one, so OpenCode keeps its own default.
    pub async fn activate_skill(
        &self,
        session_id: &str,
        skill: &str,
        resume: Option<bool>,
    ) -> Result<Value, AgentError> {
        let mut body = json!({ "id": skill });
        if let Some(resume) = resume {
            body["resume"] = json!(resume);
        }
        self.post(
            &format!("/api/experimental/session/{session_id}/skill"),
            &body,
        )
        .await
    }

    // -----------------------------------------------------------------
    // Session operations
    // -----------------------------------------------------------------

    /// `POST /api/session/{id}/compact`. Steers by default: the compaction
    /// runs at the next step boundary rather than behind queued prompts.
    pub async fn compact_session(
        &self,
        session_id: &str,
        delivery: Option<&str>,
    ) -> Result<Value, AgentError> {
        let mut body = json!({});
        if let Some(d) = delivery.filter(|d| *d == "steer" || *d == "queue") {
            body["delivery"] = json!(d);
        }
        self.post(&format!("/api/session/{session_id}/compact"), &body)
            .await
    }

    /// `GET /api/session/{id}/context`: the messages still in the model's
    /// context, i.e. everything after the last compaction.
    pub async fn get_context(&self, session_id: &str) -> Result<Vec<Value>, AgentError> {
        let res = self
            .get_plain(&format!("/api/session/{session_id}/context"))
            .await?;
        Ok(res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// `POST /api/session/{id}/background`: detach the foreground tools that
    /// are blocking the agent loop. They keep running.
    pub async fn background_session(&self, session_id: &str) -> Result<Value, AgentError> {
        self.post(&format!("/api/session/{session_id}/background"), &json!({}))
            .await
    }

    /// `POST /api/experimental/session/{id}/wait`: resolves when the agent loop is idle.
    pub async fn wait_session(&self, session_id: &str) -> Result<Value, AgentError> {
        self.post(
            &format!("/api/experimental/session/{session_id}/wait"),
            &json!({}),
        )
        .await
    }

    pub async fn rename_session(&self, session_id: &str, title: &str) -> Result<Value, AgentError> {
        self.patch(
            &format!("/api/session/{session_id}"),
            &json!({ "title": title }),
        )
        .await
    }

    pub async fn delete_session(&self, session_id: &str) -> Result<Value, AgentError> {
        self.delete(&format!("/api/session/{session_id}")).await
    }

    /// `DELETE /api/session/{id}/revert`: cancel a staged rollback.
    pub async fn clear_revert(&self, session_id: &str) -> Result<Value, AgentError> {
        self.delete(&format!("/api/session/{session_id}/revert"))
            .await
    }

    /// `POST /api/session/{id}/view {idle}`: mark the session read up to a
    /// point. `idle` greater than `viewed` is the unread rule.
    pub async fn view_session(&self, session_id: &str, idle: u64) -> Result<Value, AgentError> {
        self.post(
            &format!("/api/session/{session_id}/view"),
            &json!({ "idle": idle }),
        )
        .await
    }

    /// `GET /api/experimental/session/{id}/export`.
    pub async fn export_session(
        &self,
        session_id: &str,
        sanitize: bool,
    ) -> Result<Value, AgentError> {
        self.get(
            &format!("/api/experimental/session/{session_id}/export"),
            &[("sanitize", if sanitize { "true" } else { "false" })],
        )
        .await
    }

    /// `POST /api/session/{id}/command`: run a slash command. `command` is the
    /// name without the leading slash; `text` fills `$ARGUMENTS`.
    pub async fn run_command(
        &self,
        session_id: &str,
        command: &str,
        text: &str,
        delivery: Option<&str>,
    ) -> Result<Value, AgentError> {
        let mut body = json!({ "command": command, "text": text });
        if let Some(d) = delivery.filter(|d| *d == "steer" || *d == "queue") {
            body["delivery"] = json!(d);
        }
        self.post(&format!("/api/session/{session_id}/command"), &body)
            .await
    }

    // -----------------------------------------------------------------
    // Inbox
    // -----------------------------------------------------------------

    pub async fn get_inbox(&self, session_id: &str) -> Result<Vec<Value>, AgentError> {
        let res = self
            .get_plain(&format!("/api/session/{session_id}/inbox"))
            .await?;
        Ok(res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|item| !super::mapper::is_hidden_synthetic_inbox_item(item))
            .collect())
    }

    pub async fn cancel_inbox_item(
        &self,
        session_id: &str,
        inbox_id: &str,
    ) -> Result<Value, AgentError> {
        self.delete(&format!("/api/session/{session_id}/inbox/{inbox_id}"))
            .await
    }

    /// Re-target a queued item as `steer` or `queue`.
    pub async fn set_inbox_delivery(
        &self,
        session_id: &str,
        inbox_id: &str,
        delivery: &str,
    ) -> Result<Value, AgentError> {
        self.patch(
            &format!("/api/session/{session_id}/inbox/{inbox_id}"),
            &json!({ "delivery": delivery }),
        )
        .await
    }

    // -----------------------------------------------------------------
    // Catch-up reads for things raised while the stream was down
    // -----------------------------------------------------------------

    pub async fn get_session_permissions(
        &self,
        session_id: &str,
    ) -> Result<Vec<Value>, AgentError> {
        let res = self
            .get_plain(&format!("/api/session/{session_id}/permission"))
            .await?;
        Ok(res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    // -----------------------------------------------------------------
    // Session-scoped permission rules
    // -----------------------------------------------------------------

    /// The rules currently attached to a session, as `Session.Info` carries
    /// them. There is no endpoint that reads the ruleset on its own -- the
    /// session document is where it lives -- and a session with no rules omits
    /// the field entirely, which reads the same as an empty ruleset.
    pub async fn get_session_permission_rules(
        &self,
        session_id: &str,
    ) -> Result<Vec<Value>, AgentError> {
        let raw = self.get_session(session_id).await?;
        let info = raw.get("data").unwrap_or(&raw);
        Ok(info
            .get("permissions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// `PATCH /api/session/{id}` with `permissions` **replaces** the session's
    /// ruleset, so anything already on the session has to be sent back with
    /// whatever is being added. Answers `204`.
    pub async fn set_session_permission_rules(
        &self,
        session_id: &str,
        rules: &[Value],
    ) -> Result<(), AgentError> {
        self.patch(
            &format!("/api/session/{session_id}"),
            &json!({ "permissions": rules }),
        )
        .await?;
        Ok(())
    }

    pub async fn get_session_forms(&self, session_id: &str) -> Result<Vec<Value>, AgentError> {
        let res = self
            .get_plain(&format!("/api/session/{session_id}/form"))
            .await?;
        Ok(res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    // -----------------------------------------------------------------
    // Catalog extras
    // -----------------------------------------------------------------

    /// `GET /api/config` returns the merged configuration as the list of
    /// documents it was assembled from.
    pub async fn get_config(&self, directory: Option<&str>) -> Result<Vec<Value>, AgentError> {
        let res = self.get("/api/config", &location_query(directory)).await?;
        match res {
            Value::Array(arr) => Ok(arr),
            other => Ok(other
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()),
        }
    }

    /// `GET /api/model/default`: the model OpenCode would pick on its own.
    pub async fn get_default_model(
        &self,
        directory: Option<&str>,
    ) -> Result<Option<Value>, AgentError> {
        let res = self
            .get("/api/model/default", &location_query(directory))
            .await?;
        Ok(res.get("data").cloned().filter(|d| !d.is_null()))
    }

    pub async fn get_providers(&self, directory: Option<&str>) -> Result<Vec<Value>, AgentError> {
        let res = self
            .get("/api/provider", &location_query(directory))
            .await?;
        Ok(res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub async fn get_commands(&self, directory: Option<&str>) -> Result<Vec<Value>, AgentError> {
        let res = self.get("/api/command", &location_query(directory)).await?;
        Ok(res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    // -----------------------------------------------------------------
    // Background shells
    // -----------------------------------------------------------------

    pub async fn list_shells(&self, directory: Option<&str>) -> Result<Vec<Value>, AgentError> {
        let res = self.get("/api/shell", &location_query(directory)).await?;
        Ok(res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub async fn get_shell(
        &self,
        shell_id: &str,
        directory: Option<&str>,
    ) -> Result<Value, AgentError> {
        let res = self
            .get(
                &format!("/api/shell/{shell_id}"),
                &location_query(directory),
            )
            .await?;
        Ok(res.get("data").cloned().unwrap_or(res))
    }

    pub async fn get_shell_output(
        &self,
        shell_id: &str,
        directory: Option<&str>,
        cursor: Option<u64>,
        limit: Option<usize>,
    ) -> Result<Value, AgentError> {
        let mut query = location_query(directory);
        if let Some(c) = cursor {
            query.push(("cursor".to_string(), c.to_string()));
        }
        if let Some(l) = limit {
            query.push(("limit".to_string(), l.to_string()));
        }
        let res = self
            .get(&format!("/api/shell/{shell_id}/output"), &query)
            .await?;
        Ok(res.get("data").cloned().unwrap_or(res))
    }

    /// Stop a background shell and return its final state.
    pub async fn kill_shell(
        &self,
        shell_id: &str,
        directory: Option<&str>,
    ) -> Result<Value, AgentError> {
        self.kill_shell_with_options(
            shell_id,
            directory,
            ShellKillOptions {
                session_id: None,
                notify_user_stop: true,
            },
        )
        .await
    }

    async fn find_running_shell_job(&self, shell_id: &str) -> Option<Value> {
        let res = self
            .get(
                "/api/experimental/job",
                &[("kind", "shell"), ("status", "running")],
            )
            .await
            .ok()?;
        let items = res
            .get("data")
            .and_then(Value::as_array)
            .or_else(|| res.as_array())?;
        items
            .iter()
            .find(|job| {
                job.get("shellID").and_then(Value::as_str) == Some(shell_id)
                    || job.get("id").and_then(Value::as_str) == Some(shell_id)
            })
            .cloned()
    }

    async fn cancel_background_job(&self, job_id: &str) -> bool {
        self.post(
            &format!("/api/experimental/job/{job_id}/cancel"),
            &json!({}),
        )
        .await
        .is_ok()
    }

    async fn send_hidden_shell_stop_notice(
        &self,
        session_id: &str,
        shell_id: &str,
        command: Option<&str>,
    ) -> Result<(), AgentError> {
        self.post(
            &format!("/api/session/{session_id}/synthetic"),
            &json!({
                "text": format_user_stopped_shell_notice(shell_id, command),
                "description": "Background command stopped by user",
                "metadata": {
                    "source": super::mapper::HIDDEN_SHELL_STOP_SOURCE,
                    "shellID": shell_id,
                    "hidden": true,
                },
                "delivery": "steer",
                "resume": false,
            }),
        )
        .await
        .map(|_| ())
    }

    /// Stop a background shell with caller context.
    ///
    /// In OpenCode 2.5+, agent-started background commands are backed by an
    /// active `Job` (`GET /api/experimental/job?kind=shell&status=running`).
    /// Calling `DELETE /api/shell/{id}` (`Shell.remove`) directly while that
    /// job runs deletes the shell record out from under the job watcher, which
    /// reports `state="error"` with `Shell.NotFoundError` to the model and
    /// prompts the model to retry or spawn detached processes.
    ///
    /// We therefore:
    /// 1. Pre-stage a hidden `steer` synthetic reminder (`resume: false`) on
    ///    the owning session when `opts.notify_user_stop` is set so the model
    ///    learns the user intentionally stopped the command and must not
    ///    restart it.
    /// 2. Cancel the background job via `POST /api/experimental/job/{id}/cancel`
    ///    when one exists (so OpenCode stops the shell with `state="cancelled"`
    ///    instead of `Shell.NotFoundError`), falling back to location-scoped
    ///    `DELETE /api/shell/{id}` otherwise.
    /// 3. Verify OS process termination (`SIGTERM` -> `SIGKILL` against the
    ///    verified child / dedicated process group) and ensure no stale
    ///    `running` record remains.
    pub async fn kill_shell_with_options(
        &self,
        shell_id: &str,
        directory: Option<&str>,
        opts: ShellKillOptions<'_>,
    ) -> Result<Value, AgentError> {
        let service_pid = self.endpoint.pid;
        let before = match self.get_shell(shell_id, directory).await {
            Ok(s) => Some(s),
            Err(err) if is_not_found_error(&err) => None,
            Err(err) => return Err(err),
        };
        let running_job = self.find_running_shell_job(shell_id).await;
        let pre_target = before.as_ref().and_then(|shell| {
            let pid = shell_kill::shell_pid(shell)?;
            let proc_info = shell_kill::read_proc_info(pid);
            let verified =
                shell_kill::should_force_kill(shell, service_pid, proc_info.as_ref()).is_some();
            let pgid = if verified {
                proc_info.as_ref().and_then(|info| {
                    shell_kill::dedicated_process_group(pid, service_pid, info.ppid)
                })
            } else {
                None
            };
            let start_token = proc_info.as_ref().and_then(|info| info.start_token);
            Some((pid, start_token, verified, pgid))
        });

        let was_active =
            running_job.is_some() || before.as_ref().is_some_and(shell_kill::is_running);
        let owning_session_id = running_job
            .as_ref()
            .and_then(|job| job.get("sessionID").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| before.as_ref().and_then(shell_kill::shell_session_id))
            .or_else(|| opts.session_id.map(str::trim).filter(|s| !s.is_empty()));
        let command = before
            .as_ref()
            .and_then(|s| s.get("command").and_then(Value::as_str))
            .or_else(|| {
                running_job
                    .as_ref()
                    .and_then(|job| job.get("command").and_then(Value::as_str))
            });

        if opts.notify_user_stop && was_active {
            if let Some(sid) = owning_session_id {
                if let Err(err) = self
                    .send_hidden_shell_stop_notice(sid, shell_id, command)
                    .await
                {
                    tracing::debug!(
                        session_id = sid,
                        shell_id,
                        %err,
                        "opencode user-stop synthetic notice skipped"
                    );
                }
            }
        }

        let cancelled_via_job = if let Some(ref job) = running_job {
            let job_id = job
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .unwrap_or(shell_id);
            self.cancel_background_job(job_id).await
        } else {
            false
        };

        if !cancelled_via_job {
            self.delete_with_query(
                &format!("/api/shell/{shell_id}"),
                &location_query(directory),
            )
            .await?;
        }

        let read_after = || async {
            match self.get_shell(shell_id, directory).await {
                Ok(s) => Ok(Some(s)),
                Err(err) if is_not_found_error(&err) => Ok(None),
                Err(err) => Err(err),
            }
        };

        let mut after = read_after().await?;
        let candidate_shell = after
            .as_ref()
            .filter(|s| shell_kill::shell_pid(s).is_some())
            .or(before.as_ref())
            .cloned();
        let Some(pid) = pre_target
            .map(|(pid, _, _, _)| pid)
            .or_else(|| candidate_shell.as_ref().and_then(shell_kill::shell_pid))
        else {
            if cancelled_via_job && after.as_ref().is_some_and(shell_kill::is_running) {
                let _ = self
                    .delete_with_query(
                        &format!("/api/shell/{shell_id}"),
                        &location_query(directory),
                    )
                    .await;
                after = read_after().await?;
            }
            if let Some(s) = after {
                if shell_kill::is_running(&s) {
                    return Err(AgentError::RequestFailed(format!(
                        "shell {shell_id} is still reported as running without a pid"
                    )));
                }
                return Ok(s);
            }
            return Ok(json!({ "id": shell_id, "status": "gone" }));
        };

        let mut expected_start = pre_target.and_then(|(_, tok, _, _)| tok);
        let mut verified = pre_target.is_some_and(|(_, _, v, _)| v);
        let mut dedicated_pgid = pre_target.and_then(|(_, _, _, pg)| pg);

        if !verified {
            let probe = running_probe(shell_id, pid, candidate_shell.as_ref());
            let info = shell_kill::read_proc_info(pid);
            if shell_kill::should_force_kill(&probe, service_pid, info.as_ref()).is_some() {
                verified = true;
                if expected_start.is_none() {
                    expected_start = info.as_ref().and_then(|i| i.start_token);
                }
                if dedicated_pgid.is_none() {
                    dedicated_pgid = info.as_ref().and_then(|i| {
                        shell_kill::dedicated_process_group(pid, service_pid, i.ppid)
                    });
                }
            }
        }

        // Fast path: give OpenCode's own `Shell.stop` / `terminatePipe` a brief
        // moment to reap the child before sending duplicate signals.
        for attempt in 0..4 {
            let proc_alive = shell_kill::same_process_alive(pid, expected_start);
            let record_running = after.as_ref().is_some_and(shell_kill::is_running);
            if !proc_alive && !record_running {
                return Ok(after.unwrap_or_else(|| json!({ "id": shell_id, "status": "gone" })));
            }
            if !proc_alive && !verified {
                break;
            }
            if attempt < 3 {
                tokio::time::sleep(Duration::from_millis(75)).await;
                after = read_after().await?;
            }
        }

        let proc_alive = shell_kill::same_process_alive(pid, expected_start);
        if !proc_alive {
            if cancelled_via_job && after.as_ref().is_some_and(shell_kill::is_running) {
                let _ = self
                    .delete_with_query(
                        &format!("/api/shell/{shell_id}"),
                        &location_query(directory),
                    )
                    .await;
                after = read_after().await?;
            }
            if let Some(s) = after {
                if !shell_kill::is_running(&s) {
                    return Ok(s);
                }
                // Record lags behind an already-exited OS process on non-procfs platforms
                // (or right as OpenCode observes the exit). On Linux/macOS where procfs
                // confirmed the PID is dead, return stopped; where procfs is unavailable,
                // report that the shell is still running.
                if cfg!(any(target_os = "linux", target_os = "macos")) {
                    return Ok(json!({ "id": shell_id, "status": "stopped" }));
                }
                return Err(AgentError::RequestFailed(format!(
                    "shell {shell_id} is still running (pid {pid})"
                )));
            }
            return Ok(json!({ "id": shell_id, "status": "gone" }));
        }

        if !verified {
            return Err(AgentError::RequestFailed(format!(
                "shell {shell_id} is still running; pid {pid} is not a verified child of OpenCode, so the Gateway left it alone"
            )));
        }

        let probe = running_probe(shell_id, pid, candidate_shell.as_ref());
        for signal in [shell_kill::Signal::Term, shell_kill::Signal::Kill] {
            let live_info = shell_kill::read_proc_info(pid);
            let same_incarnation = match (
                expected_start,
                live_info.as_ref().and_then(|i| i.start_token),
            ) {
                (Some(exp), Some(act)) => exp == act,
                _ => live_info.is_some(),
            };
            if !same_incarnation {
                after = read_after().await?;
                break;
            }
            if !pre_target.is_some_and(|(_, _, v, _)| v)
                && shell_kill::should_force_kill(&probe, service_pid, live_info.as_ref()).is_none()
            {
                break;
            }
            let mut sent = false;
            if let Some(pgid) = dedicated_pgid {
                sent |= shell_kill::send_group_signal(pgid, signal);
            }
            sent |= shell_kill::send_signal(pid, signal);
            if !sent && !shell_kill::same_process_alive(pid, expected_start) {
                after = read_after().await?;
                break;
            }
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                after = read_after().await?;
                let still_alive = shell_kill::same_process_alive(pid, expected_start);
                let record_running = after.as_ref().is_some_and(shell_kill::is_running);
                if !still_alive && !record_running {
                    return Ok(
                        after.unwrap_or_else(|| json!({ "id": shell_id, "status": "stopped" }))
                    );
                }
                if !still_alive && cfg!(any(target_os = "linux", target_os = "macos")) {
                    if cancelled_via_job && record_running {
                        let _ = self
                            .delete_with_query(
                                &format!("/api/shell/{shell_id}"),
                                &location_query(directory),
                            )
                            .await;
                    }
                    return Ok(json!({ "id": shell_id, "status": "stopped" }));
                }
            }
        }

        if !shell_kill::same_process_alive(pid, expected_start) {
            if cancelled_via_job && after.as_ref().is_some_and(shell_kill::is_running) {
                let _ = self
                    .delete_with_query(
                        &format!("/api/shell/{shell_id}"),
                        &location_query(directory),
                    )
                    .await;
                after = read_after().await?;
            }
            if !after.as_ref().is_some_and(shell_kill::is_running) {
                return Ok(after.unwrap_or_else(|| json!({ "id": shell_id, "status": "stopped" })));
            }
        }

        Err(AgentError::RequestFailed(format!(
            "could not stop shell {shell_id}: pid {pid} is still running"
        )))
    }

    /// `GET /api/fs/find` (or `/api/fs/list` for an empty query). `/api/fs/list`
    /// takes `location` and `path` only -- it has no `limit`, so the cap is
    /// applied here instead of being sent and ignored.
    pub async fn find_files(
        &self,
        query: &str,
        limit: usize,
        directory: Option<&str>,
    ) -> Result<Vec<Value>, AgentError> {
        if query.trim().is_empty() {
            let res = self.get("/api/fs/list", &location_query(directory)).await?;
            let mut items = res
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            items.truncate(limit);
            Ok(items)
        } else {
            let mut params = location_query(directory);
            params.push(("query".to_string(), query.to_string()));
            params.push(("limit".to_string(), limit.to_string()));
            let res = self.get("/api/fs/find", &params).await?;
            Ok(res
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default())
        }
    }
}

/// Serialize a directory into the deepObject `location` parameter that every
/// catalog, filesystem and VCS endpoint in v2 declares. A flat `directory=` is
/// not a parameter those endpoints define, so it was silently ignored and the
/// catalog always resolved against the server's own cwd.
pub(crate) fn location_query(directory: Option<&str>) -> Vec<(String, String)> {
    match directory {
        Some(d) if !d.trim().is_empty() => {
            vec![("location[directory]".to_string(), d.to_string())]
        }
        _ => Vec::new(),
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ShellKillOptions<'a> {
    pub session_id: Option<&'a str>,
    pub notify_user_stop: bool,
}

fn format_user_stopped_shell_notice(shell_id: &str, command: Option<&str>) -> String {
    let cmd_clause = match command.map(str::trim).filter(|c| !c.is_empty()) {
        Some(cmd) => format!(" `{cmd}` (shell ID: {shell_id})"),
        None => format!(" (shell ID: {shell_id})"),
    };
    format!(
        "<system-reminder>\n\
         The user intentionally stopped background shell command{cmd_clause}. \
         Do not treat its cancellation or termination as an error, and do not restart or re-run it \
         (neither as a background command nor detached via nohup, setsid, or disown) \
         unless the user explicitly asks you to run it again.\n\
         </system-reminder>"
    )
}

fn is_not_found_error(err: &AgentError) -> bool {
    matches!(err, AgentError::SessionNotFound(_))
        || matches!(
            err,
            AgentError::RequestFailed(msg)
                if msg.starts_with("HTTP 404") || msg.contains("answered 404 ")
        )
}

fn running_probe(shell_id: &str, pid: u32, template: Option<&Value>) -> Value {
    let command = template
        .and_then(|s| s.get("command"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    json!({
        "id": shell_id,
        "status": "running",
        "pid": pid,
        "command": command,
    })
}

/// True when an older OpenCode `< 2.5` server rejects the `2.5+` `projectID`
/// worktree contract because it still expects `location[directory]`.
pub(crate) fn is_legacy_location_worktree_error(err: &AgentError) -> bool {
    let AgentError::RequestFailed(msg) = err else {
        return false;
    };
    if !msg.starts_with("HTTP 400") {
        return false;
    }
    (msg.contains("projectID")
        && (msg.contains("Unexpected") || msg.contains("Unknown") || msg.contains("excess")))
        || (msg.contains("Missing key") && msg.contains("location"))
}

fn clean_single_sentence(raw: &str) -> String {
    let mut s = raw.trim();
    for prefix in [
        "Worktree strategy git failed to create: ",
        "Worktree strategy git failed to remove: ",
        "Worktree strategy git failed to list: ",
        "Worktree strategy hg failed to create: ",
        "Worktree strategy hg failed to remove: ",
        "error: ",
        "fatal: ",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
        }
    }
    let collapsed = s
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    if collapsed.is_empty() {
        "The agent rejected the request.".to_string()
    } else {
        collapsed
    }
}

/// Parse an OpenCode `"HTTP <status> ...: <body-or-json>"` error string into a
/// clean `(http_status, error_code, human_readable_message)` tuple so raw
/// upstream Effect Schema / JSON error payloads are never forwarded verbatim to
/// Apps.
pub(crate) fn humanize_opencode_http_error(
    raw: &str,
    surface: Option<&str>,
) -> Option<(u16, String, String)> {
    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix("HTTP ")?;
    let status_digits = rest.get(..3)?;
    let http_status: u16 = status_digits.parse().ok()?;
    let (_, body) = rest.split_once(": ")?;
    let body = body.trim();
    if !body.starts_with('{') {
        return None;
    }
    let parsed: Value = serde_json::from_str(body).ok()?;
    let tag = parsed
        .get("_tag")
        .or_else(|| parsed.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let data = parsed.get("data");
    let force_required = data
        .and_then(|d| d.get("forceRequired"))
        .or_else(|| parsed.get("forceRequired"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let inner_msg = data
        .and_then(|d| d.get("message"))
        .or_else(|| parsed.get("message"))
        .or_else(|| parsed.pointer("/error/message"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let lower = inner_msg.to_ascii_lowercase();

    if tag.contains("Worktree") || surface == Some("worktree") {
        if force_required
            || lower.contains("modified or untracked")
            || lower.contains("uncommitted")
            || lower.contains("use --force")
        {
            return Some((
                409,
                "worktree_force_required".into(),
                "This worktree has uncommitted changes. Confirm force removal to delete it.".into(),
            ));
        }
        if tag.contains("Project.NotFoundError") || lower.starts_with("project not found:") {
            return Some((
                404,
                "project_not_found".into(),
                "OpenCode could not find a registered project for this directory.".into(),
            ));
        }
        if lower.starts_with("invalid worktree directory:")
            || lower.contains("cannot remove a main working tree")
            || lower.contains("is a main working tree")
        {
            return Some((
                400,
                "worktree_invalid_directory".into(),
                "Only secondary worktrees can be removed; the main repository folder cannot be deleted.".into(),
            ));
        }
        if lower.starts_with("worktree destination already exists:")
            || lower.contains("already exists")
        {
            return Some((
                409,
                "worktree_already_exists".into(),
                "A worktree already exists at that path. Choose a different name.".into(),
            ));
        }
        if lower.contains("already checked out") || lower.contains("is already used by worktree") {
            return Some((
                409,
                "worktree_branch_in_use".into(),
                "That branch is already checked out in another worktree.".into(),
            ));
        }
        if lower.contains("invalid reference")
            || lower.contains("not a valid object name")
            || lower.contains("unknown revision")
        {
            return Some((
                400,
                "worktree_invalid_branch".into(),
                "The specified branch or Git reference does not exist in this repository.".into(),
            ));
        }
        if lower.contains("not a checkout of this project that supports worktrees")
            || lower.contains("not a git repository")
            || lower.contains("worktree source not found")
        {
            return Some((
                400,
                "worktree_not_supported".into(),
                "This folder is not a Git repository that supports worktrees.".into(),
            ));
        }
        if lower.starts_with("worktree directory unavailable:") {
            return Some((
                404,
                "worktree_not_found".into(),
                "The requested worktree folder is not available on disk.".into(),
            ));
        }
        if lower.starts_with("worktree strategy unavailable:")
            || lower.contains("worktrees require a local environment")
        {
            return Some((
                400,
                "worktree_unavailable".into(),
                "Git worktrees are not available in this environment.".into(),
            ));
        }
        if tag == "InvalidRequestError" || tag.ends_with("SchemaError") {
            return Some((
                400,
                "invalid_worktree_request".into(),
                "OpenCode rejected the worktree request parameters.".into(),
            ));
        }
        let status = if (400..500).contains(&http_status) {
            http_status
        } else {
            502
        };
        return Some((
            status,
            "worktree_error".into(),
            clean_single_sentence(inner_msg),
        ));
    }

    if tag.contains("NotFoundError") || http_status == 404 {
        let code = if tag.contains("Session") {
            "session_not_found"
        } else if tag.contains("Project") {
            "project_not_found"
        } else {
            "not_found"
        };
        let msg = if inner_msg.trim().is_empty() {
            "The requested resource was not found.".to_string()
        } else {
            clean_single_sentence(inner_msg)
        };
        return Some((404, code.into(), msg));
    }

    if tag == "InvalidRequestError" || tag.ends_with("InvalidRequestError") || http_status == 400 {
        let msg = if inner_msg.contains("Missing key") || inner_msg.contains("Expected ") {
            "The agent rejected the request parameters.".to_string()
        } else if inner_msg.trim().is_empty() {
            "The agent rejected the request as invalid.".to_string()
        } else {
            clean_single_sentence(inner_msg)
        };
        return Some((400, "invalid_request".into(), msg));
    }

    if !inner_msg.trim().is_empty() {
        let status = if (400..600).contains(&http_status) {
            http_status
        } else {
            502
        };
        let code = parsed
            .pointer("/error/code")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .unwrap_or("agent_error");
        return Some((status, code.into(), clean_single_sentence(inner_msg)));
    }

    None
}

pub(crate) fn classify_opencode_error(err: AgentError, surface: Option<&str>) -> AgentError {
    match err {
        AgentError::RequestFailed(ref raw) => {
            if let Some((status, code, message)) = humanize_opencode_http_error(raw, surface) {
                AgentError::Classified {
                    status,
                    code,
                    message,
                }
            } else {
                err
            }
        }
        other => other,
    }
}

/// `Model.Ref` as v2 spells it: `{providerID, id, variant?}`, with `variant`
/// omitted rather than sent as null.
/// What to say when upstream failed and said nothing.
///
/// A status with an empty body is the shape OpenCode uses for a directory that
/// has been deleted, and relaying it verbatim produced a 502 whose message was
/// empty after the colon. Naming the status and the route at least tells the
/// reader which call fell over.
pub(crate) fn empty_body_failure(status: u16, method: &str, path: &str) -> String {
    format!("OpenCode answered {status} to {method} {path}")
}

/// `projectID` scopes the saved-permission list to one project. Without it
/// OpenCode answers with every project's, which is never what a route hanging
/// off one session means.
pub(crate) fn saved_permission_query(project_id: Option<&str>) -> Vec<(String, String)> {
    project_id
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| vec![("projectID".to_string(), p.to_string())])
        .unwrap_or_default()
}

pub(crate) fn model_ref_json(model: &crate::agents::domain::ModelRef) -> Value {
    let mut obj = json!({
        "providerID": model.provider_id,
        "id": model.model_id,
    });
    if let Some(ref v) = model.variant {
        obj["variant"] = json!(v);
    }
    obj
}

#[cfg(test)]
mod tests {
    use super::*;

    type SessionRequests =
        std::sync::Arc<std::sync::Mutex<Vec<std::collections::HashMap<String, String>>>>;

    async fn session_pages_upstream(
        pages: Vec<(StatusCode, String)>,
    ) -> (OpencodeClient, SessionRequests, tokio::task::JoinHandle<()>) {
        use axum::{extract::Query, routing::get, Router};
        use std::sync::{Arc, Mutex};

        let calls: SessionRequests = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let pages = Arc::new(pages);
        let app = Router::new().route(
            "/api/session",
            get(
                move |Query(query): Query<std::collections::HashMap<String, String>>| {
                    let recorded = recorded.clone();
                    let pages = pages.clone();
                    async move {
                        let mut calls = recorded.lock().unwrap();
                        let index = calls.len();
                        calls.push(query);
                        pages.get(index).cloned().unwrap_or((
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "unexpected request".into(),
                        ))
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = OpencodeClient::new(OpencodeEndpoint {
            url: format!("http://{}", listener.local_addr().unwrap()),
            password: None,
            version: Some("2.0.27".into()),
            pid: None,
        });
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (client, calls, task)
    }

    fn session_page(start: usize, count: usize, next: Option<&str>) -> String {
        json!({
            "data": (start..start + count).map(|id| json!({"id": format!("ses-{id}")})).collect::<Vec<_>>(),
            "cursor": {"next": next, "previous": null}
        }).to_string()
    }

    #[tokio::test]
    async fn session_page_preserves_filters_cursors_and_order_in_one_request() {
        let page = json!({"data": [{"id": "ses-z"}, {"id": "ses-a"}],
            "cursor": {"next": "opaque+next/日本語", "previous": "opaque-previous"}});
        let (client, calls, task) =
            session_pages_upstream(vec![(StatusCode::OK, page.to_string())]).await;
        let result = client
            .list_sessions_page(
                Some("/work/example"),
                &SessionListFilter {
                    parent_id: Some("null"),
                    limit: Some(50),
                    order: Some("asc"),
                    search: Some("title 日本語"),
                    cursor: Some("opaque?input+/"),
                },
            )
            .await
            .unwrap();
        assert_eq!(result.data, page["data"].as_array().unwrap().clone());
        assert_eq!(result.cursor.next.as_deref(), Some("opaque+next/日本語"));
        assert_eq!(result.cursor.previous.as_deref(), Some("opaque-previous"));
        assert_eq!(
            *calls.lock().unwrap(),
            vec![std::collections::HashMap::from([
                ("directory".into(), "/work/example".into()),
                ("parentID".into(), "null".into()),
                ("limit".into(), "50".into()),
                ("order".into(), "asc".into()),
                ("search".into(), "title 日本語".into()),
                ("cursor".into(), "opaque?input+/".into()),
            ])]
        );
        task.abort();
    }

    #[tokio::test]
    async fn legacy_session_list_follows_next_until_the_total_limit_not_page_length() {
        for (limit, expected_requests, expected_count) in [(50, 1, 50), (100, 2, 100)] {
            let (client, calls, task) = session_pages_upstream(vec![
                (StatusCode::OK, session_page(0, 50, Some("page-two"))),
                (StatusCode::OK, session_page(50, 50, Some("page-three"))),
            ])
            .await;
            let result = client
                .list_sessions(
                    Some("/work"),
                    &SessionListFilter {
                        limit: Some(limit),
                        parent_id: Some("parent"),
                        order: Some("desc"),
                        search: Some("query"),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(result.len(), expected_count);
            assert_eq!(result[0]["id"], "ses-0");
            assert_eq!(
                result[result.len() - 1]["id"],
                format!("ses-{}", expected_count - 1)
            );
            let calls = calls.lock().unwrap();
            assert_eq!(calls.len(), expected_requests);
            assert_eq!(calls[0]["limit"], limit.to_string());
            for call in calls.iter() {
                assert_eq!(call["directory"], "/work");
                assert_eq!(call["parentID"], "parent");
                assert_eq!(call["order"], "desc");
                assert_eq!(call["search"], "query");
            }
            if expected_requests == 2 {
                assert_eq!(calls[1]["cursor"], "page-two");
                assert_eq!(calls[1]["limit"], "50");
            }
            task.abort();
        }
        let (client, calls, task) = session_pages_upstream(vec![
            (StatusCode::OK, session_page(0, 0, Some("after-empty"))),
            (StatusCode::OK, session_page(1, 1, Some("after-short"))),
            (StatusCode::OK, session_page(2, 1, None)),
        ])
        .await;
        let result = client
            .list_sessions(
                None,
                &SessionListFilter {
                    limit: Some(50),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(result, vec![json!({"id": "ses-1"}), json!({"id": "ses-2"})]);
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[1]["cursor"], "after-empty");
        assert_eq!(calls[2]["limit"], "49");
        task.abort();
    }

    #[tokio::test]
    async fn session_list_rejects_cursor_cycles_and_page_two_failures() {
        for pages in [
            vec![
                (StatusCode::OK, session_page(0, 1, Some("loop"))),
                (StatusCode::OK, session_page(1, 1, Some("loop"))),
            ],
            vec![
                (StatusCode::OK, session_page(0, 1, Some("next"))),
                (StatusCode::INTERNAL_SERVER_ERROR, "failed".into()),
            ],
        ] {
            let (client, calls, task) = session_pages_upstream(pages).await;
            assert!(client
                .list_sessions(None, &SessionListFilter::default())
                .await
                .is_err());
            assert_eq!(calls.lock().unwrap().len(), 2);
            task.abort();
        }
        let (client, calls, task) =
            session_pages_upstream(vec![(StatusCode::OK, session_page(0, 1, Some("start")))]).await;
        assert!(
            matches!(client.list_sessions(None, &SessionListFilter {cursor: Some("start"), ..Default::default()}).await, Err(AgentError::Protocol(message)) if message.contains("cursor cycle"))
        );
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert_eq!(calls.lock().unwrap()[0]["cursor"], "start");
        task.abort();
    }

    #[tokio::test]
    async fn session_list_keeps_repeated_records_and_requests_only_remaining_capacity() {
        let (client, calls, task) = session_pages_upstream(vec![
            (StatusCode::OK, session_page(0, 1, Some("next"))),
            (StatusCode::OK, session_page(0, 1, Some("unused"))),
        ])
        .await;
        let result = client
            .list_sessions(
                None,
                &SessionListFilter {
                    limit: Some(2),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(result, vec![json!({"id": "ses-0"}), json!({"id": "ses-0"})]);
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["limit"], "2");
        assert_eq!(calls[1]["limit"], "1");
        task.abort();
    }

    #[tokio::test]
    async fn session_pages_reject_malformed_shapes_and_overfull_pages() {
        for malformed in [
            json!({}),
            json!({"data": []}),
            json!({"data": null, "cursor": {}}),
            json!({"data": [], "cursor": null}),
            json!({"data": [], "cursor": {"next": 123}}),
            json!({"data": [], "cursor": {"previous": false}}),
            json!({"data": [{"id": "a"}, {"id": "b"}], "cursor": {}}),
        ] {
            let (client, _, task) =
                session_pages_upstream(vec![(StatusCode::OK, malformed.to_string())]).await;
            assert!(matches!(
                client
                    .list_sessions_page(
                        None,
                        &SessionListFilter {
                            limit: Some(1),
                            ..Default::default()
                        }
                    )
                    .await,
                Err(AgentError::Protocol(_))
            ));
            task.abort();
        }
        for cursor in [json!({}), json!({"next": null, "previous": null})] {
            let (client, calls, task) = session_pages_upstream(vec![(
                StatusCode::OK,
                json!({"data": [], "cursor": cursor}).to_string(),
            )])
            .await;
            let page = client
                .list_sessions_page(None, &SessionListFilter::default())
                .await
                .unwrap();
            assert!(page.cursor.next.is_none());
            assert!(page.cursor.previous.is_none());
            assert_eq!(calls.lock().unwrap()[0]["limit"], "50");
            task.abort();
        }
        let (client, calls, task) = session_pages_upstream(Vec::new()).await;
        for limit in [0, 101] {
            assert!(matches!(
                client
                    .list_sessions_page(
                        None,
                        &SessionListFilter {
                            limit: Some(limit),
                            ..Default::default()
                        }
                    )
                    .await,
                Err(AgentError::InvalidRequest(_))
            ));
        }
        assert!(calls.lock().unwrap().is_empty());
        task.abort();
    }

    #[tokio::test]
    async fn unlimited_session_list_enforces_request_and_record_budget_boundaries() {
        for (count, pages, exhausted) in [
            (1, 20, false),
            (1, 20, true),
            (100, 10, false),
            (100, 10, true),
        ] {
            let responses = (0..pages)
                .map(|index| {
                    let next = format!("cursor-{}", index + 1);
                    (
                        StatusCode::OK,
                        session_page(
                            index * count,
                            count,
                            if index + 1 == pages && exhausted {
                                None
                            } else {
                                Some(&next)
                            },
                        ),
                    )
                })
                .collect();
            let (client, calls, task) = session_pages_upstream(responses).await;
            let result = client
                .list_sessions(None, &SessionListFilter::default())
                .await;
            if exhausted {
                assert_eq!(result.unwrap().len(), count * pages);
            } else {
                assert!(matches!(result, Err(AgentError::Protocol(_))));
            }
            assert_eq!(calls.lock().unwrap().len(), pages);
            task.abort();
        }
        let (client, calls, task) = session_pages_upstream(Vec::new()).await;
        assert!(matches!(
            client
                .list_sessions(
                    None,
                    &SessionListFilter {
                        limit: Some(1001),
                        ..Default::default()
                    }
                )
                .await,
            Err(AgentError::Protocol(_))
        ));
        assert!(calls.lock().unwrap().is_empty());
        task.abort();
    }

    #[tokio::test]
    async fn session_pages_bound_actual_body_bytes_individually_and_cumulatively() {
        let mut exact = session_page(0, 1, None);
        exact.push_str(&" ".repeat(SESSION_LIST_MAX_BYTES - exact.len()));
        let (client, _, task) = session_pages_upstream(vec![(StatusCode::OK, exact.clone())]).await;
        assert_eq!(
            client
                .list_sessions_page(None, &SessionListFilter::default())
                .await
                .unwrap()
                .data
                .len(),
            1
        );
        task.abort();
        exact.push(' ');
        let (client, _, task) = session_pages_upstream(vec![(StatusCode::OK, exact)]).await;
        assert!(matches!(
            client
                .list_sessions_page(None, &SessionListFilter::default())
                .await,
            Err(AgentError::Protocol(_))
        ));
        task.abort();
        let mut first = session_page(0, 1, Some("next"));
        first.push_str(&" ".repeat(SESSION_LIST_MAX_BYTES / 2 + 1 - first.len()));
        let mut second = session_page(1, 1, None);
        second.push_str(&" ".repeat(SESSION_LIST_MAX_BYTES / 2 - second.len()));
        let (client, calls, task) =
            session_pages_upstream(vec![(StatusCode::OK, first), (StatusCode::OK, second)]).await;
        assert!(matches!(
            client
                .list_sessions(None, &SessionListFilter::default())
                .await,
            Err(AgentError::Protocol(_))
        ));
        assert_eq!(calls.lock().unwrap().len(), 2);
        task.abort();
    }

    #[tokio::test]
    async fn session_page_bounds_chunked_bodies_without_content_length() {
        use axum::{body::Body, routing::get, Router};
        let chunk = vec![b' '; SESSION_LIST_MAX_BYTES / 2];
        let app = Router::new().route(
            "/api/session",
            get(move || {
                let chunks = vec![chunk.clone(), chunk.clone(), vec![b' ']];
                async move {
                    Body::from_stream(tokio_stream::iter(
                        chunks.into_iter().map(Ok::<_, std::io::Error>),
                    ))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = OpencodeClient::new(OpencodeEndpoint {
            url: format!("http://{}", listener.local_addr().unwrap()),
            password: None,
            version: None,
            pid: None,
        });
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert!(
            matches!(client.list_sessions_page(None, &SessionListFilter::default()).await, Err(AgentError::Protocol(message)) if message.contains("byte budget"))
        );
        task.abort();
    }

    #[tokio::test]
    async fn session_list_has_one_total_deadline_across_pages() {
        use axum::{routing::get, Router};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let recorded = calls.clone();
        let app = Router::new().route(
            "/api/session",
            get(move || {
                let recorded = recorded.clone();
                async move {
                    let index = recorded.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(SESSION_LIST_TIMEOUT / 2 + Duration::from_secs(1)).await;
                    session_page(index, 1, Some("next"))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = OpencodeClient::new(OpencodeEndpoint {
            url: format!("http://{}", listener.local_addr().unwrap()),
            password: None,
            version: None,
            pid: None,
        });
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let started = tokio::time::Instant::now();
        assert!(
            matches!(client.list_sessions(None, &SessionListFilter::default()).await, Err(AgentError::Protocol(message)) if message.contains("total time budget"))
        );
        assert!(started.elapsed() >= SESSION_LIST_TIMEOUT);
        assert!(started.elapsed() < SESSION_LIST_TIMEOUT + Duration::from_secs(2));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        task.abort();
    }

    #[tokio::test]
    async fn permission_reply_requires_decision_for_all_upstream_variants() {
        use axum::{routing::post, Json, Router};
        use std::sync::{Arc, Mutex};

        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let app = Router::new().route(
            "/api/session/ses_QA/permission/req_QA/reply",
            post(move |Json(body): Json<Value>| async move {
                let valid = !body.as_object().unwrap().contains_key("reply")
                    && matches!(
                        body.get("decision").and_then(Value::as_str),
                        Some("once" | "always" | "reject")
                    );
                recorded.lock().unwrap().push(body);
                if valid {
                    StatusCode::NO_CONTENT
                } else {
                    StatusCode::BAD_REQUEST
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = OpencodeClient::new(OpencodeEndpoint {
            url: format!("http://{}", listener.local_addr().unwrap()),
            password: None,
            version: Some("2.0.27".into()),
            pid: None,
        });
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        // The mock must reject the old spelling, not silently accept any body.
        assert!(client
            .post(
                "/api/session/ses_QA/permission/req_QA/reply",
                &json!({"reply": "once"}),
            )
            .await
            .is_err());
        for (decision, message) in [
            ("once", None),
            ("always", Some("  ")),
            ("reject", Some("Please use the read-only tool instead.")),
        ] {
            assert_eq!(
                client
                    .reply_permission("ses_QA", "req_QA", decision, message)
                    .await
                    .unwrap(),
                json!({"success": true})
            );
        }
        task.abort();
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                json!({"reply": "once"}),
                json!({"decision": "once"}),
                json!({"decision": "always"}),
                json!({"decision": "reject", "message": "Please use the read-only tool instead."}),
            ]
        );
    }

    async fn rename_against_upstream(
        patch_status: StatusCode,
    ) -> (Result<Value, AgentError>, Vec<(String, Value)>) {
        use axum::{
            routing::{patch, post},
            Json, Router,
        };
        use std::sync::{Arc, Mutex};

        let calls = Arc::new(Mutex::new(Vec::new()));
        let patch_calls = calls.clone();
        let legacy_calls = calls.clone();
        let app = Router::new()
            .route(
                "/api/session/ses_QA",
                patch(move |Json(body): Json<Value>| async move {
                    patch_calls
                        .lock()
                        .unwrap()
                        .push(("PATCH".to_string(), body));
                    patch_status
                }),
            )
            .route(
                "/api/session/ses_QA/rename",
                post(move |Json(body): Json<Value>| async move {
                    legacy_calls
                        .lock()
                        .unwrap()
                        .push(("POST rename".to_string(), body));
                    StatusCode::NO_CONTENT
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = OpencodeClient::new(OpencodeEndpoint {
            url: format!("http://{}", listener.local_addr().unwrap()),
            password: None,
            version: None,
            pid: None,
        });
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let result = client.rename_session("ses_QA", "New title 日本語").await;
        task.abort();
        let recorded = calls.lock().unwrap().clone();
        (result, recorded)
    }

    #[tokio::test]
    async fn rename_uses_session_update_and_accepts_no_content() {
        let (result, calls) = rename_against_upstream(StatusCode::NO_CONTENT).await;
        assert_eq!(result.unwrap(), json!({ "success": true }));
        assert_eq!(
            calls,
            vec![("PATCH".into(), json!({ "title": "New title 日本語" }))]
        );
    }

    #[tokio::test]
    async fn rename_does_not_retry_rejected_or_ambiguous_updates() {
        for status in [
            StatusCode::NOT_FOUND,
            StatusCode::METHOD_NOT_ALLOWED,
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            let (result, calls) = rename_against_upstream(status).await;
            assert!(result.is_err());
            assert_eq!(calls.len(), 1);
        }
    }

    #[tokio::test]
    async fn session_operations_follow_the_2_0_15_http_contract() {
        use axum::{body::to_bytes, extract::Request, Json, Router};
        use std::sync::{Arc, Mutex};

        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let app = Router::new().fallback(move |request: Request| {
            let recorded = recorded.clone();
            async move {
                let method = request.method().to_string();
                let uri = request.uri().to_string();
                let bytes = to_bytes(request.into_body(), 4096).await.unwrap();
                let body = if bytes.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&bytes).unwrap()
                };
                recorded.lock().unwrap().push((method, uri, body));
                Json(json!({ "data": [] }))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = OpencodeClient::new(OpencodeEndpoint {
            url: format!("http://{}", listener.local_addr().unwrap()),
            password: None,
            version: None,
            pid: None,
        });
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        client
            .activate_skill("ses_QA", "review", Some(false))
            .await
            .unwrap();
        client.wait_session("ses_QA").await.unwrap();
        client.export_session("ses_QA", true).await.unwrap();
        client.clear_revert("ses_QA").await.unwrap();
        client
            .set_inbox_delivery("ses_QA", "msg_QA", "steer")
            .await
            .unwrap();
        client
            .set_session_permission_rules("ses_QA", &[])
            .await
            .unwrap();
        task.abort();
        let calls = calls.lock().unwrap();
        assert_eq!(
            *calls,
            vec![
                (
                    "POST".into(),
                    "/api/experimental/session/ses_QA/skill".into(),
                    json!({ "id": "review", "resume": false })
                ),
                (
                    "POST".into(),
                    "/api/experimental/session/ses_QA/wait".into(),
                    json!({})
                ),
                (
                    "GET".into(),
                    "/api/experimental/session/ses_QA/export?sanitize=true".into(),
                    Value::Null
                ),
                (
                    "DELETE".into(),
                    "/api/session/ses_QA/revert".into(),
                    Value::Null
                ),
                (
                    "PATCH".into(),
                    "/api/session/ses_QA/inbox/msg_QA".into(),
                    json!({ "delivery": "steer" })
                ),
                (
                    "PATCH".into(),
                    "/api/session/ses_QA".into(),
                    json!({ "permissions": [] })
                ),
            ]
        );
    }

    /// The URL these parameters produce, spelled exactly as it goes on the
    /// wire. `reqwest` does the encoding, so the test asks it.
    fn query_url<K, V>(path: &str, params: &[(K, V)]) -> String
    where
        K: AsRef<str> + serde::Serialize,
        V: AsRef<str> + serde::Serialize,
    {
        reqwest::Client::new()
            .get(format!("http://127.0.0.1:1{path}"))
            .query(params)
            .build()
            .expect("request builds")
            .url()
            .to_string()
    }

    #[test]
    fn a_directory_is_sent_as_the_deep_object_location() {
        let url = query_url(
            "/api/model",
            &location_query(Some("/home/dev/Work/muqun/app")),
        );
        assert!(
            url.contains("location%5Bdirectory%5D=%2Fhome%2Fdev%2FWork%2Fmuqun%2Fapp"),
            "expected location[directory], got {url}"
        );
        assert!(
            !url.contains("directory=%2Fhome") || url.contains("location%5Bdirectory%5D"),
            "a flat directory= is not a parameter these endpoints define: {url}"
        );
    }

    #[test]
    fn no_directory_means_no_location_parameter() {
        assert!(location_query(None).is_empty());
        assert!(location_query(Some("   ")).is_empty());
        let url = query_url("/api/model", &location_query(None));
        assert_eq!(url, "http://127.0.0.1:1/api/model");
    }

    #[test]
    fn a_vcs_diff_always_carries_its_required_mode() {
        let mut query = location_query(Some("/repo"));
        query.push(("mode".to_string(), "working".to_string()));
        let url = query_url("/api/vcs/diff", &query);
        assert!(url.contains("mode=working"), "got {url}");
        assert!(url.contains("location%5Bdirectory%5D=%2Frepo"), "got {url}");
    }

    #[test]
    fn messages_are_requested_newest_first_and_reversed_locally() {
        // `limit` counts from the start of the requested order, so the page has
        // to be `desc` for the tail of a long session to come back.
        let url = query_url(
            "/api/session/ses_1/message",
            &[("limit", "100"), ("order", "desc")],
        );
        assert!(url.contains("order=desc"), "got {url}");
        assert!(url.contains("limit=100"), "got {url}");
    }

    #[test]
    fn a_session_list_carries_every_filter_it_was_given() {
        let filter = SessionListFilter {
            parent_id: Some("null"),
            limit: Some(25),
            order: Some("desc"),
            search: Some("gateway"),
            cursor: Some("abc"),
        };
        let mut query: Vec<(String, String)> = vec![("directory".to_string(), "/repo".to_string())];
        if let Some(parent) = filter.parent_id {
            query.push(("parentID".to_string(), parent.to_string()));
        }
        if let Some(limit) = filter.limit {
            query.push(("limit".to_string(), limit.to_string()));
        }
        if let Some(order) = filter.order {
            query.push(("order".to_string(), order.to_string()));
        }
        if let Some(search) = filter.search {
            query.push(("search".to_string(), search.to_string()));
        }
        if let Some(cursor) = filter.cursor {
            query.push(("cursor".to_string(), cursor.to_string()));
        }
        let url = query_url("/api/session", &query);
        // `GET /api/session` is the one endpoint that takes a flat directory.
        assert!(url.contains("directory=%2Frepo"), "got {url}");
        assert!(
            url.contains("parentID=null"),
            "roots-only is a literal null: {url}"
        );
        assert!(url.contains("search=gateway"), "got {url}");
        assert!(url.contains("cursor=abc"), "got {url}");
    }

    /// A 502 must never be blank.
    ///
    /// OpenCode answers a directory that has been deleted with a bare 500 and
    /// an empty body, and the gateway relayed that as `Agent request failed:
    /// HTTP 500 Internal Server Error: ` -- nothing after the colon, for the
    /// user and for the log. When upstream will not say what went wrong, the
    /// message says what was asked and what came back.
    #[test]
    fn an_upstream_failure_with_no_body_still_says_what_happened() {
        let blank = empty_body_failure(500, "GET", "/api/vcs/diff");
        assert_eq!(blank, "OpenCode answered 500 to GET /api/vcs/diff");

        let with_route = empty_body_failure(503, "POST", "/api/worktree/refresh");
        assert!(with_route.contains("503"), "the status: {with_route}");
        assert!(
            with_route.contains("POST /api/worktree/refresh"),
            "the route: {with_route}"
        );
        assert!(!with_route.ends_with(": "), "and never a dangling colon");
    }

    /// The worktree routes take the project as the same deep-object
    /// `location` every catalog endpoint takes, not a flat `directory`.
    #[test]
    fn a_worktree_call_names_its_project_as_a_location() {
        let url = query_url("/api/worktree", &location_query(Some("/tmp/muqun-gw-wt")));
        assert!(
            url.contains("location%5Bdirectory%5D=%2Ftmp%2Fmuqun-gw-wt"),
            "got {url}"
        );
        assert!(
            !url.contains("directory=%2Ftmp") || url.contains("location%5Bdirectory%5D"),
            "a flat directory= is not what this endpoint reads: {url}"
        );
    }

    /// `Worktree.RemoveInput` requires `force`. Leaving it out is a 400 from
    /// OpenCode -- `Missing key at ["force"]` -- and not a default, so the
    /// body always carries it.
    #[test]
    fn a_worktree_removal_always_spells_out_force() {
        for force in [false, true] {
            let body = json!({ "directory": "/w/probe", "force": force });
            assert_eq!(body["directory"], "/w/probe");
            assert_eq!(body["force"], force);
            assert_eq!(
                body.as_object().unwrap().len(),
                2,
                "Worktree.RemoveInput declares additionalProperties:false"
            );
        }
    }

    /// A saved-permission list that is not scoped is every project's, so the
    /// parameter has to survive the trip.
    #[test]
    fn saved_permissions_are_scoped_to_one_project() {
        let url = query_url(
            "/api/permission/saved",
            &saved_permission_query(Some("cb4a45a3")),
        );
        assert!(url.contains("projectID=cb4a45a3"), "got {url}");

        assert!(saved_permission_query(None).is_empty());
        assert!(
            saved_permission_query(Some("  ")).is_empty(),
            "a blank project is not a project"
        );
    }

    #[test]
    fn a_model_ref_omits_the_variant_rather_than_sending_null() {
        let bare = model_ref_json(&crate::agents::domain::ModelRef {
            provider_id: "opencode".to_string(),
            model_id: "union-alpha".to_string(),
            variant: None,
        });
        assert_eq!(bare["providerID"], "opencode");
        assert_eq!(bare["id"], "union-alpha");
        assert!(
            bare.get("variant").is_none(),
            "Model.Ref declares additionalProperties:false and variant as a string"
        );

        let with_variant = model_ref_json(&crate::agents::domain::ModelRef {
            provider_id: "opencode".to_string(),
            model_id: "union-alpha".to_string(),
            variant: Some("thinking".to_string()),
        });
        assert_eq!(with_variant["variant"], "thinking");
    }

    #[tokio::test]
    async fn shell_get_output_and_delete_forward_location_directory() {
        use axum::{
            extract::{Path, Query},
            http::StatusCode,
            routing::{get, on, MethodFilter},
            Json, Router,
        };
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        let seen = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
        let rec_get = seen.clone();
        let rec_del = seen.clone();
        let rec_out = seen.clone();

        let app = Router::new()
            .route(
                "/api/shell/{id}",
                get(
                    move |Path(id): Path<String>, Query(q): Query<HashMap<String, String>>| {
                        let rec = rec_get.clone();
                        async move {
                            let loc = q.get("location[directory]").cloned();
                            rec.lock().unwrap().push((format!("GET {id}"), loc.clone()));
                            if loc.as_deref() != Some("/work/non-default") {
                                return (
                                    StatusCode::NOT_FOUND,
                                    Json(json!({"name": "Shell.NotFoundError"})),
                                );
                            }
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "data": { "id": id, "status": "exited", "command": "sleep 300" }
                                })),
                            )
                        }
                    },
                )
                .merge(on(
                    MethodFilter::DELETE,
                    move |Path(id): Path<String>, Query(q): Query<HashMap<String, String>>| {
                        let rec = rec_del.clone();
                        async move {
                            let loc = q.get("location[directory]").cloned();
                            rec.lock()
                                .unwrap()
                                .push((format!("DELETE {id}"), loc.clone()));
                            if loc.as_deref() != Some("/work/non-default") {
                                return StatusCode::NOT_FOUND;
                            }
                            StatusCode::NO_CONTENT
                        }
                    },
                )),
            )
            .route(
                "/api/shell/{id}/output",
                get(
                    move |Path(id): Path<String>, Query(q): Query<HashMap<String, String>>| {
                        let rec = rec_out.clone();
                        async move {
                            let loc = q.get("location[directory]").cloned();
                            rec.lock()
                                .unwrap()
                                .push((format!("OUTPUT {id}"), loc.clone()));
                            if loc.as_deref() != Some("/work/non-default") {
                                return (
                                    StatusCode::NOT_FOUND,
                                    Json(json!({"name": "Shell.NotFoundError"})),
                                );
                            }
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "data": { "output": "hello\n", "cursor": 6 }
                                })),
                            )
                        }
                    },
                ),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = OpencodeClient::new(OpencodeEndpoint {
            url: format!("http://{}", listener.local_addr().unwrap()),
            password: None,
            version: Some("2.5.1".into()),
            pid: None,
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let info = client
            .get_shell("sh_42", Some("/work/non-default"))
            .await
            .expect("location-scoped get_shell");
        assert_eq!(info["id"], "sh_42");

        let out = client
            .get_shell_output("sh_42", Some("/work/non-default"), Some(0), Some(1024))
            .await
            .expect("location-scoped get_shell_output");
        assert_eq!(out["output"], "hello\n");

        let killed = client
            .kill_shell("sh_42", Some("/work/non-default"))
            .await
            .expect("location-scoped kill_shell");
        assert_eq!(killed["id"], "sh_42");

        let calls = seen.lock().unwrap().clone();
        assert!(calls
            .iter()
            .all(|(_, loc)| loc.as_deref() == Some("/work/non-default")));
        assert!(calls.iter().any(|(op, _)| op == "DELETE sh_42"));
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_shell_terminates_surviving_child_even_when_delete_removes_record() {
        use axum::{
            extract::Path,
            http::StatusCode,
            routing::{get, on, MethodFilter},
            Json, Router,
        };
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep child");
        let child_pid = child.id();

        let deleted = Arc::new(AtomicBool::new(false));
        let deleted_get = deleted.clone();
        let deleted_del = deleted.clone();

        let app = Router::new().route(
            "/api/shell/{id}",
            get(move |Path(id): Path<String>| {
                let deleted = deleted_get.clone();
                async move {
                    // OpenCode 2.5.1 `Shell.remove` deletes the shell record immediately
                    // on DELETE, so post-delete GET returns 404 even if the OS child lived.
                    if deleted.load(Ordering::SeqCst) {
                        return (
                            StatusCode::NOT_FOUND,
                            Json(json!({"name": "Shell.NotFoundError"})),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "data": {
                                "id": id,
                                "status": "running",
                                "pid": child_pid,
                                "command": "sleep 60"
                            }
                        })),
                    )
                }
            })
            .merge(on(MethodFilter::DELETE, move |Path(_id): Path<String>| {
                let deleted = deleted_del.clone();
                async move {
                    deleted.store(true, Ordering::SeqCst);
                    StatusCode::NO_CONTENT
                }
            })),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = OpencodeClient::new(OpencodeEndpoint {
            url: format!("http://{}", listener.local_addr().unwrap()),
            password: None,
            version: Some("2.5.1".into()),
            // Current test process is the parent of `child_pid`.
            pid: Some(std::process::id()),
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        // Reap the child asynchronously as soon as it receives SIGTERM so it
        // transitions cleanly rather than remaining an unreaped child of ours.
        let waiter = tokio::task::spawn_blocking(move || child.wait());

        let result = client
            .kill_shell("sh_live", Some("/work/project"))
            .await
            .expect("kill_shell must terminate surviving child");
        assert!(
            matches!(result["status"].as_str(), Some("stopped" | "gone")),
            "unexpected result: {result}"
        );
        let status = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("child exited promptly")
            .expect("join")
            .expect("wait");
        assert!(!status.success(), "sleep should have been terminated");
        server.abort();
    }

    #[test]
    fn humanize_opencode_http_error_replaces_raw_schema_and_worktree_json_with_clean_codes() {
        let missing_project = r#"HTTP 400 Bad Request: {"_tag":"InvalidRequestError","message":"Missing key\n  at [\"projectID\"]","kind":"Query"}"#;
        let (status, code, msg) =
            humanize_opencode_http_error(missing_project, Some("worktree")).expect("classified");
        assert_eq!(status, 400);
        assert_eq!(code, "invalid_worktree_request");
        assert!(!msg.contains('{') && !msg.contains("_tag"), "got: {msg}");

        let (gen_status, gen_code, gen_msg) =
            humanize_opencode_http_error(missing_project, None).expect("generic classified");
        assert_eq!(gen_status, 400);
        assert_eq!(gen_code, "invalid_request");
        assert!(!gen_msg.contains('{'), "got: {gen_msg}");

        let main_root = r#"HTTP 400 Bad Request: {"name":"WorktreeError","data":{"message":"Invalid worktree directory: /repo"}}"#;
        let (s2, c2, m2) =
            humanize_opencode_http_error(main_root, Some("worktree")).expect("invalid dir");
        assert_eq!((s2, c2.as_str()), (400, "worktree_invalid_directory"));
        assert!(!m2.contains('{'));

        let exists = r#"HTTP 400 Bad Request: {"name":"WorktreeError","data":{"message":"Worktree destination already exists: /wt/feat"}}"#;
        let (s3, c3, m3) =
            humanize_opencode_http_error(exists, Some("worktree")).expect("already exists");
        assert_eq!((s3, c3.as_str()), (409, "worktree_already_exists"));
        assert!(!m3.contains('{'));
    }

    #[tokio::test]
    async fn kill_shell_cancels_opencode_background_job_and_prestages_hidden_user_stop_notice() {
        use axum::{
            extract::Path,
            http::StatusCode,
            routing::{get, on, post, MethodFilter},
            Json, Router,
        };
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        };

        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let synthetic_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let cancelled_sh_bg = Arc::new(AtomicBool::new(false));
        let cancelled_sh_teardown = Arc::new(AtomicBool::new(false));

        let ev_get_shell = events.clone();
        let ev_del_shell = events.clone();
        let c_bg_shell = cancelled_sh_bg.clone();
        let c_td_shell = cancelled_sh_teardown.clone();

        let c_bg_jobs = cancelled_sh_bg.clone();
        let c_td_jobs = cancelled_sh_teardown.clone();

        let ev_cancel = events.clone();
        let c_bg_cancel = cancelled_sh_bg.clone();
        let c_td_cancel = cancelled_sh_teardown.clone();

        let ev_syn = events.clone();
        let syn_bodies = synthetic_bodies.clone();
        let syn_inbox = synthetic_bodies.clone();

        let app = Router::new()
            .route(
                "/api/shell/{id}",
                get(move |Path(id): Path<String>| {
                    let ev = ev_get_shell.clone();
                    let c_bg = c_bg_shell.clone();
                    let c_td = c_td_shell.clone();
                    async move {
                        ev.lock().unwrap().push(format!("GET_SHELL {id}"));
                        let is_killed = match id.as_str() {
                            "sh_bg" => c_bg.load(Ordering::SeqCst),
                            "sh_teardown" => c_td.load(Ordering::SeqCst),
                            _ => false,
                        };
                        (
                            StatusCode::OK,
                            Json(json!({
                                "data": {
                                    "id": id,
                                    "status": if is_killed { "killed" } else { "running" },
                                    "command": "sleep 400",
                                    "metadata": {
                                        "sessionID": "ses_primes",
                                        "background": true
                                    }
                                }
                            })),
                        )
                    }
                })
                .merge(on(MethodFilter::DELETE, move |Path(id): Path<String>| {
                    let ev = ev_del_shell.clone();
                    async move {
                        ev.lock().unwrap().push(format!("DELETE_SHELL {id}"));
                        StatusCode::NO_CONTENT
                    }
                })),
            )
            .route(
                "/api/experimental/job",
                get(move || {
                    let c_bg = c_bg_jobs.clone();
                    let c_td = c_td_jobs.clone();
                    async move {
                        let mut jobs = Vec::new();
                        if !c_bg.load(Ordering::SeqCst) {
                            jobs.push(json!({
                                "id": "sh_bg",
                                "kind": "shell",
                                "sessionID": "ses_primes",
                                "status": "running",
                                "shellID": "sh_bg",
                                "command": "sleep 400",
                                "time": { "started": 1_700_000_000_000u64 }
                            }));
                        }
                        if !c_td.load(Ordering::SeqCst) {
                            jobs.push(json!({
                                "id": "sh_teardown",
                                "kind": "shell",
                                "sessionID": "ses_primes",
                                "status": "running",
                                "shellID": "sh_teardown",
                                "command": "sleep 400",
                                "time": { "started": 1_700_000_000_000u64 }
                            }));
                        }
                        Json(json!({ "data": jobs }))
                    }
                }),
            )
            .route(
                "/api/experimental/job/{id}/cancel",
                post(move |Path(id): Path<String>| {
                    let ev = ev_cancel.clone();
                    let c_bg = c_bg_cancel.clone();
                    let c_td = c_td_cancel.clone();
                    async move {
                        ev.lock().unwrap().push(format!("CANCEL_JOB {id}"));
                        match id.as_str() {
                            "sh_bg" => c_bg.store(true, Ordering::SeqCst),
                            "sh_teardown" => c_td.store(true, Ordering::SeqCst),
                            _ => {}
                        }
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route(
                "/api/session/{session_id}/synthetic",
                post(
                    move |Path(session_id): Path<String>, Json(body): Json<Value>| {
                        let ev = ev_syn.clone();
                        let bodies = syn_bodies.clone();
                        async move {
                            ev.lock().unwrap().push(format!("SYNTHETIC {session_id}"));
                            bodies.lock().unwrap().push(body.clone());
                            Json(json!({
                                "data": {
                                    "id": "msg_syn_1",
                                    "sessionID": session_id,
                                    "type": "synthetic",
                                    "delivery": "steer",
                                    "payload": body
                                }
                            }))
                        }
                    },
                ),
            )
            .route(
                "/api/session/{session_id}/inbox",
                get(move |Path(_session_id): Path<String>| {
                    let bodies = syn_inbox.clone();
                    async move {
                        let mut items = vec![json!({
                            "id": "msg_user_1",
                            "type": "user",
                            "delivery": "queue",
                            "payload": { "text": "real user prompt" }
                        })];
                        for (idx, b) in bodies.lock().unwrap().iter().enumerate() {
                            items.push(json!({
                                "id": format!("msg_syn_{idx}"),
                                "type": "synthetic",
                                "delivery": "steer",
                                "payload": b
                            }));
                        }
                        Json(json!({ "data": items }))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = OpencodeClient::new(OpencodeEndpoint {
            url: format!("http://{}", listener.local_addr().unwrap()),
            password: None,
            version: Some("2.5.1".into()),
            pid: None,
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // 1. User-initiated stop: pre-stages hidden synthetic steer notice BEFORE
        //    cancelling the background job, and avoids DELETE /api/shell/{id}
        //    so OpenCode never raises `Shell.NotFoundError`.
        let stopped = client
            .kill_shell_with_options(
                "sh_bg",
                Some("/work/project"),
                ShellKillOptions {
                    session_id: None,
                    notify_user_stop: true,
                },
            )
            .await
            .expect("user stop via background job cancel");
        assert_eq!(stopped["status"], "killed");

        let recorded = events.lock().unwrap().clone();
        let syn_pos = recorded
            .iter()
            .position(|e| e == "SYNTHETIC ses_primes")
            .expect("synthetic notice must be sent");
        let cancel_pos = recorded
            .iter()
            .position(|e| e == "CANCEL_JOB sh_bg")
            .expect("job cancel must be sent");
        assert!(
            syn_pos < cancel_pos,
            "synthetic steer notice must be admitted before job cancel wakes the session: {recorded:?}"
        );
        assert!(
            !recorded.iter().any(|e| e == "DELETE_SHELL sh_bg"),
            "DELETE /api/shell/sh_bg must not be called when job.cancel stopped the shell: {recorded:?}"
        );

        let bodies = synthetic_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["delivery"], "steer");
        assert_eq!(bodies[0]["resume"], false);
        assert_eq!(
            bodies[0]["metadata"]["source"],
            super::super::mapper::HIDDEN_SHELL_STOP_SOURCE
        );
        assert_eq!(bodies[0]["metadata"]["hidden"], true);
        let reminder = bodies[0]["text"].as_str().unwrap_or_default();
        assert!(reminder.contains("sleep 400") && reminder.contains("sh_bg"));
        assert!(reminder.contains("do not restart"));

        // Hidden synthetic reminder is filtered out of client inbox reads.
        let visible_inbox = client.get_inbox("ses_primes").await.expect("get_inbox");
        assert_eq!(visible_inbox.len(), 1);
        assert_eq!(visible_inbox[0]["id"], "msg_user_1");

        // 2. Automated sub-task teardown (`notify_user_stop: false`): cancels the
        //    job without injecting a user-stop synthetic message.
        let torn_down = client
            .kill_shell_with_options(
                "sh_teardown",
                Some("/work/project"),
                ShellKillOptions {
                    session_id: Some("ses_primes"),
                    notify_user_stop: false,
                },
            )
            .await
            .expect("internal teardown shell stop");
        assert_eq!(torn_down["status"], "killed");
        assert_eq!(
            synthetic_bodies.lock().unwrap().len(),
            1,
            "automated teardown must not inject user-stop synthetic notices"
        );

        server.abort();
    }
}
