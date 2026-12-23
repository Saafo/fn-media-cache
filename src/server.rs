use std::{
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, atomic::Ordering},
    task::Poll,
    time::Instant,
};

use axum::{
    Json, Router,
    body::{Body, HttpBody, to_bytes},
    extract::{ConnectInfo, DefaultBodyLimit, Path, State},
    http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{StreamExt, TryStreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use crate::{
    engine::Engine,
    local_history,
    protocol::{
        Range, Source, clean_headers, parse_content_range, parse_range, strong_etag, text_header,
    },
    transfers::PlaybackRange,
};

pub fn proxy_router(engine: Arc<Engine>) -> Router {
    Router::new().fallback(proxy).with_state(engine)
}

pub fn admin_router(engine: Arc<Engine>) -> Router {
    let api = Router::new()
        .route("/stats", get(stats))
        .route("/connection", get(connection).post(update_connection))
        .route("/qr-ticket", post(issue_qr_ticket))
        .route("/observations", get(observations))
        .route("/proxy-requests", get(proxy_requests))
        .route("/progress-events", get(progress_events))
        .route("/routes", get(routes))
        .route("/routes/probe", post(probe_routes))
        .route("/sessions", get(sessions))
        .route("/sessions/refresh", post(refresh_sessions))
        .route("/diagnostics", get(diagnostics))
        .route("/library/search", post(library_search))
        .route("/library/browse", post(library_browse))
        .route("/library/series", post(library_series))
        .route("/library/download", post(library_download))
        .route("/automation", get(automation))
        .route("/automation/policy", post(save_policy))
        .route(
            "/automation/prevent-idle-sleep",
            get(prevent_idle_sleep).post(save_prevent_idle_sleep),
        )
        .route("/managed/retention", post(retention))
        .route("/observations/{id}/probe", post(probe))
        .route("/downloads", get(downloads).post(enqueue))
        .route("/downloads/{id}/cache-samples", post(cache_samples))
        .route("/downloads/{id}/{action}", post(control))
        .route_layer(middleware::from_fn_with_state(engine.clone(), authorize));
    Router::new()
        .route("/", get(index))
        .route("/assets/app.js", get(app_script))
        .route("/assets/app.css", get(app_stylesheet))
        .route("/licenses.txt", get(app_licenses))
        .route("/health", get(health))
        .route("/api/login", post(login))
        .nest("/api", api)
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(engine)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right.iter())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

async fn health(State(engine): State<Arc<Engine>>) -> Json<serde_json::Value> {
    let passcode_enabled = engine.live_auth.read().unwrap().passcode.is_some();
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "passcode_enabled": passcode_enabled,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginRequest {
    passcode: Option<String>,
    ticket: Option<String>,
}

async fn login(State(engine): State<Arc<Engine>>, Json(input): Json<LoginRequest>) -> Response {
    let now = Instant::now();
    {
        let mut limiter = engine.login_limiter.lock().unwrap();
        if limiter.check_locked(now) {
            return (StatusCode::TOO_MANY_REQUESTS, "尝试次数过多，请稍后再试").into_response();
        }
    }
    let live_auth = engine.live_auth.read().unwrap().clone();
    let matched_token = if let Some(ticket) = input.ticket.as_deref().map(str::trim) {
        if let Some(web_token) = live_auth.web_token.as_deref()
            && engine
                .qr_tickets
                .lock()
                .unwrap()
                .redeem(ticket, web_token, now)
        {
            Some(web_token.to_owned())
        } else {
            None
        }
    } else if let Some(supplied) = input.passcode.as_deref().map(str::trim) {
        if let (Some(expected), Some(web_token)) = (
            live_auth.passcode.as_deref(),
            live_auth.web_token.as_deref(),
        ) && constant_time_eq(supplied.as_bytes(), expected.as_bytes())
        {
            Some(web_token.to_owned())
        } else if constant_time_eq(supplied.as_bytes(), engine.token.as_bytes()) {
            Some(engine.token.clone())
        } else {
            None
        }
    } else {
        None
    };
    let Some(token) = matched_token else {
        engine.login_limiter.lock().unwrap().record_failure(now);
        let message = if input.ticket.is_some() {
            "二维码已失效，请重新扫码或输入密码"
        } else {
            "访问密码无效"
        };
        return (StatusCode::UNAUTHORIZED, message).into_response();
    };
    engine.login_limiter.lock().unwrap().clear();
    let mut response = Json(json!({ "ok": true, "token": token })).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn issue_qr_ticket(State(engine): State<Arc<Engine>>) -> Response {
    let Some(web_token) = engine.live_auth.read().unwrap().web_token.clone() else {
        return (StatusCode::BAD_REQUEST, "未设置手机管理密码").into_response();
    };
    let (ticket, expires_in_seconds) = engine
        .qr_tickets
        .lock()
        .unwrap()
        .issue(web_token, Instant::now());
    Json(json!({
        "ticket": ticket,
        "expires_in_seconds": expires_in_seconds,
    }))
    .into_response()
}

async fn authorize(
    State(engine): State<Arc<Engine>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let expected = format!("Bearer {}", engine.token);
    let supplied = request
        .headers()
        .get(header::AUTHORIZATION)
        .map(|h| h.as_bytes())
        .unwrap_or_default();
    let matches_admin = constant_time_eq(supplied, expected.as_bytes());
    let matches_web = engine
        .live_auth
        .read()
        .unwrap()
        .web_token
        .as_deref()
        .is_some_and(|token| {
            let expected_web = format!("Bearer {token}");
            constant_time_eq(supplied, expected_web.as_bytes())
        });
    if !matches_admin && !matches_web {
        return (StatusCode::UNAUTHORIZED, "management token required").into_response();
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn index() -> Response {
    let mut response = Html(include_str!("../desktop/dist/index.html")).into_response();
    response.headers_mut().insert("content-security-policy", HeaderValue::from_static("default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'"));
    response.headers_mut().insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn app_script() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        include_str!("../desktop/dist/assets/app.js"),
    )
        .into_response()
}

async fn app_stylesheet() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        include_str!("../desktop/dist/assets/app.css"),
    )
        .into_response()
}

async fn app_licenses() -> Response {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        include_str!("../desktop/dist/licenses.txt"),
    )
        .into_response()
}

async fn diagnostics(State(engine): State<Arc<Engine>>) -> ApiResult<serde_json::Value> {
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for row in engine.store.list().map_err(catalog_error)? {
        *counts.entry(row.state).or_default() += 1;
    }
    let logs = engine.config.data_dir.join("logs/service.log");
    Ok(Json(
        json!({"version":env!("CARGO_PKG_VERSION"),"downloads":counts,"playing":engine.playing(),
        "log_bytes":std::fs::metadata(logs).map(|m|m.len()).unwrap_or(0),"log_max_bytes":engine.config.log_max_bytes,"log_keep_files":engine.config.log_keep_files}),
    ))
}

async fn refresh_sessions(State(engine): State<Arc<Engine>>) -> ApiResult<serde_json::Value> {
    engine
        .store
        .db
        .lock()
        .unwrap()
        .execute("UPDATE sessions SET checked_at=0", [])
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "cannot refresh sessions"))?;
    engine.refresh_sessions().await.map_err(catalog_error)?;
    Ok(Json(json!({"ok":true})))
}

