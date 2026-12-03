use super::*;

async fn new_job(f: &Fixture, id: &str, publish_at: i64) {
    let hashes = json!([
        wccs_protocol::digest("first"),
        wccs_protocol::digest("second")
    ]);
    f.db.execute("INSERT INTO distribution_artifacts VALUES($1,jsonb_build_object('id',$1::text,'name','notice.txt','size',262145,'hashes',$2::jsonb),true,0)", &[&id,&hashes]).await.unwrap();
    f.db.execute("INSERT INTO distribution_jobs(id,request_id,actor_id,actor_version,device_id,generation,room_ids,
            artifact_id,directory,adapter,publish_at,bytes_per_second,stage,updated_at)
        SELECT $1,$1,o.id,o.version,d.id,d.enrollment_generation,ARRAY['room'],$1,'synthetic','simulation',$2,65536,'queued',0
        FROM devices d,operators o WHERE d.id='device-1' AND o.username='test-admin'", &[&id,&publish_at]).await.unwrap();
}

async fn report(f: &Fixture, id: &str, stage: &str, count: usize, detail: &str) -> Response {
    f.admin
        .device(
            "distribution/progress",
            &f.credential,
            &json!({"job_id":id,"stage":stage,"verified_chunks":count,"detail":detail}),
        )
        .await
}

async fn poll_jobs(f: &Fixture) -> Value {
    expect_ok(
        f.admin
            .device(
                "distribution/poll",
                &f.credential,
                &json!({"adapter":"simulation"}),
            )
            .await,
    )
    .await
}

