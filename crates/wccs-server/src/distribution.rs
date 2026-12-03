use crate::{ApiError, ApiResult, App, auth, management, seating};
use axum::{
    Json,
    body::Body,
    extract::{FromRequest, FromRequestParts, Path, Request, State},
    http::HeaderMap,
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_postgres::Transaction;
use wccs_protocol::{
    bytes_digest, digest,
    distribution::{Command, Manifest, Progress},
    now, token, valid_id,
};

const TRANSFER_RATES: std::ops::RangeInclusive<i64> = 65_536..=16_777_216;

#[derive(Default, Deserialize)]
pub struct History {
    request_id: Option<String>,
    #[serde(default)]
    jobs_only: bool,
}

#[derive(Default, Deserialize)]
pub struct Search {
    #[serde(default)]
    search: String,
    #[serde(default)]
    page: u32,
}

pub async fn catalog(
    State(app): State<App>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<Search>,
) -> ApiResult<Json<Value>> {
    if query.search.len() > 256 {
        return Err(ApiError::bad("搜索词过长"));
    }
    let session = auth::admin(&app, &headers, false).await?;
    let mut db = app.preview_db.lock().await?;
    let tx = db.transaction().await?;
    auth::authorize_snapshot(&tx, &session, auth::Permission::Read).await?;
    let rows = tx
        .query(
            "SELECT id,manifest->>'name' FROM distribution_artifacts
        WHERE ready AND (strpos(lower(manifest->>'name'),lower($1))>0 OR strpos(id,$1)>0)
        ORDER BY created_at DESC,id LIMIT 51 OFFSET $2",
            &[&query.search, &(i64::from(query.page) * 50)],
        )
        .await?;
    Ok(Json(
        json!({"more":rows.len()>50,"items":rows.iter().take(50).map(|r|json!({"id":r.get::<_,String>(0),"name":r.get::<_,String>(1)})).collect::<Vec<_>>()}),
    ))
}

pub async fn list(
    State(app): State<App>,
    headers: HeaderMap,
    axum::extract::Query(filter): axum::extract::Query<History>,
) -> ApiResult<Json<Value>> {
    let session = auth::admin(&app, &headers, false).await?;
    let mut db = app.preview_db.lock().await?;
    let tx = db.transaction().await?;
    let actor = auth::authorize_snapshot(&tx, &session, auth::Permission::Read).await?;
    let artifacts = if filter.jobs_only {
        Vec::new()
    } else {
        tx.query("SELECT manifest,ready,(SELECT count(*) FROM distribution_chunks c WHERE c.artifact_id=a.id) AS uploaded FROM distribution_artifacts a ORDER BY created_at DESC LIMIT 100", &[]).await?
    };
    let jobs = tx.query("SELECT j.*,d.name,a.manifest->>'name' AS filename,jsonb_array_length(a.manifest->'hashes') AS total FROM distribution_jobs j JOIN distribution_artifacts a ON a.id=j.artifact_id JOIN devices d ON d.id=j.device_id WHERE ($1 OR (cardinality(j.room_ids)>0 AND j.room_ids<@$2)) AND ($3::text IS NULL OR j.request_id=$3) ORDER BY j.updated_at DESC,j.id LIMIT 1000", &[&actor.all_rooms,&actor.room_ids,&filter.request_id]).await?;
    Ok(Json(
        json!({"artifacts":artifacts.iter().map(|row|json!({"manifest":row.get::<_,Value>(0),"ready":row.get::<_,bool>(1),"uploaded_chunks":row.get::<_,i64>(2)})).collect::<Vec<_>>(),
        "jobs":jobs.iter().map(|row|json!({"id":row.get::<_,String>("id"),"device_id":row.get::<_,String>("device_id"),"device_name":row.get::<_,String>("name"),"request_id":row.get::<_,String>("request_id"),"filename":row.get::<_,String>("filename"),"total_chunks":row.get::<_,i32>("total"),"artifact_id":row.get::<_,String>("artifact_id"),"stage":if row.get::<_,bool>("publication_claimed") && row.get::<_,String>("stage")=="ready" {"publishing".to_string()} else {row.get::<_,String>("stage")},"verified_chunks":row.get::<_,i32>("verified_chunks"),"detail":row.get::<_,String>("detail"),"directory":row.get::<_,String>("directory"),"adapter":row.get::<_,String>("adapter"),"publish_at":row.get::<_,i64>("publish_at"),"updated_at":row.get::<_,i64>("updated_at")})).collect::<Vec<_>>() }),
    ))
}

pub(crate) struct MaterialUpload {
    session: auth::Session,
    _global_slot: tokio::sync::OwnedSemaphorePermit,
    _operator_slot: tokio::sync::OwnedSemaphorePermit,
}

async fn while_logged_in<T>(
    session: &auth::Session,
    work: impl Future<Output = ApiResult<T>>,
) -> ApiResult<T> {
    tokio::select! {
        biased;
        _ = session.ended() => Err(ApiError::unauthorized("上传会话已结束，请重新登录")),
        result = work => result,
    }
}

impl FromRequestParts<App> for MaterialUpload {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        app: &App,
    ) -> ApiResult<Self> {
        let session = auth::admin(app, &parts.headers, true).await?;
        let global_slot = app
            .material_upload_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| ApiError::new(429, "资料上传繁忙，请稍后续传"))?;
        let operator_slot = app
            .material_upload_operators
            .try_acquire(
                session.operator_id.clone(),
                "该账号正在上传资料，请稍后续传",
            )
            .await?;
        while_logged_in(&session, async {
            let mut db = app.distribution_upload_db.lock().await?;
            let tx = db.transaction().await?;
            auth::authorize_snapshot(&tx, &session, auth::Permission::Admin)
                .await?
                .global()
        })
        .await?;
        Ok(Self {
            session,
            _global_slot: global_slot,
            _operator_slot: operator_slot,
        })
    }
}

