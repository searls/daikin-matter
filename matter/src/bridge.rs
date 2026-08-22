use dsiot::protocol::DaikinInfo;
use rs_matter::dm::clusters::decl::bridged_device_basic_information;
use rs_matter::dm::clusters::decl::electrical_power_measurement;
use rs_matter::dm::clusters::decl::fan_control as rs_fan_control;
use rs_matter::dm::clusters::decl::power_topology as rs_power_topology;
use rs_matter::dm::clusters::decl::relative_humidity_measurement;
use rs_matter::dm::clusters::decl::thermostat as rs_thermostat;
use rs_matter::dm::clusters::decl::wi_fi_network_diagnostics;
use rs_matter::dm::clusters::decl::{identify, on_off};
use rs_matter::dm::clusters::desc::{self, ClusterHandler as _};
use rs_matter::dm::devices::{DEV_TYPE_AGGREGATOR, DEV_TYPE_BRIDGED_NODE};
use rs_matter::dm::{
    AttrChangeNotifier, Dataver, DeviceType, Endpoint, Handler, InvokeContext, InvokeReply,
    MatchContext, Matcher, Node, NonBlockingHandler, ReadContext, ReadReply, WriteContext,
};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::{clusters, devices, root_endpoint};
use std::path::PathBuf;

use crate::bridged_info::BridgedInfo;
use crate::identify::StubIdentify;
use crate::{
    device, fan_auto_switch, fan_control, humidity, onoff, power, power_topology, thermostat,
    wifi_diag,
};

pub(crate) const DEV_TYPE_ROOM_AC: DeviceType = DeviceType {
    dtype: 0x0072,
    drev: 2,
};

pub(crate) const DEV_TYPE_ELECTRICAL_SENSOR: DeviceType = DeviceType {
    dtype: 0x0510,
    drev: 1,
};

pub(crate) const DEV_TYPE_FAN: DeviceType = DeviceType {
    dtype: 0x002B,
    drev: 1,
};

const ROOT_EP: Endpoint<'static> = root_endpoint!(eth);

const AGGREGATOR_EP: Endpoint<'static> = Endpoint {
    id: 1,
    device_types: devices!(DEV_TYPE_AGGREGATOR),
    clusters: clusters!(desc::DescHandler::CLUSTER),
    client_clusters: &[],
};

const BRIDGED_EP: Endpoint<'static> = Endpoint {
    id: 0, // placeholder, overridden at runtime
    device_types: devices!(DEV_TYPE_ROOM_AC, DEV_TYPE_BRIDGED_NODE),
    clusters: clusters!(
        desc::DescHandler::CLUSTER,
        StubIdentify::CLUSTER,
        BridgedInfo::CLUSTER,
        onoff::OnOffHandler::CLUSTER,
        thermostat::ThermostatHandler::CLUSTER,
        fan_control::FanControlHandler::CLUSTER,
        humidity::HumidityHandler::CLUSTER,
        wifi_diag::WifiDiagHandler::CLUSTER
    ),
    client_clusters: &[],
};

const BRIDGED_EP_POWER: Endpoint<'static> = Endpoint {
    id: 0, // placeholder, overridden at runtime
    device_types: devices!(
        DEV_TYPE_ROOM_AC,
        DEV_TYPE_ELECTRICAL_SENSOR,
        DEV_TYPE_BRIDGED_NODE
    ),
    clusters: clusters!(
        desc::DescHandler::CLUSTER,
        StubIdentify::CLUSTER,
        BridgedInfo::CLUSTER,
        onoff::OnOffHandler::CLUSTER,
        thermostat::ThermostatHandler::CLUSTER,
        fan_control::FanControlHandler::CLUSTER,
        humidity::HumidityHandler::CLUSTER,
        power_topology::PowerTopologyHandler::CLUSTER,
        power::PowerHandler::CLUSTER,
        wifi_diag::WifiDiagHandler::CLUSTER
    ),
    client_clusters: &[],
};

