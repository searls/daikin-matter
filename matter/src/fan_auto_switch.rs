use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use dsiot::{DaikinStatus, WindSpeed};
use rs_matter::dm::clusters::decl::{fan_control, on_off};
use rs_matter::dm::{Cluster, Dataver, InvokeContext, ReadContext, WriteContext};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::im::Percent;
use rs_matter::tlv::Nullable;
use rs_matter::with;

use crate::device::Device;
use crate::fan_control::{apply_wind_speed, current_wind_speed};

pub(crate) struct FanAutoSwitchHandler {
    pub(crate) dataver: Dataver,
    device: Device,
    forced: Mutex<bool>,
    last_fixed_speed: Mutex<Option<WindSpeed>>,
    state_path: Option<PathBuf>,
}

impl FanAutoSwitchHandler {
    pub const ON_OFF_CLUSTER: Cluster<'static> = on_off::FULL_CLUSTER
        .with_revision(6)
        .with_features(0)
        .with_attrs(with!(required; on_off::AttributeId::OnOff))
        .with_cmds(with!(
            on_off::CommandId::Off | on_off::CommandId::On | on_off::CommandId::Toggle
        ));
    pub const FAN_CONTROL_CLUSTER: Cluster<'static> = fan_control::FULL_CLUSTER
        .with_revision(4)
        .with_features(fan_control::Feature::AUTO.bits())
        .with_attrs(with!(
            required;
            fan_control::AttributeId::FanMode
            | fan_control::AttributeId::FanModeSequence
            | fan_control::AttributeId::PercentSetting
            | fan_control::AttributeId::PercentCurrent
        ))
        .with_cmds(with!());

    pub(crate) fn new(dataver: Dataver, device: Device, state_path: Option<PathBuf>) -> Self {
        let forced = state_path
            .as_ref()
            .and_then(|path| match std::fs::read_to_string(path) {
                Ok(contents) => Some(contents.trim() == "1"),
                Err(error) if error.kind() == ErrorKind::NotFound => None,
                Err(error) => {
                    warn!(
                        "Fan auto switch failed to read state {}: {error}",
                        path.display()
                    );
                    None
                }
            })
            .unwrap_or(false);
        Self {
            dataver,
            device,
            forced: Mutex::new(forced),
            last_fixed_speed: Mutex::new(
                state_path
                    .as_ref()
                    .and_then(|path| read_cached_speed(&last_speed_path(path))),
            ),
            state_path,
        }
    }

    pub(crate) fn is_forced(&self) -> bool {
        *self.forced.lock().unwrap()
    }

    pub(crate) fn enforce_if_enabled(&self, status: &mut DaikinStatus) -> Result<bool, Error> {
        if !self.is_forced() {
            return Ok(false);
        }
        let Some(speed) = current_wind_speed(status) else {
            return Ok(false);
        };
        if speed == WindSpeed::Auto {
            return Ok(false);
        }
        self.cache_fixed_speed(speed)?;
        apply_wind_speed(status, WindSpeed::Auto).map_err(|e| {
            warn!("Fan auto switch failed to apply Auto: {e}");
            Error::from(ErrorCode::InvalidState)
        })?;
        self.device.update(status.clone()).map_err(|e| {
            warn!("Fan auto switch failed to update device: {e}");
            Error::from(ErrorCode::Busy)
        })?;
        self.dataver.changed();
        Ok(true)
    }

