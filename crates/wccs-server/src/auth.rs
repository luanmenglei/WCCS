use crate::{ApiError, ApiResult, App};
use argon2::{Argon2, PasswordHash, PasswordVerifier};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio_postgres::Transaction;
use wccs_protocol::{digest, now, token};

#[derive(Clone)]
pub struct Session {
    pub operator_id: String,
    pub version: i64,
    pub csrf: String,
    browser: Option<Arc<BrowserSession>>,
}

const SESSIONS_PER_OPERATOR: usize = 128;
const SESSION_SECONDS: i64 = 8 * 3600;

struct BrowserSession {
    expires: i64,
    deadline: Instant,
    revoked: AtomicBool,
    ended: tokio::sync::Notify,
}

impl Session {
    fn browser(operator_id: String, version: i64) -> Self {
        Self {
            operator_id,
            version,
            csrf: token(),
            browser: Some(Arc::new(BrowserSession {
                expires: now() + SESSION_SECONDS,
                deadline: Instant::now() + Duration::from_secs(SESSION_SECONDS as u64),
                revoked: AtomicBool::new(false),
                ended: tokio::sync::Notify::new(),
            })),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_browser() -> (Self, impl FnOnce()) {
        let session = Self::browser("synthetic".into(), 1);
        let registration = StoredSession(session.clone());
        (session, move || drop(registration))
    }

    pub(crate) fn scheduled(operator_id: String, version: i64) -> Self {
        Self {
            operator_id,
            version,
            csrf: String::new(),
            browser: None,
        }
    }

    fn active_at(&self, wall: i64, instant: Instant) -> bool {
        self.browser.as_ref().is_none_or(|browser| {
            wall < browser.expires
                && instant < browser.deadline
                && !browser.revoked.load(Ordering::Acquire)
        })
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active_at(now(), Instant::now())
    }

    pub(crate) async fn ended(&self) {
        let Some(browser) = &self.browser else {
            return std::future::pending().await;
        };
        // Register before checking the flag so a concurrent logout cannot be missed.
        let revoked = browser.ended.notified();
        tokio::pin!(revoked);
        while self.is_active() {
            // Recheck the wall clock even if it jumps ahead of the monotonic deadline.
            let until = browser
                .deadline
                .min(Instant::now() + Duration::from_secs(1));
            tokio::select! {
                _ = &mut revoked => return,
                _ = tokio::time::sleep_until(until.into()) => {}
            }
        }
    }
}

// A request may already hold a clone while it waits for the configuration fence.
struct StoredSession(Session);

impl Drop for StoredSession {
    fn drop(&mut self) {
        if let Some(browser) = &self.0.browser {
            browser.revoked.store(true, Ordering::Release);
            browser.ended.notify_waiters();
        }
    }
}

#[derive(Default)]
pub struct Sessions(HashMap<String, StoredSession>);

impl Sessions {
    fn register(&mut self, key: String, session: Session, previous: Option<&str>) {
        let wall = now();
        let instant = Instant::now();
        self.0.retain(|_, stored| stored.0.active_at(wall, instant));
        if let Some(previous) = previous {
            self.0.remove(&digest(previous));
        }
        let same_operator = self
            .0
            .iter()
            .filter(|(_, stored)| stored.0.operator_id == session.operator_id);
        if same_operator.clone().count() >= SESSIONS_PER_OPERATOR {
            let oldest = same_operator
                .min_by_key(|(_, stored)| stored.0.browser.as_ref().map(|b| b.deadline))
                .map(|(key, _)| key.clone());
            if let Some(key) = oldest {
                self.0.remove(&key);
            }
        }
        self.0.insert(key, StoredSession(session));
    }

    pub(crate) fn revoke_operator(&mut self, id: &str) {
        self.0.retain(|_, stored| stored.0.operator_id != id);
    }
}

#[derive(Clone, Serialize)]
pub struct Identity {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub role: String,
    pub all_rooms: bool,
    pub room_ids: Vec<String>,
    pub version: i64,
}
#[derive(Clone, Copy)]
pub enum Permission {
    Read,
    Operate,
    Admin,
}

pub fn login_key(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

// The configuration fence serializes authorization with permission edits and business writes.
// Cookie inspection releases the session mutex before entering this transaction.
pub async fn authorize(
    tx: &Transaction<'_>,
    session: &Session,
    permission: Permission,
) -> ApiResult<Identity> {
    crate::seating::lock(tx).await?;
    authorize_snapshot(tx, session, permission).await
}

// Read-only previews authorize against their consistent snapshot. Commit rechecks
// the current operator version and room scope under the configuration fence.
pub async fn authorize_snapshot(
    tx: &Transaction<'_>,
    session: &Session,
    permission: Permission,
) -> ApiResult<Identity> {
    let row = tx.query_opt("SELECT id,username,display_name,role,all_rooms,room_ids,version FROM operators WHERE id=$1 AND enabled AND version=$2", &[&session.operator_id,&session.version]).await?
        .filter(|_| session.is_active())
        .ok_or_else(|| ApiError::unauthorized("账号或权限已变化，请重新登录并核对当前授权"))?;
    let identity = Identity {
        id: row.get(0),
        username: row.get(1),
        display_name: row.get(2),
        role: row.get(3),
        all_rooms: row.get(4),
        room_ids: row.get(5),
        version: row.get(6),
    };
    let allowed = match permission {
        Permission::Read => true,
        Permission::Operate => identity.role != "viewer",
        Permission::Admin => identity.role == "admin",
    };
    if !allowed {
        return Err(ApiError::forbidden("当前角色无权执行此操作"));
    }
    tx.query_one(
        "SELECT set_config('wccs.actor_id',$1,true),set_config('wccs.actor_name',$2,true)",
        &[&identity.id, &identity.username],
    )
    .await?;
    Ok(identity)
}

pub async fn context(
    tx: &Transaction<'_>,
    request: &str,
    rooms: Option<&[String]>,
    devices: &[String],
) -> ApiResult<()> {
    tx.query_one("SELECT set_config('wccs.request_id',$1,true),set_config('wccs.room_ids',COALESCE($2::text[]::text,''),true),set_config('wccs.device_ids',$3::text[]::text,true)", &[&request,&rooms,&devices]).await?;
    Ok(())
}

impl Identity {
    pub fn global(&self) -> ApiResult<()> {
        if !self.all_rooms {
            return Err(ApiError::forbidden(
                "此查询包含全场或未知范围历史，需要全场授权",
            ));
        }
        Ok(())
    }
    pub fn rooms(&self, rooms: Option<&[String]>) -> ApiResult<()> {
        if self.all_rooms
            || rooms.is_some_and(|ids| {
                !ids.is_empty() && ids.iter().all(|id| self.room_ids.contains(id))
            })
        {
            return Ok(());
        }
        Err(ApiError::forbidden(
            "目标不在授权机房范围内，或归属尚未核对",
        ))
    }
    pub async fn devices(
        &self,
        tx: &Transaction<'_>,
        ids: &[String],
        request: &str,
    ) -> ApiResult<()> {
        let mut rooms = Vec::new();
        let mut known = true;
        let scopes = tx
            .query(
                "SELECT device_room_scope(id) FROM unnest($1::text[]) AS id",
                &[&ids],
            )
            .await?;
        for row in scopes {
            let scope: Option<Vec<String>> = row.get(0);
            self.rooms(scope.as_deref())?;
            if let Some(scope) = scope {
                rooms.extend(scope);
            } else {
                known = false;
            }
        }
        rooms.sort();
        rooms.dedup();
        context(tx, request, if known { Some(&rooms) } else { None }, ids).await
    }
    pub async fn seats(
        &self,
        tx: &Transaction<'_>,
        ids: &[String],
        request: &str,
    ) -> ApiResult<()> {
        let rows = tx
            .query("SELECT id,room_id FROM seats WHERE id=ANY($1)", &[&ids])
            .await?;
        if !self.all_rooms
            && (rows.len() != ids.len()
                || rows
                    .iter()
                    .any(|r| !self.room_ids.contains(&r.get::<_, String>(1))))
        {
            return Err(ApiError::forbidden("选择的座位不在授权范围内"));
        }
        let rooms: Vec<String> = rows.iter().map(|r| r.get(1)).collect();
        context(tx, request, Some(&rooms), &[]).await
    }
}

pub async fn verify(app: &App, password: String, hash: String) -> ApiResult<bool> {
    let permit = app
        .password_slots
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal())?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        PasswordHash::new(&hash).ok().is_some_and(|hash| {
            Argon2::default()
                .verify_password(password.as_bytes(), &hash)
                .is_ok()
        })
    })
    .await
    .map_err(|_| ApiError::internal())
}

