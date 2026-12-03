//! Windows interface notifications. The callback never opens devices or reads input.
use crate::http_response::SuccessResponse;
use crate::{AgentResult as Result, identity::Identity};
use std::{
    ffi::c_void,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    time::Duration,
};
use wccs_protocol::health::{InputChange, InputDevice, PeripheralBatch, PeripheralEvent};
use windows::{
    Win32::Devices::{
        DeviceAndDriverInstallation::*,
        HumanInterfaceDevice::{GUID_DEVINTERFACE_KEYBOARD, GUID_DEVINTERFACE_MOUSE},
    },
    core::GUID,
};

struct Context {
    sender: SyncSender<PeripheralEvent>,
    overflow: Arc<AtomicBool>,
    kind: InputDevice,
}

unsafe extern "system" fn notify(
    _: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    _: *const CM_NOTIFY_EVENT_DATA,
    _: u32,
) -> u32 {
    let change = match action {
        CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL => InputChange::Attached,
        CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL => InputChange::Removed,
        _ => return 0,
    };
    // SAFETY: Registration owns this immutable context until unregistration drains callbacks.
    let ctx = unsafe { &*context.cast::<Context>() };
    if ctx
        .sender
        .try_send(event(ctx.kind.clone(), change))
        .is_err()
    {
        ctx.overflow.store(true, Ordering::Release);
    }
    0
}
fn event(kind: InputDevice, change: InputChange) -> PeripheralEvent {
    PeripheralEvent {
        id: String::new(),
        kind,
        change,
        observed_at: wccs_protocol::now(),
    }
}
struct Registration {
    handle: HCMNOTIFICATION,
    context: Option<Box<Context>>,
}
impl Registration {
    fn new(class: GUID, context: Context) -> Result<Self> {
        let context = Box::new(context);
        let filter = CM_NOTIFY_FILTER {
            cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
            FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
            u: CM_NOTIFY_FILTER_0 {
                DeviceInterface: CM_NOTIFY_FILTER_0_0 { ClassGuid: class },
            },
            ..Default::default()
        };
        let mut handle = HCMNOTIFICATION::default();
        // SAFETY: filter/output live for the call; the boxed context has a stable address.
        let status = unsafe {
            CM_Register_Notification(
                &filter,
                Some((&*context as *const Context).cast()),
                Some(notify),
                &mut handle,
            )
        };
        if status != CR_SUCCESS {
            return Err(format!("peripheral_registration_{}", status.0).into());
        }
        Ok(Self {
            handle,
            context: Some(context),
        })
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: this owning thread is outside the callback. Success closes the
        // handle and waits for active callbacks. Keep context alive on OS failure.
        if unsafe { CM_Unregister_Notification(self.handle) } != CR_SUCCESS {
            std::mem::forget(self.context.take());
        }
    }
}
fn listen(
    sender: SyncSender<PeripheralEvent>,
    overflow: &Arc<AtomicBool>,
) -> Result<Vec<Registration>> {
    [
        (GUID_DEVINTERFACE_KEYBOARD, InputDevice::Keyboard),
        (GUID_DEVINTERFACE_MOUSE, InputDevice::Mouse),
    ]
    .into_iter()
    .map(|(class, kind)| {
        Registration::new(
            class,
            Context {
                sender: sender.clone(),
                overflow: overflow.clone(),
                kind,
            },
        )
    })
    .collect()
}
fn collect(rx: &Receiver<PeripheralEvent>, overflow: &AtomicBool) -> Vec<PeripheralEvent> {
    let mut events: Vec<_> = rx.try_iter().take(31).collect();
    if overflow.swap(false, Ordering::AcqRel) {
        events.push(event(InputDevice::Monitor, InputChange::QueueOverflow));
    }
    // Assign IDs outside the Windows callback, once per batch. Retries keep them unchanged.
    for item in &mut events {
        item.id = wccs_protocol::token();
    }
    events
}
pub fn worker(path: &Path, instance: &str, stop: Arc<AtomicBool>) {
    let (send, receive) = sync_channel(256);
    let overflow = Arc::new(AtomicBool::new(false));
    let mut reported_unavailable = false;
    let mut subscriptions = None;
    let mut pending = PeripheralBatch {
        instance_id: instance.to_string(),
        events: Vec::new(),
    };
    let Ok(client) = crate::discovery::client(path, 5, 5) else {
        return;
    };
    while !stop.load(Ordering::Relaxed) {
        if subscriptions.is_none() {
            match listen(send.clone(), &overflow) {
                Ok(registered) => {
                    subscriptions = Some(registered);
                    if reported_unavailable {
                        let _ = send.try_send(event(InputDevice::Monitor, InputChange::Restored));
                    }
                }
                Err(_) if !reported_unavailable => {
                    reported_unavailable = true;
                    let _ = send.try_send(event(InputDevice::Monitor, InputChange::Unavailable));
                }
                Err(_) => {}
            }
        }
        if pending.events.is_empty() {
            pending.events = collect(&receive, &overflow);
        }
        let sent = (|| -> Result<()> {
            if pending.events.is_empty() {
                return Ok(());
            }
            let identity: Identity = serde_json::from_slice(&std::fs::read(path)?)?;
            let server = crate::connection::server(path, &identity)?;
            let credential = crate::identity::credential(path, &identity)?;
            let ack: serde_json::Value = client
                .post(format!("{server}/api/device/peripherals"))
                .bearer_auth(credential)
                .header("X-WCCS-Device-ID", identity.device_id)
                .json(&pending)
                .send()?
                .require_success()?
                .json()?;
            if ack["accepted"] != pending.events.len() {
                return Err("peripheral_ack_mismatch".into());
            }
            Ok(())
        })();
        if sent.is_ok() {
            pending.events.clear();
        }
        for _ in 0..if sent.is_err() || subscriptions.is_none() {
            25
        } else {
            5
        } {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_subscription_captures_quick_remove_and_attach_without_count_change() -> Result<()> {
        let (tx, rx) = sync_channel(8);
        let overflow = Arc::new(AtomicBool::new(false));
        let subscription = Registration::new(
            GUID_DEVINTERFACE_MOUSE,
            Context {
                sender: tx,
                kind: InputDevice::Mouse,
                overflow: overflow.clone(),
            },
        )?;
        let context = &**subscription.context.as_ref().unwrap() as *const Context;
        for action in [
            CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL,
            CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL,
        ] {
            // SAFETY: registration owns the context across both synchronous test calls.
            unsafe {
                notify(
                    subscription.handle,
                    context.cast(),
                    action,
                    std::ptr::null(),
                    0,
                );
            }
        }
        drop(subscription);
        let events = collect(&rx, &overflow);
        assert!(
            events
                .windows(2)
                .any(|pair| matches!(pair[0].change, InputChange::Removed)
                    && matches!(pair[1].change, InputChange::Attached)
                    && pair[0].id != pair[1].id)
        );
        Ok(())
    }
}
