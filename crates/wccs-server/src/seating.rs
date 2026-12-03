use crate::{ApiError, ApiResult, App, auth, management};
use axum::{Json, extract::State, http::HeaderMap};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use tokio_postgres::Transaction;
use wccs_protocol::{ONLINE_SECONDS, digest, now, token, valid_id};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SeatInput {
    row: i32,
    column: i32,
    number: i32,
    expected_ip: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RoomWrite {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding: Option<RoomBinding>,
    request_id: String,
    base_version: i64,
    id: String,
    name: String,
    rows: i32,
    columns: i32,
    start_number: i32,
    numbering: String,
    origin: String,
    seats: Vec<SeatInput>,
    #[serde(default)]
    preview_token: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RoomBinding {
    prefix: String,
    network: Option<String>,
}

impl RoomBinding {
    fn validate(&self) -> ApiResult<()> {
        if self.prefix.is_empty()
            || self.prefix.len() > 61
            || !self
                .prefix
                .split('-')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            return Err(ApiError::bad("机器名前缀应由字母、数字和连字符组成"));
        }
        if let Some(network) = &self.network {
            crate::deployment::ipv4_network(network)?;
        }
        Ok(())
    }
}

fn validate(input: &RoomWrite) -> ApiResult<()> {
    if !valid_id(&input.id)
        || !valid_id(&input.request_id)
        || input.name.trim().is_empty()
        || input.name.len() > 200
        || !(1..=50).contains(&input.rows)
        || !(1..=50).contains(&input.columns)
        || input.rows * input.columns > 500
        || !(0..=1_000_000).contains(&input.start_number)
        || !["row", "column", "snake", "custom"].contains(&input.numbering.as_str())
        || !["top-left", "top-right", "bottom-left", "bottom-right"]
            .contains(&input.origin.as_str())
    {
        return Err(ApiError::bad(
            "机房字段无效，每边 1～50，最多 500 个座位，起始号 0～1000000",
        ));
    }
    if let Some(rule) = &input.binding {
        rule.validate()?;
        if input.seats.iter().any(|s| s.expected_ip.is_some()) {
            return Err(ApiError::bad("按机器名匹配时，座位不需要固定 IP"));
        }
    }
    if input.seats.len() != (input.rows * input.columns) as usize {
        return Err(ApiError::bad("座位数量与矩形尺寸不一致"));
    }
    let mut positions = HashSet::new();
    let mut numbers = HashSet::new();
    let mut ips = HashSet::new();
    for seat in &input.seats {
        let location = format!(
            "第 {} 行第 {} 列",
            i64::from(seat.row) + 1,
            i64::from(seat.column) + 1
        );
        if !(0..input.rows).contains(&seat.row)
            || !(0..input.columns).contains(&seat.column)
            || !positions.insert((seat.row, seat.column))
        {
            return Err(ApiError::bad(&format!("{location} 位置无效或重复")));
        }
        if !(input.start_number..input.start_number + input.rows * input.columns)
            .contains(&seat.number)
            || !numbers.insert(seat.number)
        {
            return Err(ApiError::bad(&format!(
                "{location} 编号 {} 重复或不在连续范围内",
                seat.number
            )));
        }
        if input.numbering != "custom" {
            let row = if input.origin.starts_with("bottom") {
                input.rows - 1 - seat.row
            } else {
                seat.row
            };
            let column = if input.origin.ends_with("right") {
                input.columns - 1 - seat.column
            } else {
                seat.column
            };
            let offset = match input.numbering.as_str() {
                "column" => column * input.rows + row,
                "snake" if row % 2 == 1 => row * input.columns + input.columns - 1 - column,
                _ => row * input.columns + column,
            };
            if seat.number != input.start_number + offset {
                return Err(ApiError::bad(&format!(
                    "{location} 编号与规则不符，请应用编号规则或选择自定义排列"
                )));
            }
        }
        if let Some(ip) = &seat.expected_ip {
            if ip.parse::<std::net::Ipv4Addr>().is_err() {
                return Err(ApiError::bad(&format!("{location} IPv4 格式错误")));
            }
            if !ips.insert(ip) {
                return Err(ApiError::bad(&format!("{location} IP {ip} 重复")));
            }
        }
    }
    Ok(())
}

// All administrative mutations and observations lock this row in the same order.
// This also serializes requests across multiple server processes.
pub(crate) async fn lock(tx: &Transaction<'_>) -> ApiResult<i64> {
    Ok(tx
        .query_one(
            "SELECT version FROM configuration_head WHERE id=1 FOR UPDATE",
            &[],
        )
        .await?
        .get(0))
}

pub(crate) async fn snapshot(tx: &Transaction<'_>) -> ApiResult<Value> {
    let device_rows = tx
        .query(
            "SELECT d.id, a.machine_name, peer_ip, d.observed_ip, address_source, reported_ips, previous_ip,
                address_version, needs_review, excluded, last_seen, lifecycle,
                d.credential_hash IS NOT NULL AS registered
         FROM devices d LEFT JOIN image_applications a ON a.id=d.application_id AND a.device_id=d.id AND a.status='approved' ORDER BY d.id",
            &[],
        )
        .await?;
    let devices: Vec<Value> = device_rows
        .iter()
        .map(|row| {
            let seen: Option<i64> = row.get("last_seen");
            json!({
                "id": row.get::<_,String>("id"),
                "machine_name": row.get::<_,Option<String>>("machine_name"),
                "peer_ip": row.get::<_,Option<String>>("peer_ip"),
                "observed_ip": row.get::<_,Option<String>>("observed_ip"),
                "address_source": row.get::<_,Option<String>>("address_source"),
                "reported_ips": row.get::<_,Value>("reported_ips"),
                "previous_ip": row.get::<_,Option<String>>("previous_ip"),
                "address_version": row.get::<_,i64>("address_version"),
                "needs_review": row.get::<_,bool>("needs_review"),
                "excluded": row.get::<_,bool>("excluded"),
                "lifecycle": row.get::<_,String>("lifecycle"),
                "registered": row.get::<_,bool>("registered"),
                "online": row.get::<_,bool>("registered") && seen.is_some_and(|time| now()-time < ONLINE_SECONDS),
            })
        })
        .collect();
    let mut candidates =
        std::collections::HashMap::<String, Vec<(String, Option<String>, Option<String>)>>::new();
    for row in tx
        .query(
            "SELECT seat_id,device_id,observed_ip,issue FROM seat_candidates ORDER BY device_id",
            &[],
        )
        .await?
    {
        candidates
            .entry(row.get(0))
            .or_default()
            .push((row.get(1), row.get(2), row.get(3)));
    }
    let online: HashSet<_> = devices
        .iter()
        .filter(|d| d["online"] == true)
        .filter_map(|d| d["id"].as_str())
        .collect();
    let seat_rows = tx
        .query(
            "SELECT id, room_id, row_index, column_index, number, expected_ip
         FROM seats ORDER BY room_id, row_index, column_index",
            &[],
        )
        .await?;
    let seats: Vec<Value> = seat_rows
        .iter()
        .map(|row| {
            let ip: Option<String> = row.get("expected_ip");
            let id: String = row.get("id");
            let matches = candidates.remove(&id).unwrap_or_default();
            let issue = if matches.len() > 1 { Some("duplicate_seat") } else { matches.first().and_then(|m| m.2.as_deref()) };
            let status = match matches.first() {
                None => "unbound",
                Some(_) if issue.is_some() => "conflict",
                Some(m) if online.contains(m.0.as_str()) => "online",
                Some(_) => "offline",
            };
            json!({
                "id": row.get::<_,String>("id"),
                "room_id": row.get::<_,String>("room_id"),
                "row": row.get::<_,i32>("row_index"),
                "column": row.get::<_,i32>("column_index"),
                "number": row.get::<_,i32>("number"),
                "expected_ip": ip,
                "status": status,
                "binding_issue": issue,
                "bound_ip": matches.first().filter(|_| issue.is_none()).and_then(|m| m.1.as_deref()),
                "devices": matches.iter().map(|m| &m.0).collect::<Vec<_>>(),
            })
        })
        .collect();
    let room_rows = tx
        .query(
            "SELECT *,ip_network::text AS network FROM rooms ORDER BY name,id",
            &[],
        )
        .await?;
    let rooms: Vec<Value> = room_rows
        .iter()
        .map(|row| {
            let id: String = row.get("id");
            json!({
                "id": id,
                "name": row.get::<_,String>("name"),
                "rows": row.get::<_,i32>("rows"),
                "columns": row.get::<_,i32>("columns"),
                "start_number": row.get::<_,i32>("start_number"),
                "numbering": row.get::<_,String>("numbering"),
                "origin": row.get::<_,String>("origin"),
                "binding": row.get::<_,Option<String>>("machine_prefix").map(|prefix| json!({"prefix":prefix,"network":row.get::<_,Option<String>>("network")})),
                "version": row.get::<_,i64>("version"),
                "seats": seats.iter().filter(|seat| seat["room_id"] == id).collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(json!({"rooms":rooms,"devices":devices}))
}

async fn room_preview(tx: &Transaction<'_>, input: &RoomWrite) -> ApiResult<Value> {
    validate(input)?;
    let current = snapshot(tx).await?;
    let rooms = current["rooms"].as_array().unwrap();
    let old = rooms.iter().find(|room| room["id"] == input.id);
    let version = old.map_or(0, |room| room["version"].as_i64().unwrap());
    if version != input.base_version {
        return Err(ApiError::conflict(&format!(
            "机房已更新到 v{version}，请重新加载机房"
        )));
    }
    if old.is_none() && rooms.len() >= 100 {
        return Err(ApiError::bad("最多 100 间机房"));
    }
    let prefix = input
        .binding
        .as_ref()
        .map(|r| r.prefix.to_ascii_uppercase());
    let network = input.binding.as_ref().and_then(|r| r.network.as_deref());
    let fixed: Vec<String> = input
        .seats
        .iter()
        .filter_map(|s| s.expected_ip.clone())
        .collect();
    if tx.query_opt("SELECT 1 FROM rooms r WHERE r.id<>$1 AND (
        r.machine_prefix=$2 OR r.ip_network && $3::text::inet::cidr
        OR EXISTS (SELECT 1 FROM seats s WHERE s.room_id=r.id AND s.expected_ip::inet <<= $3::text::inet::cidr)
        OR EXISTS (SELECT 1 FROM unnest($4::text[]) i WHERE i::inet <<= r.ip_network)) LIMIT 1",
        &[&input.id,&prefix,&network,&fixed]).await?.is_some() {
        return Err(ApiError::conflict("机器名前缀或专属网段与其他机房重叠"));
    }
    for room in rooms.iter().filter(|room| room["id"] != input.id) {
        for seat in room["seats"].as_array().unwrap() {
            if let Some(ip) = seat["expected_ip"].as_str()
                && let Some(candidate) = input
                    .seats
                    .iter()
                    .find(|candidate| candidate.expected_ip.as_deref() == Some(ip))
            {
                return Err(ApiError::conflict(&format!(
                    "第 {} 行第 {} 列 IP {ip} 已用于机房 {} 座位 {}",
                    candidate.row + 1,
                    candidate.column + 1,
                    room["name"],
                    seat["number"]
                )));
            }
        }
    }
    let old_seats = old
        .map(|room| room["seats"].as_array().unwrap().as_slice())
        .unwrap_or(&[]);
    let removed_ids: Vec<String> = old_seats
        .iter()
        .filter(|seat| {
            seat["row"].as_i64().unwrap() >= i64::from(input.rows)
                || seat["column"].as_i64().unwrap() >= i64::from(input.columns)
        })
        .map(|seat| seat["id"].as_str().unwrap().to_string())
        .collect();
    if let Some(row) = tx.query_opt("SELECT c.name,p.code FROM assignments a JOIN contests c ON c.id=a.contest_id JOIN participants p ON p.id=a.participant_id WHERE a.seat_id=ANY($1) LIMIT 1", &[&removed_ids]).await? {
        return Err(ApiError::conflict(&format!("移除座位仍分配给比赛 {} 的选手 {}，请在对应比赛先调整或解除分配",row.get::<_,String>(0),row.get::<_,String>(1))));
    }
    if tx
        .query_opt(
            "SELECT 1 FROM pause_seats WHERE seat_id=ANY($1) LIMIT 1",
            &[&removed_ids],
        )
        .await?
        .is_some()
    {
        return Err(ApiError::conflict(
            "不能移除待恢复的暂停座位，请先完成比赛恢复",
        ));
    }
    let mut incoming_by_number = std::collections::HashMap::<i32, Vec<Value>>::new();
    let by_id: std::collections::HashMap<_, _> = current["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| (d["id"].as_str().unwrap(), d))
        .collect();
    for row in tx.query("SELECT s.number,m.device_id,m.issue FROM jsonb_to_recordset($1) AS s(number integer,expected_ip text)
        CROSS JOIN LATERAL match_seat($2,$3::text::inet::cidr,s.number,s.expected_ip,$4) m ORDER BY m.device_id",
        &[&json!(input.seats),&prefix,&network,&input.id]).await? {
        let id: String = row.get(1);
        let mut device = by_id[id.as_str()].clone();
        device["binding_issue"] = json!(row.get::<_, Option<String>>(2));
        incoming_by_number.entry(row.get(0)).or_default().push(device);
    }
    let mut changes = Vec::new();
    for seat in &input.seats {
        let previous = old_seats
            .iter()
            .find(|old| old["row"] == seat.row && old["column"] == seat.column);
        let incoming = incoming_by_number.remove(&seat.number).unwrap_or_default();
        changes.push(json!({
            "row": seat.row,
            "column": seat.column,
            "number": seat.number,
            "expected_ip": seat.expected_ip,
            "kind": if previous.is_some() {"retained"} else {"added"},
            "previous": previous,
            "incoming_devices": incoming,
        }));
    }
    for seat in old_seats.iter().filter(|seat| {
        seat["row"].as_i64().unwrap() >= input.rows as i64
            || seat["column"].as_i64().unwrap() >= input.columns as i64
    }) {
        changes.push(json!({
            "row": seat["row"],
            "column": seat["column"],
            "number": seat["number"],
            "expected_ip": null,
            "kind": "removed",
            "previous": seat,
            "incoming_devices": [],
        }));
    }
    let mut payload = serde_json::to_value(input).unwrap();
    payload.as_object_mut().unwrap().remove("preview_token");
    payload.as_object_mut().unwrap().remove("request_id");
    let preview_token = digest(&json!([payload, changes]).to_string());
    Ok(json!({"changes":changes,"preview_token":preview_token}))
}

pub async fn preview(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<RoomWrite>,
) -> ApiResult<Json<Value>> {
    let session = auth::admin(&app, &headers, true).await?;
    let mut db = app.db.lock().await?;
    let tx = db.transaction().await?;
    auth::authorize(&tx, &session, auth::Permission::Admin).await?;
    lock(&tx).await?;
    Ok(Json(room_preview(&tx, &input).await?))
}

pub async fn save(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<RoomWrite>,
) -> ApiResult<Json<Value>> {
    let session = auth::admin(&app, &headers, true).await?;
    let payload = serde_json::to_value(&input).unwrap();
    let mut db = app.db.lock().await?;
    let tx = db.transaction().await?;
    auth::authorize(&tx, &session, auth::Permission::Admin).await?;
    auth::context(
        &tx,
        &input.request_id,
        Some(std::slice::from_ref(&input.id)),
        &[],
    )
    .await?;
    lock(&tx).await?;
    if let Some(response) =
        management::previous(&tx, &input.request_id, "room_save", &payload).await?
    {
        return Ok(Json(response));
    }
    let preview = room_preview(&tx, &input).await?;
    if input.preview_token.as_deref() != preview["preview_token"].as_str() {
        return Err(ApiError::conflict("布局或关联影响已变化，请重新预览后保存"));
    }
    let version = input.base_version + 1;
    tx.execute("INSERT INTO rooms (id,name,rows,columns,start_number,numbering,origin,version) VALUES ($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT (id) DO UPDATE SET name=$2,rows=$3,columns=$4,start_number=$5,numbering=$6,origin=$7,version=$8", &[&input.id,&input.name,&input.rows,&input.columns,&input.start_number,&input.numbering,&input.origin,&version]).await?;
    let rule = input.binding.as_ref();
    tx.execute(
        "UPDATE rooms SET machine_prefix=$2,ip_network=$3::text::inet::cidr WHERE id=$1",
        &[
            &input.id,
            &rule.map(|r| r.prefix.to_ascii_uppercase()),
            &rule.and_then(|r| r.network.as_deref()),
        ],
    )
    .await?;
    tx.execute(
        "DELETE FROM seats WHERE room_id=$1 AND (row_index >= $2 OR column_index >= $3)",
        &[&input.id, &input.rows, &input.columns],
    )
    .await?;
    for seat in &input.seats {
        tx.execute("INSERT INTO seats (id,room_id,row_index,column_index,number,expected_ip) VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (room_id,row_index,column_index) DO UPDATE SET number=$5,expected_ip=$6", &[&token(),&input.id,&seat.row,&seat.column,&seat.number,&seat.expected_ip]).await?;
    }
    let response =
        management::remember(&tx, &app, &input.request_id, "room_save", &payload, version).await?;
    tx.commit().await?;
    Ok(Json(response))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    request_id: String,
    base_version: i64,
    seat_ids: Vec<String>,
    #[serde(default)]
    preview_token: Option<String>,
}

async fn selected_targets(
    tx: &Transaction<'_>,
    input: &Selection,
    version: i64,
    identity: &auth::Identity,
) -> ApiResult<Value> {
    if version == 0 || version != input.base_version {
        return Err(ApiError::conflict(
            "请先发布工具配置，或重新加载当前配置版本",
        ));
    }
    let unique: HashSet<_> = input.seat_ids.iter().collect();
    if unique.is_empty() || unique.len() != input.seat_ids.len() || unique.len() > 500 {
        return Err(ApiError::bad("请选择 1～500 个不同座位"));
    }
    let state = snapshot(tx).await?;
    let configured: Value = tx
        .query_one(
            "SELECT targets FROM configurations WHERE version=$1",
            &[&version],
        )
        .await?
        .get(0);
    let mut targets = Vec::new();
    for id in &input.seat_ids {
        let seat = state["rooms"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|room| room["seats"].as_array().unwrap())
            .find(|seat| seat["id"] == *id)
            .ok_or_else(|| ApiError::conflict("选择的座位已移除，请重新选择"))?;
        let device = seat["devices"].as_array().unwrap().first();
        let status = match seat["status"].as_str().unwrap() {
            "unbound" => "unregistered",
            "conflict" => "conflict",
            "offline" => "offline",
            _ if state["devices"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| Some(&d["id"]) == device && d["lifecycle"] != "enabled") =>
            {
                "disabled"
            }
            _ if !configured.as_array().unwrap().contains(device.unwrap()) => {
                "outside_configuration"
            }
            _ => "ready",
        };
        targets.push(json!({
            "seat_id": id,
            "number": seat["number"],
            "device_id": device,
            "device_ids": seat["devices"],
            "status": status,
        }));
    }
    if !identity.all_rooms {
        for target in &mut targets {
            let mut visible = Vec::new();
            for id in target["device_ids"].as_array().unwrap() {
                let rooms: Option<Vec<String>> = tx
                    .query_one("SELECT device_room_scope($1)", &[&id.as_str().unwrap()])
                    .await?
                    .get(0);
                if identity.rooms(rooms.as_deref()).is_ok() {
                    visible.push(id.clone());
                }
            }
            if !visible.contains(&target["device_id"]) {
                target["device_id"] = Value::Null;
            }
            target["device_ids"] = json!(visible);
        }
    }
    let preview_token = digest(&json!([version, targets]).to_string());
    Ok(json!({"targets":targets,"preview_token":preview_token}))
}

pub async fn check_preview(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Selection>,
) -> ApiResult<Json<Value>> {
    let session = auth::admin(&app, &headers, true).await?;
    let mut db = app.db.lock().await?;
    let tx = db.transaction().await?;
    let identity = auth::authorize(&tx, &session, auth::Permission::Operate).await?;
    identity
        .seats(&tx, &input.seat_ids, &input.request_id)
        .await?;
    let version = lock(&tx).await?;
    Ok(Json(
        selected_targets(&tx, &input, version, &identity).await?,
    ))
}

pub async fn check(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Selection>,
) -> ApiResult<Json<Value>> {
    let session = auth::admin(&app, &headers, true).await?;
    let payload = serde_json::to_value(&input).unwrap();
    let mut db = app.db.lock().await?;
    let tx = db.transaction().await?;
    let identity = auth::authorize(&tx, &session, auth::Permission::Operate).await?;
    identity
        .seats(&tx, &input.seat_ids, &input.request_id)
        .await?;
    let version = lock(&tx).await?;
    if let Some(response) =
        management::previous(&tx, &input.request_id, "seat_check", &payload).await?
    {
        return Ok(Json(response));
    }
    let preview = selected_targets(&tx, &input, version, &identity).await?;
    if input.preview_token.as_deref() != preview["preview_token"].as_str() {
        return Err(ApiError::conflict("实际设备目标或状态已变化，请重新预览"));
    }
    let ids: Vec<String> = preview["targets"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|target| target["status"] == "ready")
        .map(|target| target["device_id"].as_str().unwrap().to_owned())
        .collect();
    management::issue(&tx, &ids, version).await?;
    let response = json!({"version":version,"request_id":input.request_id,"targets":preview["targets"],"issued":ids});
    management::record(&tx, &input.request_id, "seat_check", &payload, &response).await?;
    tx.commit().await?;
    Ok(Json(response))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    request_id: String,
    device_id: String,
    base_version: i64,
    exclude: bool,
}

pub async fn review(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Review>,
) -> ApiResult<Json<Value>> {
    let session = auth::admin(&app, &headers, true).await?;
    let payload = serde_json::to_value(&input).unwrap();
    let mut db = app.db.lock().await?;
    let tx = db.transaction().await?;
    auth::authorize(&tx, &session, auth::Permission::Admin).await?;
    lock(&tx).await?;
    if let Some(response) =
        management::previous(&tx, &input.request_id, "address_review", &payload).await?
    {
        return Ok(Json(response));
    }
    let version: i64 = tx.query_opt("UPDATE devices SET excluded=$1,needs_review=false,address_version=address_version+CASE WHEN excluded<>$1 OR needs_review THEN 1 ELSE 0 END WHERE id=$2 AND address_version=$3 RETURNING address_version", &[&input.exclude,&input.device_id,&input.base_version]).await?.ok_or_else(|| ApiError::conflict("设备地址已变化，请重新加载后核对"))?.get(0);
    if input.exclude {
        crate::distribution::expire_device_jobs(&tx, &input.device_id).await?;
        crate::waiting::cancel_device(&tx, &input.device_id).await?;
    }
    let response = management::remember(
        &tx,
        &app,
        &input.request_id,
        "address_review",
        &payload,
        version,
    )
    .await?;
    tx.commit().await?;
    Ok(Json(response))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_contiguous_numbers_positions_and_ips() {
        let mut room: RoomWrite = serde_json::from_value(json!({"request_id":"r","base_version":0,"id":"a","name":"A","rows":1,"columns":2,"start_number":10,"numbering":"custom","origin":"top-left","seats":[{"row":0,"column":0,"number":11,"expected_ip":"10.0.0.1"},{"row":0,"column":1,"number":10,"expected_ip":null}]})).unwrap();
        assert!(validate(&room).is_ok());
        room.seats[1].number = 11;
        assert!(validate(&room).is_err());
        room.seats[1].number = 10;
        room.seats[1].expected_ip = Some("10.0.0.1".into());
        assert!(validate(&room).is_err());
        room.seats[1].expected_ip = Some("010.0.0.2".into());
        assert!(validate(&room).is_err());
        room.seats[0].row = i32::MAX;
        assert!(validate(&room).is_err());
    }
}
