//! Inspect a restored deployment without running startup migrations or contest workers.
use crate::{App, Config, app::validate_config, database::Database, migrations::SCHEMA_VERSION};
use axum::{Json, extract::State, http::StatusCode};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

/// Database-wide ownership for the lifetime of the serving process. Never reconnect
/// this session: losing it requires a fresh startup and retirement of the old epoch.
pub struct ControllerLease {
    _client: tokio_postgres::Client,
    driver: tokio::task::JoinHandle<Result<(), tokio_postgres::Error>>,
}

impl ControllerLease {
    pub async fn acquire(config: &Config) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let connection = Database::connection_config(&config.database_url)?;
        let (client, driver) = tokio::time::timeout(
            Duration::from_secs(4),
            connection.connect(tokio_postgres::NoTls),
        )
        .await??;
        let driver = tokio::spawn(driver);
        let acquired: bool = tokio::time::timeout(
            Duration::from_secs(4),
            client.query_one("SELECT pg_try_advisory_lock(87127414::bigint)", &[]),
        )
        .await??
        .get(0);
        Ok(acquired.then_some(Self {
            _client: client,
            driver,
        }))
    }

    pub async fn lost(&mut self) {
        let _ = (&mut self.driver).await;
    }
}

async fn inspect_database(db: &Database) -> Result<(i32, bool), &'static str> {
    let mut client = db.lock().await.map_err(|_| "数据库连接不可用")?;
    let tx = client
        .transaction()
        .await
        .map_err(|_| "无法查询数据库状态")?;
    tx.batch_execute("SET LOCAL statement_timeout='2s'")
        .await
        .map_err(|_| "数据库检查初始化失败")?;
    let row = tx.query_one(
        "SELECT version, pg_is_in_recovery() OR current_setting('transaction_read_only') = 'on' FROM schema_version",
        &[],
    ).await.map_err(|_| "无法读取唯一的数据库版本，请检查目标数据库及 schema")?;
    let version = row.try_get(0).map_err(|_| "数据库版本字段无效")?;
    let read_only = row.try_get(1).map_err(|_| "数据库状态无效")?;
    tx.commit().await.map_err(|_| "数据库检查未完成")?;
    Ok((version, read_only))
}

async fn database_status(db: &Database) -> Result<(i32, bool), &'static str> {
    tokio::time::timeout(Duration::from_secs(4), inspect_database(db))
        .await
        .map_err(|_| "数据库就绪检查超时")?
}

pub async fn check_standby(config: &Config) -> Result<Value, Box<dyn std::error::Error>> {
    validate_config(config)?;
    let index =
        std::fs::File::open(Path::new(&config.static_dir).join("index.html"))?.metadata()?;
    if !index.is_file() || index.len() == 0 {
        return Err("管理台入口 index.html 不可用".into());
    }
    let db = Database::new(&config.database_url)?;
    let (schema, read_only) = database_status(&db).await?;
    if !(1..=SCHEMA_VERSION).contains(&schema) {
        return Err("备用数据库版本不在当前服务支持的迁移范围内".into());
    }
    Ok(
        json!({"origin":config.origin, "database_schema":schema, "target_schema":SCHEMA_VERSION,
        "migration_required":schema != SCHEMA_VERSION, "database_read_only":read_only}),
    )
}