    fn persist_forced(&self, forced: bool) -> Result<(), Error> {
        let Some(path) = &self.state_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                warn!(
                    "Fan auto switch failed to create state dir {}: {error}",
                    parent.display()
                );
                Error::from(ErrorCode::Failure)
            })?;
        }
        std::fs::write(path, if forced { "1\n" } else { "0\n" }).map_err(|error| {
            warn!(
                "Fan auto switch failed to write state {}: {error}",
                path.display()
            );
            Error::from(ErrorCode::Failure)
        })
    }

    fn cache_fixed_speed(&self, speed: WindSpeed) -> Result<(), Error> {
        if !is_restorable_speed(speed) {
            return Ok(());
        }
        if let Some(path) = self.state_path.as_ref().map(|path| last_speed_path(path)) {
            persist_cached_speed(&path, speed)?;
        }
        *self.last_fixed_speed.lock().unwrap() = Some(speed);
        Ok(())
    }

    fn restore_cached_speed(&self) -> Result<(), Error> {
        let Some(speed) = *self.last_fixed_speed.lock().unwrap() else {
            return Ok(());
        };
        let mut status = self.device.get_status().map_err(|e| {
            warn!("Fan auto switch failed to get status for speed restore: {e}");
            Error::from(ErrorCode::Busy)
        })?;
        apply_wind_speed(&mut status, speed).map_err(|e| {
            warn!("Fan auto switch failed to restore {speed:?}: {e}");
            Error::from(ErrorCode::InvalidState)
        })?;
        self.device.update(status).map_err(|e| {
            warn!("Fan auto switch failed to update restored speed {speed:?}: {e}");
            Error::from(ErrorCode::Busy)
        })?;
        Ok(())
    }

    fn set_forced(&self, forced: bool) -> Result<(), Error> {
        self.persist_forced(forced)?;
        *self.forced.lock().unwrap() = forced;
        self.dataver.changed();
        if forced {
            match self.device.get_status() {
                Ok(mut status) => {
                    if let Err(error) = self.enforce_if_enabled(&mut status) {
                        warn!(
                            "Fan auto switch accepted On but immediate Auto apply failed: {error}"
                        );
                    }
                }
                Err(error) => {
                    warn!("Fan auto switch accepted On but failed to get status: {error}");
                }
            }
            debug!("FanAutoSwitch: on");
        } else {
            if let Err(error) = self.restore_cached_speed() {
                warn!("Fan auto switch accepted Off but speed restore failed: {error}");
            }
            debug!("FanAutoSwitch: off");
        }
        Ok(())
    }
}

fn last_speed_path(state_path: &Path) -> PathBuf {
    state_path.with_extension("last-speed")
}

fn is_restorable_speed(speed: WindSpeed) -> bool {
    !matches!(speed, WindSpeed::Auto | WindSpeed::Unknown)
}

fn read_cached_speed(path: &Path) -> Option<WindSpeed> {
    match std::fs::read_to_string(path) {
        Ok(contents) => contents.trim().parse::<u8>().ok()?.try_into().ok(),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => {
            warn!(
                "Fan auto switch failed to read speed cache {}: {error}",
                path.display()
            );
            None
        }
    }
    .filter(|speed| is_restorable_speed(*speed))
}

fn persist_cached_speed(path: &Path, speed: WindSpeed) -> Result<(), Error> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            warn!(
                "Fan auto switch failed to create speed cache dir {}: {error}",
                parent.display()
            );
            Error::from(ErrorCode::Failure)
        })?;
    }
    let value = format!("{}\n", speed as u8);
    std::fs::write(path, value).map_err(|error| {
        warn!(
            "Fan auto switch failed to write speed cache {}: {error}",
            path.display()
        );
        Error::from(ErrorCode::Failure)
    })
}

impl on_off::ClusterHandler for FanAutoSwitchHandler {
    const CLUSTER: Cluster<'static> = Self::ON_OFF_CLUSTER;

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }
    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    fn on_off(&self, _ctx: impl ReadContext) -> Result<bool, Error> {
        Ok(self.is_forced())
    }

    fn handle_off(&self, _ctx: impl InvokeContext) -> Result<(), Error> {
        self.set_forced(false)
    }

    fn handle_on(&self, _ctx: impl InvokeContext) -> Result<(), Error> {
        self.set_forced(true)
    }

    fn handle_toggle(&self, _ctx: impl InvokeContext) -> Result<(), Error> {
        self.set_forced(!self.is_forced())
    }

    fn handle_off_with_effect(
        &self,
        _ctx: impl InvokeContext,
        _req: on_off::OffWithEffectRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::InvalidCommand.into())
    }

    fn handle_on_with_recall_global_scene(&self, _ctx: impl InvokeContext) -> Result<(), Error> {
        Err(ErrorCode::InvalidCommand.into())
    }

    fn handle_on_with_timed_off(
        &self,
        _ctx: impl InvokeContext,
        _req: on_off::OnWithTimedOffRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::InvalidCommand.into())
    }
}