const FAN_AUTO_SWITCH_EP: Endpoint<'static> = Endpoint {
    id: 0, // placeholder, overridden at runtime
    device_types: devices!(DEV_TYPE_FAN, DEV_TYPE_BRIDGED_NODE),
    clusters: clusters!(
        desc::DescHandler::CLUSTER,
        StubIdentify::CLUSTER,
        BridgedInfo::CLUSTER,
        fan_auto_switch::FanAutoSwitchHandler::ON_OFF_CLUSTER,
        fan_auto_switch::FanAutoSwitchHandler::FAN_CONTROL_CLUSTER
    ),
    client_clusters: &[],
};

#[derive(Clone, Copy)]
pub(crate) struct EndpointConfig {
    pub(crate) ep_id: u16,
    pub(crate) has_power: bool,
    pub(crate) fan_auto_switch_ep_id: Option<u16>,
}

pub(crate) fn build_node(devices: &[EndpointConfig]) -> Node<'static> {
    let mut sorted = devices.to_vec();
    sorted.sort_by_key(|config| config.ep_id);
    sorted.dedup_by_key(|config| config.ep_id);

    let mut endpoints = vec![ROOT_EP, AGGREGATOR_EP];
    for config in sorted {
        let template = if config.has_power {
            BRIDGED_EP_POWER
        } else {
            BRIDGED_EP
        };
        endpoints.push(Endpoint {
            id: config.ep_id,
            ..template
        });
        if let Some(id) = config.fan_auto_switch_ep_id {
            endpoints.push(Endpoint {
                id,
                ..FAN_AUTO_SWITCH_EP
            });
        }
    }
    endpoints.sort_by_key(|ep| ep.id);
    Node {
        endpoints: Box::leak(endpoints.into_boxed_slice()),
    }
}

pub(crate) struct FanAutoSwitchEndpoint {
    pub(crate) ep_id: u16,
    desc: desc::HandlerAdaptor<desc::DescHandler<'static>>,
    identify: StubIdentify,
    pub(crate) bridged_info: BridgedInfo,
    pub(crate) on_off: fan_auto_switch::FanAutoSwitchHandler,
}

pub(crate) struct BridgedDevice {
    pub(crate) ep_id: u16,
    desc: desc::HandlerAdaptor<desc::DescHandler<'static>>,
    identify: StubIdentify,
    pub(crate) bridged_info: BridgedInfo,
    pub(crate) on_off: onoff::OnOffHandler,
    pub(crate) therm: thermostat::ThermostatHandler,
    pub(crate) fan_ctl: fan_control::FanControlHandler,
    pub(crate) humidity: humidity::HumidityHandler,
    pub(crate) power: Option<power::PowerHandler>,
    pub(crate) power_topology: Option<power_topology::PowerTopologyHandler>,
    pub(crate) wifi_diag: wifi_diag::WifiDiagHandler,
    pub(crate) fan_auto_switch: Option<FanAutoSwitchEndpoint>,
    pub(crate) device: device::Device,
}

impl BridgedDevice {
    pub(crate) fn new(
        ep_id: u16,
        rand: &mut impl rand::RngCore,
        bridged_info: BridgedInfo,
        device: device::Device,
        info: DaikinInfo,
        fan_auto_switch_ep_id: Option<u16>,
        fan_auto_switch_state_path: Option<PathBuf>,
    ) -> Self {
        let (power, power_topology) = if info.en_ipower {
            (
                Some(power::PowerHandler::new(
                    Dataver::new_rand(rand),
                    device.clone(),
                )),
                Some(power_topology::PowerTopologyHandler::new(
                    Dataver::new_rand(rand),
                )),
            )
        } else {
            (None, None)
        };
        let fan_auto_switch = fan_auto_switch_ep_id.map(|switch_ep_id| FanAutoSwitchEndpoint {
            ep_id: switch_ep_id,
            desc: desc::DescHandler::new(Dataver::new_rand(rand)).adapt(),
            identify: StubIdentify::new(Dataver::new_rand(rand)),
            bridged_info: BridgedInfo::new_fan_auto_switch(
                Dataver::new_rand(rand),
                &info,
                device.clone(),
            ),
            on_off: fan_auto_switch::FanAutoSwitchHandler::new(
                Dataver::new_rand(rand),
                device.clone(),
                fan_auto_switch_state_path.clone(),
            ),
        });
        let wifi_diag =
            wifi_diag::WifiDiagHandler::new(Dataver::new_rand(rand), info, device.clone());
        Self {
            ep_id,
            desc: desc::DescHandler::new(Dataver::new_rand(rand)).adapt(),
            identify: StubIdentify::new(Dataver::new_rand(rand)),
            bridged_info,
            on_off: onoff::OnOffHandler::new(Dataver::new_rand(rand), device.clone()),
            therm: thermostat::ThermostatHandler::new(Dataver::new_rand(rand), device.clone()),
            fan_ctl: fan_control::FanControlHandler::new(Dataver::new_rand(rand), device.clone()),
            humidity: humidity::HumidityHandler::new(Dataver::new_rand(rand), device.clone()),
            power,
            power_topology,
            wifi_diag,
            fan_auto_switch,
            device,
        }
    }
}