pub(crate) async fn ready(State(app): State<App>) -> (StatusCode, Json<Value>) {
    let ready = matches!(
        database_status(&app.readiness_db).await,
        Ok((SCHEMA_VERSION, false))
    );
    (
        if ready {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Json(json!({"service":"wccs","ready":ready})),
    )
}

/// Inclusive usable host range. /31 and /32 have no reserved edge addresses.
pub(crate) fn ipv4_network(value: &str) -> crate::ApiResult<(u32, u32)> {
    let invalid = || crate::ApiError::bad("请输入规范的 IPv4 CIDR，例如 10.20.0.0/16");
    let (address, length) = value.split_once('/').ok_or_else(invalid)?;
    let ip = address
        .parse::<std::net::Ipv4Addr>()
        .map_err(|_| invalid())?;
    let bits: u32 = length.parse().map_err(|_| invalid())?;
    if bits == 0 || bits > 32 || ip.octets()[0] == 0 || ip.octets()[0] >= 224 {
        return Err(invalid());
    }
    let mask = u32::MAX << (32 - bits);
    let base = u32::from(ip) & mask;
    let end = base | !mask;
    if base < 1 << 24 || end >= u32::from(std::net::Ipv4Addr::new(224, 0, 0, 0)) {
        return Err(invalid());
    }
    let edge = u32::from(bits < 31);
    Ok((base + edge, end - edge))
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Announce {
    request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    room_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    network: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    offset: Option<u32>,
}

pub(crate) async fn announce(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    Json(input): Json<Announce>,
) -> crate::ApiResult<Json<Value>> {
    use crate::{ApiError, auth, management};
    use std::net::Ipv4Addr;
    let session = auth::admin(&app, &headers, true).await?;
    if !wccs_protocol::valid_id(&input.request_id)
        || input
            .room_id
            .as_ref()
            .is_some_and(|id| !wccs_protocol::valid_id(id))
    {
        return Err(ApiError::bad("请求或机房编号无效"));
    }
    let mut db = app.db.lock().await?;
    let tx = db.transaction().await?;
    auth::authorize(&tx, &session, auth::Permission::Admin)
        .await?
        .global()?;
    let payload = json!(input);
    if let Some(result) =
        management::previous(&tx, &input.request_id, "site_discovery", &payload).await?
    {
        return Ok(Json(result));
    }
    let addresses: Vec<Ipv4Addr> =
        match (&input.room_id, input.version, &input.network, input.offset) {
            (None, None, Some(network), offset) => {
                let (first, last) = ipv4_network(network)?;
                let count = last - first + 1;
                let offset = offset.unwrap_or(0);
                if count > 65536 || offset >= count || !offset.is_multiple_of(256) {
                    return Err(ApiError::bad(
                        "发现范围最大 /16，批次起点须为范围内的 256 倍数",
                    ));
                }
                (first + offset..=(first + offset + 255).min(last))
                    .map(Ipv4Addr::from)
                    .collect()
            }
            (Some(room), Some(version), None, None) => {
                if tx
                    .query_opt(
                        "SELECT 1 FROM rooms WHERE id=$1 AND version=$2",
                        &[room, &version],
                    )
                    .await?
                    .is_none()
                {
                    return Err(ApiError::conflict("机房已变化，请刷新后核对地址"));
                }
                let rows = tx
                .query(
                    "SELECT expected_ip FROM seats WHERE room_id=$1 AND expected_ip IS NOT NULL",
                    &[room],
                )
                .await?;
                if rows.is_empty() {
                    return Err(ApiError::bad("请填写发现网段，或选择已配置座位 IP 的机房"));
                }
                rows.iter()
                    .map(|r| r.get::<_, String>(0).parse())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| ApiError::bad("座位 IPv4 地址无效"))?
            }
            _ => return Err(ApiError::bad("请指定发现网段或已保存的机房")),
        };
    if addresses
        .iter()
        .any(|ip| ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast())
    {
        return Err(ApiError::bad("机房需要单播座位地址"));
    }
    let socket = tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .await
        .map_err(|_| ApiError::new(503, "发现通知套接字不可用"))?;
    for ip in &addresses {
        socket
            .send_to(b"WCCS-DISCOVER/1", (*ip, 48731))
            .await
            .map_err(|_| ApiError::new(503, "部分通知可能已发送，请核对机房网络并重试"))?;
    }
    let result = json!({"sent":addresses.len(),"room_id":input.room_id});
    management::record(&tx, &input.request_id, "site_discovery", &payload, &result).await?;
    tx.commit().await?;
    Ok(Json(result))
}