fn session_value(session: &Session, identity: &Identity) -> serde_json::Value {
    let mut value = serde_json::to_value(identity).unwrap();
    value["csrf"] = json!(session.csrf);
    value
}

pub fn origin(app: &App, headers: &HeaderMap) -> ApiResult<()> {
    if headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) != Some(app.config.origin.as_str())
    {
        return Err(ApiError::forbidden("请求来源不匹配"));
    }
    Ok(())
}

fn cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|part| part.trim().strip_prefix("wccs_session="))
}

pub async fn admin(app: &App, headers: &HeaderMap, write: bool) -> ApiResult<Session> {
    let key = digest(cookie(headers).unwrap_or_default());
    let sessions = app.sessions.lock().await;
    let session = sessions
        .0
        .get(&key)
        .map(|stored| &stored.0)
        .filter(|session| session.is_active())
        .ok_or_else(|| ApiError::unauthorized("管理员会话已失效，请登录"))?;
    if let Some(binding) = headers.get("x-wccs-session")
        && binding.to_str().ok() != Some(session.csrf.as_str())
    {
        return Err(ApiError::unauthorized("浏览器身份已切换，请重新登录"));
    }
    if write {
        origin(app, headers)?;
        if headers.get("x-csrf-token").and_then(|v| v.to_str().ok()) != Some(session.csrf.as_str())
        {
            return Err(ApiError::forbidden("CSRF 校验失败"));
        }
    }
    Ok(session.clone())
}

