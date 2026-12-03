use super::*;

#[tokio::test]
#[ignore = "requires WCCS_TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
async fn recovery_batch_is_not_truncated_by_newer_steps() {
    let fixture = Fixture::new().await;
    let mut socket = socket_for(&fixture.admin, &fixture.credential, "device-1").await;
    poll(&mut socket, &observation()).await.unwrap();
    fixture.db.batch_execute("INSERT INTO maintenance_jobs
        (id,request_id,device_id,command,command_digest,actor_id,actor_version,room_ids,created_at,expires_at,stage,updated_at)
        SELECT 'step-'||sequence, CASE WHEN sequence<=300 THEN 'inspected' ELSE 'archived' END,
        'device-'||(1+(sequence-1)%300),'{\"template\":{\"operation\":\"recovery\",\"options\":{\"contest_id\":\"contest\"}}}',
        'test',actor.id,1,ARRAY['room'],sequence,9999999999,'succeeded',sequence
        FROM generate_series(1,600) sequence CROSS JOIN (SELECT id FROM operators WHERE role='admin' LIMIT 1) actor").await.unwrap();
    let latest = expect_ok(fixture.admin.get("recovery?contest_id=contest").await).await;
    assert_eq!(latest["jobs"].as_array().unwrap().len(), 500);
    let batch = expect_ok(
        fixture
            .admin
            .get("recovery?contest_id=contest&request_id=inspected")
            .await,
    )
    .await;
    let rows = batch["jobs"].as_array().unwrap();
    assert_eq!(rows.len(), 300);
    assert!(rows.iter().all(|job| job["request_id"] == "inspected"));
    socket.close(None).await.unwrap();
    fixture.finish().await;
}

#[tokio::test]
#[ignore = "requires WCCS_TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
async fn recovery_v2_negotiates_capacity_and_compact_authorization() {
    let f = Fixture::new().await;
    let mut ws = socket_for(&f.admin, &f.credential, "device-1").await;
    poll(&mut ws, &observation()).await.unwrap();
    let mut runtime = json!({"schema_version":1,"instance_id":"host-one","session_key":"session-one","adapter":"service","capabilities":["recovery-v1"]});
    expect_ok(
        f.admin
            .root_device("maintenance/poll", &f.credential, &runtime)
            .await,
    )
    .await;
    let mut input = json!({"request_id":token(),"template_version":1,"targets":["device-1"],"template":{"operation":"recovery","options":{"action":"inspect","contest_id":"contest","target":"C:\\Contest","scope":"workspace","extensions":["cpp"],"skip_reason":"","previous_request":null,"confirm_session_end":false,"limits":{"max_entries":10000,"archive_bytes":536870912,"timeout_seconds":3600}}}});
    let preview = expect_ok(f.admin.post("maintenance/preview", &input).await).await;
    assert_eq!(preview["targets"][0]["reason"], "unsupported_client");
    runtime["capabilities"] = json!(["recovery-v1", "recovery-v2"]);
    expect_ok(
        f.admin
            .device("maintenance/poll", &f.credential, &runtime)
            .await,
    )
    .await;
    let legacy = expect_ok(f.admin.post("maintenance/preview", &input).await).await;
    assert_eq!(
        legacy["targets"][0]["reason"],
        "recovery_client_upgrade_required"
    );

    expect_ok(
        f.admin
            .root_device("maintenance/poll", &f.credential, &runtime)
            .await,
    )
    .await;
    let preview = expect_ok(f.admin.post("maintenance/preview", &input).await).await;
    assert!(preview["targets"][0]["reason"].is_null());
    input["preview_token"] = preview["preview_token"].clone();
    expect_ok(f.admin.post("maintenance/commit", &input).await).await;
    let command = expect_ok(
        f.admin
            .root_device("maintenance/poll", &f.credential, &runtime)
            .await,
    )
    .await["command"]
        .clone();
    for (path, key) in [
        ("maintenance/poll", "command"),
        ("maintenance/authorize", "command_digest"),
    ] {
        let downgraded = expect_ok(f.admin.device(path, &f.credential, &runtime).await).await;
        assert_eq!(downgraded.get(key), Some(&Value::Null));
    }
    let digest = wccs_protocol::digest(&command.to_string());
    let lease = expect_ok(
        f.admin
            .root_device("maintenance/authorize", &f.credential, &runtime)
            .await,
    )
    .await;
    assert_eq!(lease["command_digest"], digest);
    assert!(lease.get("command").is_none());
    let report = json!({"schema_version":1,"job_id":command["job_id"],"command_digest":digest,"stage":"accepted","detail":"persisted"});
    expect_ok(
        f.admin
            .device("maintenance/result", &f.credential, &report)
            .await,
    )
    .await;
    expect_ok(
        f.admin
            .post(
                "maintenance/cancel",
                &json!({"request_id":token(),"job_id":command["job_id"]}),
            )
            .await,
    )
    .await;
    let lease = expect_ok(
        f.admin
            .root_device("maintenance/authorize", &f.credential, &runtime)
            .await,
    )
    .await;
    assert!(lease["command_digest"].is_null());
    ws.close(None).await.unwrap();
    f.finish().await;
}

async fn set_receipt_detail(f: &Fixture, job: &str, detail: &str) {
    f.db.execute("UPDATE maintenance_jobs SET result=jsonb_set(result,'{detail}',to_jsonb($2::text)) WHERE id=$1", &[&job,&detail]).await.unwrap();
}

async fn check_historical_archive_delivery(
    f: &Fixture,
    input: &Value,
    runtime: &Value,
    inspection_id: &str,
) {
    // An upgrade may find a queued or already delivered job approved against an invalid receipt.
    for delivered in [false, true] {
        let mut request = input.clone();
        request["request_id"] = json!(token());
        request["preview_token"] = expect_ok(f.admin.post("maintenance/preview", &request).await)
            .await["preview_token"]
            .clone();
        let receipt = expect_ok(f.admin.post("maintenance/commit", &request).await).await;
        let old_job = receipt["jobs"][0]["job_id"].as_str().unwrap();
        if delivered {
            let cmd = expect_ok(
                f.admin
                    .root_device("maintenance/poll", &f.credential, runtime)
                    .await,
            )
            .await["command"]
                .clone();
            assert_eq!(cmd["job_id"], old_job);
            let accepted = json!({"schema_version":1,"job_id":old_job,"command_digest":wccs_protocol::digest(&cmd.to_string()),"stage":"accepted","detail":"persisted"});
            expect_ok(
                f.admin
                    .device("maintenance/result", &f.credential, &accepted)
                    .await,
            )
            .await;
        }
        set_receipt_detail(f, inspection_id, "display_closed").await;
        assert_eq!(
            f.admin.post("maintenance/preview", input).await.status(),
            409
        );
        if delivered {
            assert_eq!(
                f.admin
                    .device(
                        &format!("recovery/{old_job}/finish"),
                        &f.credential,
                        &json!({})
                    )
                    .await
                    .status(),
                409
            );
        }
        let (path, key) = if delivered {
            ("maintenance/authorize", "command_digest")
        } else {
            ("maintenance/poll", "command")
        };
        for _ in 0..2 {
            assert_eq!(
                expect_ok(f.admin.root_device(path, &f.credential, runtime).await)
                    .await
                    .get(key),
                Some(&Value::Null)
            );
        }
        let state = f.db.query_one("SELECT stage,result->>'detail',(SELECT count(*) FROM events WHERE target=$1 AND operation='maintenance_delivery_failed') FROM maintenance_jobs WHERE id=$1",&[&old_job]).await.unwrap();
        assert_eq!(
            state.get::<_, String>(0),
            if delivered { "interrupted" } else { "failed" }
        );
        assert_eq!(state.get::<_, String>(1), "recovery_predecessor_invalid");
        assert_eq!(state.get::<_, i64>(2), 1);
        set_receipt_detail(f, inspection_id, "recovery_inspected").await;
    }
}

// Drive the normal router with an observable body, independently of socket buffering.
async fn check_archive_upload_admission(f: &Fixture, job: &str, bytes: &'static [u8]) {
    use axum::{
        body::{Body, Bytes},
        http::Request,
    };
    use hyper::service::Service;
    use hyper_util::service::TowerToHyperService;

    let service = TowerToHyperService::new(router(f.app.clone()));
    let uri = format!("/api/device/recovery/{job}/0/0");
    let authorized =
        || Request::post(&uri).header("authorization", format!("Bearer {}", f.credential));
    let unread_body = || {
        Body::from_stream(futures_util::stream::poll_fn(
            |_| -> std::task::Poll<Option<std::io::Result<Bytes>>> {
                panic!("a rejected upload read the request body")
            },
        ))
    };
    let held = f.app.archive_upload_slots.acquire_many(16).await.unwrap();
    let invalid = Request::post(&uri).body(unread_body()).unwrap();
    assert_eq!(service.call(invalid).await.unwrap().status(), 401);
    let busy = authorized().body(unread_body()).unwrap();
    assert_eq!(service.call(busy).await.unwrap().status(), 429);
    drop(held);
    let bad_length = authorized()
        .header("content-length", bytes.len() + 1)
        .body(unread_body())
        .unwrap();
    assert_eq!(service.call(bad_length).await.unwrap().status(), 400);
    let missing = Request::post(format!("/api/device/recovery/{job}/1/0"))
        .header("authorization", format!("Bearer {}", f.credential))
        .body(unread_body())
        .unwrap();
    assert_eq!(service.call(missing).await.unwrap().status(), 400);
    let oversized = authorized()
        .body(Body::from(vec![0; bytes.len() + 1]))
        .unwrap();
    assert_eq!(service.call(oversized).await.unwrap().status(), 413);

    let (reading, started) = tokio::sync::oneshot::channel();
    let (finish, waiting) = tokio::sync::oneshot::channel();
    let body = Body::from_stream(futures_util::stream::once(async move {
        reading.send(()).unwrap();
        waiting.await.unwrap();
        Ok::<_, std::io::Error>(Bytes::from_static(bytes))
    }));
    let upload = tokio::spawn(service.call(authorized().body(body).unwrap()));
    tokio::time::timeout(Duration::from_secs(3), started)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(f.app.archive_upload_slots.available_permits(), 15);
    let (reading, started) = tokio::sync::oneshot::channel();
    let second_body = Body::from_stream(futures_util::stream::once(async move {
        reading.send(()).unwrap();
        std::future::pending::<std::io::Result<Bytes>>().await
    }));
    let second = tokio::spawn(service.call(authorized().body(second_body).unwrap()));
    tokio::time::timeout(Duration::from_secs(3), started)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        service
            .call(authorized().body(unread_body()).unwrap())
            .await
            .unwrap()
            .status(),
        429
    );
    assert_eq!(f.app.archive_upload_slots.available_permits(), 14);
    second.abort();
    assert!(second.await.unwrap_err().is_cancelled());
    assert_eq!(f.app.archive_upload_slots.available_permits(), 15);
    drop(
        tokio::time::timeout(Duration::from_secs(2), f.app.archive_upload_db.lock())
            .await
            .expect("waiting for the request body held the database")
            .unwrap(),
    );
    f.db.execute(
        "UPDATE maintenance_jobs SET cancel_requested=true WHERE id=$1",
        &[&job],
    )
    .await
    .unwrap();
    let cancelled = authorized().body(unread_body()).unwrap();
    assert_eq!(service.call(cancelled).await.unwrap().status(), 409);
    finish.send(()).unwrap();
    assert_eq!(upload.await.unwrap().unwrap().status(), 409);
    assert_eq!(f.app.archive_upload_slots.available_permits(), 16);
    let count: i64 =
        f.db.query_one(
            "SELECT count(*) FROM recovery_chunks WHERE job_id=$1",
            &[&job],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(count, 0);
    f.db.execute(
        "UPDATE maintenance_jobs SET cancel_requested=false WHERE id=$1",
        &[&job],
    )
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires WCCS_TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
async fn recovery_requires_verified_archive_confirmation_and_frozen_target() {
    let f = Fixture::new().await;
    let mut ws = socket_for(&f.admin, &f.credential, "device-1").await;
    poll(&mut ws, &observation()).await.unwrap();
    let runtime = json!({"schema_version":1,"instance_id":"host-one","session_key":"session-one","adapter":"service","capabilities":["recovery-v1"]});
    expect_ok(
        f.admin
            .root_device("maintenance/poll", &f.credential, &runtime)
            .await,
    )
    .await;
    let bytes = b"int main(){}";
    let hash = wccs_protocol::bytes_digest(bytes);
    let manifest = json!({"target":"C:\\Contest","volume":{"guid":"synthetic-volume","serial":"1234","label":"test","system":true},"files":[{"path":"main.cpp","size":bytes.len(),"sha256":hash,"hashes":[hash]}],"directories":[]});
    let mut options = json!({"action":"inspect","contest_id":"contest","target":"C:\\Contest","scope":"workspace","extensions":["cpp"],"skip_reason":"","previous_request":null,"confirm_session_end":false});
    let mut archive_id = String::new();
    let mut inspection_id = String::new();
    for action in ["inspect", "archive", "clean", "reboot"] {
        options["action"] = json!(action);
        let mut input = json!({"request_id":token(),"template_version":1,"targets":["device-1"],"template":{"operation":"recovery","options":options}});
        if ["clean", "reboot"].contains(&action) {
            assert_eq!(
                f.admin.post("maintenance/preview", &input).await.status(),
                400
            );
            options["confirm_session_end"] = json!(true);
            input["template"]["options"] = options.clone();
            let p = expect_ok(f.admin.post("maintenance/preview", &input).await).await;
            assert_eq!(p["targets"][0]["reason"], "restore_teaching_required");
            f.db.execute("UPDATE control_devices SET actual=jsonb_set(actual,'{account}',$1) WHERE device_id='device-1'",&[&json!({"phase":"teaching","policy":{"state":"ready"}})]).await.unwrap();
        }
        if action == "archive" {
            check_historical_archive_delivery(&f, &input, &runtime, &inspection_id).await;
        }
        if action == "reboot" {
            // A matching cleanup receipt still needs a confirmed archive and inspection.
            set_receipt_detail(&f, &inspection_id, "cleanup_complete").await;
            assert_eq!(
                f.admin.post("maintenance/preview", &input).await.status(),
                409
            );
            set_receipt_detail(&f, &inspection_id, "recovery_inspected").await;
        }
        let preview = expect_ok(f.admin.post("maintenance/preview", &input).await).await;
        assert!(preview["targets"][0]["reason"].is_null(), "{preview}");
        input["preview_token"] = preview["preview_token"].clone();
        let receipt = expect_ok(f.admin.post("maintenance/commit", &input).await).await;
        if action != "inspect" {
            let reference = &receipt["preview"]["targets"][0]["recovery"];
            assert_eq!(reference["file_count"], 1);
            assert!(reference["job_id"].is_string());
            assert!(reference.get("manifest").is_none());
        }
        assert_eq!(
            expect_ok(f.admin.post("maintenance/commit", &input).await).await,
            receipt
        );
        let command = expect_ok(
            f.admin
                .root_device("maintenance/poll", &f.credential, &runtime)
                .await,
        )
        .await["command"]
            .clone();
        let id = command["job_id"].as_str().unwrap();
        if action == "inspect" {
            inspection_id = id.to_owned();
        }
        let digest = wccs_protocol::digest(&command.to_string());
        let mut report = json!({"schema_version":1,"job_id":id,"command_digest":digest,"stage":"accepted","detail":"persisted"});
        expect_ok(
            f.admin
                .device("maintenance/result", &f.credential, &report)
                .await,
        )
        .await;
        if action == "archive" {
            archive_id = id.into();
            check_archive_upload_admission(&f, id, bytes).await;
            assert_eq!(
                f.admin
                    .device(&format!("recovery/{id}/finish"), &f.credential, &json!({}))
                    .await
                    .status(),
                409
            );
            let send = |data: Vec<u8>| {
                f.admin
                    .client
                    .post(format!("{}/api/device/recovery/{id}/0/0", f.admin.url))
                    .bearer_auth(&f.credential)
                    .body(data)
                    .send()
            };
            assert_eq!(send(b"bad".to_vec()).await.unwrap().status(), 400);
            assert_eq!(send(bytes.to_vec()).await.unwrap().status(), 200);
            let corrupt = vec![0u8; bytes.len()];
            let damage = || async {
                f.db.execute(
                    "UPDATE recovery_chunks SET content=$2 WHERE job_id=$1",
                    &[&id, &corrupt],
                )
                .await
            };
            damage().await.unwrap();
            let (first, second) = tokio::join!(send(bytes.to_vec()), send(bytes.to_vec()));
            assert_eq!(first.unwrap().status(), 200);
            assert_eq!(second.unwrap().status(), 200);
            expect_ok(
                f.admin
                    .device(&format!("recovery/{id}/finish"), &f.credential, &json!({}))
                    .await,
            )
            .await;
            assert_eq!(send(bytes.to_vec()).await.unwrap().status(), 200);
            let is_verified = || async {
                f.db.query_one(
                    "SELECT verified FROM recovery_archives WHERE job_id=$1",
                    &[&id],
                )
                .await
                .unwrap()
                .get::<_, bool>(0)
            };
            assert!(is_verified().await);
            damage().await.unwrap();
            let finish_path = format!("recovery/{id}/finish");
            assert_eq!(
                f.admin
                    .device(&finish_path, &f.credential, &json!({}))
                    .await
                    .status(),
                409
            );
            assert!(!is_verified().await);
            assert_eq!(send(bytes.to_vec()).await.unwrap().status(), 200);
            expect_ok(
                f.admin
                    .device(&finish_path, &f.credential, &json!({}))
                    .await,
            )
            .await;
            f.db.execute("DELETE FROM recovery_chunks WHERE job_id=$1", &[&id])
                .await
                .unwrap();
            assert_eq!(send(bytes.to_vec()).await.unwrap().status(), 200);
            assert!(!is_verified().await);
            expect_ok(
                f.admin
                    .device(&finish_path, &f.credential, &json!({}))
                    .await,
            )
            .await;
            let listed = expect_ok(
                f.admin
                    .get(&format!(
                        "recovery?contest_id=contest&request_id={}",
                        input["request_id"].as_str().unwrap()
                    ))
                    .await,
            )
            .await;
            let binding = listed["jobs"][0]["archive_binding"].as_str().unwrap();
            assert_ne!(binding, f.admin.csrf);
            let link = format!("recovery/archives/{id}?binding={binding}");
            let another_session = f
                .admin
                .identity("test-admin", "synthetic-test-password")
                .await;
            assert_eq!(another_session.get(&link).await.status(), 409);
            assert_eq!(
                f.admin
                    .get(&format!("recovery/archives/other?binding={binding}"))
                    .await
                    .status(),
                409
            );
            let anonymous = f
                .admin
                .client
                .get(format!("{}/api/{link}", f.admin.url))
                .send()
                .await
                .unwrap();
            assert_eq!(anonymous.status(), 401);
            let response = f.admin.get(&link).await;
            assert_eq!(response.status(), 200);
            let body = response.bytes().await.unwrap();
            let mut zip = zip::ZipArchive::new(std::io::Cursor::new(body)).unwrap();
            use std::io::Read;
            let mut restored = Vec::new();
            zip.by_name("files/main.cpp")
                .unwrap()
                .read_to_end(&mut restored)
                .unwrap();
            assert_eq!(restored, bytes);
        }
        report["stage"] = json!("succeeded");
        report["detail"] = json!(match action {
            "inspect" => "recovery_inspected",
            "archive" => "archive_verified",
            "clean" => "cleanup_complete",
            _ => "reboot_requested",
        });
        report["recovery"] = manifest.clone();
        // An acknowledgement of another operation cannot advance this task.
        let mut wrong = report.clone();
        wrong["detail"] = json!(if action == "archive" {
            "archive_skipped"
        } else {
            "archive_verified"
        });
        assert_eq!(
            f.admin
                .device("maintenance/result", &f.credential, &wrong)
                .await
                .status(),
            409
        );
        wrong["detail"] = report["detail"].clone();
        wrong["steps"] = json!([{"phase":"verification","outcome":"failed","path":"","detail":"execution_failed"}]);
        assert_eq!(
            f.admin
                .device("maintenance/result", &f.credential, &wrong)
                .await
                .status(),
            409
        );
        wrong["stage"] = json!("failed");
        wrong["detail"] = json!("execution_failed");
        assert_eq!(
            f.admin
                .device("maintenance/result", &f.credential, &wrong)
                .await
                .status(),
            400
        );
        assert_eq!(
            f.db.query_one("SELECT stage FROM maintenance_jobs WHERE id=$1", &[&id])
                .await
                .unwrap()
                .get::<_, String>(0),
            "accepted"
        );
        if action == "inspect" {
            let mut conflict = report.clone();
            conflict["recovery"]["directories"] = json!(["MAIN.cpp/sub"]);
            assert_eq!(
                f.admin
                    .device("maintenance/result", &f.credential, &conflict)
                    .await
                    .status(),
                400
            );
        }
        let mut changed = report.clone();
        changed["recovery"]["target"] = json!("D:\\Other");
        assert_eq!(
            f.admin
                .device("maintenance/result", &f.credential, &changed)
                .await
                .status(),
            409
        );
        expect_ok(
            f.admin
                .device("maintenance/result", &f.credential, &report)
                .await,
        )
        .await;
        expect_ok(
            f.admin
                .device("maintenance/result", &f.credential, &report)
                .await,
        )
        .await;
        assert_eq!(
            f.db.query_one(
                "SELECT count(*) FROM events WHERE source='maintenance' AND source_id=$1",
                &[&format!("{id}-succeeded")]
            )
            .await
            .unwrap()
            .get::<_, i64>(0),
            1
        );
        let batch = expect_ok(
            f.admin
                .get(&format!(
                    "recovery?contest_id=contest&request_id={}",
                    input["request_id"].as_str().unwrap()
                ))
                .await,
        )
        .await;
        assert_eq!(batch["jobs"].as_array().unwrap().len(), 1);
        assert_eq!(batch["jobs"][0]["request_id"], input["request_id"]);
        options["previous_request"] = input["request_id"].clone();
        options["confirm_session_end"] = json!(false);
        if action == "clean" {
            f.db.execute(
                "UPDATE control_devices SET actual=$1 WHERE device_id='device-1'",
                &[&observation()["actual"]],
            )
            .await
            .unwrap();
        }
    }
    let listed = expect_ok(f.admin.get("recovery?contest_id=contest").await).await;
    let jobs = listed["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 6);
    assert_eq!(
        jobs.iter()
            .filter(|job| job["stage"] == "succeeded")
            .count(),
        4
    );
    assert_eq!(
        jobs.iter()
            .filter(|job| job["result"]["detail"] == "recovery_predecessor_invalid")
            .count(),
        2
    );
    assert!(listed["jobs"][0]["result"].get("recovery").is_none());
    assert_eq!(
        expect_ok(f.admin.get("recovery?contest_id=other").await).await["jobs"],
        json!([])
    );
    let page = expect_ok(
        f.admin
            .get(&format!(
                "recovery/manifest/{archive_id}?contest_id=contest"
            ))
            .await,
    )
    .await;
    assert_eq!(page["files"][0]["path"], "main.cpp");
    assert!(
        listed["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|j| j["reboot_observed"] == false)
    );
    assert_eq!(
        f.admin
            .device(
                &format!("recovery/{archive_id}/finish"),
                &f.credential,
                &json!({})
            )
            .await
            .status(),
        409
    );
    let reboot = listed["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["template"]["options"]["action"] == "reboot")
        .unwrap()["job_id"]
        .as_str()
        .unwrap();
    ws.close(None).await.unwrap();
    let mut next = socket_for(&f.admin, &f.credential, "device-1").await;
    let mut obs = observation();
    obs["instance_id"] = json!("new-host");
    poll(&mut next, &obs).await.unwrap();
    f.db.execute(
        "UPDATE control_devices SET actual=$1 WHERE device_id='device-1'",
        &[&json!({"state":"desktop","account":{"phase":"teaching","policy":{"state":"ready"}}})],
    )
    .await
    .unwrap();
    let unknown = json!({"sampled_at":1,"observation":{"status":"unavailable","reason":"unsupported","code":null}});
    let mut health = json!({"schema_version":1,"device_id":"device-1","instance_id":"new-host","sequence":1,"collection_ms":20,
        "agent_version":{"sampled_at":1,"observation":{"status":"available","value":"test"}},"deployment_version":unknown,
        "health":{"uptime_seconds":{"sampled_at":1,"observation":{"status":"available","value":1}},"cpu_percent":unknown,"memory":unknown,"displays":unknown,"keyboards":unknown,"mice":unknown}});
    let send = |marker: &str, h: &Value| {
        f.admin
            .client
            .post(format!("{}/api/device/health", f.admin.url))
            .bearer_auth(&f.credential)
            .header("x-wccs-requested-reboot", marker)
            .json(h)
            .send()
    };
    assert_eq!(send("unrelated", &health).await.unwrap().status(), 200);
    assert!(
        f.db.query_one(
            "SELECT reboot_observed_at FROM maintenance_jobs WHERE id=$1",
            &[&reboot]
        )
        .await
        .unwrap()
        .get::<_, Option<i64>>(0)
        .is_none()
    );
    health["sequence"] = json!(2);
    assert_eq!(send(reboot, &health).await.unwrap().status(), 200);
    next.close(None).await.unwrap();
    assert!(
        f.db.query_one(
            "SELECT reboot_observed_at FROM maintenance_jobs WHERE id=$1",
            &[&reboot]
        )
        .await
        .unwrap()
        .get::<_, Option<i64>>(0)
        .is_some()
    );
    f.finish().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn recovery_batch_approval_size_is_independent_of_file_lists() {
    let f = Fixture::new().await;
    let mut ws = socket_for(&f.admin, &f.credential, "device-1").await;
    poll(&mut ws, &observation()).await.unwrap();
    let targets: Vec<_> = (1..=300).map(|n| format!("device-{n}")).collect();
    let mut options = json!({"action":"inspect","contest_id":"contest","scope":"workspace","target":"C:\\Contest","extensions":["cpp"],"skip_reason":"","previous_request":null,"confirm_session_end":false});
    let cmd = json!({"instance_id":"host-one","generation":1,"template":{"operation":"recovery","options":options}});
    let hash = wccs_protocol::bytes_digest(b"");
    let files: Vec<_> = (0..1000)
        .map(|n| json!({"path":format!("{n}.cpp"),"size":0,"hashes":[],"sha256":hash}))
        .collect();
    let result = json!({"stage":"succeeded","detail":"recovery_inspected","recovery":{"target":"C:\\Contest","volume":{"guid":"test","serial":"1","label":"","system":true},"directories":[],"files":files}});
    f.db.execute("INSERT INTO maintenance_jobs(id,request_id,device_id,command,command_digest,actor_id,actor_version,room_ids,created_at,expires_at,stage,updated_at,result)
      SELECT 'inspect-'||device,'previous',device,$2,'synthetic',o.id,1,ARRAY['room'],1,10,'succeeded',1,$3 FROM unnest($1::text[]) device CROSS JOIN operators o WHERE o.role='admin'", &[&targets,&cmd,&result]).await.unwrap();
    f.db.execute("INSERT INTO maintenance_devices SELECT device,'host-one','session-one','local_test',$2,$3 FROM unnest($1::text[]) device", &[&targets,&json!(["recovery-v1","recovery-root-v1"]),&wccs_protocol::now()]).await.unwrap();
    f.db.execute(
        "UPDATE control_devices SET last_seen=$1",
        &[&wccs_protocol::now()],
    )
    .await
    .unwrap();
    f.db.execute("INSERT INTO events(source,source_id,category,occurred_at,operation,device_ids,room_ids,outcome,detail)
        SELECT 'maintenance','large-'||n,'task_result',100,'maintenance_result',ARRAY['device-1'],ARRAY['room'],'succeeded',$1 FROM generate_series(1,50)n", &[&result]).await.unwrap();
    let event_bytes = f
        .admin
        .get("events?operation=maintenance_result")
        .await
        .bytes()
        .await
        .unwrap();
    let events: Value = serde_json::from_slice(&event_bytes).unwrap();
    assert_eq!(events["items"].as_array().unwrap().len(), 50);
    assert!(event_bytes.len() < 100_000);
    options["action"] = json!("archive");
    options["previous_request"] = json!("previous");
    let mut request = json!({"request_id":token(),"template_version":1,"targets":targets,"template":{"operation":"recovery","options":options}});
    let started = Instant::now();
    let approval = async {
        let preview = expect_ok(f.admin.post("maintenance/preview", &request).await).await;
        request["preview_token"] = preview["preview_token"].clone();
        let commit = expect_ok(f.admin.post("maintenance/commit", &request).await).await;
        (preview, commit)
    };
    let heartbeat = async {
        let mut maximum = Duration::ZERO;
        for _ in 0..3 {
            let sample = Instant::now();
            poll(&mut ws, &observation()).await.unwrap();
            maximum = maximum.max(sample.elapsed());
        }
        maximum
    };
    let ((preview, commit), heartbeat_max) = tokio::join!(approval, heartbeat);
    println!("concurrent heartbeat max={heartbeat_max:?}");
    assert_eq!(commit["jobs"].as_array().unwrap().len(), 300);
    assert!(preview.to_string().len() < 500_000 && commit.to_string().len() < 550_000);
    println!(
        "300 devices x 1000 files: preview={} commit={} events={} bytes elapsed={:?}",
        preview.to_string().len(),
        commit.to_string().len(),
        event_bytes.len(),
        started.elapsed()
    );
    // Read a mixed archive through a bounded channel while fetching an independent preview.
    let block = vec![42u8; wccs_protocol::distribution::CHUNK_SIZE];
    let large = block.repeat(16);
    let mut manifest = result["recovery"].clone();
    manifest["files"].as_array_mut().unwrap().push(json!({"path":"large.cpp","size":large.len(),
        "sha256":wccs_protocol::bytes_digest(&large),"hashes":vec![wccs_protocol::bytes_digest(&block);16]}));
    let snapshot =
        json!({"inspection_job":"inspect-device-1","archive_job":null,"manifest":manifest});
    let archive = "inspect-device-1";
    f.db.execute(
        "INSERT INTO recovery_archives VALUES($1,$2,$3,true)",
        &[&archive, &snapshot, &options],
    )
    .await
    .unwrap();
    f.db.execute(
        "INSERT INTO recovery_chunks SELECT $1,1000,n,$2 FROM generate_series(0,15)n",
        &[&archive, &block],
    )
    .await
    .unwrap();
    let start = Instant::now();
    let mut response = f.admin.get(&format!("recovery/archives/{archive}")).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let mut bytes = response.chunk().await.unwrap().unwrap().to_vec();
    let first = start.elapsed();
    let preview_started = Instant::now();
    assert_eq!(
        f.admin.post("maintenance/preview", &request).await.status(),
        200
    );
    let preview_elapsed = preview_started.elapsed();
    while let Some(chunk) = response.chunk().await.unwrap() {
        bytes.extend_from_slice(&chunk);
    }
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    assert_eq!(zip.len(), 1002);
    let mut restored = Vec::new();
    std::io::Read::read_to_end(&mut zip.by_name("files/large.cpp").unwrap(), &mut restored)
        .unwrap();
    assert_eq!(restored, large);
    println!(
        "1000 empty files + 4 MiB archive: first byte={first:?} simultaneous preview={preview_elapsed:?}"
    );

    // Hold the chunk read until this browser has received manifest bytes and logged out.
    let reader = f
        .admin
        .identity("test-admin", "synthetic-test-password")
        .await;
    f.db.batch_execute("BEGIN; LOCK TABLE recovery_chunks IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let mut interrupted = reader.get(&format!("recovery/archives/{archive}")).await;
    assert!(!interrupted.chunk().await.unwrap().unwrap().is_empty());
    let mut independent = f.admin.get(&format!("recovery/archives/{archive}")).await;
    assert!(!independent.chunk().await.unwrap().unwrap().is_empty());
    let wait_for_readers = |count: i64| {
        let fixture = &f;
        async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let waiting: i64 = fixture.db.query_one(
                        "SELECT count(*) FROM pg_locks WHERE relation='recovery_chunks'::regclass
                         AND database=(SELECT oid FROM pg_database WHERE datname=current_database())
                         AND NOT granted",
                        &[],
                    ).await.unwrap().get(0);
                    if waiting == count
                        && fixture.app.archive_slots.available_permits() == 2 - count as usize
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("cancelled archive must release both its database waiter and slot");
        }
    };
    wait_for_readers(2).await;
    assert_eq!(reader.post("logout", &json!({})).await.status(), 200);
    wait_for_readers(1).await;
    assert!(interrupted.bytes().await.is_err());
    // The other session still owns its transfer. Closing that body cancels only its query.
    drop(independent);
    wait_for_readers(0).await;
    f.db.batch_execute("COMMIT").await.unwrap();
    assert_eq!(
        reader
            .get(&format!("recovery/archives/{archive}"))
            .await
            .status(),
        401
    );

    // An already verified row must still match the immutable manifest during export.
    let changed = vec![43u8; block.len()];
    f.db.execute(
        "UPDATE recovery_chunks SET content=$2 WHERE job_id=$1 AND chunk_index=15",
        &[&archive, &changed],
    )
    .await
    .unwrap();
    let damaged = f.admin.get(&format!("recovery/archives/{archive}")).await;
    assert!(damaged.bytes().await.is_err());
    assert_eq!(f.app.archive_slots.available_permits(), 2);
    // A queued archive from an older controller can refer to a conflicting inspection tree.
    f.db.execute("UPDATE maintenance_jobs SET result=jsonb_set(result,'{recovery,directories}',$2) WHERE id=$1",
        &[&archive, &json!(["0.CPP/nested"])]).await.unwrap();
    poll(&mut ws, &observation()).await.unwrap();
    let old_job: String =
        f.db.query_one(
            "SELECT id FROM maintenance_jobs WHERE request_id=$1 AND device_id='device-1'",
            &[&request["request_id"].as_str().unwrap()],
        )
        .await
        .unwrap()
        .get(0);
    let poll_body = json!({"schema_version":1,"instance_id":"host-one","session_key":"session-one","adapter":"local_test","capabilities":["recovery-v1"]});
    for _ in 0..2 {
        let reply = expect_ok(
            f.admin
                .root_device("maintenance/poll", &f.credential, &poll_body)
                .await,
        )
        .await;
        assert!(reply["command"].is_null());
    }
    let row = f.db.query_one("SELECT stage,delivered,result->>'detail',(SELECT count(*) FROM events WHERE target=$1 AND operation='maintenance_delivery_failed') FROM maintenance_jobs WHERE id=$1",&[&old_job]).await.unwrap();
    assert_eq!(row.get::<_, String>(0), "failed");
    assert!(!row.get::<_, bool>(1));
    assert_eq!(row.get::<_, String>(2), "recovery_snapshot_invalid");
    assert_eq!(row.get::<_, i64>(3), 1);
    ws.close(None).await.unwrap();
    f.finish().await;
}
