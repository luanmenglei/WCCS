use super::*;

#[tokio::test]
#[ignore = "requires WCCS_TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
async fn contest_schedule_cancel_replay_and_restart() {
    let f = Fixture::new().await;
    let mut ws = socket_for(&f.admin, &f.credential, "device-1").await;
    poll(&mut ws, &observation()).await.unwrap();
    let input = json!({"request_id":token(),"contest_id":"contest","remote_contest_id":"demo","seat_ids":["seat-1"],"action":"pause","execute_at":0,"duration_seconds":900});
    assert_eq!(
        f.admin
            .post("contest-control/preview", &input)
            .await
            .status(),
        409
    );
    expect_ok(f.admin.post("domjudge/bind",&json!({"request_id":token(),"contest_id":"contest","remote_contest_id":"demo","previous":null})).await).await;
    f.db.execute(
        "INSERT INTO pause_seats VALUES('demo','seat-1'),('demo','seat-2')",
        &[],
    )
    .await
    .unwrap();
    let mut resume = input.clone();
    resume["action"] = json!("resume");
    let rejected = f.admin.post("contest-control/preview", &resume).await;
    assert_eq!(rejected.status(), 409);
    assert!(rejected.text().await.unwrap().contains("暂停座位未选中"));
    resume["seat_ids"] = json!(["seat-1", "seat-2"]);
    assert!(
        f.admin
            .post("contest-control/preview", &resume)
            .await
            .text()
            .await
            .unwrap()
            .contains("尚未配置 DOMjudge")
    );
    let review =
        json!({"request_id":token(),"device_id":"device-2","base_version":0,"exclude":false});
    assert_eq!(
        expect_ok(f.admin.post("seating/review", &review).await).await["version"],
        0
    );
    let actor: String =
        f.db.query_one("SELECT id FROM operators WHERE role='admin'", &[])
            .await
            .unwrap()
            .get(0);
    let insert = "INSERT INTO contest_control_jobs(id,actor_id,actor_version,stage,execute_at,payload,plan,created_at,updated_at) VALUES($1,$2,1,'scheduled',9999999999,$3,'{}',0,0)";
    f.db.execute(insert, &[&"cancel-probe", &actor, &input])
        .await
        .unwrap();
    let cancel = json!({"request_id":token(),"job_id":"cancel-probe"});
    let result = expect_ok(f.admin.post("contest-control/cancel", &cancel).await).await;
    assert_eq!(result["stage"], "cancelled");
    assert_eq!(
        expect_ok(f.admin.post("contest-control/cancel", &cancel).await).await,
        result
    );
    assert_eq!(
        f.admin
            .post(
                "contest-control/cancel",
                &json!({"request_id":token(),"job_id":"cancel-probe"})
            )
            .await
            .status(),
        409
    );
    // Live progress is read from the already-durable per-seat commands.
    f.db.execute("INSERT INTO contest_control_jobs(id,actor_id,actor_version,stage,execute_at,payload,plan,results,created_at,updated_at)
        VALUES('progress-probe',$1,1,'running',0,$2,'{}','{\"desktop\":{}}',1,1)", &[&actor,&input]).await.unwrap();
    f.db.execute("INSERT INTO waiting_commands(id,request_id,device_id,actor_id,actor_version,room_ids,contest_id,generation,instance_id,session_key,expires_at,command,stage,updated_at)
        SELECT 'probe-'||n,'cc-progress-probe','device-'||n,$1,1,ARRAY['room'],'contest',1,'host-one','session-one',9999999999,
        jsonb_build_object('identity',jsonb_build_object('seat_label','Desk '||n)),CASE WHEN n=3 THEN 'executing' ELSE 'succeeded' END,123 FROM generate_series(1,3)n",&[&actor]).await.unwrap();
    let page = expect_ok(f.admin.get("contest-control?contest_id=contest").await).await;
    let running = page["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["id"] == "progress-probe")
        .unwrap();
    let reports = running["results"]["reports"].as_array().unwrap();
    assert_eq!(
        reports.iter().filter(|r| r["stage"] == "succeeded").count(),
        2
    );
    assert!(reports.iter().any(|r| r["seat_label"] == "Desk 3"
        && r["stage"] == "executing"
        && r["updated_at"] == 123));
    f.db.execute("UPDATE contest_control_jobs SET stage='failed',results=jsonb_build_object('armed',true) WHERE id='progress-probe'",&[]).await.unwrap();
    let response = f
        .admin
        .post(
            "contest-control/cancel",
            &json!({"request_id":token(),"job_id":"progress-probe"}),
        )
        .await;
    assert_eq!(response.status(), 409);
    assert!(response.text().await.unwrap().contains("明确取消并恢复"));
    f.db.execute(insert, &[&"restart-probe", &actor, &input])
        .await
        .unwrap();
    let restarted = wccs_server::connect(f.app.config.clone()).await.unwrap();
    assert_eq!(
        f.db.query_one(
            "SELECT stage FROM contest_control_jobs WHERE id='restart-probe'",
            &[]
        )
        .await
        .unwrap()
        .get::<_, String>(0),
        "interrupted"
    );
    assert_eq!(
        f.db.query_one(
            "SELECT stage FROM contest_control_jobs WHERE id='cancel-probe'",
            &[]
        )
        .await
        .unwrap()
        .get::<_, String>(0),
        "cancelled"
    );
    drop(restarted);
    drop(ws);
    f.finish().await;
}