pub async fn create(
    State(app): State<App>,
    upload: MaterialUpload,
    request: Request,
) -> ApiResult<Json<Value>> {
    let session = &upload.session;
    let Json(input) = while_logged_in(session, async {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            Json::<Manifest>::from_request(request, &app),
        )
        .await
        .map_err(|_| ApiError::new(408, "资料清单接收超时，请重试"))?
        .map_err(|e| ApiError::new(e.status().as_u16(), &e.body_text()))
    })
    .await?;
    if !input.valid() {
        return Err(ApiError::bad(
            "资料 ID 或文件名不适用于 Windows，或大小、分块摘要无效。单文件上限 512 MiB",
        ));
    }
    let mut db = while_logged_in(session, app.distribution_upload_db.lock()).await?;
    let tx = db.transaction().await?;
    auth::authorize_snapshot(&tx, session, auth::Permission::Admin)
        .await?
        .global()?;
    let manifest = json!(input);
    tx.execute(
        "INSERT INTO distribution_artifacts(id,manifest,created_at) VALUES($1,$2,$3) ON CONFLICT(id) DO NOTHING",
        &[&input.id, &manifest, &now()],
    ).await?;
    let row = tx
        .query_one(
            "SELECT manifest FROM distribution_artifacts WHERE id=$1 FOR NO KEY UPDATE",
            &[&input.id],
        )
        .await?;
    if row.get::<_, Value>(0) != manifest {
        return Err(ApiError::conflict("文件 ID 已关联另一内容"));
    }
    let indices = verified_indices(&tx, &input).await?;
    save_readiness(&tx, session, &input.id, indices.len() == input.hashes.len()).await?;
    tx.commit().await?;
    Ok(Json(json!({"id":input.id,"uploaded":indices})))
}

async fn verified_indices(tx: &Transaction<'_>, manifest: &Manifest) -> ApiResult<Vec<i32>> {
    // Hash in PostgreSQL so a resume transfers only the indices of verified chunks.
    let rows = tx.query("SELECT chunk_index,octet_length(content),encode(sha256(content),'hex')
        FROM distribution_chunks WHERE artifact_id=$1 AND chunk_index>=0 AND chunk_index<$2 ORDER BY chunk_index",
        &[&manifest.id, &(manifest.hashes.len() as i32)]).await?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let index: i32 = row.get(0);
            (manifest.chunk_length(index as usize) == Some(row.get::<_, i32>(1) as usize)
                && manifest.hashes[index as usize] == row.get::<_, &str>(2))
            .then_some(index)
        })
        .collect())
}

async fn save_readiness(
    tx: &Transaction<'_>,
    session: &auth::Session,
    id: &str,
    ready: bool,
) -> ApiResult<()> {
    // Keep bulk reads off the shared control connection and recheck authority at commit.
    auth::authorize(tx, session, auth::Permission::Admin)
        .await?
        .global()?;
    tx.execute(
        "UPDATE distribution_artifacts SET ready=$2 WHERE id=$1 AND ready<>$2",
        &[&id, &ready],
    )
    .await?;
    Ok(())
}

