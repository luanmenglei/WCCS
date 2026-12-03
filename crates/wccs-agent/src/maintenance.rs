//! 维护线程优先处理本轮派发，再轮转补交旧回执。控制连接的续租由独立线程负责。
mod channel;
mod identification;
mod journal;
mod outcome;

use crate::{AgentResult as Result, connection};
use channel::Channel;
pub use identification::identify_local;
use journal::Record;
pub use journal::{diagnostic_summary, quarantined_count};
use serde_json::json;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use wccs_protocol::{
    digest,
    maintenance::{Command, Result as TaskResult, Template},
};

fn command_digest(command: &Command) -> String {
    digest(&json!(command).to_string())
}

fn result(command: &Command, stage: &str, detail: &str) -> TaskResult {
    TaskResult {
        recovery: None,
        steps: Vec::new(),
        schema_version: 1,
        job_id: command.job_id.clone(),
        command_digest: command_digest(command),
        stage: stage.into(),
        detail: detail.into(),
    }
}
pub fn simulate_recovery_once(path: &Path, instance: &str) -> Result<()> {
    if !wccs_protocol::valid_id(instance) {
        return Err("simulation_instance_invalid".into());
    }
    let client = crate::discovery::client(path, 8, 8)?;
    let _owner = journal::open_worker(path, true)?;
    let channel = Channel::open(&client, path, instance, true, true)?;
    cycle(
        &channel,
        Path::new("unused-simulation-session.exe"),
        &AtomicBool::new(false),
        &mut journal::ReplayCursor::default(),
    )
}

pub fn worker(
    path: &Path,
    executable: &Path,
    instance: &str,
    test_mode: bool,
    stop: Arc<AtomicBool>,
) {
    let _owner = loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match journal::open_worker(path, test_mode) {
            Ok(owner) => break owner,
            Err(_) => {
                eprintln!("maintenance_recovery_unavailable");
                wait_for_poll(&stop);
            }
        }
    };
    let Ok(client) = crate::discovery::client(path, 3, 2) else {
        return;
    };
    let mut cursor = journal::ReplayCursor::default();
    while !stop.load(Ordering::Relaxed) {
        if Channel::open(&client, path, instance, test_mode, false)
            .and_then(|channel| cycle(&channel, executable, &stop, &mut cursor))
            .is_err()
        {
            eprintln!("maintenance_sync_failed");
        }
        wait_for_poll(&stop);
    }
}

