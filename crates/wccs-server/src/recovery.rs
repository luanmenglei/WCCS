use crate::{ApiError, ApiResult, App, auth};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::HeaderMap,
    response::IntoResponse,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_postgres::Transaction;
use wccs_protocol::{
    bytes_digest,
    maintenance::Command,
    now,
    recovery::{Options, Snapshot},
};

pub(crate) struct Previous {
    instance: String,
    generation: i64,
    reference: Value,
}

impl Previous {
    pub(crate) fn reference(&self, instance: Option<&str>, generation: i64) -> ApiResult<&Value> {
        if Some(self.instance.as_str()) != instance || self.generation != generation {
            return Err(ApiError::conflict("设备代次或实例已变化，请重新检查"));
        }
        Ok(&self.reference)
    }
}

pub(crate) fn completion_detail(options: &Options) -> Option<&'static str> {
    match options.action.as_str() {
        "inspect" => Some("recovery_inspected"),
        "archive" if options.extensions.is_empty() => Some("archive_skipped"),
        "archive" => Some("archive_verified"),
        "clean" => Some("cleanup_complete"),
        "reboot" => Some("reboot_requested"),
        _ => None,
    }
}

fn follows(options: &Options, previous: &Options) -> bool {
    matches!(
        (previous.action.as_str(), options.action.as_str()),
        ("inspect", "archive") | ("archive", "clean") | ("clean", "reboot")
    ) && options.same_scope(previous)
}

// Start at each proposed predecessor or in-flight job and follow its immutable
// references to inspection. Only compact metadata is read, even for a 300-seat batch.
async fn confirmed_histories(
    tx: &Transaction<'_>,
    jobs: &[String],
) -> ApiResult<std::collections::HashSet<String>> {
    let rows = tx
        .query(
            "WITH RECURSIVE chain AS (
        SELECT id AS root,device_id,recovery_template->'options' AS options,
               recovery_reference->>'job_id' AS frozen,inspection_source,archive_source,
               recovery_instance,recovery_generation,NULL::text AS detail,0 AS depth
        FROM maintenance_jobs WHERE id=ANY($1)
        UNION ALL
        SELECT c.root,p.device_id,p.recovery_template->'options',p.recovery_reference->>'job_id',
               p.inspection_source,p.archive_source,p.recovery_instance,p.recovery_generation,
               p.recovery_summary->>'detail',c.depth+1
        FROM chain c JOIN maintenance_jobs p ON p.device_id=c.device_id
             AND p.request_id=c.options->>'previous_request' AND (c.frozen IS NULL OR p.id=c.frozen)
        WHERE c.depth<3 AND p.stage='succeeded' AND p.recovery_files IS NOT NULL
          AND p.recovery_instance=c.recovery_instance AND p.recovery_generation=c.recovery_generation
          AND c.inspection_source=COALESCE(p.inspection_source,p.id)
          AND c.archive_source IS NOT DISTINCT FROM CASE WHEN c.options->>'action'='clean' THEN p.id ELSE p.archive_source END
          AND NOT (p.recovery_summary @> '{\"steps\":[{\"outcome\":\"failed\"}]}')
          AND (p.recovery_template#>>'{options,action}'<>'archive'
               OR EXISTS(SELECT 1 FROM recovery_archives a WHERE a.job_id=p.id AND a.verified)))
        SELECT root,options,detail,depth FROM chain ORDER BY root,depth DESC",
            &[&jobs],
        )
        .await?;
    let mut confirmed = std::collections::HashSet::new();
    let mut previous: Option<(String, Options)> = None;
    for row in rows {
        let root: String = row.get(0);
        let depth: i32 = row.get(3);
        let options = row
            .get::<_, Option<Value>>(1)
            .and_then(|v| serde_json::from_value::<Options>(v).ok());
        let Some(options) = options.filter(|opts| opts.valid()) else {
            previous = None;
            continue;
        };
        let has_source = options.action == "inspect"
            || previous
                .as_ref()
                .is_some_and(|(origin, old)| origin == &root && follows(&options, old));
        // At depth zero the caller is checking the authority to run the job itself.
        let valid = has_source
            && (depth == 0 || completion_detail(&options) == row.get::<_, Option<&str>>(2));
        if depth == 0 && valid {
            confirmed.insert(root.clone());
        }
        previous = valid.then_some((root, options));
    }
    Ok(confirmed)
}

