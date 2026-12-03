#![cfg(windows)]
#![forbid(unsafe_code)]

use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    process::Command,
    thread,
    time::Duration,
};
use wccs_protocol::{now, token};

fn request(stream: &mut TcpStream) -> (String, Value) {
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 1024];
    let header_end = loop {
        let count = stream.read(&mut buffer).unwrap();
        assert!(count > 0);
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(index) = bytes.windows(4).position(|slice| slice == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let header = String::from_utf8(bytes[..header_end].to_vec()).unwrap();
    let length: usize = header
        .lines()
        .find_map(|line| {
            line.to_lowercase()
                .strip_prefix("content-length: ")
                .map(str::to_string)
        })
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    while bytes.len() < header_end + length {
        let count = stream.read(&mut buffer).unwrap();
        assert!(count > 0);
        bytes.extend_from_slice(&buffer[..count]);
    }
    (
        header.lines().next().unwrap().to_string(),
        serde_json::from_slice(&bytes[header_end..header_end + length]).unwrap(),
    )
}
fn reply(stream: &mut TcpStream, value: &Value) {
    let body = serde_json::to_vec(value).unwrap();
    write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).unwrap();
    stream.write_all(&body).unwrap();
}

#[test]
fn credential_rotation_recovers_before_and_after_commit() {
    for committed in [false, true] {
        let directory = std::env::temp_dir().join(format!("wccs-rotation-{}", token()));
        fs::create_dir(&directory).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let identity = directory.join("device.json");
        let old = token();
        fs::write(&identity,serde_json::to_vec(&json!({"server":format!("http://{}",listener.local_addr().unwrap()),"device_id":"rotation","enrollment_token":token(),"device_token":old})).unwrap()).unwrap();
        let worker = thread::spawn(move || {
            let heartbeat = json!({"protocol_version":1,"server_time":now(),"lifecycle":"enabled","rotation_id":"rotate-test","job":null});
            let (mut stream, _) = listener.accept().unwrap();
            assert!(request(&mut stream).0.contains("heartbeat"));
            reply(&mut stream, &heartbeat);
            drop(stream);
            let (mut stream, _) = listener.accept().unwrap();
            let (path, first) = request(&mut stream);
            assert!(path.contains("rotate"));
            drop(stream);
            // The subprocess exits with its durable candidate after losing the response.
            let (mut stream, _) = listener.accept().unwrap();
            assert!(request(&mut stream).0.contains("heartbeat"));
            if committed {
                write!(stream,"HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").unwrap();
                drop(stream);
                let (mut stream, _) = listener.accept().unwrap();
                assert!(request(&mut stream).0.contains("heartbeat"));
                reply(
                    &mut stream,
                    &json!({"protocol_version":1,"server_time":now(),"lifecycle":"enabled","rotation_id":null,"job":null}),
                );
            } else {
                reply(&mut stream, &heartbeat);
                drop(stream);
                let (mut stream, _) = listener.accept().unwrap();
                let (path, second) = request(&mut stream);
                assert!(path.contains("rotate"));
                assert_eq!(first, second);
                reply(&mut stream, &json!({"ok":true}));
            }
            first["new_token"].as_str().unwrap().to_string()
        });
        let run = || {
            Command::new(env!("CARGO_BIN_EXE_wccs-agent"))
                .arg("--identity")
                .arg(&identity)
                .arg("--once")
                .output()
                .unwrap()
        };
        assert!(!run().status.success());
        assert!(identity.with_extension("rotation.json").exists());
        assert_eq!(
            fs::read_to_string(identity.with_extension("credential")).unwrap(),
            old
        );
        assert!(run().status.success());
        assert_eq!(
            fs::read_to_string(identity.with_extension("credential")).unwrap(),
            worker.join().unwrap()
        );
        assert!(!identity.with_extension("rotation.json").exists());
        fs::remove_dir_all(directory).unwrap();
    }
}