pub(crate) struct BridgeHandler {
    pub(crate) devices: Vec<BridgedDevice>,
}

impl BridgeHandler {
    fn find(&self, ep_id: u16) -> Option<&BridgedDevice> {
        self.devices.iter().find(|d| d.ep_id == ep_id)
    }

    fn find_fan_auto_switch(&self, ep_id: u16) -> Option<(&BridgedDevice, &FanAutoSwitchEndpoint)> {
        self.devices.iter().find_map(|d| {
            d.fan_auto_switch
                .as_ref()
                .filter(|s| s.ep_id == ep_id)
                .map(|s| (d, s))
        })
    }

    fn notify_all_clusters(&self, ep: u16, notifier: &dyn AttrChangeNotifier) {
        notify_on_off(ep, notifier);
        notify_thermostat(ep, notifier);
        notifier.notify_attr_changed(ep, fan_control::FanControlHandler::CLUSTER.id, 0);
        notifier.notify_attr_changed(ep, humidity::HumidityHandler::CLUSTER.id, 0);
        if self.find(ep).is_some_and(|d| d.power.is_some()) {
            notifier.notify_attr_changed(ep, power::PowerHandler::CLUSTER.id, 0);
        }
    }

    fn notify_fan_auto_switch(
        &self,
        switch: &FanAutoSwitchEndpoint,
        notifier: &dyn AttrChangeNotifier,
    ) {
        notifier.notify_attr_changed(
            switch.ep_id,
            fan_auto_switch::FanAutoSwitchHandler::ON_OFF_CLUSTER.id,
            0,
        );
        notifier.notify_attr_changed(
            switch.ep_id,
            fan_auto_switch::FanAutoSwitchHandler::FAN_CONTROL_CLUSTER.id,
            0,
        );
    }
}

pub(crate) fn notify_on_off(ep: u16, notifier: &dyn AttrChangeNotifier) {
    notifier.notify_attr_changed(
        ep,
        onoff::OnOffHandler::CLUSTER.id,
        on_off::AttributeId::OnOff as u32,
    );
}

pub(crate) fn notify_thermostat(ep: u16, notifier: &dyn AttrChangeNotifier) {
    for attr in [
        rs_thermostat::AttributeId::LocalTemperature,
        rs_thermostat::AttributeId::OutdoorTemperature,
        rs_thermostat::AttributeId::SystemMode,
        rs_thermostat::AttributeId::OccupiedCoolingSetpoint,
        rs_thermostat::AttributeId::OccupiedHeatingSetpoint,
        rs_thermostat::AttributeId::ThermostatRunningMode,
        rs_thermostat::AttributeId::ThermostatRunningState,
    ] {
        notifier.notify_attr_changed(ep, thermostat::ThermostatHandler::CLUSTER.id, attr as u32);
    }
}

/// Matches any bridged endpoint (id >= 2).
pub(crate) struct BridgedMatcher;

impl Matcher for BridgedMatcher {
    fn matches(&self, ctx: impl MatchContext) -> bool {
        ctx.endpt().is_some_and(|e| e >= 2)
    }
}