pub(crate) async fn predecessor_confirmed(tx: &Transaction<'_>, job: &str) -> ApiResult<bool> {
    Ok(confirmed_histories(tx, &[job.to_owned()])
        .await?
        .contains(job))
}

pub(crate) async fn reject_delivery(
    tx: &Transaction<'_>,
    job: &str,
    detail: &str,
) -> ApiResult<()> {
    tx.execute("WITH rejected AS (
        UPDATE maintenance_jobs SET stage=CASE WHEN delivered THEN 'interrupted' ELSE 'failed' END,
          result=jsonb_build_object('job_id',id,'stage',CASE WHEN delivered THEN 'interrupted' ELSE 'failed' END,'detail',$2::text,'steps','[]'::jsonb),updated_at=$3
        WHERE id=$1 AND stage IN ('queued','accepted','executing')
        RETURNING id,device_id,room_ids,request_id,recovery_contest,stage,result)
        INSERT INTO events(source,source_id,category,occurred_at,operation,target,device_ids,room_ids,request_id,outcome,detail,contest_id)
        SELECT 'maintenance',id||'-delivery','task_result',$3,'maintenance_delivery_failed',id,ARRAY[device_id],room_ids,request_id,stage,result,recovery_contest FROM rejected",
        &[&job,&detail,&now()]).await?;
    Ok(())
}

pub(crate) async fn references(
    tx: &Transaction<'_>,
    options: &Options,
    devices: &[String],
    actor: &auth::Identity,
) -> ApiResult<std::collections::HashMap<String, Previous>> {
    if !tx
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM contests WHERE id=$1)",
            &[&options.contest_id],
        )
        .await?
        .get::<_, bool>(0)
    {
        return Err(ApiError::bad("请选择已创建的比赛"));
    }
    let mut references = std::collections::HashMap::new();
    let Some(previous) = &options.previous_request else {
        return Ok(references);
    };
    let rows = tx.query("SELECT j.device_id,j.id,j.recovery_template->'options' AS options,j.recovery_summary->>'detail' AS result_detail,
        (j.recovery_summary @> '{\"steps\":[{\"outcome\":\"failed\"}]}') AS failed_step,j.recovery_instance,j.recovery_generation,
        COALESCE(j.inspection_source,j.id) AS inspection_job,
        CASE WHEN $3='clean' THEN j.id ELSE j.archive_source END AS archive_job,
        j.recovery_files,j.recovery_directories,j.recovery_bytes::text,j.recovery_volume,j.recovery_collected,a.verified
        FROM maintenance_jobs j LEFT JOIN recovery_archives a ON a.job_id=CASE WHEN $3='clean' THEN j.id ELSE j.archive_source END
        WHERE j.request_id=$1 AND j.device_id=ANY($2) AND j.stage='succeeded' AND j.recovery_files IS NOT NULL AND ($4 OR (cardinality(j.room_ids)>0 AND j.room_ids<@$5))",
        &[previous,&devices,&options.action,&actor.all_rooms,&actor.room_ids]).await?;
    if rows.len() != devices.len() {
        return Err(ApiError::conflict(
            "前一步尚未成功或缺少清单，请核对逐机结果",
        ));
    }
    if options.action != "archive" {
        let jobs: Vec<String> = rows.iter().map(|r| r.get("id")).collect();
        if confirmed_histories(tx, &jobs).await?.len() != jobs.len() {
            return Err(ApiError::conflict("恢复步骤引用的历史回执无效，请重新检查"));
        }
    }
    for row in rows {
        let old: Options = row
            .get::<_, Option<Value>>("options")
            .and_then(|value| serde_json::from_value(value).ok())
            .ok_or_else(|| ApiError::conflict("前一步缺少有效的恢复范围，请重新检查"))?;
        if row.get::<_, Option<bool>>("failed_step") != Some(false)
            || !old.valid()
            || !follows(options, &old)
            || completion_detail(&old) != row.get("result_detail")
        {
            return Err(ApiError::conflict(
                "前一步回执与恢复步骤或范围不符，请重新检查",
            ));
        }
        let archive_job: Option<String> = row.get("archive_job");
        if archive_job.is_some() && row.get::<_, Option<bool>>("verified") != Some(true) {
            return Err(ApiError::conflict("归档或跳过回执尚未由服务器核验"));
        }
        let reference = json!({"job_id":row.get::<_,String>("id"),"inspection_job":row.get::<_,String>("inspection_job"),
            "archive_job":archive_job,"volume":row.try_get::<_,Value>("recovery_volume").map_err(|_|ApiError::conflict("前一步缺少卷身份"))?,"collected_count":row.get::<_,i32>("recovery_collected"),"file_count":row.get::<_,i32>("recovery_files"),"directory_count":row.get::<_,i32>("recovery_directories"),"total_bytes":row.get::<_,String>("recovery_bytes")});
        references.insert(
            row.get("device_id"),
            Previous {
                instance: row
                    .try_get("recovery_instance")
                    .map_err(|_| ApiError::conflict("前一步缺少设备实例"))?,
                generation: row
                    .try_get("recovery_generation")
                    .map_err(|_| ApiError::conflict("前一步缺少设备代次"))?,
                reference,
            },
        );
    }
    Ok(references)
}

