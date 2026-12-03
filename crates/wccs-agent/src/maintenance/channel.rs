//! 一轮维护轮询使用同一份设备身份与凭据。续权还要检查当前配置是否仍指向该服务器。
use super::journal::Record;
use crate::http_response::SuccessResponse;
use crate::{AgentResult as Result, connection, identity::Identity};
use reqwest::blocking::Client;
use std::{fs, path::Path};
use wccs_protocol::maintenance::{Command, Poll, Reply};
use wccs_session::ipc;

pub(super) struct Channel<'a> {
    pub(super) client: &'a Client,
    pub(super) path: &'a Path,
    pub(super) instance: &'a str,
    pub(super) test_mode: bool,
    pub(super) simulation: bool,
    pub(super) identity: Identity,
    pub(super) server: String,
    pub(super) credential: String,
}
impl<'a> Channel<'a> {
    pub(super) fn open(
        client: &'a Client,
        path: &'a Path,
        instance: &'a str,
        test_mode: bool,
        simulation: bool,
    ) -> Result<Self> {
        let identity: Identity = serde_json::from_slice(&fs::read(path)?)?;
        let server = connection::server(path, &identity)?;
        let credential = crate::identity::credential(path, &identity)?;
        Ok(Self {
            client,
            path,
            instance,
            test_mode,
            simulation,
            identity,
            server,
            credential,
        })
    }
    pub(super) fn post_result(&self, record: &Record) -> Result<()> {
        let request = self
            .client
            .post(format!("{}/api/device/maintenance/result", self.server))
            .bearer_auth(&self.credential)
            .header("X-WCCS-Device-ID", &self.identity.device_id)
            .json(&record.result);
        // The server allows 15 seconds for the entire request. Keep short receipts on
        // the normal polling budget, but allow a recovery manifest and its ACK to finish.
        let request = if record.result.recovery.is_some() {
            request.timeout(std::time::Duration::from_secs(18))
        } else {
            request
        };
        let receipt: serde_json::Value = crate::http_response::read_ack(request.send()?)
            .map_err(|e| e as Box<dyn std::error::Error>)?;
        if receipt["accepted"] != true
            || receipt["job_id"] != record.command.job_id
            || receipt["stage"] != record.result.stage
        {
            return Err("maintenance_ack_mismatch".into());
        }
        Ok(())
    }
    pub(super) fn poll(&self) -> Result<Reply> {
        let session = if self.simulation {
            None
        } else {
            ipc::discover(self.test_mode).ok()
        };
        let mut input = Poll {
            schema_version: 1,
            instance_id: self.instance.into(),
            session_key: if self.simulation {
                Some("recovery-simulation".into())
            } else {
                session.map(|s| s.key)
            },
            adapter: if self.test_mode {
                "local_test"
            } else {
                "service"
            }
            .into(),
            capabilities: if self.simulation {
                vec!["recovery-v1".into(), "recovery-v2".into()]
            } else if self.test_mode {
                vec!["identify-v1".into()]
            } else {
                vec![
                    "identify-v1".into(),
                    "preparation-v1".into(),
                    "competition-v1".into(),
                    "recovery-v1".into(),
                    "recovery-v2".into(),
                ]
            },
        };
        let send = |input: &Poll| {
            self.client
                .post(format!("{}/api/device/maintenance/poll", self.server))
                .header("x-wccs-volume-policy", "1")
                .header("x-wccs-recovery-root", "1")
                .header(
                    "x-wccs-shutdown",
                    if !self.test_mode || self.simulation {
                        "1"
                    } else {
                        "0"
                    },
                )
                .header(
                    "x-wccs-desktop-files",
                    if !self.test_mode { "1" } else { "0" },
                )
                .bearer_auth(&self.credential)
                .header("X-WCCS-Device-ID", &self.identity.device_id)
                .json(input)
                .send()
        };
        let mut response = send(&input)?;
        // Servers predating v2 reject additional capabilities. Keep their v1 operations usable.
        if response.status() == reqwest::StatusCode::BAD_REQUEST {
            input
                .capabilities
                .retain(|capability| capability != "recovery-v2");
            response = send(&input)?;
        }
        let reply: Reply = response.require_success()?.json()?;
        if reply.schema_version != 1 {
            return Err("maintenance_protocol_mismatch".into());
        }
        Ok(reply)
    }