impl Handler for BridgeHandler {
    fn read(&self, ctx: impl ReadContext, reply: impl ReadReply) -> Result<(), Error> {
        let ep = ctx
            .endpt()
            .ok_or(Error::from(ErrorCode::EndpointNotFound))?;
        let cl = ctx
            .cluster()
            .ok_or(Error::from(ErrorCode::ClusterNotFound))?;
        if let Some(dev) = self.find(ep) {
            if cl == desc::DescHandler::CLUSTER.id {
                dev.desc.read(ctx, reply)
            } else if cl == StubIdentify::CLUSTER.id {
                identify::HandlerAdaptor(&dev.identify).read(ctx, reply)
            } else if cl == BridgedInfo::CLUSTER.id {
                bridged_device_basic_information::HandlerAdaptor(&dev.bridged_info).read(ctx, reply)
            } else if cl == onoff::OnOffHandler::CLUSTER.id {
                on_off::HandlerAdaptor(&dev.on_off).read(ctx, reply)
            } else if cl == thermostat::ThermostatHandler::CLUSTER.id {
                rs_thermostat::HandlerAdaptor(&dev.therm).read(ctx, reply)
            } else if cl == fan_control::FanControlHandler::CLUSTER.id {
                rs_fan_control::HandlerAdaptor(&dev.fan_ctl).read(ctx, reply)
            } else if cl == humidity::HumidityHandler::CLUSTER.id {
                relative_humidity_measurement::HandlerAdaptor(&dev.humidity).read(ctx, reply)
            } else if cl == power::PowerHandler::CLUSTER.id {
                match &dev.power {
                    Some(p) => electrical_power_measurement::HandlerAdaptor(p).read(ctx, reply),
                    None => Err(ErrorCode::ClusterNotFound.into()),
                }
            } else if cl == power_topology::PowerTopologyHandler::CLUSTER.id {
                match &dev.power_topology {
                    Some(p) => rs_power_topology::HandlerAdaptor(p).read(ctx, reply),
                    None => Err(ErrorCode::ClusterNotFound.into()),
                }
            } else if cl == wifi_diag::WifiDiagHandler::CLUSTER.id {
                wi_fi_network_diagnostics::HandlerAdaptor(&dev.wifi_diag).read(ctx, reply)
            } else {
                Err(ErrorCode::ClusterNotFound.into())
            }
        } else if let Some((_, switch)) = self.find_fan_auto_switch(ep) {
            if cl == desc::DescHandler::CLUSTER.id {
                switch.desc.read(ctx, reply)
            } else if cl == StubIdentify::CLUSTER.id {
                identify::HandlerAdaptor(&switch.identify).read(ctx, reply)
            } else if cl == BridgedInfo::CLUSTER.id {
                bridged_device_basic_information::HandlerAdaptor(&switch.bridged_info)
                    .read(ctx, reply)
            } else if cl == fan_auto_switch::FanAutoSwitchHandler::ON_OFF_CLUSTER.id {
                on_off::HandlerAdaptor(&switch.on_off).read(ctx, reply)
            } else if cl == fan_auto_switch::FanAutoSwitchHandler::FAN_CONTROL_CLUSTER.id {
                rs_fan_control::HandlerAdaptor(&switch.on_off).read(ctx, reply)
            } else {
                Err(ErrorCode::ClusterNotFound.into())
            }
        } else {
            Err(ErrorCode::EndpointNotFound.into())
        }
    }