// Load one immutable predecessor off the heartbeat connection. Delivery rechecks the lease afterwards.
pub(crate) async fn prepare_delivery(app: &App, job: &str) -> ApiResult<()> {
    let mut db = app.archive_db.lock().await?;
    let tx = db.transaction().await?;
    let Some(row) = tx
        .query_opt(
            "SELECT j.command,j.recovery_reference,p.result->'recovery'
        FROM maintenance_jobs j JOIN maintenance_jobs p ON p.id=j.recovery_reference->>'job_id'
        WHERE j.id=$1 AND j.command_digest='' AND j.stage='queued' AND NOT j.delivered AND NOT j.cancel_requested AND p.stage='succeeded'
        FOR UPDATE OF j",
            &[&job],
        )
        .await?
    else {
        return Ok(());
    };
    let mut command: Value = row.get(0);
    let reference: Value = row.get(1);
    command["recovery"] = json!({"inspection_job":reference["inspection_job"],"archive_job":reference["archive_job"],"manifest":row.get::<_,Option<Value>>(2)});
    let Some(typed) = serde_json::from_value::<Command>(command)
        .ok()
        .filter(|command| {
            matches!((&command.template, &command.recovery),
            (wccs_protocol::maintenance::Template::Recovery { options }, Some(snapshot))
            if snapshot.manifest.valid_for(options))
        })
    else {
        // An undeliverable frozen snapshot cannot improve on retry. Release its queue position.
        reject_delivery(&tx, job, "recovery_snapshot_invalid").await?;
        tx.commit().await?;
        return Ok(());
    };
    let value = json!(typed);
    tx.execute(
        "UPDATE maintenance_jobs SET delivery_command=$2,command_digest=$3 WHERE id=$1",
        &[&job, &value, &wccs_protocol::digest(&value.to_string())],
    )
    .await?;
    if value["template"]["options"]["action"] == "archive" {
        tx.execute(
            "INSERT INTO recovery_archives(job_id,snapshot,options) VALUES($1,$2,$3)",
            &[&job, &value["recovery"], &value["template"]["options"]],
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn active(tx: &Transaction<'_>, headers: &HeaderMap, job: &str) -> ApiResult<String> {
    let device = auth::device(tx, headers).await?;
    tx.query_opt("SELECT 1 FROM recovery_archives a JOIN maintenance_jobs j ON j.id=a.job_id JOIN devices d ON d.id=j.device_id JOIN operators o ON o.id=j.actor_id JOIN control_devices c ON c.device_id=d.id WHERE a.job_id=$1 AND d.id=$2 AND d.lifecycle='enabled' AND (j.command->>'generation')::bigint=d.enrollment_generation AND (j.command->>'device_version')::bigint=d.lifecycle_version AND (j.command->>'address_version')::bigint=d.address_version AND j.stage IN ('accepted','executing') AND NOT j.cancel_requested AND j.expires_at>$3 AND o.enabled AND o.version=j.actor_version AND o.role<>'viewer' AND (o.all_rooms OR (cardinality(j.room_ids)>0 AND j.room_ids<@o.room_ids AND device_room_scope(d.id)<@o.room_ids)) AND j.grant_connection=c.connection_id AND j.grant_epoch=c.server_epoch AND c.connected AND c.last_seen>$3-15 AND c.instance_id=j.command->>'instance_id' AND c.session_key=j.command->>'session_key'", &[&job,&device,&now()]).await?
        .ok_or_else(||ApiError::conflict("归档任务授权已结束，请重新检查并重试"))?;
    if !predecessor_confirmed(tx, job).await? {
        return Err(ApiError::conflict("归档所引用的检查回执无效，请重新检查"));
    }
    Ok(device)
}

async fn archive_chunk(
    tx: &Transaction<'_>,
    job: &str,
    file: i32,
    index: usize,
) -> ApiResult<(usize, String)> {
    let row = tx.query_opt("SELECT (snapshot#>'{manifest,files}')->$2::integer,options FROM recovery_archives WHERE job_id=$1", &[&job, &file]).await?
        .ok_or_else(|| ApiError::conflict("归档任务已变化，请重新检查"))?;
    let entry: wccs_protocol::recovery::File = serde_json::from_value(
        row.get::<_, Option<Value>>(0)
            .ok_or_else(|| ApiError::bad("归档文件索引无效"))?,
    )
    .map_err(|_| ApiError::internal())?;
    let options: Options = serde_json::from_value(row.get(1)).map_err(|_| ApiError::internal())?;
    let length = entry
        .chunk_length(index)
        .filter(|_| options.collects(&entry.path))
        .ok_or_else(|| ApiError::bad("归档分块不在收集范围内"))?;
    Ok((length, entry.hashes[index].clone()))
}

pub async fn upload(
    State(app): State<App>,
    headers: HeaderMap,
    Path((job, file, index)): Path<(String, usize, usize)>,
    body: axum::body::Body,
) -> ApiResult<Json<Value>> {
    let file = i32::try_from(file).map_err(|_| ApiError::bad("归档文件索引无效"))?;
    let chunk_index = i32::try_from(index).map_err(|_| ApiError::bad("归档分块索引无效"))?;
    let _slot = auth::device_transfer_slot(
        &headers,
        &app.archive_upload_slots,
        &app.archive_upload_waiters,
        &app.archive_upload_db,
        "归档上传繁忙，请重试",
    )
    .await?;
    let (device, (length, hash)) = {
        let mut db = app.archive_upload_db.lock().await?;
        let tx = db.transaction().await?;
        let device = active(&tx, &headers, &job).await?;
        (device, archive_chunk(&tx, &job, file, index).await?)
    };
    let _device_slot = app
        .archive_upload_devices
        .try_acquire(device, "该设备的归档分块正在接收，请重试")
        .await?;
    let bytes =
        crate::upload::read_chunk(&headers, body, length, std::time::Duration::from_secs(30))
            .await?;
    if bytes_digest(&bytes) != hash {
        return Err(ApiError::bad("归档分块摘要不匹配"));
    }

    let mut db = app.archive_upload_db.lock().await?;
    let tx = db.transaction().await?;
    tx.query_opt(
        "SELECT 1 FROM recovery_archives WHERE job_id=$1 FOR NO KEY UPDATE",
        &[&job],
    )
    .await?
    .ok_or_else(|| ApiError::conflict("归档任务已变化，请重新检查"))?;
    if archive_chunk(&tx, &job, file, index).await? != (length, hash) {
        return Err(ApiError::conflict("归档分块清单已变化，请重新检查"));
    }
    crate::seating::lock(&tx).await?;
    active(&tx, &headers, &job).await?;
    let changed = tx
        .execute(
            "INSERT INTO recovery_chunks VALUES($1,$2,$3,$4)
        ON CONFLICT(job_id,file_index,chunk_index) DO UPDATE SET content=EXCLUDED.content
        WHERE recovery_chunks.content IS DISTINCT FROM EXCLUDED.content",
            &[&job, &file, &chunk_index, &&bytes[..]],
        )
        .await?;
    if changed != 0 {
        tx.execute(
            "UPDATE recovery_archives SET verified=false WHERE job_id=$1 AND verified",
            &[&job],
        )
        .await?;
    }
    tx.commit().await?;
    Ok(Json(
        json!({"accepted":true,"file_index":file,"chunk_index":index}),
    ))
}
pub async fn finish(
    State(app): State<App>,
    headers: HeaderMap,
    Path(job): Path<String>,
) -> ApiResult<Json<Value>> {
    let mut db = app.archive_db.lock().await?;
    let tx = db.transaction().await?;
    active(&tx, &headers, &job).await?;
    let row = tx
        .query_one(
            "SELECT snapshot,options FROM recovery_archives WHERE job_id=$1 FOR NO KEY UPDATE",
            &[&job],
        )
        .await?;
    let result = verify_archive(&tx, &job, &row).await;
    crate::seating::lock(&tx).await?;
    if result.is_ok() {
        active(&tx, &headers, &job).await?;
    }
    let verified = result.is_ok();
    tx.execute(
        "UPDATE recovery_archives SET verified=$2 WHERE job_id=$1 AND verified<>$2",
        &[&job, &verified],
    )
    .await?;
    tx.commit().await?;
    result?;
    Ok(Json(json!({"verified":true,"job_id":job})))
}

async fn verify_archive(
    tx: &Transaction<'_>,
    job: &str,
    row: &tokio_postgres::Row,
) -> ApiResult<()> {
    let snapshot: Snapshot = serde_json::from_value(row.get(0))
        .map_err(|_| ApiError::conflict("归档清单无效，请重新检查目标目录"))?;
    let options: Options = serde_json::from_value(row.get(1))
        .map_err(|_| ApiError::conflict("归档选项无效，请重新检查目标目录"))?;
    use futures_util::TryStreamExt;
    if !snapshot.manifest.valid_for(&options) {
        return Err(ApiError::conflict("归档清单无效，请重新检查目标目录"));
    }
    let stream = tx.query_raw("SELECT file_index,chunk_index,content FROM recovery_chunks WHERE job_id=$1 ORDER BY file_index,chunk_index", [&job]).await?;
    tokio::pin!(stream);
    for (file_index, file) in snapshot
        .manifest
        .files
        .iter()
        .enumerate()
        .filter(|(_, f)| options.collects(&f.path))
    {
        let mut digest = Sha256::new();
        for index in 0..file.hashes.len() {
            let row = stream
                .try_next()
                .await?
                .ok_or_else(|| ApiError::conflict("归档分块未齐全"))?;
            let bytes = verified_chunk(&row, file, file_index, index)
                .ok_or_else(|| ApiError::conflict("归档分块核验失败"))?;
            digest.update(bytes);
        }
        if format!("{:x}", digest.finalize()) != file.sha256 {
            return Err(ApiError::conflict("归档文件摘要核验失败"));
        }
    }
    if stream.try_next().await?.is_some() {
        return Err(ApiError::conflict("归档含额外分块"));
    }
    Ok(())
}

fn verified_chunk<'a>(
    row: &'a tokio_postgres::Row,
    file: &wccs_protocol::recovery::File,
    file_index: usize,
    index: usize,
) -> Option<&'a [u8]> {
    let bytes: &[u8] = row.get(2);
    (row.get::<_, i32>(0) == file_index as i32
        && row.get::<_, i32>(1) == index as i32
        && file.chunk_length(index) == Some(bytes.len())
        && file.hashes[index] == bytes_digest(bytes))
    .then_some(bytes)
}
#[derive(serde::Deserialize)]
pub struct DownloadQuery {
    binding: Option<String>,
}

fn archive_binding(session: &auth::Session, job: &str) -> String {
    // Native download links carry a per-job identifier; the cookie still authorizes access.
    wccs_protocol::digest(&format!("archive-link-v1/{job}/{}", session.csrf))
}

pub async fn download(
    State(app): State<App>,
    headers: HeaderMap,
    Path(job): Path<String>,
    Query(query): Query<DownloadQuery>,
) -> ApiResult<impl IntoResponse> {
    let session = auth::admin(&app, &headers, false).await?;
    if query
        .binding
        .is_some_and(|binding| binding != archive_binding(&session, &job))
    {
        return Err(ApiError::conflict(
            "归档链接与当前登录或任务不符，请回到赛后恢复页面重新下载",
        ));
    }
    let slot = app
        .archive_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::new(429, "归档下载繁忙，请稍后重试"))?;
    let config = crate::database::Database::connection_config(&app.config.database_url)?;
    let (mut db, connection) = tokio::time::timeout(
        crate::database::CONNECT_TIMEOUT,
        config.connect(tokio_postgres::NoTls),
    )
    .await
    .map_err(|_| ApiError::unavailable())??;
    let cancel = db.cancel_token();
    let (body_open, body_closed) = tokio::sync::oneshot::channel::<()>();
    let owner = session.clone();
    // Only this download uses the connection. Dropping the driver also wakes a worker
    // blocked on a query. Send PostgreSQL cancellation for a backend waiting on a lock.
    tokio::spawn(async move {
        tokio::select! {
            _ = connection => return,
            _ = owner.ended() => {},
            _ = body_closed => {},
        }
        let _ = tokio::time::timeout(
            crate::database::CONNECT_TIMEOUT,
            cancel.cancel_query(tokio_postgres::NoTls),
        )
        .await;
    });
    {
        let tx = db.transaction().await?;
        let actor = auth::authorize_snapshot(&tx, &session, auth::Permission::Read).await?;
        let row=tx.query_opt("SELECT j.room_ids FROM recovery_archives a JOIN maintenance_jobs j ON j.id=a.job_id WHERE a.job_id=$1 AND a.verified",&[&job]).await?.ok_or_else(||ApiError::new(404,"归档尚未核验"))?;
        actor.rooms(row.get::<_, Option<Vec<String>>>(0).as_deref())?;
    }
    let (sender, receiver) = tokio::sync::mpsc::channel(2);
    let archive_id = job.clone();
    let output = ArchiveOutput {
        sender: Some(sender),
        session: session.clone(),
        stall_timeout: std::time::Duration::from_secs(30),
    };
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = slot;
        write_archive(db, &archive_id, output)
    });
    // Buffered chunks still belong to the session that opened the download.
    let stream = futures_util::stream::try_unfold(
        (receiver, worker, session, body_open),
        |(mut rx, worker, session, body_open)| async move {
            if let Some(bytes) = rx.recv().await {
                if !session.is_active() {
                    return Err(std::io::Error::other("归档下载会话已结束"));
                }
                return Ok(Some((bytes, (rx, worker, session, body_open))));
            }
            match worker.await {
                Ok(Ok(())) => Ok(None),
                _ => Err(std::io::Error::other("归档传输未完成")),
            }
        },
    );
    let bytes = axum::body::Body::from_stream(stream);
    Ok((
        [
            ("content-type", "application/zip".to_string()),
            (
                "content-disposition",
                format!("attachment; filename=\"wccs-archive-{job}.zip\""),
            ),
        ],
        bytes,
    ))
}