async fn connection(State(engine): State<Arc<Engine>>) -> Json<crate::engine::ConnectionInfo> {
    Json(engine.connection_info())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnectionUpdate {
    upstream_alternates: Vec<String>,
    admin_passcode: Option<String>,
}

async fn update_connection(
    State(engine): State<Arc<Engine>>,
    headers: HeaderMap,
    Json(input): Json<ConnectionUpdate>,
) -> Response {
    let expected_admin = format!("Bearer {}", engine.token);
    let supplied = headers
        .get(header::AUTHORIZATION)
        .map(|h| h.as_bytes())
        .unwrap_or_default();
    let is_admin_token = constant_time_eq(supplied, expected_admin.as_bytes());
    match engine.update_connection(input.upstream_alternates, input.admin_passcode) {
        Ok((connection, web_token, passcode_changed)) => {
            let token = if passcode_changed && !is_admin_token {
                web_token
            } else {
                None
            };
            let mut body = json!({ "connection": connection });
            if let Some(token) = token {
                body["token"] = json!(token);
            }
            Json(body).into_response()
        }
        Err(crate::engine::ConnectionError::Invalid(message)) => {
            (StatusCode::BAD_REQUEST, message).into_response()
        }
        Err(crate::engine::ConnectionError::Storage) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "无法保存连接配置").into_response()
        }
    }
}

async fn stats(State(engine): State<Arc<Engine>>) -> Json<serde_json::Value> {
    let c = &engine.counters;
    let (playback_totals, playback) = engine.transfers.playback();
    let playback_recent_24h = engine.transfers.playback_recent_24h();
    Json(
        json!({ "upstream_outage": engine.client.outage(), "requests": c.requests.load(Ordering::Relaxed), "cache_hits": c.cache_hits.load(Ordering::Relaxed),
        "origin_bytes": c.origin_bytes.load(Ordering::Relaxed), "cache_bytes": c.cache_bytes.load(Ordering::Relaxed),
        "external_redirects": c.external_redirects.load(Ordering::Relaxed), "max_cache_bytes": engine.cache_limit(),
        "playback_totals": playback_totals, "playback_recent_24h": playback_recent_24h, "playback": playback }),
    )
}

async fn observations(State(engine): State<Arc<Engine>>) -> Json<serde_json::Value> {
    Json(json!(*engine.observations.lock().unwrap()))
}

async fn proxy_requests(
    State(engine): State<Arc<Engine>>,
) -> Json<Vec<crate::proxy_requests::ProxyRequest>> {
    Json(engine.proxy_requests.lock().unwrap().snapshot())
}

async fn progress_events(State(engine): State<Arc<Engine>>) -> Json<serde_json::Value> {
    Json(json!(*engine.progress_events.lock().unwrap()))
}

async fn routes(State(engine): State<Arc<Engine>>) -> Json<crate::routes::RouteStatus> {
    Json(engine.routes.status())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteProbe {
    download_id: Option<String>,
}

async fn probe_routes(
    State(engine): State<Arc<Engine>>,
    Json(input): Json<RouteProbe>,
) -> ApiResult<crate::routes::RouteStatus> {
    let source = if let Some(id) = input.download_id {
        engine
            .store
            .get(&id)
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "cannot read source"))?
            .map(|item| item.source)
    } else {
        let observed = engine
            .observations
            .lock()
            .unwrap()
            .iter()
            .find(|item| item.cacheable && crate::fntv::media_guid(&item.source).is_some())
            .map(|item| item.source.clone());
        match observed {
            Some(source) => Some(source),
            None => engine
                .store
                .list()
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "cannot read sources"))?
                .into_iter()
                .find(|item| crate::fntv::media_guid(&item.source).is_some())
                .map(|item| item.source),
        }
    }
    .ok_or((
        StatusCode::CONFLICT,
        "play a native FN video through the proxy first",
    ))?;
    engine.refresh_routes(&source).await.map(Json).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "route measurement requires a native FN single-file source",
        )
    })
}

