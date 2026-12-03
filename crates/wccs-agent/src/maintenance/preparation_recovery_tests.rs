use super::*;
use crate::host::Result as TestResult;
use crate::maintenance::sample_command;
use serde_json::Value;

fn setup(root: &Path) -> (Identity, Record) {
    let identity: Identity = serde_json::from_value(json!({"server":"https://example.test","device_id":"device","enrollment_token":"synthetic"})).unwrap();
    let mut command = sample_command();
    command.template = Template::PrepareDesktop { profile_version: 1 };
    command.preparation = Some(serde_json::from_value(json!({"version":1,"tools":[],"profile":{
        "schema_version":1,"tool_version":1,"work_directory":root,"desktop_directory":root.join("desktop"),
        "script_directory":root.join("scripts"),"links":[],"package":null
    }})).unwrap());
    let record = Record {
        server: identity.server.clone(),
        device_binding: connection::binding(&identity),
        result: result(&command, "executing", "preparation_started"),
        command,
        acknowledged: false,
        preparation_digest: None,
        inspection_root: None,
    };
    (identity, record)
}
fn outputs(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    [".wccs-owner.json", "恢复后关机.lnk", "恢复后重启.lnk"]
        .map(|name| (root.join("desktop/WCCS").join(name), b"new".to_vec()))
        .into()
}

#[test]
fn recovery_binds_previous_bytes_job_device_and_parent_before_rollback() -> TestResult<()> {
    let root = std::env::temp_dir().join(format!("wccs-bound-{}", wccs_protocol::token()));
    let identity_path = root.join("device.json");
    let (identity, mut record) = setup(&root);
    let transactions = identity_path.with_extension("preparation");
    let journal = transactions.join("job.json");
    let pending = identity_path.with_extension("maintenance").join("job.json");
    fs::create_dir_all(&transactions)?;
    fs::create_dir_all(pending.parent().unwrap())?;
    let output = outputs(&root);
    let parent = output[0].0.parent().unwrap().to_owned();
    fs::create_dir_all(&parent)?;
    for (p, _) in &output {
        fs::write(p, b"old")?;
    }

    // Capture the same immutable snapshot as the service, then simulate a crash before the phase commit.
    let mut transaction = files::apply(
        &journal,
        "job",
        "desktop_updated",
        output.clone(),
        |snapshot| {
            record.preparation_digest = Some(files::snapshot_digest(
                snapshot,
                &record.result.command_digest,
            )?);
            save(&pending, &record).unwrap();
            Ok(())
        },
        || true,
        |_| Ok(()),
    )?;
    transaction.phase = "applying".into();
    let original = serde_json::to_value(&transaction)?;
    let write = |value: &Value| fs::write(&journal, serde_json::to_vec(value).unwrap());
    let recover = || {
        files::recover_pending(&transactions, |t| {
            verify_saved_transaction(&identity_path, &identity, t)
        })
    };
    let unchanged = || {
        for (p, _) in &output {
            assert_eq!(fs::read(p).unwrap(), b"new");
        }
    };
    for (field, value) in [
        ("previous", json!([42])),
        ("path", json!(root.join("neighbor"))),
    ] {
        let mut changed = original.clone();
        changed["files"][0][field] = value;
        write(&changed)?;
        assert!(recover().is_err());
        unchanged();
    }
    write(&original)?;
    let other = transactions.join("other.json");
    fs::rename(&journal, &other)?;
    assert!(recover().is_err());
    fs::rename(other, &journal)?;
    record.device_binding = "other-device".into();
    save(&pending, &record).unwrap();
    assert!(recover().is_err());
    unchanged();
    record.device_binding = connection::binding(&identity);
    record.result = result(&record.command, "failed", "rollback_failed");
    archive_ack(&pending, &mut record).unwrap();
    assert!(record.command.preparation.is_none());
    let moved = root.join("original-directory");
    fs::rename(&parent, &moved)?;
    fs::create_dir(&parent)?;
    for (p, data) in &output {
        fs::write(p, data)?;
    }
    assert!(recover().is_err());
    unchanged();
    fs::rename(&parent, root.join("replacement-directory"))?;
    fs::rename(moved, &parent)?;
    fs::write(&output[0].0, b"external")?;
    assert!(recover().is_err());
    assert_eq!(fs::read(&output[2].0)?, b"new");
    fs::write(&output[0].0, b"new")?;
    recover()?;
    recover()?;
    for (p, _) in &output {
        assert_eq!(fs::read(p)?, b"old");
    }
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn legacy_recovery_requires_the_original_complete_output_list() -> TestResult<()> {
    let root = std::env::temp_dir().join(format!("wccs-legacy-{}", wccs_protocol::token()));
    let (identity, mut record) = setup(&root);
    let output = outputs(&root);
    fs::create_dir_all(output[0].0.parent().unwrap())?;
    let updates = output
        .into_iter()
        .map(|(path, content)| files::Update {
            file_id: None,
            parent_id: None,
            path,
            content,
            previous: None,
        })
        .collect();
    let mut transaction = files::Journal {
        schema: 1,
        job_id: "job".into(),
        completion: "desktop_updated".into(),
        phase: "applying".into(),
        files: updates,
    };
    verify_transaction(&record, &identity, &transaction)?;
    let original = transaction.files[0].path.clone();
    transaction.files[0].path = root.join("neighbor");
    assert!(verify_transaction(&record, &identity, &transaction).is_err());
    transaction.files[0].path = original;
    record.command.template = Template::DeployScripts { profile_version: 1 };
    let snapshot = record.command.preparation.as_mut().unwrap();
    snapshot.profile.package = Some(serde_json::from_value(
        json!({"schema_version":1,"id":"example","version":"v1","configuration_version":"c1","runtime_tool_id":"pwsh","runtime_file_version":"1","source":"fixture","license":"MIT","files":[{"path":"tools/program.ps1","content":"test","sha256":wccs_protocol::digest("test")}]}),
    )?);
    record.result = result(&record.command, "failed", "rollback_failed");
    let scripts = root.join("scripts");
    transaction.completion = "scripts_activated".into();
    transaction.files = [
        ".wccs-owner.json",
        "packages/example/v1/tools/program.ps1",
        "packages/example/v1/manifest.json",
        "active.json",
    ]
    .map(|path| files::Update {
        path: scripts.join(path),
        file_id: None,
        parent_id: None,
        content: vec![1],
        previous: None,
    })
    .into();
    for u in &transaction.files {
        fs::create_dir_all(u.path.parent().unwrap())?;
    }
    verify_transaction(&record, &identity, &transaction)?;
    record.command.preparation = None;
    assert!(verify_transaction(&record, &identity, &transaction).is_err());
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn schema_two_snapshots_keep_the_original_digest_encoding() -> TestResult<()> {
    let journal: files::Journal = serde_json::from_value(
        json!({"schema":2,"job_id":"job","phase":"applying","completion":"desktop_updated",
        "files":[{"parent_id":"b".repeat(64),"path":r"C:\synthetic\a.lnk","content":[1,2],"previous":[3]}]}),
    )?;
    assert!(journal.files[0].file_id.is_none());
    assert_eq!(
        files::snapshot_digest(&journal, &"a".repeat(64))?,
        "c325f2dc806c114554f56bc3e7382e963f484d7bd01ece22e9ac3efb156986df"
    );
    Ok(())
}
