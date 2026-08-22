use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use daikin_client::{Daikin, ReqwestClient};
use dsiot::DaikinStatus;
use dsiot::protocol::DaikinInfo;

static NEXT_COMMAND_ID: AtomicU64 = AtomicU64::new(1);

struct DeviceIdentity {
    name: String,
    endpoint_id: u16,
    target: String,
}

struct CommandLogContext<'a> {
    id: u64,
    device_name: &'a str,
    endpoint_id: u16,
    target: &'a str,
    action: &'a str,
}

impl<'a> CommandLogContext<'a> {
    fn new(
        id: u64,
        device_name: &'a str,
        endpoint_id: u16,
        target: &'a str,
        action: &'a str,
    ) -> Self {
        Self {
            id,
            device_name,
            endpoint_id,
            target,
            action,
        }
    }

    fn received_message(&self) -> String {
        format!(
            "command received id={} device={} endpoint={} target={} action={}",
            self.id, self.device_name, self.endpoint_id, self.target, self.action
        )
    }

    fn operation_message(&self, operation: &str, elapsed: Duration, success: bool) -> String {
        format!(
            "command operation id={} device={} endpoint={} action={} operation={} elapsed_ms={} result={}",
            self.id,
            self.device_name,
            self.endpoint_id,
            self.action,
            operation,
            elapsed.as_millis(),
            if success { "success" } else { "failure" }
        )
    }

    fn completed_message(&self, elapsed: Duration, success: bool) -> String {
        format!(
            "command completed id={} device={} endpoint={} action={} elapsed_ms={} result={}",
            self.id,
            self.device_name,
            self.endpoint_id,
            self.action,
            elapsed.as_millis(),
            if success { "success" } else { "failure" }
        )
    }
}

#[derive(Clone)]
pub struct Device {
    dk: Daikin<ReqwestClient>,
    rt: tokio::runtime::Handle,
    reachable: Arc<AtomicBool>,
    identity: Arc<DeviceIdentity>,
}

impl Device {
    pub fn new(
        dk: Daikin<ReqwestClient>,
        rt: tokio::runtime::Handle,
        name: String,
        endpoint_id: u16,
    ) -> Self {
        let target = dk.endpoint().to_string();
        Self {
            dk,
            rt,
            reachable: Arc::new(AtomicBool::new(true)),
            identity: Arc::new(DeviceIdentity {
                name,
                endpoint_id,
                target,
            }),
        }
    }

    pub fn run_command<T, E>(
        &self,
        action: &str,
        operation: impl FnOnce(&DeviceCommand<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        let id = NEXT_COMMAND_ID.fetch_add(1, Ordering::Relaxed);
        let context = CommandLogContext::new(
            id,
            &self.identity.name,
            self.identity.endpoint_id,
            &self.identity.target,
            action,
        );
        info!("{}", context.received_message());

        let started = Instant::now();
        let result = operation(&DeviceCommand {
            device: self,
            context: &context,
        });
        info!(
            "{}",
            context.completed_message(started.elapsed(), result.is_ok())
        );
        result
    }

    pub fn get_status(&self) -> anyhow::Result<DaikinStatus> {
        let result = self.rt.block_on(self.dk.get_status());
        self.reachable.store(result.is_ok(), Ordering::Relaxed);
        result
    }

    pub fn update(&self, status: DaikinStatus) -> anyhow::Result<()> {
        let result = self.rt.block_on(self.dk.update(status));
        self.reachable.store(result.is_ok(), Ordering::Relaxed);
        result
    }

    pub fn get_info(&self) -> anyhow::Result<DaikinInfo> {
        self.rt.block_on(self.dk.get_info())
    }

    pub fn is_reachable(&self) -> bool {
        self.reachable.load(Ordering::Relaxed)
    }
}

pub struct DeviceCommand<'a> {
    device: &'a Device,
    context: &'a CommandLogContext<'a>,
}

impl DeviceCommand<'_> {
    pub fn get_status(&self) -> anyhow::Result<DaikinStatus> {
        let started = Instant::now();
        let result = self.device.get_status();
        let message =
            self.context
                .operation_message("status_read", started.elapsed(), result.is_ok());
        match &result {
            Ok(_) => info!("{message}"),
            Err(error) => warn!("{message} error={error:#}"),
        }
        result
    }

    pub fn update(&self, status: DaikinStatus) -> anyhow::Result<()> {
        let started = Instant::now();
        let result = self.device.update(status);
        let message =
            self.context
                .operation_message("device_update", started.elapsed(), result.is_ok());
        match &result {
            Ok(_) => info!("{message}"),
            Err(error) => warn!("{message} error={error:#}"),
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn command_log_context_identifies_the_device_and_action() {
        let context = CommandLogContext::new(
            42,
            "Justin",
            22374,
            "https://192.168.1.151/dsiot/multireq",
            "power_on",
        );

        assert_eq!(
            context.received_message(),
            "command received id=42 device=Justin endpoint=22374 target=https://192.168.1.151/dsiot/multireq action=power_on"
        );
    }

    #[test]
    fn command_log_context_reports_operation_timing_and_outcome() {
        let context = CommandLogContext::new(
            42,
            "Justin",
            22374,
            "https://192.168.1.151/dsiot/multireq",
            "power_on",
        );

        assert_eq!(
            context.operation_message("status_read", Duration::from_millis(2114), true),
            "command operation id=42 device=Justin endpoint=22374 action=power_on operation=status_read elapsed_ms=2114 result=success"
        );
        assert_eq!(
            context.completed_message(Duration::from_millis(4203), false),
            "command completed id=42 device=Justin endpoint=22374 action=power_on elapsed_ms=4203 result=failure"
        );
    }
}