type ApiResult<T> = Result<Json<T>, (StatusCode, &'static str)>;

fn catalog_error(_: anyhow::Error) -> (StatusCode, &'static str) {
    (
        StatusCode::BAD_GATEWAY,
        "catalog request failed; check session and native media availability",
    )
}

async fn sessions(State(engine): State<Arc<Engine>>) -> ApiResult<Vec<crate::library::Session>> {
    let mut seen = std::collections::HashSet::new();
    engine
        .store
        .sessions()
        .map(|sessions| {
            Json(
                sessions
                    .into_iter()
                    .filter(|session| {
                        seen.insert(
                            session
                                .account_key
                                .clone()
                                .unwrap_or_else(|| session.id.clone()),
                        )
                    })
                    .collect(),
            )
        })
        .map_err(catalog_error)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogQuery {
    session_id: Option<String>,
    query: Option<String>,
    item_guid: Option<String>,
    page: Option<u64>,
}

async fn library_search(
    State(engine): State<Arc<Engine>>,
    Json(input): Json<CatalogQuery>,
) -> ApiResult<crate::library::CatalogPage> {
    let session = engine
        .session(input.session_id.as_deref())
        .map_err(catalog_error)?;
    engine
        .catalog_search(
            &session,
            input.query.as_deref().unwrap_or(""),
            input.page.unwrap_or(1),
        )
        .await
        .map(Json)
        .map_err(catalog_error)
}

async fn library_browse(
    State(engine): State<Arc<Engine>>,
    Json(input): Json<CatalogQuery>,
) -> ApiResult<crate::library::CatalogPage> {
    let session = engine
        .session(input.session_id.as_deref())
        .map_err(catalog_error)?;
    let guid = input
        .item_guid
        .ok_or((StatusCode::BAD_REQUEST, "item_guid required"))?;
    engine
        .catalog_children(&session, &guid, input.page.unwrap_or(1))
        .await
        .map(Json)
        .map_err(catalog_error)
}

async fn library_series(
    State(engine): State<Arc<Engine>>,
    Json(input): Json<CatalogQuery>,
) -> ApiResult<crate::library::MediaItem> {
    let session = engine
        .session(input.session_id.as_deref())
        .map_err(catalog_error)?;
    let guid = input
        .item_guid
        .ok_or((StatusCode::BAD_REQUEST, "season item_guid required"))?;
    let season = engine
        .catalog_item(&session, &guid)
        .await
        .map_err(catalog_error)?;
    if season.kind != "Season" || season.guid != guid {
        return Err((StatusCode::BAD_REQUEST, "expected a season"));
    }
    let series = engine
        .catalog_item(&session, &season.parent_guid)
        .await
        .map_err(catalog_error)?;
    if series.kind != "TV" || series.guid != season.parent_guid {
        return Err((StatusCode::BAD_REQUEST, "expected the parent series"));
    }
    Ok(Json(series))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    session_id: Option<String>,
    item_guids: Vec<String>,
    #[serde(default)]
    paused: bool,
}

async fn library_download(
    State(engine): State<Arc<Engine>>,
    Json(input): Json<Selection>,
) -> ApiResult<serde_json::Value> {
    if input.item_guids.is_empty() || input.item_guids.len() > 20 {
        return Err((
            StatusCode::BAD_REQUEST,
            "select between 1 and 20 individual items",
        ));
    }
    let session = engine
        .session(input.session_id.as_deref())
        .map_err(catalog_error)?;
    let mut results = vec![];
    for guid in input.item_guids {
        match engine.queue_catalog_item(&session,&guid,None,input.paused).await {
            Ok(Some(id))=>results.push(json!({"item_guid":guid,"id":id,"ok":true})),
            Ok(None) | Err(_)=>results.push(json!({"item_guid":guid,"ok":false,"error":"无法取得可缓存的原始文件，请检查会话与权限"})),
        }
    }
    Ok(Json(json!({"results":results})))
}

async fn automation(State(engine): State<Arc<Engine>>) -> ApiResult<serde_json::Value> {
    let policy = engine.policy.read().unwrap().clone();
    let managed = engine.store.managed().map_err(catalog_error)?;
    Ok(Json(json!({
        "policy": policy,
        "managed": managed,
        "playing": engine.playing(),
        "downloads_yielding": engine.downloads_yielding(),
        "prevent_idle_sleep_supported": crate::power::SUPPORTED,
        "cross_season_cleanup_supported": true,
        "optional_retention_supported": true,
        "playback_range_cache_supported": true,
        "cache_limit_bytes": engine.cache_limit()
    })))
}

async fn save_policy(
    State(engine): State<Arc<Engine>>,
    Json(input): Json<serde_json::Value>,
) -> ApiResult<serde_json::Value> {
    let changes_sleep = input.get("prevent_idle_sleep").is_some();
    let mut policy: crate::scheduler::Policy = serde_json::from_value(input).map_err(|_| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid automation policy",
        )
    })?;
    policy.validate().map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "configuration value is out of range",
        )
    })?;
    {
        let mut active = engine.policy.write().unwrap();
        if !changes_sleep {
            policy.prevent_idle_sleep = active.prevent_idle_sleep;
        }
        let clear = active.local_history != policy.local_history || policy.incognito;
        engine
            .store
            .save_policy(&policy, clear)
            .map_err(catalog_error)?;
        if clear {
            engine.progress_events.lock().unwrap().clear();
            engine.history_metadata.clear();
        }
        if clear || !policy.prevent_idle_sleep {
            engine.power.clear_reports();
        }
        if clear || !policy.tracks_watch_time() {
            *engine.watch_time.lock().unwrap() = Default::default();
        }
        if policy.incognito {
            engine.observations.lock().unwrap().clear();
            engine.proxy_requests.lock().unwrap().clear();
            engine.transfers.clear_playback();
        } else if policy.local_history {
            engine
                .observations
                .lock()
                .unwrap()
                .retain(|item| crate::privacy::endpoint(&item.path) != Some("play/list"));
        }
        *active = policy;
    }
    engine.scheduler_wake.notify_one();
    Ok(Json(json!({"ok":true})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdleSleepPreference {
    enabled: bool,
}

async fn prevent_idle_sleep(State(engine): State<Arc<Engine>>) -> ApiResult<serde_json::Value> {
    let enabled = engine.policy.read().unwrap().prevent_idle_sleep;
    Ok(Json(json!({ "enabled": enabled })))
}

async fn save_prevent_idle_sleep(
    State(engine): State<Arc<Engine>>,
    Json(input): Json<IdleSleepPreference>,
) -> ApiResult<serde_json::Value> {
    let mut active = engine.policy.write().unwrap();
    if input.enabled != active.prevent_idle_sleep {
        let mut policy = active.clone();
        policy.prevent_idle_sleep = input.enabled;
        engine
            .store
            .save_policy(&policy, false)
            .map_err(catalog_error)?;
        if !input.enabled {
            engine.power.clear_reports();
        }
        *active = policy;
    }
    Ok(Json(json!({ "enabled": active.prevent_idle_sleep })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Retention {
    session_id: String,
    item_guid: String,
    keep: Option<bool>,
    completed: Option<bool>,
}

async fn retention(
    State(engine): State<Arc<Engine>>,
    Json(input): Json<Retention>,
) -> ApiResult<serde_json::Value> {
    if input.keep.is_none() && input.completed.is_none() {
        return Err((StatusCode::BAD_REQUEST, "retention action required"));
    }
    engine
        .store
        .set_retention(
            &input.session_id,
            &input.item_guid,
            input.keep,
            input.completed,
            crate::scheduler::now(),
        )
        .map_err(|_| {
            (
                StatusCode::CONFLICT,
                "item missing or cleanup already in progress",
            )
        })?;
    engine.scheduler_wake.notify_one();
    Ok(Json(json!({"ok":true})))
}

async fn downloads(
    State(engine): State<Arc<Engine>>,
) -> ApiResult<Vec<crate::transfers::DownloadView>> {
    let yielding = engine.downloads_yielding();
    engine
        .store
        .list()
        .map(|items| {
            Json(
                items
                    .into_iter()
                    .map(|item| engine.transfers.download_view(item, yielding))
                    .collect(),
            )
        })
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "cannot read queue"))
}

async fn probe(
    State(engine): State<Arc<Engine>>,
    Path(id): Path<String>,
) -> ApiResult<crate::probe::ProbeResult> {
    let (source, progress) = {
        let observations = engine.observations.lock().unwrap();
        let source = observations
            .iter()
            .find(|item| item.id == id && item.cacheable)
            .map(|item| item.source.clone())
            .ok_or((
                StatusCode::NOT_FOUND,
                "media observation no longer available",
            ))?;
        let progress = observations
            .iter()
            .find(|item| item.source.display_path() == "/v/api/v1/play/list")
            .map(|item| item.source.clone());
        (source, progress)
    };
    engine
        .probe(&source, progress.as_ref())
        .await
        .map(Json)
        .map_err(|error| {
            crate::event!("bounded probe {} failed: {}", &id[..12], error);
            (
                StatusCode::BAD_GATEWAY,
                "bounded range probe failed; no complete download was started",
            )
        })
}

async fn cache_samples(
    State(engine): State<Arc<Engine>>,
    Path(id): Path<String>,
) -> ApiResult<crate::segments::SampleCacheResult> {
    let _guard = engine.transfers.file_gate(&id).read_owned().await;
    let item = engine
        .store
        .get(&id)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "cannot read source"))?
        .ok_or((StatusCode::NOT_FOUND, "download source not found"))?;
    if matches!(item.state.as_str(), "deleting" | "removed") {
        return Err((
            StatusCode::CONFLICT,
            "cache is being deleted; enqueue it again first",
        ));
    }
    engine
        .cache_samples(&item.source)
        .await
        .map(Json)
        .map_err(|error| {
            crate::event!("sample cache {} failed: {}", &id[..12], error);
            (StatusCode::BAD_GATEWAY, "bounded sample caching failed")
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Enqueue {
    observation_id: String,
    #[serde(default)]
    paused: bool,
}

async fn enqueue(
    State(engine): State<Arc<Engine>>,
    Json(input): Json<Enqueue>,
) -> ApiResult<serde_json::Value> {
    let source = engine
        .observations
        .lock()
        .unwrap()
        .iter()
        .find(|o| o.id == input.observation_id && o.cacheable)
        .map(|o| o.source.clone())
        .ok_or((
            StatusCode::BAD_REQUEST,
            "observe a directly served media request first",
        ))?;
    let id = engine
        .store
        .enqueue(&source, input.paused)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "cannot save download"))?;
    crate::event!("download {} saved paused={}", &id[..12], input.paused);
    engine.wake.notify_one();
    Ok(Json(json!({"id": id})))
}

async fn control(
    State(engine): State<Arc<Engine>>,
    Path((id, action)): Path<(String, String)>,
) -> ApiResult<serde_json::Value> {
    if ["cancel", "delete", "up", "down", "first"].contains(&action.as_str()) {
        let changed = match action.as_str() {
            "cancel" => engine.store.cancel(&id),
            "delete" => engine.store.request_delete(&id),
            _ => engine.store.reorder(&id, &action),
        }
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "cannot update task"))?;
        if !changed {
            return Err((
                StatusCode::CONFLICT,
                "task is missing or cannot enter that state",
            ));
        }
        engine.wake.notify_one();
        engine.scheduler_wake.notify_one();
        crate::event!("download {} command={}", &id[..id.len().min(12)], action);
        return Ok(Json(json!({"ok":true})));
    }
    let resume = match action.as_str() {
        "resume" => true,
        "pause" => false,
        _ => return Err((StatusCode::NOT_FOUND, "unknown action")),
    };
    let changed = engine
        .store
        .command(&id, resume)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "cannot update download"))?;
    if !changed {
        return Err((
            StatusCode::CONFLICT,
            "download does not exist or cannot enter that state",
        ));
    }
    crate::event!("download {} command={}", &id[..id.len().min(12)], action);
    engine.wake.notify_one();
    Ok(Json(json!({"ok": true})))
}

