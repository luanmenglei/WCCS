use super::*;

// Wait for this request's rate reservation so revocations happen after admission.
async fn throttled_request(
    f: &Fixture,
    url: &str,
    credential: &str,
) -> tokio::task::JoinHandle<Response> {
    let previous = f.app.download_limits.lock().await.get("device-1").copied();
    let request = f.admin.client.get(url).bearer_auth(credential);
    let pending = tokio::spawn(async move { request.send().await.unwrap() });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let reservation = f.app.download_limits.lock().await.get("device-1").copied();
            if reservation.is_some() && reservation != previous {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("download did not reserve its rate interval");
    pending
}

async fn denied_download(response: Response, status: u16) {
    assert_eq!(response.status(), status);
    assert!(response.json::<Value>().await.unwrap()["error"].is_string());
}

async fn set_excluded(f: &Fixture, exclude: bool) {
    let version: i64 =
        f.db.query_one(
            "SELECT address_version FROM devices WHERE id='device-1'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    expect_ok(f.admin.post("seating/review", &json!({"request_id":token(),"device_id":"device-1","base_version":version,"exclude":exclude})).await).await;
}

#[tokio::test]
#[ignore = "requires WCCS_TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
async fn distribution_revocation_during_rate_wait_withholds_content() {
    let f = Fixture::new().await;
    let mut ws = socket_for(&f.admin, &f.credential, "device-1").await;
    poll(&mut ws, &observation()).await.unwrap();
    let bytes = vec![42u8; wccs_protocol::distribution::CHUNK_SIZE];
    let manifest = json!({"id":"paced","name":"paced.pdf","size":bytes.len(),"hashes":[wccs_protocol::bytes_digest(&bytes)]});
    f.db.execute(
        "INSERT INTO distribution_artifacts VALUES('paced',$1,true,0)",
        &[&manifest],
    )
    .await
    .unwrap();
    f.db.execute(
        "INSERT INTO distribution_chunks VALUES('paced',0,$1)",
        &[&bytes],
    )
    .await
    .unwrap();
    f.db.execute("INSERT INTO distribution_jobs(id,request_id,actor_id,actor_version,device_id,generation,room_ids,
        artifact_id,directory,adapter,publish_at,bytes_per_second,stage,updated_at)
        SELECT 'paced-job','paced-request',o.id,o.version,d.id,d.enrollment_generation,ARRAY['room'],
        'paced','synthetic','simulation',0,0,'downloading',0 FROM devices d,operators o
        WHERE d.id='device-1' AND o.username='test-admin'", &[]).await.unwrap();
    let url = format!("{}/api/device/distribution/paced-job/0", f.admin.url);
    denied_download(
        f.admin
            .client
            .get(&url)
            .bearer_auth(&f.credential)
            .send()
            .await
            .unwrap(),
        409,
    )
    .await;
    f.db.execute(
        "UPDATE distribution_jobs SET bytes_per_second=262144 WHERE id='paced-job'",
        &[],
    )
    .await
    .unwrap();
    let pending = throttled_request(&f, &url, &f.credential).await;
    let new_token = token();
    f.db.execute(
        "UPDATE devices SET credential_hash=$1 WHERE id='device-1'",
        &[&wccs_protocol::digest(&new_token)],
    )
    .await
    .unwrap();
    denied_download(pending.await.unwrap(), 401).await;
    let pending = throttled_request(&f, &url, &new_token).await;
    expect_ok(
        f.admin
            .post(
                "distribution/cancel",
                &json!({"request_id":token(),"job_id":"paced-job"}),
            )
            .await,
    )
    .await;
    denied_download(pending.await.unwrap(), 409).await;
    // Neither enabling the device nor including its seat again reissues an old grant.
    for (job, claimed) in [("before-disable", false), ("before-exclusion", true)] {
        f.db.execute("INSERT INTO distribution_jobs(id,request_id,actor_id,actor_version,device_id,generation,room_ids,
            artifact_id,directory,adapter,publish_at,bytes_per_second,stage,updated_at,publication_claimed)
            SELECT $1,$1,actor_id,actor_version,device_id,generation,room_ids,artifact_id,directory,adapter,
            publish_at,65536,'ready',0,$2 FROM distribution_jobs WHERE id='paced-job'", &[&job,&claimed]).await.unwrap();
        let url = format!("{}/api/device/distribution/{job}/0", f.admin.url);
        let pending = throttled_request(&f, &url, &new_token).await;
        if claimed {
            for exclude in [true, false] {
                set_excluded(&f, exclude).await;
            }
        } else {
            for action in ["disable", "enable"] {
                let version: i64 =
                    f.db.query_one(
                        "SELECT lifecycle_version FROM devices WHERE id='device-1'",
                        &[],
                    )
                    .await
                    .unwrap()
                    .get(0);
                expect_ok(f.admin.post("devices/action", &json!({"request_id":token(),"device_id":"device-1","base_version":version,"action":action})).await).await;
            }
        }
        denied_download(pending.await.unwrap(), 409).await;
        let row =
            f.db.query_one(
                "SELECT stage,detail FROM distribution_jobs WHERE id=$1",
                &[&job],
            )
            .await
            .unwrap();
        let outcome = (row.get::<_, &str>(0), row.get::<_, &str>(1));
        assert_eq!(
            outcome,
            if claimed {
                ("failed", "publication_unconfirmed")
            } else {
                ("cancelled", "authorization_changed")
            }
        );
    }
    drop(ws);
    f.finish().await;
}

#[tokio::test]
#[ignore = "requires WCCS_TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
async fn desktop_download_checks_frozen_manifest_and_stored_content() {
    let f = Fixture::new().await;
    let mut ws = socket_for(&f.admin, &f.credential, "device-1").await;
    poll(&mut ws, &observation()).await.unwrap();
    let mut input = json!({"request_id":token(),"contest_id":"contest","seat_ids":["seat-1"],"action":"enter","duration_seconds":900});
    input["preview_token"] =
        expect_ok(f.admin.post("waiting/preview", &input).await).await["preview_token"].clone();
    let command =
        expect_ok(f.admin.post("waiting/commit", &input).await).await["commands"][0].clone();
    let job = command["command_id"].as_str().unwrap();
    let bytes = vec![42u8; wccs_protocol::distribution::CHUNK_SIZE];
    let corrupt = vec![41u8; bytes.len()];
    let hash = wccs_protocol::bytes_digest(&bytes);
    let files = json!({"keep":[],"materials":[{"id":"note","name":"note.txt","size":bytes.len(),"chunks_digest":wccs_protocol::digest(&hash)}]});
    let mut manifest = json!({"id":"note","name":"note.txt","size":bytes.len(),"hashes":[hash]});
    f.db.execute("UPDATE waiting_commands SET stage='executing',command=jsonb_set(command,'{desktop_files}',$2) WHERE id=$1", &[&job,&files]).await.unwrap();
    f.db.execute(
        "INSERT INTO distribution_artifacts VALUES('note',$1,true,0)",
        &[&manifest],
    )
    .await
    .unwrap();
    f.db.execute(
        "INSERT INTO distribution_chunks VALUES('note',0,$1)",
        &[&bytes],
    )
    .await
    .unwrap();
    let url = format!("{}/api/device/desktop-files/{job}/note/0", f.admin.url);
    let get = || f.admin.client.get(&url).bearer_auth(&f.credential).send();
    let good = get().await.unwrap();
    assert_eq!(good.status(), 200);
    assert_eq!(good.bytes().await.unwrap().as_ref(), bytes);
    f.db.execute(
        "UPDATE distribution_chunks SET content=$1 WHERE artifact_id='note'",
        &[&corrupt],
    )
    .await
    .unwrap();
    assert_eq!(get().await.unwrap().status(), 409);
    manifest["hashes"] = json!([wccs_protocol::bytes_digest(&corrupt)]);
    f.db.execute(
        "UPDATE distribution_artifacts SET manifest=$1 WHERE id='note'",
        &[&manifest],
    )
    .await
    .unwrap();
    assert_eq!(get().await.unwrap().status(), 409);
    manifest["hashes"] = json!([hash]);
    f.db.execute(
        "UPDATE distribution_artifacts SET manifest=$1 WHERE id='note'",
        &[&manifest],
    )
    .await
    .unwrap();
    f.db.execute(
        "UPDATE distribution_chunks SET content=$1 WHERE artifact_id='note'",
        &[&bytes],
    )
    .await
    .unwrap();
    let pending = throttled_request(&f, &url, &f.credential).await;
    f.db.execute(
        "UPDATE control_devices SET session_key='new-session' WHERE device_id='device-1'",
        &[],
    )
    .await
    .unwrap();
    denied_download(pending.await.unwrap(), 403).await;
    assert_eq!(
        f.db.query_one("SELECT stage FROM waiting_commands WHERE id=$1", &[&job])
            .await
            .unwrap()
            .get::<_, String>(0),
        "cancelled"
    );
    // A new, explicitly approved desktop task also loses its grant when the
    // operator excludes the seat, even if no device poll observes the exclusion.
    poll(&mut ws, &observation()).await.unwrap();
    input["request_id"] = json!(token());
    input["preview_token"] =
        expect_ok(f.admin.post("waiting/preview", &input).await).await["preview_token"].clone();
    let next =
        expect_ok(f.admin.post("waiting/commit", &input).await).await["commands"][0]["command_id"]
            .as_str()
            .unwrap()
            .to_owned();
    f.db.execute("UPDATE waiting_commands SET stage='executing',command=jsonb_set(command,'{desktop_files}',$2) WHERE id=$1", &[&next,&files]).await.unwrap();
    let url = format!("{}/api/device/desktop-files/{next}/note/0", f.admin.url);
    assert_eq!(
        f.admin
            .client
            .get(&url)
            .bearer_auth(&f.credential)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    set_excluded(&f, true).await;
    set_excluded(&f, false).await;
    denied_download(
        f.admin
            .client
            .get(&url)
            .bearer_auth(&f.credential)
            .send()
            .await
            .unwrap(),
        403,
    )
    .await;
    drop(ws);
    f.finish().await;
}

#[tokio::test]
#[ignore = "requires WCCS_TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
async fn resumable_upload_distribution_scope_publication_and_restart() {
    let f = Fixture::new().await;
    let mut ws = socket_for(&f.admin, &f.credential, "device-1").await;
    poll(&mut ws, &observation()).await.unwrap();
    expect_ok(
        f.admin
            .post(
                "configuration",
                &json!({"request_id":token(),"base_version":0,"tools":[],"targets":["device-1"]}),
            )
            .await,
    )
    .await;
    expect_ok(f.admin.post("preparation",&json!({"request_id":token(),"base_version":0,"profile":{"schema_version":1,"tool_version":1,"work_directory":"C:\\Contest","desktop_directory":"C:\\Contest\\Desktop","script_directory":"C:\\Contest\\Scripts","links":[],"package":null}})).await).await;
    let bytes = vec![42u8; wccs_protocol::distribution::CHUNK_SIZE];
    let manifest = json!({"id":"resource","name":"资料.pdf","size":bytes.len()+1,"hashes":[wccs_protocol::bytes_digest(&bytes),wccs_protocol::bytes_digest(b"x")]});
    let mut reserved = manifest.clone();
    reserved["id"] = json!("NUL");
    assert_eq!(
        f.admin
            .post("distribution/artifacts", &reserved)
            .await
            .status(),
        400
    );
    assert_eq!(
        expect_ok(f.admin.post("distribution/artifacts", &manifest).await).await["uploaded"],
        json!([])
    );
    let send_chunk = |index: usize, body: Vec<u8>| {
        f.admin
            .client
            .post(format!(
                "{}/api/distribution/artifacts/resource/{index}",
                f.admin.url
            ))
            .header("Origin", &f.admin.url)
            .header("Cookie", &f.admin.cookie)
            .header("X-CSRF-Token", &f.admin.csrf)
            .header("Content-Type", "application/octet-stream")
            .body(body)
            .send()
    };
    assert_eq!(
        send_chunk(0, b"wrong".to_vec()).await.unwrap().status(),
        400
    );
    assert_eq!(send_chunk(0, bytes.clone()).await.unwrap().status(), 200);
    assert_eq!(send_chunk(0, bytes.clone()).await.unwrap().status(), 200);
    assert_eq!(
        expect_ok(f.admin.post("distribution/artifacts", &manifest).await).await["uploaded"],
        json!([0])
    );
    let corrupt = vec![41u8; bytes.len()];
    let damage = || async {
        f.db.execute("UPDATE distribution_chunks SET content=$1 WHERE artifact_id='resource' AND chunk_index=0", &[&corrupt]).await.unwrap();
    };
    damage().await;
    assert_eq!(
        expect_ok(send_chunk(1, b"x".to_vec()).await.unwrap()).await["ready"],
        false
    );
    assert_eq!(
        expect_ok(f.admin.post("distribution/artifacts", &manifest).await).await["uploaded"],
        json!([1])
    );
    let mut request = json!({"request_id":token(),"artifact_id":"resource","profile_version":1,"device_ids":["device-1"],"publish_at":wccs_protocol::now()+600,"bytes_per_second":16777216});
    assert_eq!(
        f.admin
            .post("distribution/preview", &request)
            .await
            .status(),
        400
    );
    assert_eq!(
        expect_ok(send_chunk(0, bytes.clone()).await.unwrap()).await["ready"],
        true
    );
    expect_ok(
        f.admin
            .device(
                "distribution/poll",
                &f.credential,
                &json!({"adapter":"simulation"}),
            )
            .await,
    )
    .await;
    let preview = expect_ok(f.admin.post("distribution/preview", &request).await).await;
    assert!(preview["targets"][0]["reason"].is_null());
    request["preview_token"] = preview["preview_token"].clone();
    let receipt = expect_ok(f.admin.post("distribution/commit", &request).await).await;
    assert_eq!(
        expect_ok(f.admin.post("distribution/commit", &request).await).await,
        receipt
    );
    f.db.batch_execute("INSERT INTO distribution_artifacts(id,manifest,ready,created_at)
        SELECT 'history-'||n,jsonb_build_object('id','history-'||n,'name','manual-'||n,'size',1,'hashes',jsonb_build_array('digest')),true,0 FROM generate_series(1,101) n").await.unwrap();
    let catalog = expect_ok(f.admin.get("distribution/catalog?search=manual-101").await).await;
    assert_eq!(catalog["items"][0]["id"], "history-101");
    assert_eq!(
        expect_ok(f.admin.get("distribution/catalog?page=2").await).await["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    f.db.batch_execute("INSERT INTO distribution_jobs(id,request_id,actor_id,actor_version,device_id,generation,room_ids,artifact_id,directory,adapter,publish_at,bytes_per_second,stage,updated_at)
        SELECT 'history-job-'||n,'batch-'||((n-1)/300),o.id,1,'device-'||(((n-1)%300)+1),1,ARRAY['room'],'resource','test','simulation',0,65536,'failed',n FROM generate_series(1,1200) n CROSS JOIN operators o WHERE o.role='admin'").await.unwrap();
    let batch = expect_ok(
        f.admin
            .get("distribution?jobs_only=true&request_id=batch-0")
            .await,
    )
    .await;
    assert_eq!(batch["jobs"].as_array().unwrap().len(), 300);
    assert!(
        batch["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|j| j["request_id"] == "batch-0" && j["total_chunks"] == 2)
    );
    let id = receipt["jobs"][0].as_str().unwrap();
    f.db.execute(
        "INSERT INTO distribution_artifacts(id,manifest,ready,created_at) VALUES('NUL',$1,true,0)",
        &[&reserved],
    )
    .await
    .unwrap();
    let mut old = request.clone();
    old["artifact_id"] = json!("NUL");
    assert_eq!(
        f.admin.post("distribution/preview", &old).await.status(),
        409
    );
    f.db.execute("INSERT INTO distribution_jobs(id,request_id,actor_id,actor_version,device_id,generation,room_ids,artifact_id,directory,adapter,publish_at,bytes_per_second,stage,updated_at)
        SELECT 'legacy-name','legacy-name',actor_id,actor_version,device_id,generation,room_ids,'NUL',directory,adapter,0,bytes_per_second,'ready',0 FROM distribution_jobs WHERE id=$1", &[&id]).await.unwrap();
    let jobs = expect_ok(
        f.admin
            .device(
                "distribution/poll",
                &f.credential,
                &json!({"adapter":"simulation"}),
            )
            .await,
    )
    .await;
    assert_eq!(jobs["jobs"].as_array().unwrap().len(), 1);
    assert_eq!(jobs["jobs"][0]["job_id"], id);
    assert_eq!(jobs["jobs"][0]["publish"], false);
    let rejected =
        f.db.query_one(
            "SELECT stage,detail,publication_claimed FROM distribution_jobs WHERE id='legacy-name'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rejected.get::<_, String>(0), "failed");
    assert_eq!(rejected.get::<_, String>(1), "manifest_invalid");
    assert!(!rejected.get::<_, bool>(2));
    damage().await;
    let download = || {
        f.admin
            .client
            .get(format!("{}/api/device/distribution/{id}/0", f.admin.url))
            .bearer_auth(&f.credential)
            .send()
    };
    assert_eq!(download().await.unwrap().status(), 409);
    assert_eq!(
        expect_ok(f.admin.post("distribution/artifacts", &manifest).await).await["uploaded"],
        json!([1])
    );
    assert!(
        !f.db
            .query_one(
                "SELECT ready FROM distribution_artifacts WHERE id='resource'",
                &[]
            )
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    assert_eq!(
        expect_ok(send_chunk(0, bytes.clone()).await.unwrap()).await["ready"],
        true
    );
    let download = download().await.unwrap();
    assert_eq!(download.status(), 200);
    assert_eq!(download.bytes().await.unwrap().as_ref(), bytes);
    let mut result =
        json!({"job_id":id,"stage":"published","verified_chunks":2,"detail":"file_published"});
    assert_eq!(
        f.admin
            .device("distribution/progress", &f.credential, &result)
            .await
            .status(),
        400
    );
    result["stage"] = json!("ready");
    result["detail"] = json!("awaiting_publication");
    expect_ok(
        f.admin
            .device("distribution/progress", &f.credential, &result)
            .await,
    )
    .await;
    let restarted = wccs_server::connect(f.app.config.clone()).await.unwrap();
    assert_eq!(
        f.db.query_one("SELECT stage FROM distribution_jobs WHERE id=$1", &[&id])
            .await
            .unwrap()
            .get::<_, String>(0),
        "ready"
    );
    drop(restarted);
    // A busy server still authenticates queue admission and bounds the wait.
    let slots = f.app.download_slots.acquire_many(16).await.unwrap();
    let chunk_url = format!("{}/api/device/distribution/{id}/0", f.admin.url);
    let download = |credential: &str| {
        f.admin
            .client
            .get(&chunk_url)
            .bearer_auth(credential)
            .send()
    };
    assert_eq!(download(&token()).await.unwrap().status(), 401);
    assert_eq!(download(&f.credential).await.unwrap().status(), 429);
    let pending = download(&f.credential);
    tokio::pin!(pending);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut pending)
            .await
            .is_err()
    );
    let cancel = json!({"request_id":token(),"job_id":id});
    let cancelled = expect_ok(f.admin.post("distribution/cancel", &cancel).await).await;
    assert_eq!(
        expect_ok(f.admin.post("distribution/cancel", &cancel).await).await,
        cancelled
    );
    drop(slots);
    assert_eq!(pending.await.unwrap().status(), 409);
    assert_eq!(
        f.admin
            .client
            .get(format!("{}/api/device/distribution/{id}/0", f.admin.url))
            .bearer_auth(&f.credential)
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        expect_ok(
            f.admin
                .device("distribution/progress", &f.credential, &result)
                .await
        )
        .await["cancelled"],
        true
    );
    request["request_id"] = json!(token());
    request["publish_at"] = json!(0);
    let preview = expect_ok(f.admin.post("distribution/preview", &request).await).await;
    request["preview_token"] = preview["preview_token"].clone();
    let retry = expect_ok(f.admin.post("distribution/commit", &request).await).await;
    let publishing_id = retry["jobs"][0].as_str().unwrap();
    result["job_id"] = json!(publishing_id);
    expect_ok(
        f.admin
            .device("distribution/progress", &f.credential, &result)
            .await,
    )
    .await;
    let jobs = expect_ok(
        f.admin
            .device(
                "distribution/poll",
                &f.credential,
                &json!({"adapter":"simulation"}),
            )
            .await,
    )
    .await;
    assert_eq!(jobs["jobs"][0]["publish"], true);
    assert_eq!(
        f.admin
            .post(
                "distribution/cancel",
                &json!({"request_id":token(),"job_id":publishing_id})
            )
            .await
            .status(),
        409
    );
    result["stage"] = json!("published");
    result["detail"] = json!("file_published");
    expect_ok(
        f.admin
            .device("distribution/progress", &f.credential, &result)
            .await,
    )
    .await;
    request["request_id"] = json!(token());
    let preview = expect_ok(f.admin.post("distribution/preview", &request).await).await;
    request["preview_token"] = preview["preview_token"].clone();
    let retry = expect_ok(f.admin.post("distribution/commit", &request).await).await;
    let retry_id = retry["jobs"][0].as_str().unwrap();
    f.db.execute(
        "UPDATE devices SET enrollment_generation=enrollment_generation+1 WHERE id='device-1'",
        &[],
    )
    .await
    .unwrap();
    assert_eq!(
        expect_ok(
            f.admin
                .device(
                    "distribution/poll",
                    &f.credential,
                    &json!({"adapter":"simulation"})
                )
                .await
        )
        .await["jobs"],
        json!([])
    );
    assert_eq!(
        f.db.query_one(
            "SELECT stage FROM distribution_jobs WHERE id=$1",
            &[&retry_id]
        )
        .await
        .unwrap()
        .get::<_, String>(0),
        "cancelled"
    );
    f.db.execute(
        "UPDATE operators SET role='viewer' WHERE username='test-admin'",
        &[],
    )
    .await
    .unwrap();
    assert_eq!(
        f.admin
            .post("distribution/artifacts", &manifest)
            .await
            .status(),
        403
    );
    assert_eq!(
        f.admin.post("distribution/commit", &request).await.status(),
        403
    );
    ws.close(None).await.unwrap();
    f.finish().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn material_manifest_and_chunk_admission_follow_the_browser_session() {
    use axum::{
        body::{Body, Bytes},
        http::Request,
    };
    use hyper::service::Service;
    use hyper_util::service::TowerToHyperService;

    let f = Fixture::new().await;
    let service = TowerToHyperService::new(router(f.app.clone()));
    let manifest = json!({"id":"guarded","name":"notes.txt","size":1,"hashes":[wccs_protocol::bytes_digest(b"x")]});
    expect_ok(f.admin.post("distribution/artifacts", &manifest).await).await;
    let mut account = json!({"id":"writer","username":"writer","display_name":"Writer","role":"admin",
        "enabled":true,"all_rooms":true,"room_ids":[],"request_id":token(),"base_version":0,"password":"synthetic-writer-password"});
    expect_ok(f.admin.post("operators", &account).await).await;
    let first = f
        .admin
        .identity("writer", "synthetic-writer-password")
        .await;
    let second = f
        .admin
        .identity("writer", "synthetic-writer-password")
        .await;
    let create = "/api/distribution/artifacts";
    let chunk = "/api/distribution/artifacts/guarded/0";
    let request = |actor: &Harness, path: &str| {
        Request::post(path)
            .header("origin", &actor.url)
            .header("cookie", &actor.cookie)
            .header("x-csrf-token", &actor.csrf)
            .header(
                "content-type",
                if path == create {
                    "application/json"
                } else {
                    "application/octet-stream"
                },
            )
    };
    let unread = || {
        Body::from_stream(futures_util::stream::poll_fn(
            |_| -> std::task::Poll<Option<std::io::Result<Bytes>>> {
                panic!("a rejected upload polled its body")
            },
        ))
    };
    for path in [create, chunk] {
        let invalid = Request::post(path).body(unread()).unwrap();
        assert_eq!(service.call(invalid).await.unwrap().status(), 401);
        let invalid = Request::post(path)
            .header("cookie", &first.cookie)
            .header("origin", &first.url)
            .body(unread())
            .unwrap();
        assert_eq!(service.call(invalid).await.unwrap().status(), 403);
    }
    assert_eq!(
        service
            .call(
                request(&first, chunk)
                    .header("content-length", 3)
                    .body(unread())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        service
            .call(request(&first, chunk).body(Body::from("xx")).unwrap())
            .await
            .unwrap()
            .status(),
        413
    );

    let stalled = |actor: &Harness, path: &str| {
        let (started, reading) = tokio::sync::oneshot::channel();
        let body = Body::from_stream(futures_util::stream::once(async move {
            started.send(()).unwrap();
            std::future::pending::<std::io::Result<Bytes>>().await
        }));
        (
            tokio::spawn(service.call(request(actor, path).body(body).unwrap())),
            reading,
        )
    };
    let (creating, started) = stalled(&first, create);
    tokio::time::timeout(Duration::from_secs(3), started)
        .await
        .unwrap()
        .unwrap();
    let (writing, started) = stalled(&second, chunk);
    tokio::time::timeout(Duration::from_secs(3), started)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        service
            .call(request(&first, chunk).body(unread()).unwrap())
            .await
            .unwrap()
            .status(),
        429
    );
    // A different administrator can still use the same database and resume this artifact.
    assert_eq!(
        expect_ok(f.admin.post("distribution/artifacts", &manifest).await).await["uploaded"],
        json!([])
    );
    assert_eq!(first.post("logout", &json!({})).await.status(), 200);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), creating)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .status(),
        401
    );
    assert!(!writing.is_finished());
    assert_eq!(
        second
            .post("distribution/artifacts", &manifest)
            .await
            .status(),
        200
    );
    account["base_version"] = json!(1);
    account["request_id"] = json!(token());
    account["role"] = json!("viewer");
    account.as_object_mut().unwrap().remove("password");
    expect_ok(f.admin.post("operators", &account).await).await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), writing)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .status(),
        401
    );
    let viewer = f
        .admin
        .identity("writer", "synthetic-writer-password")
        .await;
    for path in [create, chunk] {
        assert_eq!(
            service
                .call(request(&viewer, path).body(unread()).unwrap())
                .await
                .unwrap()
                .status(),
            403
        );
    }
    // Replacing a manifest while its old body is arriving must invalidate that write.
    let (started, reading) = tokio::sync::oneshot::channel();
    let (finish, waiting) = tokio::sync::oneshot::channel();
    let body = Body::from_stream(futures_util::stream::once(async move {
        started.send(()).unwrap();
        waiting.await.unwrap();
        Ok::<_, std::io::Error>(Bytes::from_static(b"x"))
    }));
    let pending = tokio::spawn(service.call(request(&f.admin, chunk).body(body).unwrap()));
    tokio::time::timeout(Duration::from_secs(3), reading)
        .await
        .unwrap()
        .unwrap();
    let mut changed = manifest.clone();
    changed["name"] = json!("replacement.txt");
    f.db.execute(
        "UPDATE distribution_artifacts SET manifest=$1 WHERE id='guarded'",
        &[&changed],
    )
    .await
    .unwrap();
    finish.send(()).unwrap();
    assert_eq!(pending.await.unwrap().unwrap().status(), 409);
    f.db.execute(
        "UPDATE distribution_artifacts SET manifest=$1 WHERE id='guarded'",
        &[&manifest],
    )
    .await
    .unwrap();
    let row =
        f.db.query_one(
            "SELECT ready,(SELECT count(*) FROM distribution_chunks WHERE artifact_id='guarded')
        FROM distribution_artifacts WHERE id='guarded'",
            &[],
        )
        .await
        .unwrap();
    assert!(!row.get::<_, bool>(0));
    assert_eq!(row.get::<_, i64>(1), 0);
    let ok = service
        .call(request(&f.admin, chunk).body(Body::from("x")).unwrap())
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(
        expect_ok(f.admin.post("distribution/artifacts", &manifest).await).await["uploaded"],
        json!([0])
    );
    drop(service);
    f.shutdown().await;
}
