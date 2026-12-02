use super::*;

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
    let mut request = json!({"request_id":token(),"artifact_id":"resource","profile_version":1,"device_ids":["device-1"],"publish_at":wccs_protocol::now()+600,"bytes_per_second":16777216});
    assert_eq!(
        f.admin
            .post("distribution/preview", &request)
            .await
            .status(),
        400
    );
    assert_eq!(send_chunk(1, b"x".to_vec()).await.unwrap().status(), 200);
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
    assert_eq!(jobs["jobs"][0]["publish"], false);
    let download = f
        .admin
        .client
        .get(format!("{}/api/device/distribution/{id}/0", f.admin.url))
        .bearer_auth(&f.credential)
        .send()
        .await
        .unwrap();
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