#[test]
fn lost_result_response_retries_identical_persisted_payload() {
    let directory = std::env::temp_dir().join(format!("wccs-agent-{}", token()));
    fs::create_dir(&directory).unwrap();
    let script = directory.join("合成 脚本.ps1");
    fs::write(&script, "# read-only test\n").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let identity = directory.join("device.json");
    fs::write(&identity,serde_json::to_vec(&json!({"server":server,"device_id":"synthetic","enrollment_token":token(),"device_token":token()})).unwrap()).unwrap();
    let heartbeat = json!({"protocol_version":1,"server_time":now(),"job":{"job_id":"job-1","expires_at":now()+60,"configuration":{"schema_version":1,"config_version":"1","tools":[{"id":"script","name":"合成脚本","kind":"script","path":script},{"id":"unset","name":"未配置","kind":"script","path":null}]}}});
    let worker = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        assert!(request(&mut stream).0.contains("heartbeat"));
        reply(&mut stream, &heartbeat);
        drop(stream);
        let (mut stream, _) = listener.accept().unwrap();
        let (path, first) = request(&mut stream);
        assert!(path.contains("result"));
        assert_eq!(first["tools"][0]["check"]["status"], "available");
        assert_eq!(first["tools"][1]["check"]["reason"], "not_configured");
        // Simulate a committed server write whose HTTP response is lost.
        drop(stream);
        let (mut stream, _) = listener.accept().unwrap();
        assert!(request(&mut stream).0.contains("heartbeat"));
        reply(&mut stream, &heartbeat);
        drop(stream);
        let (mut stream, _) = listener.accept().unwrap();
        let (_, second) = request(&mut stream);
        assert_eq!(first, second);
        reply(&mut stream, &json!({"accepted":true,"stale":false}));
    });
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_wccs-agent"))
            .arg("--identity")
            .arg(&identity)
            .arg("--once")
            .output()
            .unwrap()
    };
    assert!(!run().status.success());
    assert!(identity.with_extension("pending.json").exists());
    assert!(run().status.success());
    assert!(!identity.with_extension("pending.json").exists());
    assert_eq!(
        fs::read_to_string(identity.with_extension("completed")).unwrap(),
        "job-1"
    );
    worker.join().unwrap();
    // The directory is uniquely created by this test under the OS temporary path.
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn maintenance_polls_before_replay_and_redelivery_keeps_the_original_outcome() {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    let root = std::env::temp_dir().join(format!("wccs-maintenance-poll-{}", token()));
    fs::create_dir(&root).unwrap();
    let identity = root.join("device.json");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let enrollment = token();
    let binding = wccs_protocol::digest(&format!("device:{enrollment}"));
    fs::write(&identity, json!({"server":server,"device_id":"device","enrollment_token":enrollment,"device_token":token()}).to_string()).unwrap();
    let offered = json!({"schema_version":1,"job_id":"fresh","request_id":"request","device_id":"device","generation":1,"device_version":1,"address_version":1,"session_key":"recovery-simulation","instance_id":"instance","expires_at":now()+600,"template":{"operation":"shutdown"},"identity":{"contest_id":"identification","contest_name":"test","contest_version":0,"participant_id":"","name":"device","school":"","seat_id":"","seat_label":"1","room_id":"","room_version":0}});
    let mut originals = Vec::new();
    for i in 0..6 {
        let id = format!("old-{i}");
        let group = if i % 2 == 0 {
            "maintenance"
        } else {
            "maintenance-v2"
        };
        let directory = identity.with_extension(group);
        fs::create_dir_all(&directory).unwrap();
        let mut command = offered.clone();
        command["job_id"] = json!(id);
        let record = json!({"server":server,"device_binding":binding,"command":command,"acknowledged":false,
            "result":{"schema_version":1,"job_id":id,"command_digest":wccs_protocol::digest(&command.to_string()),"stage":"failed","detail":"execution_failed"}});
        let path = directory.join(format!("{id}.json"));
        let bytes = serde_json::to_vec(&record).unwrap();
        fs::write(&path, &bytes).unwrap();
        originals.push((path, bytes));
    }
    // Exercise the release executable too when validating an extracted candidate package.
    let binary = std::env::var_os("WCCS_TEST_MAINTENANCE_AGENT")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_wccs-agent").into());
    let fresh = identity.with_extension("maintenance-v2").join("fresh.json");
    let mut attempts = BTreeSet::new();
    for round in 0..6 {
        let events = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let traffic = Arc::clone(&events);
        let stop = Arc::clone(&done);
        let offered = offered.clone();
        let socket = listener.try_clone().unwrap();
        socket.set_nonblocking(true).unwrap();
        let worker = thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let mut stream = match socket.accept() {
                    Ok((s, _)) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("{e}"),
                };
                stream.set_nonblocking(false).unwrap();
                let (path, body) = request(&mut stream);
                if path.contains("/maintenance/poll ") {
                    traffic.lock().unwrap().push("poll".to_owned());
                    if round < 2 {
                        reply(
                            &mut stream,
                            &json!({"schema_version":1,"server_time":now(),"command":offered}),
                        );
                        continue;
                    }
                } else {
                    assert!(path.contains("/maintenance/result "));
                    let id = body["job_id"].as_str().unwrap();
                    let stage = body["stage"].as_str().unwrap();
                    traffic.lock().unwrap().push(format!("{id}/{stage}"));
                    if id == "fresh" {
                        let mut ack = json!({"accepted":true,"job_id":id,"stage":stage});
                        if round == 0 && stage == "succeeded" {
                            ack["padding"] = json!("x".repeat(17_000));
                        }
                        reply(&mut stream, &ack);
                        continue;
                    }
                }
                write!(
                    stream,
                    "HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
        });
        let output = Command::new(&binary)
            .arg("--recovery-test")
            .arg(&identity)
            .arg("instance")
            .output()
            .unwrap();
        done.store(true, Ordering::Relaxed);
        worker.join().unwrap();
        let traffic = events.lock().unwrap();
        let (old, foreground) = traffic
            .split_last()
            .expect("expected maintenance HTTP requests");
        assert!(old.starts_with("old-") && old.ends_with("/failed"));
        assert!(attempts.insert(old.clone()));
        match round {
            0 => {
                assert_eq!(
                    foreground,
                    [
                        "poll",
                        "fresh/accepted",
                        "fresh/executing",
                        "poll",
                        "fresh/succeeded"
                    ]
                );
                assert!(!output.status.success());
                let saved: Value = serde_json::from_slice(&fs::read(&fresh).unwrap()).unwrap();
                assert_eq!(saved["result"]["detail"], "shutdown_requested");
            }
            1 => {
                assert_eq!(foreground, ["poll", "fresh/succeeded"]);
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(!fresh.exists());
                assert!(
                    fresh
                        .with_file_name("confirmed")
                        .join("fresh.json")
                        .is_file()
                );
            }
            _ => {
                assert_eq!(foreground, ["poll"]);
                assert!(!output.status.success());
            }
        }
    }
    for (path, bytes) in originals {
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn recovery_simulation_leaves_native_preparation_journals_for_the_service() {
    let root = std::env::temp_dir().join(format!("wccs-native-scope-{}", token()));
    let identity = root.join("device.json");
    let desktop = root.join("desktop");
    let group = identity.with_extension("maintenance");
    let transactions = identity.with_extension("preparation");
    fs::create_dir_all(desktop.join("WCCS")).unwrap();
    fs::create_dir_all(&group).unwrap();
    fs::create_dir_all(&transactions).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let enrollment = token();
    fs::write(&identity,json!({"server":server,"device_id":"device","enrollment_token":enrollment,"device_token":token()}).to_string()).unwrap();
    let command = json!({"schema_version":1,"job_id":"job","request_id":"request","device_id":"device","generation":1,"device_version":1,"address_version":1,"session_key":"session","instance_id":"instance","expires_at":10,"template":{"operation":"prepare_desktop","profile_version":1},
        "identity":{"contest_id":"identification","contest_name":"test","contest_version":0,"participant_id":"","name":"device","school":"127.0.0.1","seat_id":"","seat_label":"1","room_id":"","room_version":0},
        "preparation":{"version":1,"tools":[],"profile":{"schema_version":1,"tool_version":1,"work_directory":root,"desktop_directory":desktop,"script_directory":root.join("scripts"),"links":[],"package":null}}});
    let mut record = json!({"server":server,"device_binding":wccs_protocol::digest(&format!("device:{enrollment}")),"command":command,"acknowledged":false,
        "result":{"schema_version":1,"job_id":"job","command_digest":wccs_protocol::digest(&command.to_string()),"stage":"executing","detail":"preparation_started"}});
    let paths = [".wccs-owner.json", "恢复后关机.lnk", "恢复后重启.lnk"]
        .map(|n| desktop.join("WCCS").join(n));
    let outputs: Vec<_> = paths
        .iter()
        .map(|p| {
            fs::write(p, b"new").unwrap();
            json!({"path":p,"content":b"new","previous":b"old"})
        })
        .collect();
    let transaction=json!({"schema":1,"job_id":"job","completion":"desktop_updated","phase":"applying","files":outputs}).to_string();
    let journal = transactions.join("job.json");
    fs::write(&journal, &transaction).unwrap();
    let pending = group.join("job.json");
    fs::write(&pending, record.to_string()).unwrap();
    let executable = std::env::var_os("WCCS_TEST_MAINTENANCE_AGENT")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_wccs-agent").into());
    let run = || {
        Command::new(&executable)
            .arg("--recovery-test")
            .arg(&identity)
            .arg("instance")
            .output()
            .unwrap()
    };
    let result = run();
    assert!(!result.status.success());
    assert!(
        String::from_utf8_lossy(&result.stderr)
            .contains("preparation_recovery_requires_system_service")
    );
    assert_eq!(fs::read_to_string(&pending).unwrap(), record.to_string());
    fs::remove_file(&pending).unwrap();
    record["result"]["stage"] = json!("failed");
    record["result"]["detail"] = json!("rollback_failed");
    record["acknowledged"] = json!(true);
    fs::write(group.join("confirmed/job.json"), record.to_string()).unwrap();
    let result = run();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("maintenance_rollback_pending"));
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(fs::read_to_string(&journal).unwrap(), transaction);
    for path in paths {
        assert_eq!(fs::read(path).unwrap(), b"new");
    }
    fs::remove_dir_all(root).unwrap();
}
