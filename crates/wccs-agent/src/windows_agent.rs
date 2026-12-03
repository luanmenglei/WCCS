//! 负责设备注册、凭据轮换、HTTP 心跳和工具检查任务。
use crate::http_response::SuccessResponse;
use crate::{AgentResult as Result, identity::Identity, local_state::persist};
use reqwest::blocking::{Client, Response};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path, time::Duration};
use wccs_inventory::{
    model::ToolReport,
    tools::{check_configuration, inspect_file},
};
use wccs_protocol::{
    CheckResult, Heartbeat, HeartbeatReply, PROTOCOL_VERSION, Registration, token, valid_id,
};

pub fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3
        || args.len() > 4
        || args[1] != "--identity"
        || (args.len() == 4 && args[3] != "--once")
    {
        return Err("用法 wccs-agent --identity local/m2/device.json [--once]".into());
    }
    let path = Path::new(&args[2]);
    // Windows denies other opens while this process owns the lock handle.
    // The OS releases it after a crash, so reconnect requires no manual cleanup.
    use std::os::windows::fs::OpenOptionsExt;
    let _lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(path.with_extension("lock"))?;
    run_locked(path, args.len() == 4)
}

fn run_locked(path: &Path, once: bool) -> Result<()> {
    let mut identity: Identity = serde_json::from_slice(&fs::read(path)?)?;
    if !valid_id(&identity.device_id) {
        return Err("设备 ID 无效".into());
    }
    let credential = crate::identity::credential(path, &identity)?;
    identity.device_token = Some(credential.clone());
    let client = crate::discovery::client(path, 12, 5)?;
    let boot_id = token();
    let mut delay = 5u64;
    loop {
        match cycle(&client, &mut identity, &boot_id, path) {
            Ok(seconds) => {
                delay = seconds;
                if once {
                    return Ok(());
                }
            }
            Err(error) => {
                eprintln!("device_sync_failed {error}");
                if once {
                    return Err(error);
                }
                delay = (delay * 2).min(60);
            }
        }
        std::thread::sleep(Duration::from_secs(delay + rand::random::<u64>() % 3));
    }
}

fn heartbeat_reply(response: Response) -> Result<HeartbeatReply> {
    let reply: HeartbeatReply = response.require_success()?.json()?;
    if reply.protocol_version != PROTOCOL_VERSION
        || !matches!(reply.lifecycle.as_str(), "enabled" | "disabled")
    {
        return Err("服务协议版本或设备状态不兼容".into());
    }
    Ok(reply)
}

fn result_receipt(response: Response) -> Result<()> {
    let receipt: serde_json::Value = response.require_success()?.json()?;
    if receipt["accepted"] != true {
        return Err("tool_result_ack_mismatch".into());
    }
    Ok(())
}