struct ArchiveOutput {
    sender: Option<tokio::sync::mpsc::Sender<Bytes>>,
    session: auth::Session,
    stall_timeout: std::time::Duration,
}

impl ArchiveOutput {
    async fn enqueue(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        use std::io::ErrorKind;
        if !self.session.is_active() {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let sender = self.sender.as_ref().ok_or(ErrorKind::BrokenPipe)?;
        let permit = tokio::select! {
            biased;
            result = tokio::time::timeout(self.stall_timeout, sender.reserve()) => {
                result.map_err(|_| ErrorKind::TimedOut)?.map_err(|_| ErrorKind::BrokenPipe)?
            }
            _ = self.session.ended() => return Err(ErrorKind::PermissionDenied.into()),
        };
        if !self.session.is_active() {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let size = bytes.len().min(64 * 1024);
        permit.send(Bytes::copy_from_slice(&bytes[..size]));
        Ok(size)
    }
}

impl std::io::Write for ArchiveOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let result = tokio::runtime::Handle::current().block_on(self.enqueue(bytes));
        if result.is_err() {
            // ZIP finalization may write again during unwinding.
            self.sender = None;
        }
        result
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn write_archive(
    mut db: tokio_postgres::Client,
    job: &str,
    output: ArchiveOutput,
) -> ApiResult<()> {
    use std::io::{BufWriter, Write};
    let runtime = tokio::runtime::Handle::current();
    let tx = runtime.block_on(db.transaction())?;
    let row = runtime.block_on(tx.query_one(
        "SELECT snapshot,options FROM recovery_archives WHERE job_id=$1 AND verified",
        &[&job],
    ))?;
    let snapshot: Snapshot =
        serde_json::from_value(row.get(0)).map_err(|_| ApiError::internal())?;
    let policy: Options = serde_json::from_value(row.get(1)).map_err(|_| ApiError::internal())?;
    if !snapshot.manifest.valid_for(&policy) {
        return Err(ApiError::internal());
    }
    let file_options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut sink = BufWriter::with_capacity(64 * 1024, output);
    let mut zip = zip::ZipWriter::new_stream(&mut sink);
    zip.start_file("wccs-manifest.json", file_options)
        .map_err(|_| ApiError::internal())?;
    #[derive(serde::Serialize)]
    struct ArchiveManifest<'a> {
        snapshot: &'a Snapshot,
        policy: &'a Options,
    }
    serde_json::to_writer(
        &mut zip,
        &ArchiveManifest {
            snapshot: &snapshot,
            policy: &policy,
        },
    )
    .map_err(|_| ApiError::internal())?;
    let statement = runtime.block_on(tx.prepare("SELECT file_index,chunk_index,content FROM recovery_chunks WHERE job_id=$1 ORDER BY file_index,chunk_index"))?;
    let portal = runtime.block_on(tx.bind(&statement, &[&job]))?;
    let mut rows = Vec::new().into_iter();
    for (index, file) in snapshot
        .manifest
        .files
        .iter()
        .enumerate()
        .filter(|(_, f)| policy.collects(&f.path))
    {
        zip.start_file(format!("files/{}", file.path), file_options)
            .map_err(|_| ApiError::internal())?;
        let mut digest = Sha256::new();
        for chunk in 0..file.hashes.len() {
            if rows.len() == 0 {
                rows = runtime.block_on(tx.query_portal(&portal, 4))?.into_iter();
            }
            let row = rows.next().ok_or_else(ApiError::internal)?;
            let bytes = verified_chunk(&row, file, index, chunk).ok_or_else(ApiError::internal)?;
            digest.update(bytes);
            zip.write_all(bytes).map_err(|_| ApiError::internal())?;
        }
        if format!("{:x}", digest.finalize()) != file.sha256 {
            return Err(ApiError::internal());
        }
    }
    zip.finish().map_err(|_| ApiError::internal())?;
    sink.flush().map_err(|_| ApiError::internal())?;
    Ok(())
}

#[derive(serde::Deserialize)]
pub struct Filter {
    contest_id: String,
    #[serde(default)]
    offset: i32,
    request_id: Option<String>,
}

pub async fn list(
    State(app): State<App>,
    headers: HeaderMap,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    let session = auth::admin(&app, &headers, false).await?;
    let mut db = app.preview_db.lock().await?;
    let tx = db.transaction().await?;
    let actor = auth::authorize_snapshot(&tx, &session, auth::Permission::Read).await?;
    let rows = tx.query("SELECT j.id,j.request_id,j.device_id,d.name,j.recovery_template AS template,j.stage,
        j.recovery_summary AS result,j.expires_at,j.reboot_requested_at,j.reboot_observed_at,a.verified,
        j.recovery_files AS file_count, j.recovery_bytes::text AS recovery_bytes,
        j.recovery_directories AS directory_count
        FROM maintenance_jobs j JOIN devices d ON d.id=j.device_id LEFT JOIN recovery_archives a ON a.job_id=j.id
        WHERE j.recovery_contest=$3 AND ($4::text IS NULL OR j.request_id=$4)
        AND ($1 OR (cardinality(j.room_ids)>0 AND j.room_ids<@$2)) ORDER BY j.created_at DESC,j.id LIMIT CASE WHEN $4::text IS NULL THEN 500 ELSE NULL END",
&[&actor.all_rooms,&actor.room_ids,&filter.contest_id,&filter.request_id]).await?;
    let jobs:Vec<_> = rows.iter().map(|r| {
        let job: &str = r.get("id");
        let verified = r.get::<_, Option<bool>>("verified").unwrap_or(false);
        json!({"job_id":job,"request_id":r.get::<_,String>("request_id"),
        "device_id":r.get::<_,String>("device_id"),"device_name":r.get::<_,String>("name"),"stage":r.get::<_,String>("stage"),
        "template":r.get::<_,Value>("template"),"result":r.get::<_,Option<Value>>("result"),"expired":r.get::<_,i64>("expires_at")<=now(),
        "archive_verified":verified,"archive_binding":verified.then(|| archive_binding(&session, job)),"reboot_observed":r.get::<_,Option<i64>>("reboot_observed_at").is_some(),
        "reboot_requested_at":r.get::<_,Option<i64>>("reboot_requested_at"),"reboot_observed_at":r.get::<_,Option<i64>>("reboot_observed_at"),
        "total_bytes":r.get::<_,Option<String>>("recovery_bytes"),"file_count":r.get::<_,Option<i32>>("file_count"),"directory_count":r.get::<_,Option<i32>>("directory_count")})
    }).collect();
    Ok(Json(json!({"jobs":jobs})))
}

pub async fn manifest(
    State(app): State<App>,
    headers: HeaderMap,
    Path(job): Path<String>,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    if filter.offset < 0 {
        return Err(ApiError::bad("分页位置无效"));
    }
    let session = auth::admin(&app, &headers, false).await?;
    let mut db = app.preview_db.lock().await?;
    let tx = db.transaction().await?;
    let actor = auth::authorize_snapshot(&tx, &session, auth::Permission::Read).await?;
    let row = tx.query_opt("SELECT j.result#>'{recovery,volume}', j.result#>>'{recovery,target}',
        COALESCE((SELECT jsonb_agg(jsonb_build_object('path',f->>'path','size',f->'size')) FROM
            (SELECT f FROM jsonb_array_elements(j.result#>'{recovery,files}') f LIMIT 100 OFFSET $4::integer) page),'[]'::jsonb),
        COALESCE((SELECT jsonb_agg(d) FROM (SELECT d FROM jsonb_array_elements(j.result#>'{recovery,directories}') d LIMIT 100 OFFSET $4::integer) page),'[]'::jsonb)
        FROM maintenance_jobs j WHERE j.id=$1 AND j.command#>>'{template,options,contest_id}'=$2 AND j.result ? 'recovery'
        AND ($3 OR (cardinality(j.room_ids)>0 AND j.room_ids<@$5))",
        &[&job,&filter.contest_id,&actor.all_rooms,&filter.offset,&actor.room_ids]).await?
        .ok_or_else(||ApiError::new(404,"清单不存在"))?;
    Ok(Json(
        json!({"volume":row.get::<_,Value>(0),"target":row.get::<_,String>(1),"files":row.get::<_,Value>(2),"directories":row.get::<_,Value>(3)}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{ErrorKind, Write},
        time::Duration,
    };

    #[tokio::test]
    async fn archive_body_deadline_includes_waiting_after_a_partial_frame() {
        use futures_util::{StreamExt, stream};
        let frames = stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(b"a"))])
            .chain(stream::pending());
        let error = crate::upload::read_chunk(
            &HeaderMap::new(),
            axum::body::Body::from_stream(frames),
            2,
            Duration::from_millis(20),
        )
        .await
        .unwrap_err();
        assert_eq!(error.status.as_u16(), 408);
    }

    #[tokio::test]
    async fn revoked_writer_releases_a_full_queue_without_a_reader() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        sender.try_send(Bytes::from_static(b"queued")).unwrap();
        let (session, revoke) = auth::Session::test_browser();
        let mut writer = ArchiveOutput {
            sender: Some(sender),
            session,
            stall_timeout: Duration::from_secs(30),
        };
        {
            let pending = writer.enqueue(b"pending");
            tokio::pin!(pending);
            assert!(futures_util::poll!(&mut pending).is_pending());
            revoke();
            let error = tokio::time::timeout(Duration::from_secs(2), pending)
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        }
        drop(writer);
        assert_eq!(receiver.recv().await.unwrap().as_ref(), b"queued");
        assert!(receiver.recv().await.is_none());
    }

    #[tokio::test]
    async fn stalled_archive_consumer_releases_the_writer() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let mut writer = ArchiveOutput {
            sender: Some(sender),
            session: auth::Session::scheduled("synthetic".into(), 1),
            stall_timeout: Duration::from_millis(25),
        };
        let worker = tokio::task::spawn_blocking(move || {
            writer.write_all(b"first").unwrap();
            assert_eq!(
                writer.write(b"second").unwrap_err().kind(),
                ErrorKind::TimedOut
            );
            assert_eq!(
                writer.write(b"retry").unwrap_err().kind(),
                ErrorKind::BrokenPipe
            );
        });
        tokio::time::timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receiver.recv().await.unwrap().as_ref(), b"first");
        assert!(receiver.recv().await.is_none());
    }
}