pub async fn upload(
    State(app): State<App>,
    upload: MaterialUpload,
    headers: HeaderMap,
    Path((id, index)): Path<(String, i32)>,
    body: Body,
) -> ApiResult<Json<Value>> {
    let session = &upload.session;
    let item = usize::try_from(index).map_err(|_| ApiError::bad("分块索引无效"))?;
    let (expected, bytes) = while_logged_in(session, async {
        let manifest = {
            let db = app.distribution_upload_db.lock().await?;
            let row = db
                .query_opt(
                    "SELECT manifest FROM distribution_artifacts WHERE id=$1",
                    &[&id],
                )
                .await?
                .ok_or_else(|| ApiError::bad("上传文件不存在"))?;
            stored_manifest(&row, &id)
                .ok_or_else(|| ApiError::conflict("历史资料清单无效，请重新上传资料"))?
        };
        let length = manifest
            .chunk_length(item)
            .ok_or_else(|| ApiError::bad("分块索引无效"))?;
        let bytes =
            crate::upload::read_chunk(&headers, body, length, std::time::Duration::from_secs(30))
                .await?;
        if manifest.hashes[item] != bytes_digest(&bytes) {
            return Err(ApiError::bad("分块摘要不匹配"));
        }
        Ok((manifest, bytes))
    })
    .await?;
    let mut db = while_logged_in(session, app.distribution_upload_db.lock()).await?;
    let tx = db.transaction().await?;
    auth::authorize_snapshot(&tx, session, auth::Permission::Admin)
        .await?
        .global()?;
    let row = tx
        .query_opt(
            "SELECT manifest FROM distribution_artifacts WHERE id=$1 FOR NO KEY UPDATE",
            &[&id],
        )
        .await?
        .ok_or_else(|| ApiError::bad("上传文件不存在"))?;
    let manifest = stored_manifest(&row, &id)
        .filter(|current| *current == expected)
        .ok_or_else(|| ApiError::conflict("资料清单已变化，请重新选择文件"))?;
    tx.execute(
        "INSERT INTO distribution_chunks VALUES($1,$2,$3)
         ON CONFLICT(artifact_id,chunk_index) DO UPDATE SET content=EXCLUDED.content
         WHERE distribution_chunks.content IS DISTINCT FROM EXCLUDED.content",
        &[&id, &index, &&bytes[..]],
    )
    .await?;
    let count: i64 = tx
        .query_one(
            "SELECT count(*) FROM distribution_chunks WHERE artifact_id=$1 AND chunk_index>=0 AND chunk_index<$2",
            &[&id, &(manifest.hashes.len() as i32)],
        )
        .await?
        .get(0);
    let ready = count as usize == manifest.hashes.len()
        && verified_indices(&tx, &manifest).await?.len() == manifest.hashes.len();
    save_readiness(&tx, session, &id, ready).await?;
    tx.commit().await?;
    Ok(Json(json!({"id":id,"index":index,"ready":ready})))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Write {
    request_id: String,
    artifact_id: String,
    profile_version: i64,
    device_ids: Vec<String>,
    publish_at: i64,
    bytes_per_second: i64,
    #[serde(default)]
    preview_token: Option<String>,
}
pub(crate) fn stored_manifest(row: &tokio_postgres::Row, id: &str) -> Option<Manifest> {
    serde_json::from_value::<Manifest>(row.get("manifest"))
        .ok()
        .filter(|manifest| manifest.id == id && manifest.valid())
}

async fn plan(tx: &Transaction<'_>, input: &Write) -> ApiResult<Value> {
    if !valid_id(&input.request_id)
        || !valid_id(&input.artifact_id)
        || input.device_ids.is_empty()
        || input.device_ids.len() > 500
        || input.device_ids.iter().any(|id| !valid_id(id))
        || input
            .device_ids
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len()
            != input.device_ids.len()
        || input.publish_at < 0
        || input.publish_at > now() + 30 * 86400
        || !TRANSFER_RATES.contains(&input.bytes_per_second)
    {
        return Err(ApiError::bad("分发范围、发布时间或限速无效"));
    }
    let artifact = tx
        .query_opt(
            "SELECT manifest FROM distribution_artifacts WHERE id=$1 AND ready",
            &[&input.artifact_id],
        )
        .await?
        .ok_or_else(|| ApiError::bad("文件尚未完整上传并校验"))?;
    let manifest = stored_manifest(&artifact, &input.artifact_id)
        .ok_or_else(|| ApiError::conflict("历史资料清单无效，请重新上传资料"))?;
    let profile = crate::preparation::resolve(tx, input.profile_version).await?;
    let devices = tx.query("SELECT d.id,d.name,d.enrollment_generation,d.lifecycle,d.needs_review,d.excluded,m.adapter,m.generation,m.last_seen,c.actual,device_room_scope(d.id) AS rooms,EXISTS(SELECT 1 FROM distribution_jobs j WHERE j.device_id=d.id AND j.artifact_id=$2 AND j.stage IN ('queued','downloading','ready')) AS busy FROM devices d LEFT JOIN distribution_devices m ON m.device_id=d.id LEFT JOIN control_devices c ON c.device_id=d.id WHERE d.id=ANY($1)", &[&input.device_ids,&input.artifact_id]).await?;
    if devices.len() != input.device_ids.len() {
        return Err(ApiError::bad("设备不存在"));
    }
    let targets: Vec<Value> = input.device_ids.iter().map(|id| {
        let row = devices.iter().find(|row|row.get::<_,String>("id")==*id).unwrap();
        let adapter: Option<String> = row.get("adapter");
        let actual: Option<Value> = row.get("actual");
        let rooms: Option<Vec<String>> = row.get("rooms");
        let reason = if row.get::<_,String>("lifecycle")!="enabled" || row.get::<_,bool>("needs_review") || row.get::<_,bool>("excluded") || rooms.as_ref().is_none_or(Vec::is_empty) { Some("device_not_ready") }
        else if row.get::<_,Option<i64>>("generation")!=Some(row.get("enrollment_generation")) || row.get::<_,Option<i64>>("last_seen").is_none_or(|seen|now()-seen>=35) { Some("client_offline_or_unsupported") }
        else if row.get::<_,bool>("busy") { Some("transfer_active") }
        else if adapter.as_deref()==Some("service") && actual.as_ref().is_none_or(|a|a["account"]["account"]!="owned" || a["account"]["desktop_confirmed"]!=true || a["account"]["target_sid"]!=a["account"]["observed_sid"]) { Some("ordinary_account_unavailable") }
        else { None };
        json!({"device_id":id,"name":row.get::<_,String>("name"),"generation":row.get::<_,i64>("enrollment_generation"),"adapter":adapter,"room_ids":rooms,"reason":reason})
    }).collect();
    let mut result = json!({"artifact":manifest,"directory":profile.profile.work_directory,"profile_version":input.profile_version,"publish_at":input.publish_at,"bytes_per_second":input.bytes_per_second,"targets":targets});
    result["preview_token"] = json!(digest(&result.to_string()));
    Ok(result)
}

pub async fn preview(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Write>,
) -> ApiResult<Json<Value>> {
    let session = auth::admin(&app, &headers, true).await?;
    let mut db = app.preview_db.lock().await?;
    let tx = db
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await?;
    let actor = auth::authorize_snapshot(&tx, &session, auth::Permission::Operate).await?;
    actor
        .devices(&tx, &input.device_ids, &input.request_id)
        .await?;
    Ok(Json(plan(&tx, &input).await?))
}
pub async fn commit(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Write>,
) -> ApiResult<Json<Value>> {
    let session = auth::admin(&app, &headers, true).await?;
    let mut db = app.db.lock().await?;
    let tx = db.transaction().await?;
    let actor = auth::authorize(&tx, &session, auth::Permission::Operate).await?;
    actor
        .devices(&tx, &input.device_ids, &input.request_id)
        .await?;
    let payload = json!(input);
    if let Some(previous) =
        management::previous(&tx, &input.request_id, "distribution_commit", &payload).await?
    {
        return Ok(Json(previous));
    }
    let plan = plan(&tx, &input).await?;
    if plan["preview_token"].as_str() != input.preview_token.as_deref() {
        return Err(ApiError::conflict("分发配置或目标已变化，请重新预览"));
    }
    let mut ids = Vec::new();
    for target in plan["targets"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|target| target["reason"].is_null())
    {
        let id = token();
        let rooms: Vec<String> =
            serde_json::from_value(target["room_ids"].clone()).map_err(|_| ApiError::internal())?;
        tx.execute("INSERT INTO distribution_jobs(id,request_id,actor_id,actor_version,device_id,generation,room_ids,artifact_id,directory,adapter,publish_at,bytes_per_second,stage,updated_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,'queued',$13)",
            &[&id,&input.request_id,&actor.id,&actor.version,&target["device_id"].as_str().unwrap(),&target["generation"].as_i64().unwrap(),&rooms,&input.artifact_id,&plan["directory"].as_str().unwrap(),&target["adapter"].as_str().unwrap(),&input.publish_at,&input.bytes_per_second,&now()]).await?;
        ids.push(id);
    }
    if ids.is_empty() {
        return Err(ApiError::conflict("没有可分发目标，请检查逐机原因"));
    }
    let response = json!({"request_id":input.request_id,"jobs":ids,"preview":plan});
    management::record(
        &tx,
        &input.request_id,
        "distribution_commit",
        &payload,
        &response,
    )
    .await?;
    tx.commit().await?;
    Ok(Json(response))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cancel {
    request_id: String,
    job_id: String,
}
pub async fn cancel(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Cancel>,
) -> ApiResult<Json<Value>> {
    if !valid_id(&input.request_id) || !valid_id(&input.job_id) {
        return Err(ApiError::bad("请求编号无效"));
    }
    let session = auth::admin(&app, &headers, true).await?;
    let mut db = app.db.lock().await?;
    let tx = db.transaction().await?;
    let actor = auth::authorize(&tx, &session, auth::Permission::Operate).await?;
    let row = tx
        .query_opt(
            "SELECT room_ids FROM distribution_jobs WHERE id=$1",
            &[&input.job_id],
        )
        .await?
        .ok_or_else(|| ApiError::bad("任务不存在"))?;
    actor.rooms(Some(&row.get::<_, Vec<String>>(0)))?;
    let payload = json!(input);
    if let Some(previous) =
        management::previous(&tx, &input.request_id, "distribution_cancel", &payload).await?
    {
        return Ok(Json(previous));
    }
    if tx.execute("UPDATE distribution_jobs SET stage='cancelled',detail='cancelled_by_operator',updated_at=$2 WHERE id=$1 AND NOT publication_claimed AND stage IN ('queued','downloading','ready')", &[&input.job_id,&now()]).await? != 1 {
        return Err(ApiError::conflict("任务已进入发布或已经结束，请核对逐机结果"));
    }
    let response = json!({"job_id":input.job_id});
    management::record(
        &tx,
        &input.request_id,
        "distribution_cancel",
        &payload,
        &response,
    )
    .await?;
    tx.commit().await?;
    Ok(Json(response))
}

const AUTHORIZED_JOB: &str = "SELECT 1 FROM devices d,operators o WHERE d.id=j.device_id
    AND d.enrollment_generation=j.generation
    AND d.lifecycle='enabled'
    AND NOT d.needs_review
    AND NOT d.excluded
    AND o.id=j.actor_id
    AND o.version=j.actor_version
    AND o.enabled
    AND o.role<>'viewer'
    AND (o.all_rooms OR j.room_ids<@o.room_ids)
    AND device_room_scope(d.id)=j.room_ids";

pub(crate) async fn expire_device_jobs(tx: &Transaction<'_>, device: &str) -> ApiResult<()> {
    let sql = format!("UPDATE distribution_jobs j
        SET stage=CASE WHEN publication_claimed THEN 'failed' ELSE 'cancelled' END,
            detail=CASE WHEN publication_claimed THEN 'publication_unconfirmed' ELSE 'authorization_changed' END,updated_at=$2
        WHERE j.device_id=$1 AND j.stage IN ('queued','downloading','ready') AND NOT EXISTS({AUTHORIZED_JOB})");
    tx.execute(&sql, &[&device, &now()]).await?;
    Ok(())
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Poll {
    pub adapter: String,
}
pub async fn poll(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Poll>,
) -> ApiResult<Json<Value>> {
    if !["service", "simulation"].contains(&input.adapter.as_str()) {
        return Err(ApiError::bad("分发适配器不兼容"));
    }
    let mut db = app.db.lock().await?;
    let tx = db.transaction().await?;
    seating::lock(&tx).await?;
    let device = auth::device(&tx, &headers).await?;
    expire_device_jobs(&tx, &device).await?;
    let rows=tx.query("SELECT j.*,a.manifest FROM distribution_jobs j JOIN distribution_artifacts a ON a.id=j.artifact_id
        LEFT JOIN distribution_devices m ON m.device_id=j.device_id AND m.generation=j.generation AND m.adapter=j.adapter
        WHERE j.device_id=$1 AND j.adapter=$2 AND j.stage IN ('queued','downloading','ready')
        ORDER BY (j.stage='ready' AND NOT j.publication_claimed AND j.publish_at>$3),
                 (j.id<=COALESCE(m.last_job_id,'')),j.id LIMIT 4",
        &[&device,&input.adapter,&now()]).await?;
    // Rotating the first slot also lets an older agent advance if it stops at one failed job.
    let first = rows.first().map(|row| row.get::<_, String>("id"));
    tx.execute("INSERT INTO distribution_devices(device_id,adapter,generation,last_seen,last_job_id)
        SELECT id,$2,enrollment_generation,$3,$4 FROM devices WHERE id=$1
        ON CONFLICT(device_id) DO UPDATE SET adapter=excluded.adapter,generation=excluded.generation,
        last_seen=excluded.last_seen,last_job_id=excluded.last_job_id", &[&device,&input.adapter,&now(),&first]).await?;
    let mut commands = Vec::new();
    for row in rows {
        let Some(manifest) = stored_manifest(&row, row.get("artifact_id")) else {
            tx.execute("UPDATE distribution_jobs SET stage='failed',detail=CASE WHEN publication_claimed THEN 'publication_unconfirmed' ELSE 'manifest_invalid' END,updated_at=$2 WHERE id=$1", &[&row.get::<_,String>("id"), &now()]).await?;
            continue;
        };
        let mut publish: bool = row.get("publication_claimed");
        let ready = row.get::<_, &str>("stage") == "ready";
        if !TRANSFER_RATES.contains(&row.get::<_, i64>("bytes_per_second"))
            || (ready
                && (row.get::<_, &str>("detail") != "awaiting_publication"
                    || row.get::<_, i32>("verified_chunks") != manifest.hashes.len() as i32))
        {
            tx.execute("UPDATE distribution_jobs SET stage='failed',detail=CASE WHEN publication_claimed THEN 'publication_unconfirmed' ELSE 'progress_invalid' END,updated_at=$2 WHERE id=$1", &[&row.get::<_,String>("id"), &now()]).await?;
            continue;
        }
        if !publish && ready && row.get::<_, i64>("publish_at") <= now() {
            tx.execute(
                "UPDATE distribution_jobs SET publication_claimed=true WHERE id=$1",
                &[&row.get::<_, String>("id")],
            )
            .await?;
            publish = true;
        }
        commands.push(Command {
            job_id: row.get("id"),
            device_id: device.clone(),
            generation: row.get("generation"),
            manifest,
            directory: row.get("directory"),
            publish,
            bytes_per_second: row.get::<_, i64>("bytes_per_second") as u64,
            adapter: input.adapter.clone(),
        });
    }
    tx.commit().await?;
    Ok(Json(json!({"jobs":commands})))
}
pub async fn download(
    State(app): State<App>,
    headers: HeaderMap,
    Path((job, index)): Path<(String, i32)>,
) -> ApiResult<impl IntoResponse> {
    download_chunk(&app, &headers, DownloadTarget::Distribution(&job), index).await
}

enum DownloadTarget<'a> {
    Distribution(&'a str),
    Desktop { job: &'a str, artifact: &'a str },
}

#[derive(PartialEq)]
struct DownloadGrant {
    device: String,
    artifact: String,
    rate: i64,
    desktop: Option<(String, wccs_protocol::control::DesktopMaterial)>,
}

impl DownloadTarget<'_> {
    async fn grant(
        &self,
        app: &App,
        tx: &Transaction<'_>,
        queries: &crate::waiting::WaitingQueries,
        device: String,
    ) -> ApiResult<Option<DownloadGrant>> {
        match self {
            Self::Distribution(job) => {
                let sql = format!(
                    "SELECT j.artifact_id,j.bytes_per_second FROM distribution_jobs j
                    WHERE j.id=$1 AND j.device_id=$2 AND j.stage IN ('queued','downloading','ready')
                    AND EXISTS({AUTHORIZED_JOB})"
                );
                let row = tx.query_opt(&sql, &[job, &device]).await?;
                Ok(row.map(|row| DownloadGrant {
                    device,
                    artifact: row.get(0),
                    rate: row.get(1),
                    desktop: None,
                }))
            }
            Self::Desktop { job, artifact } => {
                let control = tx
                    .query_opt(
                        "SELECT c.instance_id,c.session_key,c.connection_id FROM control_devices c
                     JOIN waiting_commands w ON w.device_id=c.device_id WHERE c.device_id=$1
                     AND c.connected AND c.server_epoch=$2 AND c.last_seen>$3::bigint-15
                     AND w.id=$4 AND w.stage IN ('accepted','executing')",
                        &[&device, &app.server_epoch, &now(), job],
                    )
                    .await?;
                let Some(control) = control else {
                    return Ok(None);
                };
                let current =
                    crate::waiting::current(tx, queries, &device, control.get(0), control.get(1))
                        .await?;
                let material = current
                    .filter(|c| c.command_id == *job)
                    .and_then(|c| c.desktop_files)
                    .and_then(|files| files.materials.into_iter().find(|f| f.id == *artifact));
                Ok(material.map(|material| DownloadGrant {
                    device,
                    artifact: material.id.clone(),
                    rate: 4 * 1024 * 1024,
                    desktop: Some((control.get(2), material)),
                }))
            }
        }
    }

    fn denied(&self) -> ApiError {
        match self {
            Self::Distribution(_) => ApiError::conflict("分发授权已撤销或分块不存在"),
            Self::Desktop { .. } => ApiError::forbidden("开赛桌面下载授权已结束"),
        }
    }

    async fn read(
        &self,
        app: &App,
        headers: &HeaderMap,
        index: i32,
        reserved: Option<&DownloadGrant>,
    ) -> ApiResult<(DownloadGrant, tokio_postgres::Row)> {
        let database = if reserved.is_some() {
            &app.db
        } else {
            &app.download_admission_db
        };
        let mut db = database.connection().await?;
        let (tx, queries) = db.waiting_transaction().await?;
        // Ordinary reservations read current metadata. Only final reads and desktop
        // command transitions need the management write fence.
        if reserved.is_some() || matches!(self, Self::Desktop { .. }) {
            seating::lock(&tx).await?;
        }
        let device = auth::device(&tx, headers).await?;
        let grant = self.grant(app, &tx, queries, device.clone()).await?;
        let Some(grant) = grant.filter(|g| reserved.is_none_or(|previous| previous == g)) else {
            if matches!(self, Self::Distribution(_)) {
                if reserved.is_none() {
                    seating::lock(&tx).await?;
                }
                expire_device_jobs(&tx, &device).await?;
            }
            tx.commit().await?;
            return Err(self.denied());
        };

        // Reserve only the stored length. Fetch the payload after the rate wait,
        // in the transaction that checked the current credential and task.
        let row = tx.query_opt(
            "SELECT a.id,octet_length(c.content) AS size,CASE WHEN $3 THEN a.manifest END AS manifest,
             CASE WHEN $3 THEN c.content END AS content FROM distribution_chunks c
             JOIN distribution_artifacts a ON a.id=c.artifact_id AND a.ready
             WHERE c.artifact_id=$1 AND c.chunk_index=$2 AND octet_length(c.content) BETWEEN 1 AND $4",
            &[&grant.artifact, &index, &reserved.is_some(), &(wccs_protocol::distribution::CHUNK_SIZE as i32)],
        ).await?;
        tx.commit().await?;
        let row = row.ok_or_else(|| match self {
            Self::Distribution(_) => self.denied(),
            Self::Desktop { .. } => ApiError::bad("资料分块不存在或尚未就绪"),
        })?;
        Ok((grant, row))
    }
}

async fn download_chunk(
    app: &App,
    headers: &HeaderMap,
    target: DownloadTarget<'_>,
    index: i32,
) -> ApiResult<axum::response::Response> {
    let _slot = auth::device_transfer_slot(
        headers,
        &app.download_slots,
        &app.download_waiters,
        &app.download_admission_db,
        "下载并发繁忙，请续传重试",
    )
    .await?;
    let (grant, metadata) = target.read(app, headers, index, None).await?;
    let size: i32 = metadata.get("size");
    if !TRANSFER_RATES.contains(&grant.rate) {
        return Err(ApiError::conflict("任务限速无效，请核对分发配置"));
    }
    throttle(app, &grant.device, size as usize, grant.rate).await?;
    let (_, row) = target.read(app, headers, index, Some(&grant)).await?;
    let bytes = verified_download(
        &row,
        index,
        grant.desktop.as_ref().map(|(_, material)| material),
    )?;
    if bytes.len() != size as usize {
        return Err(ApiError::conflict("资料分块长度已变化，请重新请求"));
    }
    Ok(([("Content-Type", "application/octet-stream")], bytes).into_response())
}

fn verified_download(
    row: &tokio_postgres::Row,
    index: i32,
    frozen: Option<&wccs_protocol::control::DesktopMaterial>,
) -> ApiResult<Vec<u8>> {
    let invalid = || ApiError::conflict("资料分块与清单不符，请重新上传资料");
    let manifest = stored_manifest(row, row.get("id")).ok_or_else(invalid)?;
    if frozen.is_some_and(|f| {
        f.name != manifest.name
            || f.size != manifest.size
            || f.chunks_digest != digest(&manifest.hashes.concat())
    }) {
        return Err(ApiError::conflict("桌面资料清单已变化，请重新预览开赛任务"));
    }
    let bytes: Vec<u8> = row.get("content");
    let index = usize::try_from(index).map_err(|_| invalid())?;
    if manifest.chunk_length(index) != Some(bytes.len())
        || manifest.hashes[index] != bytes_digest(&bytes)
    {
        return Err(invalid());
    }
    Ok(bytes)
}

async fn throttle(app: &App, device: &str, size: usize, limit: i64) -> ApiResult<()> {
    let duration = std::time::Duration::from_secs_f64(size as f64 / limit as f64);
    {
        let mut limits = app.download_limits.lock().await;
        let now = std::time::Instant::now();
        limits.retain(|_, expires| *expires > now);
        if limits.contains_key(device) {
            return Err(ApiError::new(429, "此设备达到下载限速，请续传重试"));
        }
        limits.insert(device.to_owned(), now + duration);
    }
    tokio::time::sleep(duration).await;
    Ok(())
}
pub async fn desktop_chunk(
    State(app): State<App>,
    headers: HeaderMap,
    Path((job, artifact, index)): Path<(String, String, i32)>,
) -> ApiResult<impl IntoResponse> {
    download_chunk(
        &app,
        &headers,
        DownloadTarget::Desktop {
            job: &job,
            artifact: &artifact,
        },
        index,
    )
    .await
}

#[derive(Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ReceiptDisposition {
    Recorded,
    PublicationConfirmed,
    Duplicate,
    Superseded,
    Cancelled,
}

fn classify_receipt(row: &tokio_postgres::Row, input: &Progress) -> ApiResult<ReceiptDisposition> {
    if !row.get::<_, bool>("same_generation") {
        return Err(ApiError::new(410, "分发回执所属的设备注册代次已结束"));
    }
    let stage: &str = row.get("stage");
    let detail: &str = row.get("detail");
    let count: i32 = row.get("verified_chunks");
    let claimed: bool = row.get("publication_claimed");
    let terminal_report = matches!(input.stage.as_str(), "published" | "failed");
    let late =
        stage == "failed" && detail == "publication_unconfirmed" && claimed && terminal_report;
    if stage == "cancelled" {
        if input.stage == "published" {
            return Err(ApiError::conflict("已取消的分发任务不能确认发布"));
        }
        return Ok(ReceiptDisposition::Cancelled);
    }
    if !late && matches!(stage, "published" | "failed") {
        if !terminal_report {
            return Ok(ReceiptDisposition::Superseded);
        }
        if stage == input.stage && detail == input.detail && count == input.verified_chunks as i32 {
            return Ok(ReceiptDisposition::Duplicate);
        }
        return Err(ApiError::conflict(
            "分发终态与已保存的回执不同，请核对任务结果",
        ));
    }

    let manifest = stored_manifest(row, row.get("artifact_id"))
        .ok_or_else(|| ApiError::conflict("分发任务清单无效，请核对原资料"))?;
    if input.verified_chunks > manifest.hashes.len()
        || (matches!(input.stage.as_str(), "ready" | "published")
            && input.verified_chunks != manifest.hashes.len())
        || (input.stage == "published" && !claimed)
    {
        return Err(ApiError::bad("分发进度或发布许可不匹配"));
    }
    if late {
        return Ok(ReceiptDisposition::PublicationConfirmed);
    }
    if stage == input.stage && detail == input.detail && count == input.verified_chunks as i32 {
        return Ok(ReceiptDisposition::Duplicate);
    }
    // An agent rebuilding its cache may report an earlier prefix. It can still
    // fetch the missing bytes and must verify all of them locally before publishing.
    if input.stage == "downloading" && (stage == "ready" || (input.verified_chunks as i32) < count)
    {
        return Ok(ReceiptDisposition::Superseded);
    }
    Ok(ReceiptDisposition::Recorded)
}

pub async fn progress(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Progress>,
) -> ApiResult<Json<Value>> {
    if !input.valid() {
        return Err(ApiError::bad("分发结果无效"));
    }
    let mut db = app.db.lock().await?;
    let tx = db.transaction().await?;
    seating::lock(&tx).await?;
    let device = auth::device(&tx, &headers).await?;
    expire_device_jobs(&tx, &device).await?;
    let row = tx.query_opt("SELECT j.*,a.manifest,d.enrollment_generation=j.generation AS same_generation
        FROM distribution_jobs j JOIN distribution_artifacts a ON a.id=j.artifact_id JOIN devices d ON d.id=j.device_id
        WHERE j.id=$1 AND j.device_id=$2", &[&input.job_id,&device]).await?;
    let decision = row
        .ok_or_else(|| ApiError::forbidden("分发任务不属于本设备"))
        .and_then(|row| classify_receipt(&row, &input));
    let disposition = match decision {
        Ok(value) => value,
        Err(error) => {
            // Keep revocations discovered above even when the receipt is rejected.
            tx.commit().await?;
            return Err(error);
        }
    };
    if matches!(
        disposition,
        ReceiptDisposition::Recorded | ReceiptDisposition::PublicationConfirmed
    ) {
        let at = now();
        tx.execute("UPDATE distribution_jobs SET stage=$2,verified_chunks=$3,detail=$4,updated_at=$5 WHERE id=$1",
            &[&input.job_id,&input.stage,&(input.verified_chunks as i32),&input.detail,&at]).await?;
        if disposition == ReceiptDisposition::PublicationConfirmed {
            // The original uncertainty already owns the trigger's per-job event ID.
            tx.execute("INSERT INTO events(source,source_id,category,occurred_at,actor_id,operation,target,device_ids,room_ids,request_id,outcome,detail)
                SELECT 'distribution',id||':publication-result','device_report',updated_at,actor_id,'file_distribution',device_id,
                    ARRAY[device_id],room_ids,request_id,stage,jsonb_build_object('artifact_id',artifact_id,'detail',detail,'adapter',adapter,'previous_detail','publication_unconfirmed')
                FROM distribution_jobs WHERE id=$1", &[&input.job_id]).await?;
        }
    }
    tx.commit().await?;
    Ok(Json(
        json!({"job_id":input.job_id,"accepted":true,"cancelled":disposition==ReceiptDisposition::Cancelled,"disposition":disposition}),
    ))
}