#[tokio::test]
#[ignore = "requires WCCS_TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
async fn distribution_poll_rotates_without_progress_and_keeps_future_publications_parked() {
    let f = Fixture::new().await;
    let mut ws = socket_for(&f.admin, &f.credential, "device-1").await;
    poll(&mut ws, &observation()).await.unwrap();
    for id in ["a", "b", "c", "d", "e", "f"] {
        new_job(&f, id, 0).await;
    }
    new_job(&f, "parked", wccs_protocol::now() + 3600).await;
    expect_ok(report(&f, "parked", "ready", 2, "awaiting_publication").await).await;
    for first in ["a", "b", "c", "d", "e", "f", "a"] {
        let response = poll_jobs(&f).await;
        let jobs = response["jobs"].as_array().unwrap();
        assert_eq!(jobs.len(), 4);
        assert_eq!(jobs[0]["job_id"], first);
        assert!(
            jobs.iter()
                .all(|j| j["job_id"] != "parked" && j["publish"] == false)
        );
    }
    let untouched =
        f.db.query_one(
            "SELECT count(*) FROM distribution_jobs WHERE stage='queued' AND updated_at=0",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(untouched.get::<_, i64>(0), 6);
    drop(ws);
    f.finish().await;
}

#[tokio::test]
#[ignore = "requires WCCS_TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
async fn distribution_receipts_preserve_progress_and_reconcile_only_claimed_results() {
    let f = Fixture::new().await;
    let mut ws = socket_for(&f.admin, &f.credential, "device-1").await;
    poll(&mut ws, &observation()).await.unwrap();

    new_job(&f, "flow", 0).await;
    for (stage, detail) in [
        ("ready", "file_published"),
        ("failed", "chunks_verified"),
        ("published", "transfer_failed"),
    ] {
        assert_eq!(report(&f, "flow", stage, 2, detail).await.status(), 400);
    }
    assert_eq!(
        report(&f, "flow", "ready", 1, "awaiting_publication")
            .await
            .status(),
        400
    );
    assert_eq!(
        expect_ok(report(&f, "flow", "downloading", 1, "chunks_verified").await).await["disposition"],
        "recorded"
    );
    assert_eq!(
        expect_ok(report(&f, "flow", "downloading", 0, "chunks_verified").await).await["disposition"],
        "superseded"
    );
    expect_ok(report(&f, "flow", "ready", 2, "awaiting_publication").await).await;
    f.db.execute(
        "UPDATE distribution_jobs SET updated_at=123 WHERE id='flow'",
        &[],
    )
    .await
    .unwrap();
    assert_eq!(
        expect_ok(report(&f, "flow", "ready", 2, "awaiting_publication").await).await["disposition"],
        "duplicate"
    );
    assert_eq!(
        expect_ok(report(&f, "flow", "downloading", 1, "chunks_verified").await).await["disposition"],
        "superseded"
    );
    assert_eq!(
        f.db.query_one(
            "SELECT updated_at FROM distribution_jobs WHERE id='flow'",
            &[]
        )
        .await
        .unwrap()
        .get::<_, i64>(0),
        123
    );
    assert_eq!(poll_jobs(&f).await["jobs"][0]["publish"], true);
    let (a, b) = tokio::join!(
        report(&f, "flow", "published", 2, "file_published"),
        report(&f, "flow", "failed", 0, "file_conflict")
    );
    let successful = a.status().is_success();
    assert_eq!(
        (a.status().as_u16(), b.status().as_u16()),
        if successful { (200, 409) } else { (409, 200) }
    );
    let replay = if successful {
        report(&f, "flow", "published", 2, "file_published").await
    } else {
        report(&f, "flow", "failed", 0, "file_conflict").await
    };
    assert_eq!(expect_ok(replay).await["disposition"], "duplicate");
    assert_eq!(
        f.db.query_one(
            "SELECT count(*) FROM events WHERE source='distribution' AND request_id='flow'",
            &[]
        )
        .await
        .unwrap()
        .get::<_, i64>(0),
        1
    );

    for (id, stage, count, detail) in [
        ("late-ok", "published", 2, "file_published"),
        ("late-failure", "failed", 0, "file_conflict"),
    ] {
        new_job(&f, id, 0).await;
        expect_ok(report(&f, id, "ready", 2, "awaiting_publication").await).await;
        assert_eq!(poll_jobs(&f).await["jobs"][0]["publish"], true);
        f.db.execute("UPDATE devices SET excluded=true WHERE id='device-1'", &[])
            .await
            .unwrap();
        let (a, b) = tokio::join!(
            report(&f, id, stage, count, detail),
            report(&f, id, stage, count, detail)
        );
        let mut receipts = [
            expect_ok(a).await["disposition"]
                .as_str()
                .unwrap()
                .to_owned(),
            expect_ok(b).await["disposition"]
                .as_str()
                .unwrap()
                .to_owned(),
        ];
        receipts.sort();
        assert_eq!(receipts, ["duplicate", "publication_confirmed"]);
        let events=f.db.query("SELECT outcome,detail FROM events WHERE source='distribution' AND request_id=$1 ORDER BY id",&[&id]).await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0].get::<_, Value>(1)["detail"],
            "publication_unconfirmed"
        );
        assert_eq!(events[1].get::<_, &str>(0), stage);
        assert_eq!(events[1].get::<_, Value>(1)["detail"], detail);
        assert_eq!(
            expect_ok(report(&f, id, "ready", 2, "awaiting_publication").await).await["disposition"],
            "superseded"
        );
        f.db.execute("UPDATE devices SET excluded=false WHERE id='device-1'", &[])
            .await
            .unwrap();
    }
    new_job(&f, "cancelled", 0).await;
    expect_ok(
        f.admin
            .post(
                "distribution/cancel",
                &json!({"job_id":"cancelled","request_id":token()}),
            )
            .await,
    )
    .await;
    assert_eq!(
        report(&f, "cancelled", "published", 2, "file_published")
            .await
            .status(),
        409
    );
    assert_eq!(
        expect_ok(report(&f, "cancelled", "ready", 2, "awaiting_publication").await).await["disposition"],
        "cancelled"
    );
    new_job(&f, "unclaimed", 0).await;
    f.db.execute("UPDATE distribution_jobs SET stage='failed',detail='publication_unconfirmed' WHERE id='unclaimed'",&[]).await.unwrap();
    assert_eq!(
        report(&f, "unclaimed", "published", 2, "file_published")
            .await
            .status(),
        409
    );

    new_job(&f, "old-generation", 0).await;
    expect_ok(report(&f, "old-generation", "ready", 2, "awaiting_publication").await).await;
    assert_eq!(poll_jobs(&f).await["jobs"][0]["publish"], true);
    f.db.execute(
        "UPDATE devices SET enrollment_generation=enrollment_generation+1 WHERE id='device-1'",
        &[],
    )
    .await
    .unwrap();
    assert_eq!(
        report(&f, "old-generation", "published", 2, "file_published")
            .await
            .status(),
        410
    );
    assert_eq!(
        f.db.query_one(
            "SELECT detail FROM distribution_jobs WHERE id='old-generation'",
            &[]
        )
        .await
        .unwrap()
        .get::<_, &str>(0),
        "publication_unconfirmed"
    );

    let future = wccs_protocol::now() + 3600;
    for id in ["park1", "park2", "park3", "park4"] {
        new_job(&f, id, future).await;
        expect_ok(report(&f, id, "ready", 2, "awaiting_publication").await).await;
    }
    new_job(&f, "invalid-ready", 0).await;
    f.db.execute("UPDATE distribution_jobs SET stage='ready',verified_chunks=2,detail='file_published',updated_at=0 WHERE id='invalid-ready'",&[]).await.unwrap();
    new_job(&f, "new-download", future).await;
    f.db.execute(
        "UPDATE distribution_jobs SET updated_at=$1 WHERE id='new-download'",
        &[&(future + 1)],
    )
    .await
    .unwrap();
    let commands = poll_jobs(&f).await;
    assert!(
        commands["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|j| j["job_id"] == "new-download")
    );
    let row =
        f.db.query_one(
            "SELECT detail,publication_claimed FROM distribution_jobs WHERE id='invalid-ready'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, &str>(0), "progress_invalid");
    assert!(!row.get::<_, bool>(1));
    drop(ws);
    f.finish().await;
}