async fn proxy(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request<Body>,
) -> Response {
    let client_ip = peer.ip().to_canonical();
    let pending = {
        let policy = engine.policy.read().unwrap();
        (!policy.incognito).then(|| {
            crate::proxy_requests::History::start(
                &engine.proxy_requests,
                request.method(),
                request.uri().path(),
                client_ip,
            )
        })
    };
    let target = request
        .uri()
        .path_and_query()
        .map(|v| v.as_str())
        .unwrap_or("/");
    let source = Source::new(&engine.config.upstream, target, request.headers());
    let is_get = request.method() == Method::GET;
    let media_target = target.starts_with("/v/api/v1/media/range/")
        || crate::protocol::media_candidate(&HeaderMap::new(), target);
    let trace = (is_get && !engine.policy.read().unwrap().incognito).then(|| {
        crate::media_trace::Request::new(request.headers(), engine.transfers.playback_generation())
    });
    let lease = is_get.then(|| {
        let mut file_source = source.clone();
        file_source.target = file_source
            .target
            .split('?')
            .next()
            .unwrap_or("/")
            .to_owned();
        let playback = target.starts_with("/v/api/v1/media/")
            || crate::protocol::media_candidate(&HeaderMap::new(), target);
        engine.cache_lease(file_source.cache_id(), playback)
    });
    let interactive = is_get
        && !request.headers().contains_key("x-fn-media-cache-only")
        && crate::fntv::media_guid(&source).is_some()
        && !engine.policy.read().unwrap().incognito;
    if interactive && let Ok(Some(job)) = engine.store.get_for_source(&source) {
        engine.prefer_playing(&job.id);
    }
    let response = proxy_inner(engine.clone(), request, client_ip).await;
    if let Some(pending) = pending {
        pending.finish(&response);
    }
    if target_is_api(&source)
        && response.status().is_success()
        && !response.headers().contains_key("x-fn-media-cache-privacy")
    {
        let _ = engine.store.save_session(&source);
        engine.scheduler_wake.notify_one();
    }
    if let Some(lease) = lease {
        let media = response.status().is_success()
            && crate::protocol::media_candidate(response.headers(), &source.target);
        let policy = engine.policy.read().unwrap();
        let mut trace = trace
            .filter(|_| (media || media_target) && !policy.incognito)
            .map(|trace| trace.response(engine.transfers.clone(), &source, &response));
        let mut reading = (media && !policy.incognito).then(|| {
            let download = response
                .extensions()
                .get::<ServedDownload>()
                .map(|served| served.0.clone())
                .or_else(|| {
                    engine
                        .store
                        .get_for_source(&source)
                        .ok()
                        .flatten()
                        .map(|d| d.id)
                });
            let item = engine.history_metadata.display_item(&source);
            engine.transfers.start(
                source.cache_id(),
                download,
                source.display_path(),
                item,
                playback_range(&response),
            )
        });
        drop(policy);
        let mut local_left = response
            .extensions()
            .get::<crate::transfers::LocalPrefix>()
            .map(|p| p.0)
            .unwrap_or_else(|| {
                if response
                    .headers()
                    .get("x-fn-media-cache")
                    .is_some_and(|v| v == "HIT")
                {
                    u64::MAX
                } else {
                    0
                }
            });
        let (parts, body) = response.into_parts();
        let mut body = body.into_data_stream();
        let stream = futures_util::stream::poll_fn(move |cx| {
            let _ = &lease;
            let next = body.poll_next_unpin(cx);
            match &next {
                Poll::Ready(Some(Ok(chunk))) => {
                    let bytes = chunk.len() as u64;
                    let local = local_left.min(bytes);
                    local_left = local_left.saturating_sub(local);
                    if let Some(reading) = &mut reading {
                        reading.bytes(local, bytes - local);
                    }
                    if let Some(trace) = &mut trace {
                        trace.chunk(bytes, local);
                    }
                }
                Poll::Ready(Some(Err(_))) | Poll::Ready(None) => {
                    if let Some(trace) = &mut trace {
                        trace.finish(matches!(&next, Poll::Ready(Some(Err(_)))));
                    }
                }
                Poll::Pending => {}
            }
            next
        });
        Response::from_parts(parts, Body::from_stream(stream))
    } else {
        response
    }
}