pub type RateLimits = HashMap<(&'static str, String), (Instant, u32)>;

pub async fn rate_limit(
    app: &App,
    scope: &'static str,
    peer: std::net::SocketAddr,
    headers: &HeaderMap,
    maximum: u32,
    account: Option<&str>,
) -> ApiResult<()> {
    let source = crate::device::source_address(peer.ip(), headers, &app.config.trusted_proxies)
        .0
        .unwrap_or_else(|| peer.ip().to_string());
    let mut limits = app.auth_limits.lock().await;
    limits.retain(|_, window| window.0.elapsed().as_secs() < 60);
    if let Some(account) = account {
        count_attempt(&mut limits, ("login_source", source.clone()), 120)?;
        count_attempt(
            &mut limits,
            (scope, format!("{source}/{}", digest(&login_key(account)))),
            maximum,
        )
    } else {
        count_attempt(&mut limits, (scope, source), maximum)
    }
}

fn count_attempt(
    limits: &mut RateLimits,
    key: (&'static str, String),
    maximum: u32,
) -> ApiResult<()> {
    if limits.len() >= 4096 && !limits.contains_key(&key) {
        return Err(ApiError::new(429, "认证请求过多，请稍后重试"));
    }
    let window = limits.entry(key).or_insert((Instant::now(), 0));
    if window.1 >= maximum {
        return Err(ApiError::new(429, "认证请求过多，请稍后重试"));
    }
    window.1 += 1;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Login {
    username: String,
    password: String,
}

pub async fn login(
    State(app): State<App>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Json(input): Json<Login>,
) -> ApiResult<Response> {
    origin(&app, &headers)?;
    rate_limit(&app, "login", peer, &headers, 30, Some(&input.username)).await?;
    if input.password.len() > 256 {
        return Err(ApiError::unauthorized("用户名或密码错误"));
    }
    let row = app
        .db
        .lock()
        .await?
        .query_opt(
            "SELECT id,password_hash,version FROM operators WHERE login_key=$1",
            &[&login_key(&input.username)],
        )
        .await?;
    let hash = row
        .as_ref()
        .map(|r| r.get::<_, String>(1))
        .unwrap_or_else(|| app.config.admin_password_hash.clone());
    if !verify(&app, input.password, hash).await? || row.is_none() {
        return Err(ApiError::unauthorized("用户名或密码错误"));
    }
    let row = row.unwrap();
    let mut db = app.db.lock().await?;
    let tx = db.transaction().await?;
    let session = Session::browser(row.get(0), row.get(2));
    let identity = authorize(&tx, &session, Permission::Read).await?;
    let response = session_value(&session, &identity);
    tx.commit().await?;
    let credential = token();
    app.sessions
        .lock()
        .await
        .register(digest(&credential), session, cookie(&headers));
    let secure = if app.config.origin.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    Ok(([(header::SET_COOKIE, format!("wccs_session={credential}; HttpOnly; SameSite=Strict; Path=/api; Max-Age=28800{secure}"))], Json(response)).into_response())
}

pub async fn session(
    State(app): State<App>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    let session = admin(&app, &headers, false).await?;
    let mut db = app.db.lock().await?;
    let tx = db.transaction().await?;
    let identity = authorize(&tx, &session, Permission::Read).await?;
    Ok(Json(session_value(&session, &identity)))
}

pub async fn logout(State(app): State<App>, headers: HeaderMap) -> ApiResult<Response> {
    admin(&app, &headers, true).await?;
    app.sessions
        .lock()
        .await
        .0
        .remove(&digest(cookie(&headers).unwrap_or_default()));
    Ok((
        [(
            header::SET_COOKIE,
            "wccs_session=; HttpOnly; SameSite=Strict; Path=/api; Max-Age=0",
        )],
        Json(json!({"ok": true})),
    )
        .into_response())
}

pub(crate) fn device_credential(headers: &HeaderMap) -> ApiResult<&str> {
    let credential = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default();
    if credential.len() != 64 {
        return Err(ApiError::unauthorized("设备认证失败"));
    }
    Ok(credential)
}

pub fn credential_hash(headers: &HeaderMap) -> ApiResult<String> {
    Ok(digest(device_credential(headers)?))
}

pub(crate) async fn device_transfer_slot<'a>(
    headers: &HeaderMap,
    slots: &'a tokio::sync::Semaphore,
    waiters: &tokio::sync::Semaphore,
    database: &crate::database::Database,
    message: &'static str,
) -> ApiResult<tokio::sync::SemaphorePermit<'a>> {
    device_credential(headers)?;
    if let Ok(slot) = slots.try_acquire() {
        return Ok(slot);
    }
    let busy = || ApiError::new(429, message);
    let _waiting = waiters.try_acquire().map_err(|_| busy())?;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        // Authenticate before joining the FIFO. Release the database while waiting.
        {
            let mut db = database.lock().await?;
            let tx = db.transaction().await?;
            device(&tx, headers).await?;
            tx.commit().await?;
        }
        slots.acquire().await.map_err(|_| busy())
    })
    .await
    .map_err(|_| busy())?
}