    fn write(&self, ctx: impl WriteContext) -> Result<(), Error> {
        let ep = ctx
            .endpt()
            .ok_or(Error::from(ErrorCode::EndpointNotFound))?;
        let cl = ctx
            .cluster()
            .ok_or(Error::from(ErrorCode::ClusterNotFound))?;
        if let Some(dev) = self.find(ep) {
            let result = if cl == BridgedInfo::CLUSTER.id {
                bridged_device_basic_information::HandlerAdaptor(&dev.bridged_info).write(&ctx)
            } else if cl == StubIdentify::CLUSTER.id {
                identify::HandlerAdaptor(&dev.identify).write(&ctx)
            } else if cl == onoff::OnOffHandler::CLUSTER.id {
                on_off::HandlerAdaptor(&dev.on_off).write(&ctx)
            } else if cl == thermostat::ThermostatHandler::CLUSTER.id {
                rs_thermostat::HandlerAdaptor(&dev.therm).write(&ctx)
            } else if cl == fan_control::FanControlHandler::CLUSTER.id {
                rs_fan_control::HandlerAdaptor(&dev.fan_ctl).write(&ctx)
            } else {
                Err(ErrorCode::AttributeNotFound.into())
            };
            if result.is_ok() {
                self.notify_all_clusters(ep, &ctx);
            }
            result
        } else if let Some((dev, switch)) = self.find_fan_auto_switch(ep) {
            let result = if cl == BridgedInfo::CLUSTER.id {
                bridged_device_basic_information::HandlerAdaptor(&switch.bridged_info).write(&ctx)
            } else if cl == StubIdentify::CLUSTER.id {
                identify::HandlerAdaptor(&switch.identify).write(&ctx)
            } else if cl == fan_auto_switch::FanAutoSwitchHandler::ON_OFF_CLUSTER.id {
                on_off::HandlerAdaptor(&switch.on_off).write(&ctx)
            } else if cl == fan_auto_switch::FanAutoSwitchHandler::FAN_CONTROL_CLUSTER.id {
                rs_fan_control::HandlerAdaptor(&switch.on_off).write(&ctx)
            } else {
                Err(ErrorCode::AttributeNotFound.into())
            };
            if result.is_ok() {
                self.notify_fan_auto_switch(switch, &ctx);
                ctx.notify_attr_changed(dev.ep_id, fan_control::FanControlHandler::CLUSTER.id, 0);
            }
            result
        } else {
            Err(ErrorCode::EndpointNotFound.into())
        }
    }

    fn invoke(&self, ctx: impl InvokeContext, reply: impl InvokeReply) -> Result<(), Error> {
        let ep = ctx
            .endpt()
            .ok_or(Error::from(ErrorCode::EndpointNotFound))?;
        let cl = ctx
            .cluster()
            .ok_or(Error::from(ErrorCode::ClusterNotFound))?;
        if let Some(dev) = self.find(ep) {
            let result = if cl == StubIdentify::CLUSTER.id {
                identify::HandlerAdaptor(&dev.identify).invoke(&ctx, reply)
            } else if cl == onoff::OnOffHandler::CLUSTER.id {
                on_off::HandlerAdaptor(&dev.on_off).invoke(&ctx, reply)
            } else if cl == thermostat::ThermostatHandler::CLUSTER.id {
                rs_thermostat::HandlerAdaptor(&dev.therm).invoke(&ctx, reply)
            } else if cl == fan_control::FanControlHandler::CLUSTER.id {
                rs_fan_control::HandlerAdaptor(&dev.fan_ctl).invoke(&ctx, reply)
            } else if cl == wifi_diag::WifiDiagHandler::CLUSTER.id {
                wi_fi_network_diagnostics::HandlerAdaptor(&dev.wifi_diag).invoke(&ctx, reply)
            } else {
                Err(ErrorCode::CommandNotFound.into())
            };
            if result.is_ok() {
                self.notify_all_clusters(ep, &ctx);
            }
            result
        } else if let Some((dev, switch)) = self.find_fan_auto_switch(ep) {
            let result = if cl == StubIdentify::CLUSTER.id {
                identify::HandlerAdaptor(&switch.identify).invoke(&ctx, reply)
            } else if cl == fan_auto_switch::FanAutoSwitchHandler::ON_OFF_CLUSTER.id {
                on_off::HandlerAdaptor(&switch.on_off).invoke(&ctx, reply)
            } else {
                Err(ErrorCode::CommandNotFound.into())
            };
            if result.is_ok() {
                self.notify_fan_auto_switch(switch, &ctx);
                ctx.notify_attr_changed(dev.ep_id, fan_control::FanControlHandler::CLUSTER.id, 0);
            }
            result
        } else {
            Err(ErrorCode::EndpointNotFound.into())
        }
    }