impl fan_control::ClusterHandler for FanAutoSwitchHandler {
    const CLUSTER: Cluster<'static> = Self::FAN_CONTROL_CLUSTER;

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    fn fan_mode(&self, _ctx: impl ReadContext) -> Result<fan_control::FanModeEnum, Error> {
        Ok(if self.is_forced() {
            fan_control::FanModeEnum::Auto
        } else {
            fan_control::FanModeEnum::Off
        })
    }

    fn fan_mode_sequence(
        &self,
        _ctx: impl ReadContext,
    ) -> Result<fan_control::FanModeSequenceEnum, Error> {
        Ok(fan_control::FanModeSequenceEnum::OffHighAuto)
    }

    fn percent_setting(&self, _ctx: impl ReadContext) -> Result<Nullable<Percent>, Error> {
        Ok(if self.is_forced() {
            Nullable::none()
        } else {
            Nullable::some(0)
        })
    }

    fn percent_current(&self, _ctx: impl ReadContext) -> Result<Percent, Error> {
        Ok(if self.is_forced() { 100 } else { 0 })
    }

    fn set_fan_mode(
        &self,
        _ctx: impl WriteContext,
        value: fan_control::FanModeEnum,
    ) -> Result<(), Error> {
        self.set_forced(value != fan_control::FanModeEnum::Off)
    }

    fn set_percent_setting(
        &self,
        _ctx: impl WriteContext,
        value: Nullable<Percent>,
    ) -> Result<(), Error> {
        let value: Option<Percent> = value.into();
        self.set_forced(value.is_none_or(|pct| pct > 0))
    }

    fn handle_step(
        &self,
        _ctx: impl InvokeContext,
        _req: fan_control::StepRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::InvalidCommand.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_state_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join("daikin-matter-tests")
            .join(format!("{name}-{nanos}.state"))
    }

    #[test]
    fn last_speed_path_uses_sibling_cache_file() {
        assert_eq!(
            last_speed_path(Path::new("/tmp/fan-auto/abc.state")),
            PathBuf::from("/tmp/fan-auto/abc.last-speed")
        );
    }

    #[test]
    fn cached_speed_roundtrips_restorable_speed() {
        let state_path = temp_state_path("roundtrip");
        let speed_path = last_speed_path(&state_path);

        persist_cached_speed(&speed_path, WindSpeed::Lev4).unwrap();

        assert_eq!(read_cached_speed(&speed_path), Some(WindSpeed::Lev4));
        let _ = std::fs::remove_file(speed_path);
    }

    #[test]
    fn cached_speed_ignores_auto_unknown_and_invalid_values() {
        let state_path = temp_state_path("ignore");
        let speed_path = last_speed_path(&state_path);
        std::fs::create_dir_all(speed_path.parent().unwrap()).unwrap();

        std::fs::write(&speed_path, format!("{}\n", WindSpeed::Auto as u8)).unwrap();
        assert_eq!(read_cached_speed(&speed_path), None);

        std::fs::write(&speed_path, format!("{}\n", WindSpeed::Unknown as u8)).unwrap();
        assert_eq!(read_cached_speed(&speed_path), None);

        std::fs::write(&speed_path, "not-a-speed\n").unwrap();
        assert_eq!(read_cached_speed(&speed_path), None);

        let _ = std::fs::remove_file(speed_path);
    }
}