// The caller holds the configuration fence through authentication and mutation.
pub async fn device(
    tx: &tokio_postgres::Transaction<'_>,
    headers: &HeaderMap,
) -> ApiResult<String> {
    let row = tx.query_opt("SELECT id FROM devices WHERE credential_hash=$1 AND lifecycle IN ('enabled','disabled')", &[&credential_hash(headers)?]).await?
        .ok_or_else(||ApiError::unauthorized("设备认证失败"))?;
    let id: String = row.get(0);
    if let Some(claim) = headers.get("x-wccs-device-id")
        && claim.to_str().ok() != Some(&id)
    {
        return Err(ApiError::forbidden("设备身份不匹配"));
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_quota_and_replacement_revoke_only_affected_sessions() {
        let mut sessions = Sessions::default();
        let mut stored = Session::browser("viewer".into(), 1);
        // Make the ordering deterministic even on clocks with coarse resolution.
        Arc::get_mut(stored.browser.as_mut().unwrap())
            .unwrap()
            .deadline = Instant::now() + Duration::from_secs(60);
        let oldest = stored.clone();
        sessions.register(digest("first"), stored, None);
        for n in 1..SESSIONS_PER_OPERATOR {
            sessions.register(
                digest(&n.to_string()),
                Session::browser("viewer".into(), 1),
                None,
            );
        }
        let admin = Session::browser("admin".into(), 1);
        sessions.register(digest("admin"), admin.clone(), None);
        assert!(oldest.active_at(now(), Instant::now()));
        let latest = Session::browser("viewer".into(), 1);
        sessions.register(digest("last"), latest.clone(), None);
        assert!(!oldest.active_at(now(), Instant::now()));
        assert!(admin.active_at(now(), Instant::now()));
        assert_eq!(sessions.0.len(), SESSIONS_PER_OPERATOR + 1);
        sessions.register(
            digest("switched"),
            Session::browser("admin".into(), 1),
            Some("last"),
        );
        assert!(!latest.active_at(now(), Instant::now()));
        sessions.revoke_operator("viewer");
        assert_eq!(sessions.0.len(), 2);
        assert!(admin.active_at(now(), Instant::now()));
    }

    #[tokio::test]
    async fn waiting_session_ends_at_its_deadline_without_a_logout() {
        let mut session = Session::browser("admin".into(), 1);
        Arc::get_mut(session.browser.as_mut().unwrap())
            .unwrap()
            .deadline = Instant::now() + Duration::from_millis(25);
        tokio::time::timeout(Duration::from_secs(2), session.ended())
            .await
            .unwrap();
        assert!(!session.is_active());
    }

    #[test]
    fn browser_session_expires_at_either_time_limit() {
        let session = Session::browser("admin".into(), 1);
        let browser = session.browser.as_ref().unwrap();
        assert!(session.active_at(
            browser.expires - 1,
            browser.deadline - Duration::from_secs(1)
        ));
        assert!(!session.active_at(browser.expires - 3600, browser.deadline));
        assert!(!session.active_at(browser.expires, browser.deadline - Duration::from_secs(60)));
    }
}