fn playback_range(response: &Response) -> Option<PlaybackRange> {
    let headers = response.headers();
    if headers
        .get(header::CONTENT_ENCODING)
        .is_some_and(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return None;
    }
    match response.status() {
        StatusCode::PARTIAL_CONTENT => {
            let value = headers.get(header::CONTENT_RANGE)?.to_str().ok()?;
            let (start, end, total) = parse_content_range(value)?;
            Some(PlaybackRange {
                offset: start,
                end_exclusive: end + 1,
                total,
            })
        }
        StatusCode::OK => {
            let total = headers
                .get(header::CONTENT_LENGTH)?
                .to_str()
                .ok()?
                .parse()
                .ok()?;
            (total > 0).then_some(PlaybackRange {
                offset: 0,
                end_exclusive: total,
                total,
            })
        }
        _ => None,
    }
}

fn target_is_api(source: &Source) -> bool {
    source.target.starts_with("/v/api/v1/")
}

async fn proxy_inner(engine: Arc<Engine>, request: Request<Body>, client_ip: IpAddr) -> Response {
    let started = Instant::now();
    engine.counters.requests.fetch_add(1, Ordering::Relaxed);
    let (parts, body) = request.into_parts();
    let policy = engine.policy.read().unwrap().clone();
    let private = policy.incognito;
    if private && crate::privacy::viewing_report(&parts.method, parts.uri.path()) {
        let mut response = Json(json!({"code":0,"msg":"","data":true})).into_response();
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response.headers_mut().insert(
            "x-fn-media-cache-privacy",
            HeaderValue::from_static("suppressed"),
        );
        return response;
    }
    let target = parts
        .uri
        .path_and_query()
        .map(|v| v.as_str())
        .unwrap_or("/");
    let source = Source::new(&engine.config.upstream, target, &parts.headers);
    if policy.local_history
        && (local_history::list_request(&parts.method, parts.uri.path())
            || crate::privacy::viewing_report(&parts.method, parts.uri.path()))
    {
        return local_history::handle(
            &engine,
            &source,
            &parts.method,
            parts.uri.path(),
            body,
            client_ip,
            started,
        )
        .await;
    }
    let play_info = !private && local_history::info_request(&parts.method, parts.uri.path());
    let local_info = policy.local_history && play_info;
    let id = source.id();
    if matches!(parts.method, Method::GET | Method::HEAD)
        && let Some(response) =
            cached_segment(&engine, &source, &parts.method, &parts.headers).await
    {
        engine.counters.cache_hits.fetch_add(1, Ordering::Relaxed);
        if !private && !engine.policy.read().unwrap().incognito {
            crate::event!(
                "request {} {} segment-cache={}",
                &id[..12],
                parts.method,
                response.status().as_u16()
            );
        }
        return response;
    }
    if matches!(parts.method, Method::GET | Method::HEAD)
        && let Some(response) =
            cached(&engine, &source, &parts.method, &parts.headers, !private).await
    {
        engine.counters.cache_hits.fetch_add(1, Ordering::Relaxed);
        if !private && !engine.policy.read().unwrap().incognito {
            crate::event!(
                "request {} {} cache={} elapsed_ms={}",
                &id[..12],
                parts.method,
                response.status().as_u16(),
                started.elapsed().as_millis()
            );
        }
        return response;
    }
    if matches!(parts.method, Method::GET | Method::HEAD)
        && let Some(response) =
            crate::partial_cache::cached_prefix(&engine, &source, &parts.method, &parts.headers)
                .await
    {
        if response
            .extensions()
            .get::<crate::transfers::LocalPrefix>()
            .is_some()
        {
            engine.counters.cache_hits.fetch_add(1, Ordering::Relaxed);
        }
        if !private && !engine.policy.read().unwrap().incognito {
            crate::event!(
                "request {} {} partial-cache={}",
                &id[..12],
                parts.method,
                response.status().as_u16()
            );
        }
        return response;
    }
    if parts
        .headers
        .get("x-fn-media-cache-only")
        .is_some_and(|value| value == "1")
    {
        return (
            StatusCode::GATEWAY_TIMEOUT,
            "cache-only request missed; origin body was not fetched",
        )
            .into_response();
    }
    let url = match source.url() {
        Ok(url) => url,
        Err(_) => return (StatusCode::BAD_REQUEST, "invalid proxy path").into_response(),
    };
    let progress_body =
        if parts.method == Method::POST && parts.uri.path() == "/v/api/v1/play/record" {
            Some(Arc::new(Mutex::new(Some(Vec::new()))))
        } else {
            None
        };
    // Only retry bounded login and read operations. Keep uploads and writes streaming.
    let endpoint = parts.uri.path();
    let replayable = body.size_hint().upper().is_some_and(|n| n <= 1024 * 1024)
        && (matches!(parts.method, Method::GET | Method::HEAD)
            || (parts.method == Method::POST
                && (endpoint.split('/').any(|s| s == "login")
                    || matches!(
                        endpoint,
                        "/v/api/v1/play/info" | "/v/api/v1/stream" | "/v/api/v1/item/list"
                    ))));
    let capture = progress_body.clone();
    let stream = body.into_data_stream().inspect_ok(move |chunk| {
        if let Some(capture) = &capture {
            let mut guard = capture.lock().unwrap();
            if let Some(buffer) = guard.as_mut() {
                if buffer.len() + chunk.len() <= 64 * 1024 {
                    buffer.extend_from_slice(chunk);
                } else {
                    *guard = None;
                }
            }
        }
    });
    let mut outgoing_headers = clean_headers(&parts.headers);
    if play_info {
        outgoing_headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
    }
    let pending_playback = (parts.method == Method::GET
        && crate::fntv::media_guid(&source).is_some())
    .then(|| engine.origin_playback());
    let request = engine
        .client
        .http
        .request(parts.method.clone(), url)
        .headers(outgoing_headers);
    let request = if replayable {
        let mut buffer = Vec::new();
        tokio::pin!(stream);
        while let Some(chunk) = stream.next().await {
            let Ok(chunk) = chunk else {
                return (StatusCode::BAD_REQUEST, "cannot read request body").into_response();
            };
            buffer.extend_from_slice(&chunk);
        }
        request.body(buffer)
    } else {
        request.body(reqwest::Body::wrap_stream(stream))
    };
    let result = engine.client.send(request).await;
    if let Some(capture) = progress_body {
        let status = result
            .as_ref()
            .map(|response| response.status().as_u16())
            .unwrap_or(502);
        engine.record_progress(
            &source,
            capture.lock().unwrap().take(),
            status,
            client_ip,
            started,
        );
    }
    let upstream = match result {
        Ok(response) => response,
        Err(_) => return (StatusCode::BAD_GATEWAY, "upstream request failed").into_response(),
    };
    let status = upstream.status();
    let observation = (parts.method == Method::GET)
        .then(|| engine.observe(source.clone(), status.as_u16(), upstream.headers()))
        .flatten();
    let mut headers = clean_headers(upstream.headers());
    if let Some(location) = text_header(&headers, "location")
        && let Ok(destination) = upstream.url().join(&location)
    {
        if destination.origin() == upstream.url().origin()
            || destination.origin() == source.url().unwrap().origin()
        {
            let mut relative = destination.path().to_owned();
            if let Some(query) = destination.query() {
                relative.push('?');
                relative.push_str(query);
            }
            if let Some(fragment) = destination.fragment() {
                relative.push('#');
                relative.push_str(fragment);
            }
            if let Ok(value) = HeaderValue::from_str(&relative) {
                headers.insert(header::LOCATION, value);
            }
        } else {
            engine
                .counters
                .external_redirects
                .fetch_add(1, Ordering::Relaxed);
        }
    }
    headers.insert("x-fn-media-cache", HeaderValue::from_static("MISS"));
    if !private && !engine.policy.read().unwrap().incognito {
        crate::event!(
            "request {} {} origin={} elapsed_ms={}",
            &id[..12],
            parts.method,
            status.as_u16(),
            started.elapsed().as_millis()
        );
    }
    let playback = (parts.method == Method::GET
        && matches!(status, StatusCode::OK | StatusCode::PARTIAL_CONTENT)
        && crate::protocol::media_candidate(upstream.headers(), &source.target))
    .then(|| pending_playback.unwrap_or_else(|| engine.origin_playback()));
    let capture_info = play_info
        && !local_info
        && status.is_success()
        && upstream
            .content_length()
            .is_none_or(|length| length <= local_history::INFO_LIMIT as u64)
        && text_header(&headers, "content-encoding")
            .is_none_or(|value| value.eq_ignore_ascii_case("identity"));
    let mut capture_info = capture_info.then(|| (source.clone(), Vec::new()));
    let state = engine.clone();
    let stream = upstream.bytes_stream().map_ok(move |chunk| {
        let _ = &playback;
        if let Some((source, buffer)) = &mut capture_info {
            if buffer.len() + chunk.len() > local_history::INFO_LIMIT {
                capture_info = None;
            } else {
                buffer.extend_from_slice(&chunk);
                if buffer.iter().rev().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'}')
                    && let Ok(value) = serde_json::from_slice(buffer)
                {
                    local_history::remember_display_info(&state, source, &value);
                    capture_info = None;
                }
            }
        }
        state
            .counters
            .origin_bytes
            .fetch_add(chunk.len() as u64, Ordering::Relaxed);
        chunk
    });
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    if let Some(id) = observation {
        response
            .extensions_mut()
            .insert(crate::proxy_requests::ObservedMedia(id));
    }
    if !private
        && parts.method == Method::GET
        && crate::protocol::media_candidate(response.headers(), &source.target)
        && let Some(range) = playback_range(&response)
    {
        // The origin stream is already ready. A slow metadata service or file
        // lock must not hold up the player for the upstream read timeout.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            crate::partial_cache::capture_origin(&engine, &source, range, &mut response),
        )
        .await;
    }
    if local_info && status.is_success() {
        return local_play_info(&engine, &source, response).await;
    }
    response
}