fn cycle(client: &Client, identity: &mut Identity, boot_id: &str, path: &Path) -> Result<u64> {
    let server = crate::connection::server(path, identity)?;
    let credential = identity.device_token.as_ref().unwrap().clone();
    let heartbeat = Heartbeat {
        protocol_version: PROTOCOL_VERSION,
        boot_id: boot_id.into(),
        agent_version: env!("CARGO_PKG_VERSION").into(),
        reported_ips: reported_ips(path, &server),
    };
    let mut response = client
        .post(format!("{server}/api/device/heartbeat"))
        .bearer_auth(&credential)
        .header("X-WCCS-Device-ID", &identity.device_id)
        .json(&heartbeat)
        .send()?;
    if response.status() == reqwest::StatusCode::UNAUTHORIZED
        && path.with_extension("rotation.json").exists()
    {
        let candidate: Candidate =
            serde_json::from_slice(&fs::read(path.with_extension("rotation.json"))?)?;
        // A lost response can leave the server on the candidate key. Prove it before promotion.
        let probe = client
            .post(format!("{server}/api/device/heartbeat"))
            .bearer_auth(&candidate.new_token)
            .header("X-WCCS-Device-ID", &identity.device_id)
            .json(&heartbeat)
            .send()?;
        heartbeat_reply(probe).map_err(|_| "凭据切换未恢复，请管理员核对撤销或重新授权状态")?;
        promote(identity, path, &candidate)?;
        return Ok(5);
    }
    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        let registration = Registration {
            protocol_version: PROTOCOL_VERSION,
            device_id: identity.device_id.clone(),
            enrollment_token: identity.enrollment_token.clone(),
            device_token: credential.clone(),
        };
        let registered: serde_json::Value = client
            .post(format!(
                "{server}/api/device/{}",
                identity.registration_path()
            ))
            .json(&identity.registration_body(registration, path)?)
            .send()?
            .require_success()?
            .json()?;
        if registered["status"] == "pending" {
            println!(
                "device={} registration_pending application={}",
                identity.device_id, registered["application_id"]
            );
            return Ok(60 + rand::random::<u64>() % 31);
        }
        response = client
            .post(format!("{server}/api/device/heartbeat"))
            .bearer_auth(&credential)
            .header("X-WCCS-Device-ID", &identity.device_id)
            .json(&heartbeat)
            .send()?;
    }
    let reply = heartbeat_reply(response)?;
    if let Some(rotation_id) = &reply.rotation_id {
        rotate(client, identity, path, &server, rotation_id)?;
        return Ok(5);
    }
    // Diagnostic retransmission shares HTTP ownership and cannot stall WSS renewals.
    let _ = crate::diagnostics::flush(client, path, identity, &credential, &server);
    // Retry a persisted exact result before executing a newly assigned task.
    let pending = path.with_extension("pending.json");
    if pending.exists() {
        let result: CheckResult = serde_json::from_slice(&fs::read(&pending)?)?;
        let response = client
            .post(format!("{server}/api/device/result"))
            .bearer_auth(&credential)
            .header("X-WCCS-Device-ID", &identity.device_id)
            .json(&result)
            .send()?;
        if response.status() != reqwest::StatusCode::GONE {
            result_receipt(response)?;
        }
        persist(&path.with_extension("completed"), result.job_id.as_bytes())?;
        fs::remove_file(&pending)?;
    }
    if reply.lifecycle == "disabled" {
        println!("device={} disabled_paused", identity.device_id);
        return Ok(5);
    }
    let Some(job) = reply.job else {
        println!("device={} heartbeat_ok", identity.device_id);
        return Ok(5);
    };
    if job.expires_at <= reply.server_time {
        return Err("配置任务已过期".into());
    }
    // A pending result may have completed this job after the heartbeat snapshot.
    let completed = path.with_extension("completed");
    if fs::read_to_string(&completed).ok().as_deref() == Some(&job.job_id) {
        return Ok(5);
    }
    let (_, reports) = check_configuration(
        Some(&job.configuration),
        inspect_file,
        wccs_inventory::file_version,
    )?;
    let tools = reports
        .into_iter()
        .map(|report| match report {
            ToolReport::Configured(tool) => Ok(tool),
            _ => Err("工具报告版本错误"),
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let result = CheckResult {
        protocol_version: PROTOCOL_VERSION,
        device_id: identity.device_id.clone(),
        job_id: job.job_id.clone(),
        config_version: job.configuration.config_version.clone(),
        boot_id: boot_id.into(),
        tools,
    };
    persist(&pending, &serde_json::to_vec(&result)?)?;
    let response = client
        .post(format!("{server}/api/device/result"))
        .bearer_auth(&credential)
        .header("X-WCCS-Device-ID", &identity.device_id)
        .json(&result)
        .send()?;
    result_receipt(response)?;
    persist(&completed, job.job_id.as_bytes())?;
    fs::remove_file(&pending)?;
    println!(
        "device={} config={} job={} result_accepted",
        identity.device_id, result.config_version, result.job_id
    );
    Ok(5)
}

#[derive(Serialize, Deserialize)]
struct Candidate {
    request_id: String,
    new_token: String,
}

fn promote(identity: &mut Identity, path: &Path, candidate: &Candidate) -> Result<()> {
    persist(
        &path.with_extension("credential"),
        candidate.new_token.as_bytes(),
    )?;
    identity.device_token = Some(candidate.new_token.clone());
    fs::remove_file(path.with_extension("rotation.json"))?;
    println!(
        "device={} credential_rotation_persisted",
        identity.device_id
    );
    Ok(())
}

fn rotate(
    client: &Client,
    identity: &mut Identity,
    path: &Path,
    server: &str,
    rotation_id: &str,
) -> Result<()> {
    let candidate_path = path.with_extension("rotation.json");
    let previous = if candidate_path.exists() {
        Some(serde_json::from_slice::<Candidate>(&fs::read(
            &candidate_path,
        )?)?)
    } else {
        None
    };
    let candidate = match previous {
        Some(candidate) if candidate.request_id == rotation_id => candidate,
        _ => {
            let candidate = Candidate {
                request_id: rotation_id.into(),
                new_token: token(),
            };
            persist(&candidate_path, &serde_json::to_vec(&candidate)?)?;
            candidate
        }
    };
    let receipt: serde_json::Value = client.post(format!("{server}/api/device/rotate"))
        .bearer_auth(identity.device_token.as_ref().unwrap())
        .json(&serde_json::json!({"device_id":identity.device_id,"request_id":candidate.request_id,"new_token":candidate.new_token}))
        .send()?.require_success()?.json()?;
    if receipt["ok"] != true {
        return Err("credential_rotation_ack_mismatch".into());
    }
    promote(identity, path, &candidate)
}

// The route-selected local address is diagnostic evidence only.
fn reported_ips(path: &Path, server: &str) -> Vec<String> {
    use std::net::{ToSocketAddrs, UdpSocket};
    let Ok(url) = reqwest::Url::parse(server) else {
        return vec![];
    };
    let Some(host) = url.host_str() else {
        return vec![];
    };
    let port = url.port_or_known_default().unwrap_or(443);
    let addresses: Vec<_> = if host == crate::discovery::HOST {
        crate::discovery::address(path)
            .ok()
            .map(|ip| std::net::SocketAddr::from((ip, port)))
            .into_iter()
            .collect()
    } else {
        (host, port)
            .to_socket_addrs()
            .into_iter()
            .flatten()
            .collect()
    };
    for address in addresses {
        let bind = if address.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        if let Ok(socket) = UdpSocket::bind(bind)
            && socket.connect(address).is_ok()
            && let Ok(local) = socket.local_addr()
        {
            return vec![local.ip().to_string()];
        }
    }
    vec![]
}

pub fn initialize_worker(path: &Path) -> Result<(Identity, Client)> {
    let mut identity: Identity = serde_json::from_slice(&fs::read(path)?)?;
    identity.device_token = Some(crate::identity::credential(path, &identity)?);
    let client = crate::discovery::client(path, 12, 5)?;
    Ok((identity, client))
}
pub fn run_worker(
    path: &Path,
    (mut identity, client): (Identity, Client),
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let boot = token();
    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
        let seconds = cycle(&client, &mut identity, &boot, path).unwrap_or_else(|_| {
            eprintln!("device_http_sync_failed");
            5
        });
        for _ in 0..seconds * 5 {
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::http;

    fn response(status: u16, body: &'static str) -> Response {
        http::Response::builder()
            .status(status)
            .body(body)
            .unwrap()
            .into()
    }

    #[test]
    fn result_needs_direct_acceptance_before_removing_pending_file() {
        for status in [301, 302, 303, 304, 307, 308, 401, 429, 503] {
            assert!(result_receipt(response(status, r#"{"accepted":true}"#)).is_err());
        }
        assert!(result_receipt(response(200, r#"{"accepted":false}"#)).is_err());
        assert!(result_receipt(response(204, "")).is_err());
        assert!(result_receipt(response(200, r#"{"accepted":true,"stale":true}"#)).is_ok());
    }

    #[test]
    fn candidate_credential_requires_a_direct_protocol_heartbeat() {
        const REPLY: &str = r#"{"protocol_version":1,"server_time":1,"lifecycle":"disabled"}"#;
        assert!(heartbeat_reply(response(307, REPLY)).is_err());
        assert!(heartbeat_reply(response(200, r#"{"ok":true}"#)).is_err());
        assert!(heartbeat_reply(response(200, REPLY)).is_ok());
    }
}