    pub(super) fn same_server(&self) -> bool {
        connection::server(self.path, &self.identity)
            .ok()
            .as_deref()
            == Some(self.server.as_str())
    }
    pub(super) fn still_offered(&self, command: &Command) -> Result<bool> {
        Ok(self.same_server() && self.poll()?.command.as_ref() == Some(command))
    }
    pub(super) fn authorize_recovery(&self, command: &Command, command_digest: &str) -> bool {
        let input = Poll {
            schema_version: 1,
            instance_id: self.instance.into(),
            session_key: Some(command.session_key.clone()),
            adapter: if self.test_mode {
                "local_test"
            } else {
                "service"
            }
            .into(),
            capabilities: vec!["recovery-v1".into(), "recovery-v2".into()],
        };
        self.client
            .post(format!("{}/api/device/maintenance/authorize", self.server))
            .header("x-wccs-volume-policy", "1")
            .header("x-wccs-recovery-root", "1")
            .bearer_auth(&self.credential)
            .header("X-WCCS-Device-ID", &self.identity.device_id)
            .json(&input)
            .send()
            .ok()
            .and_then(|response| response.require_success().ok())
            .and_then(|response| response.json::<serde_json::Value>().ok())
            .is_some_and(|reply| {
                reply["schema_version"] == 1 && reply["command_digest"] == command_digest
            })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;
    fn request_body(stream: &mut std::net::TcpStream) -> Vec<u8> {
        use std::io::Read;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut header = Vec::new();
        while !header.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            header.push(byte[0]);
            assert!(header.len() < 8192);
        }
        let header = String::from_utf8(header).unwrap();
        let length: usize = header
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap();
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn recovery_manifest_can_receive_ack_after_poll_timeout() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let body: wccs_protocol::maintenance::Result =
                serde_json::from_slice(&request_body(&mut stream)).unwrap();
            assert!(body.recovery.is_some());
            std::thread::sleep(Duration::from_secs(4));
            let ack = r#"{"accepted":true,"job_id":"job","stage":"succeeded"}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ack}",
                ack.len()
            )
            .unwrap();
        });
        let command = super::super::sample_command();
        let mut result = super::super::result(&command, "succeeded", "recovery_inspected");
        result.recovery = Some(
            serde_json::from_value(json!({
                "target":"synthetic","volume":{"guid":"id","serial":"1","label":"","system":false},
                "files":[],"directories":[]
            }))
            .unwrap(),
        );
        let record = Record {
            server: server.clone(),
            device_binding: "binding".into(),
            command,
            result,
            acknowledged: false,
            preparation_digest: None,
            inspection_root: None,
        };
        let identity = serde_json::from_value(json!({
            "server":server,"device_id":"device","enrollment_token":"synthetic"
        }))
        .unwrap();
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        Channel {
            client: &client,
            server,
            identity,
            credential: "synthetic".into(),
            instance: "instance",
            path: Path::new("unused"),
            test_mode: true,
            simulation: true,
        }
        .post_result(&record)
        .unwrap();
        worker.join().unwrap();
    }
    #[test]
    fn old_server_capability_rejection_falls_back_to_legacy_poll() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let bytes = request_body(&mut stream);
                let input: Poll = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(input.session_key.as_deref(), Some("recovery-simulation"));
                assert_eq!(
                    input.capabilities.iter().any(|cap| cap == "recovery-v2"),
                    attempt == 0
                );
                assert!(input.capabilities.iter().any(|cap| cap == "recovery-v1"));
                let (status, body) = if attempt == 0 {
                    ("400 Bad Request", "{}")
                } else {
                    (
                        "200 OK",
                        "{\"schema_version\":1,\"server_time\":1,\"command\":null}",
                    )
                };
                write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let identity: Identity = serde_json::from_value(
            json!({"server":server,"device_id":"synthetic","enrollment_token":"synthetic"}),
        )
        .unwrap();
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        assert!(
            Channel {
                client: &client,
                server,
                identity,
                credential: "synthetic".into(),
                instance: "instance",
                path: Path::new("unused"),
                test_mode: true,
                simulation: true
            }
            .poll()
            .unwrap()
            .command
            .is_none()
        );
        worker.join().unwrap();
    }
}