async fn local_play_info(engine: &Engine, source: &Source, response: Response) -> Response {
    let (mut parts, body) = response.into_parts();
    let error = || {
        (
            StatusCode::BAD_GATEWAY,
            "cannot read local playback information",
        )
            .into_response()
    };
    let Ok(bytes) = to_bytes(body, local_history::INFO_LIMIT).await else {
        return error();
    };
    let Ok(mut value) = serde_json::from_slice(&bytes) else {
        return error();
    };
    if local_history::overlay_play_info(engine, source, &mut value).is_err() {
        return error();
    }
    for header in [
        header::CONTENT_LENGTH,
        header::CONTENT_ENCODING,
        header::ETAG,
    ] {
        parts.headers.remove(header);
    }
    parts
        .headers
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Response::from_parts(parts, Json(value).into_response().into_body())
}

async fn cached_segment(
    engine: &Arc<Engine>,
    source: &Source,
    method: &Method,
    incoming: &HeaderMap,
) -> Option<Response> {
    if [
        "if-range",
        "if-none-match",
        "if-modified-since",
        "if-match",
        "if-unmodified-since",
    ]
    .iter()
    .any(|name| incoming.contains_key(*name))
    {
        return None;
    }
    let segments = engine.store.segments(&source.cache_id()).ok()?;
    let first = segments.first()?;
    let requested = if method == Method::HEAD {
        Range::Full
    } else {
        parse_range(
            incoming.get(header::RANGE).and_then(|v| v.to_str().ok()),
            first.total,
        )
    };
    let (segment, start, length, status) = match requested {
        Range::Partial(start, end) => {
            let segment = segments
                .iter()
                .find(|s| s.start <= start && end < s.start + s.length)?;
            (segment, start, end - start + 1, StatusCode::PARTIAL_CONTENT)
        }
        Range::Full if method == Method::HEAD => (first, 0, first.total, StatusCode::OK),
        Range::Full => {
            let segment = segments
                .iter()
                .find(|s| s.start == 0 && s.length == s.total)?;
            (segment, 0, segment.total, StatusCode::OK)
        }
        _ => return None,
    };
    engine
        .revalidate_native(source, &segment.file_version, segment.total)
        .await?;
    let mut file = tokio::fs::File::open(engine.store.segment_file(segment))
        .await
        .ok()?;
    if file.metadata().await.ok()?.len() != segment.length {
        return None;
    }
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&length.to_string()).ok()?,
    );
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&segment.content_type).ok()?,
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert("x-fn-media-cache", HeaderValue::from_static("HIT"));
    headers.insert("x-fn-media-cache-kind", HeaderValue::from_static("segment"));
    if status == StatusCode::PARTIAL_CONTENT {
        headers.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!(
                "bytes {start}-{}/{total}",
                start + length - 1,
                total = segment.total
            ))
            .ok()?,
        );
    }
    if method != Method::HEAD && length > 0 {
        file.seek(std::io::SeekFrom::Start(start - segment.start))
            .await
            .ok()?;
        let state = engine.clone();
        let stream = ReaderStream::new(file.take(length)).map_ok(move |chunk| {
            state
                .counters
                .cache_bytes
                .fetch_add(chunk.len() as u64, Ordering::Relaxed);
            chunk
        });
        *response.body_mut() = Body::from_stream(stream);
    }
    Some(response)
}