    fn bump_dataver(&self, ctx: impl MatchContext) {
        let Some(ep) = ctx.endpt() else { return };
        let Some(cl) = ctx.cluster() else { return };
        let Some(dev) = self.find(ep) else {
            if let Some((_, switch)) = self.find_fan_auto_switch(ep)
                && (cl == fan_auto_switch::FanAutoSwitchHandler::ON_OFF_CLUSTER.id
                    || cl == fan_auto_switch::FanAutoSwitchHandler::FAN_CONTROL_CLUSTER.id)
            {
                switch.on_off.dataver.changed();
            }
            return;
        };

        if cl == onoff::OnOffHandler::CLUSTER.id {
            dev.on_off.dataver.changed();
        } else if cl == thermostat::ThermostatHandler::CLUSTER.id {
            dev.therm.dataver.changed();
        } else if cl == fan_control::FanControlHandler::CLUSTER.id {
            dev.fan_ctl.dataver.changed();
        } else if cl == humidity::HumidityHandler::CLUSTER.id {
            dev.humidity.dataver.changed();
        } else if cl == BridgedInfo::CLUSTER.id {
            dev.bridged_info.dataver.changed();
        } else if cl == power::PowerHandler::CLUSTER.id {
            if let Some(p) = &dev.power {
                p.dataver.changed();
            }
        } else if cl == power_topology::PowerTopologyHandler::CLUSTER.id {
            #[allow(clippy::collapsible_if)]
            if let Some(p) = &dev.power_topology {
                p.dataver.changed();
            }
        }
    }
}

impl NonBlockingHandler for BridgeHandler {}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint_config(ep_id: u16, has_power: bool) -> EndpointConfig {
        EndpointConfig {
            ep_id,
            has_power,
            fan_auto_switch_ep_id: None,
        }
    }

    #[test]
    fn build_node_sorts_endpoints_ascending() {
        let node = build_node(&[
            endpoint_config(5, false),
            endpoint_config(3, true),
            endpoint_config(4, false),
        ]);
        let ids: Vec<u16> = node.endpoints.iter().map(|e| e.id).collect();
        // root (0) + aggregator (1) + sorted bridged eps
        assert_eq!(ids, vec![0, 1, 3, 4, 5]);
    }

    #[test]
    fn build_node_dedupes_duplicate_endpoint_ids() {
        let node = build_node(&[
            endpoint_config(3, false),
            endpoint_config(3, true),
            endpoint_config(3, false),
        ]);
        let bridged: Vec<u16> = node
            .endpoints
            .iter()
            .map(|e| e.id)
            .filter(|id| *id >= 2)
            .collect();
        assert_eq!(bridged, vec![3]);
    }

    #[test]
    fn build_node_picks_power_template_when_requested() {
        let node = build_node(&[endpoint_config(2, true)]);
        let ep = node.endpoints.iter().find(|e| e.id == 2).unwrap();
        // Power-enabled endpoint exposes ElectricalPowerMeasurement.
        assert!(
            ep.clusters
                .iter()
                .any(|c| c.id == power::PowerHandler::CLUSTER.id)
        );
    }

    #[test]
    fn build_node_omits_power_cluster_when_not_requested() {
        let node = build_node(&[endpoint_config(2, false)]);
        let ep = node.endpoints.iter().find(|e| e.id == 2).unwrap();
        assert!(
            !ep.clusters
                .iter()
                .any(|c| c.id == power::PowerHandler::CLUSTER.id)
        );
    }

    #[test]
    fn build_node_adds_fan_auto_switch_endpoint_when_requested() {
        let node = build_node(&[EndpointConfig {
            ep_id: 2,
            has_power: false,
            fan_auto_switch_ep_id: Some(3),
        }]);
        let ep = node.endpoints.iter().find(|e| e.id == 3).unwrap();

        assert_eq!(ep.device_types[0].dtype, DEV_TYPE_FAN.dtype);
        assert!(
            ep.clusters
                .iter()
                .any(|c| c.id == fan_auto_switch::FanAutoSwitchHandler::ON_OFF_CLUSTER.id)
        );
        assert!(
            ep.clusters
                .iter()
                .any(|c| c.id == fan_auto_switch::FanAutoSwitchHandler::FAN_CONTROL_CLUSTER.id)
        );
    }

    #[test]
    fn build_node_sorts_fan_auto_switch_endpoints_with_ac_endpoints() {
        let node = build_node(&[
            EndpointConfig {
                ep_id: 2,
                has_power: false,
                fan_auto_switch_ep_id: Some(10),
            },
            EndpointConfig {
                ep_id: 5,
                has_power: false,
                fan_auto_switch_ep_id: Some(11),
            },
        ]);

        let ids: Vec<u16> = node.endpoints.iter().map(|e| e.id).collect();

        assert_eq!(ids, vec![0, 1, 2, 5, 10, 11]);
    }
}