fn wait_for_poll(stop: &AtomicBool) {
    for _ in 0..10 {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn cycle(
    channel: &Channel<'_>,
    executable: &Path,
    stop: &AtomicBool,
    cursor: &mut journal::ReplayCursor,
) -> Result<()> {
    let binding = connection::binding(&channel.identity);
    let mut attempted = None;
    let polled = poll_and_execute(channel, executable, stop, &binding, &mut attempted);
    if !stop.load(Ordering::Relaxed)
        && cursor
            .resend_next(
                channel.path,
                attempted.as_deref(),
                &channel.server,
                &binding,
                stop,
                |r| channel.post_result(r),
            )
            .is_err()
    {
        eprintln!("maintenance_receipt_retry_pending");
    }
    polled
}

fn poll_and_execute(
    channel: &Channel<'_>,
    executable: &Path,
    stop: &AtomicBool,
    binding: &str,
    attempted: &mut Option<std::path::PathBuf>,
) -> Result<()> {
    let path = channel.path;
    journal::recover_preparations(path, &channel.identity, channel.test_mode)
        .map_err(|_| "maintenance_rollback_pending")?;
    let reply = channel.poll()?;
    let Some(command) = reply.command else {
        return Ok(());
    };
    if command.schema_version != 1
        || command.device_id != channel.identity.device_id
        || command.instance_id != channel.instance
        || crate::file_transaction::job_filename(&command.job_id).is_err()
        || !command.template.valid()
        || command.expires_at <= reply.server_time
    {
        return Err("maintenance_command_rejected".into());
    }
    // Historical binaries only read .maintenance. Extended records survive downgrade untouched.
    let directory = if matches!(command.template.capability(), "recovery-v2" | "shutdown-v1") {
        path.with_extension("maintenance-v2")
    } else {
        path.with_extension("maintenance")
    };
    let record_path = directory.join(format!("{}.json", command.job_id));
    *attempted = Some(record_path.clone());
    if let Some(receipt) =
        journal::previous_receipt(&record_path, &command, &channel.server, binding)?
    {
        if record_path.try_exists()? {
            return journal::resend_record(&record_path, receipt, |r| channel.post_result(r));
        }
        return channel.post_result(&receipt);
    }
    let mut record = Record {
        server: channel.server.clone(),
        device_binding: binding.to_owned(),
        result: result(&command, "accepted", "persisted"),
        command,
        acknowledged: false,
        preparation_digest: None,
        inspection_root: None,
    };
    persist_and_report(channel, &record_path, &record)?;
    execute(channel, executable, stop, &record_path, &mut record)?;
    persist_and_report(channel, &record_path, &record)?;
    journal::archive_ack(&record_path, &mut record)
}

fn persist_and_report(channel: &Channel<'_>, path: &Path, record: &Record) -> Result<()> {
    // 先落盘再发回执。响应丢失或进程退出时，下一轮从日志继续补报。
    journal::save(path, record)?;
    channel.post_result(record)
}

fn execute(
    channel: &Channel<'_>,
    executable: &Path,
    stop: &AtomicBool,
    record_path: &Path,
    record: &mut Record,
) -> Result<()> {
    let command = record.command.clone();
    let mut report_executing = |detail: &str| {
        record.result = result(&command, "executing", detail);
        persist_and_report(channel, record_path, record)
    };
    record.result = match &command.template {
        Template::Shutdown {} => {
            report_executing("shutdown_started")?;
            if stop.load(Ordering::Relaxed) || !channel.still_offered(&command)? {
                result(&command, "cancelled", "connection_lost")
            } else if channel.simulation
                || (!channel.test_mode && crate::power::shutdown_machine().is_ok())
            {
                result(&command, "succeeded", "shutdown_requested")
            } else {
                result(&command, "failed", "execution_failed")
            }
        }
        Template::Recovery { options } => {
            report_executing("recovery_started")?;
            execute_recovery(channel, &command, options, record_path, record, stop)
        }
        Template::Identify { .. } => {
            match identification::display(
                executable,
                channel.test_mode,
                &command,
                stop,
                || channel.still_offered(&command).unwrap_or(false),
                || report_executing("display_observed"),
            ) {
                Ok((stage, detail)) => result(&command, stage, detail),
                Err(_) => result(&command, "failed", "execution_failed"),
            }
        }
        Template::PrepareDesktop { .. }
        | Template::CheckWorkspace { .. }
        | Template::DeployScripts { .. } => {
            report_executing("preparation_started")?;
            let execution = if channel.test_mode {
                Err("preparation_requires_system_service".into())
            } else {
                crate::preparation::execute(
                    channel.path,
                    &command,
                    |transaction| {
                        record.preparation_digest = Some(crate::file_transaction::snapshot_digest(
                            transaction,
                            &record.result.command_digest,
                        )?);
                        journal::save(record_path, record)
                            .map_err(|_| "preparation_binding_failed".into())
                    },
                    || {
                        !stop.load(Ordering::Relaxed)
                            && channel.still_offered(&command).unwrap_or(false)
                    },
                )
            };
            outcome::preparation(&command, execution)
        }
    };
    Ok(())
}

fn execute_recovery(
    channel: &Channel<'_>,
    command: &Command,
    options: &wccs_protocol::recovery::Options,
    record_path: &Path,
    record: &mut Record,
    stop: &AtomicBool,
) -> TaskResult {
    let started = Instant::now();
    let deadline = options
        .limits
        .as_ref()
        .map_or(900, |limits| limits.timeout_seconds);
    let mut lease = None;
    let mut root_id = journal::inspection_root(record_path, record, options);
    let execution = crate::recovery::execute(
        channel.path,
        command,
        crate::recovery::Transfer {
            client: channel.client,
            server: &channel.server,
            credential: &channel.credential,
        },
        channel.simulation,
        &mut root_id,
        || {
            if stop.load(Ordering::Relaxed) || started.elapsed() >= Duration::from_secs(deadline) {
                return false;
            }
            if lease.is_some_and(|last: Instant| last.elapsed() < Duration::from_secs(1)) {
                return true;
            }
            let valid = if options.limits.is_some() {
                channel.same_server()
                    && channel.authorize_recovery(command, &record.result.command_digest)
            } else {
                channel.still_offered(command).unwrap_or(false)
            };
            if valid {
                lease = Some(Instant::now());
            }
            valid
        },
    );
    if execution.is_ok() && options.action == "inspect" {
        record.inspection_root = root_id;
    }
    outcome::recovery(command, execution)
}

#[cfg(test)]
fn sample_command() -> Command {
    serde_json::from_value(serde_json::json!({"schema_version":1,"job_id":"job","request_id":"request","device_id":"device","generation":1,"device_version":1,"address_version":1,"session_key":"session","instance_id":"instance","expires_at":10,"template":{"operation":"identify","duration_seconds":5},
        "identity":{"contest_id":"identification","contest_name":"test","contest_version":0,"participant_id":"","name":"device","school":"127.0.0.1","seat_id":"","seat_label":"1","room_id":"","room_version":0}})).unwrap()
}