#[derive(Clone)]
struct ServedDownload(String);

async fn cached(
    engine: &Arc<Engine>,
    source: &Source,
    method: &Method,
    incoming: &HeaderMap,
    allow_samples: bool,
) -> Option<Response> {
    // Complex conditional requests and multipart ranges retain upstream semantics.
    if [
        "if-none-match",
        "if-modified-since",
        "if-match",
        "if-unmodified-since",
    ]
    .iter()
    .any(|name| incoming.contains_key(*name))
    {
        return None;
    }
    let id = match engine.store.get_for_source(source).ok()? {
        Some(item) if item.state == "complete" => item.id,
        Some(_) => return None,
        None => {
            crate::fntv::media_guid(source)?;
            if !allow_samples
                || (engine.shared_files.is_empty()
                    && !engine.store.has_complete_native_files().ok()?)
            {
                return None;
            }
            let cache_only = incoming
                .get("x-fn-media-cache-only")
                .is_some_and(|v| v == "1");
            let version = crate::fntv::file_version(&engine.client, source)
                .await
                .ok()?;
            engine
                .match_native_file(
                    source,
                    &version,
                    !cache_only,
                    crate::shared_cache::Import::Automatic,
                )
                .await
                .ok()??
        }
    };
    let file_guard = engine.transfers.file_gate(&id).read_owned().await;
    // The old request may have been retired while it waited for the file.
    let item = engine.store.get(&id).ok()??;
    if item.state != "complete" || item.path != source.display_path() {
        return None;
    }
    let size = item.total?;
    let mut range = parse_range(
        incoming.get(header::RANGE).and_then(|v| v.to_str().ok()),
        size,
    );
    if range == Range::Unsupported {
        return None;
    }
    let representation = engine.revalidate(source, &item).await?;
    if allow_samples
        && let Some(item_metadata) = engine.history_metadata.display_item(source)
        && let Some(media) = crate::fntv::media_guid(source)
    {
        engine
            .store
            .attach_pending_retention(
                &crate::session_recovery::credential_key(source),
                &item_metadata,
                &media,
                &item.id,
            )
            .ok()?;
    }
    if let Some(if_range) = incoming.get(header::IF_RANGE).and_then(|v| v.to_str().ok()) {
        let (etag, modified) = if item.file_version.is_some() {
            (
                text_header(&representation, "etag"),
                text_header(&representation, "last-modified"),
            )
        } else {
            (item.etag.clone(), item.last_modified.clone())
        };
        let matches = strong_etag(&etag).is_some_and(|e| e == if_range)
            || modified.as_deref() == Some(if_range);
        if !matches {
            range = Range::Full;
        }
    }
    let mut file = tokio::fs::File::open(engine.store.file(&item.id, false))
        .await
        .ok()?;
    if file.metadata().await.ok()?.len() != size {
        return None;
    }
    let (status, start, length) = match range {
        Range::Full => (StatusCode::OK, 0, size),
        Range::Partial(start, end) => (StatusCode::PARTIAL_CONTENT, start, end - start + 1),
        Range::Unsatisfiable => (StatusCode::RANGE_NOT_SATISFIABLE, 0, 0),
        Range::Unsupported => return None,
    };
    let mut response = Response::new(Body::empty());
    response
        .extensions_mut()
        .insert(ServedDownload(item.id.clone()));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&length.to_string()).ok()?,
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert("x-fn-media-cache", HeaderValue::from_static("HIT"));
    // Preserve end-to-end representation headers without cookies or redirect metadata.
    for name in [
        header::CONTENT_TYPE,
        header::ETAG,
        header::LAST_MODIFIED,
        header::CACHE_CONTROL,
        header::VARY,
        header::CONTENT_DISPOSITION,
    ] {
        if let Some(value) = representation.get(&name) {
            headers.insert(name, value.clone());
        }
    }
    if status == StatusCode::PARTIAL_CONTENT {
        headers.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{}/{size}", start + length - 1)).ok()?,
        );
    } else if status == StatusCode::RANGE_NOT_SATISFIABLE {
        headers.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes */{size}")).ok()?,
        );
    }
    if method != Method::HEAD && length > 0 {
        file.seek(std::io::SeekFrom::Start(start)).await.ok()?;
        let state = engine.clone();
        let stream = ReaderStream::new(file.take(length)).map_ok(move |chunk| {
            let _ = &file_guard;
            state
                .counters
                .cache_bytes
                .fetch_add(chunk.len() as u64, Ordering::Relaxed);
            chunk
        });
        *response.body_mut() = Body::from_stream(stream);
    }
    Some(response)
}
