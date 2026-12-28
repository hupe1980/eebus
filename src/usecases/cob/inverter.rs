//! The inverter on an engine.

use alloc::vec;
use alloc::vec::Vec;
use core::time::Duration;

use super::{
    BatteryControl, Change, CobState, ControlMode, FAILSAFE_DURATION_KEY, Frame, HEARTBEAT_PERIOD,
    NackReason, WriteOutcome, configuration_descriptions, configuration_values,
    read_configured_power, read_control_mode, read_failsafe_duration, read_setpoint_write,
    setpoint_constraints, setpoint_data, setpoint_descriptions,
};
use super::{CONTROL_MODE_KEY, MAX_CHARGE_KEY, MAX_DISCHARGE_KEY};
use crate::model::{CmdData, FeatureAddress, Function, MsgCounter};
use crate::spine::{Engine, HeartbeatProducer, SpineEvent, WriteRequest};
use crate::usecases::partner::{Partner, PartnerEvent};

/// Where an inverter serves COB: four features of one entity.
#[derive(Clone, Debug, PartialEq)]
pub struct InverterFeatures {
    /// Built with [`setpoint_feature`](super::setpoint_feature).
    pub setpoint: FeatureAddress,
    /// Built with [`device_configuration_feature`](super::device_configuration_feature).
    pub device_configuration: FeatureAddress,
    /// Built with [`device_diagnosis_feature`](super::device_diagnosis_feature).
    pub device_diagnosis: FeatureAddress,
    /// Built with
    /// [`device_diagnosis_client_feature`](super::device_diagnosis_client_feature).
    pub device_diagnosis_client: FeatureAddress,
}

/// What an inverter's actor did.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum InverterEvent {
    /// One energy manager holds both bindings. Its heartbeat is the one that counts.
    ManagerIdentified {
        /// The client feature it binds with.
        manager: FeatureAddress,
    },
    /// The state of §2.4 changed, and with it what drives the battery
    /// ([`BatteryControl::effective`]).
    StateChanged {
        /// The state it was in.
        from: CobState,
        /// The state it is in.
        to: CobState,
    },
    /// A write was answered, and applied whole or not at all.
    ///
    /// The configuration changes are worth storing: an inverter SHOULD keep them over a
    /// restart (§2.6.4.1), and [`BatteryControl::config`] is what to store.
    Decided {
        /// The write.
        request: MsgCounter,
        /// What it asks for. Empty where it could not be read.
        changes: Vec<Change>,
        /// The answer.
        outcome: WriteOutcome,
    },
}

/// The Inverter actor of COB on an [`Engine`]: publishes what the inverter offers, answers the
/// manager's writes, and watches its heartbeat.
///
/// Give it every [`SpineEvent`], and call [`handle_timeout`](Self::handle_timeout) at
/// [`poll_timeout`](Self::poll_timeout). It owns its `Setpoint` and `DeviceConfiguration`
/// features.
///
/// ```
/// # use core::time::Duration;
/// use eebus::prelude::*;
/// use eebus::usecases::cob::{self, Bounds, CobConfig, InverterActor, InverterFeatures};
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let now = Duration::ZERO;
///
/// let mut device = LocalDevice::new("i:46925", "Inverter-1", DeviceType::Inverter)?;
/// device.add_entity(
///     LocalEntity::new([1], EntityType::Inverter)
///         .with_feature(cob::setpoint_feature(1))
///         .with_feature(cob::device_configuration_feature(2))
///         .with_feature(cob::device_diagnosis_feature(3))
///         .with_feature(cob::device_diagnosis_client_feature(4)),
/// )?;
/// let [setpoint, device_configuration, device_diagnosis, device_diagnosis_client] =
///     [1, 2, 3, 4].map(|feature| device.address_of(&[1], feature));
/// let mut engine = Engine::new(device);
/// engine.add_use_case([1], 1, &cob::INVERTER);
///
/// let config = CobConfig::new(
///     cob::InverterKind::Battery,
///     Duration::from_secs(2 * 3_600),
///     Bounds::new(-5_000, 5_000),
///     Bounds::new(-15_000, 15_000),
/// );
/// let inverter = InverterActor::install(
///     InverterFeatures {
///         setpoint,
///         device_configuration,
///         device_diagnosis,
///         device_diagnosis_client,
///     },
///     config,
///     &mut engine,
///     now,
/// );
/// // The failsafe setpoint applies until a manager takes control.
/// assert_eq!(inverter.control().effective().watts(), Some(0.0));
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct InverterActor {
    control: BatteryControl,
    setpoint: FeatureAddress,
    device_configuration: FeatureAddress,
    device_diagnosis: FeatureAddress,
    heartbeat: HeartbeatProducer,
    manager: Partner,
}

impl InverterActor {
    /// Publishes the inverter on `engine`, in `Init` until a manager is heard from.
    pub fn install(
        features: InverterFeatures,
        config: super::CobConfig,
        engine: &mut Engine,
        now: Duration,
    ) -> Self {
        let served = [
            features.setpoint.clone(),
            features.device_configuration.clone(),
        ];
        // Only one manager may write, and it needs both features to do so (§3.4.1.1).
        engine.bind_features_together(served.clone());
        let actor = Self {
            control: BatteryControl::new(config, now),
            setpoint: features.setpoint,
            device_configuration: features.device_configuration,
            device_diagnosis: features.device_diagnosis,
            heartbeat: HeartbeatProducer::new(now).with_period(HEARTBEAT_PERIOD, now),
            manager: Partner::new(served, features.device_diagnosis_client),
        };
        actor.publish(engine, now);
        actor
    }

    /// The state machine: what drives the battery, and why.
    pub fn control(&self) -> &BatteryControl {
        &self.control
    }

    /// The client feature of the manager in control, once it holds both bindings.
    pub fn manager(&self) -> Option<&FeatureAddress> {
        self.manager.client()
    }

    /// Runs the inverter's own logic while the manager is there ([COB-910/1]), and tells the
    /// manager. See [`BatteryControl::go_autonomous`].
    pub fn go_autonomous(&mut self, engine: &mut Engine, now: Duration) -> bool {
        let changed = self.control.go_autonomous(now);
        self.publish(engine, now);
        changed
    }

    /// Hands the inverter back to the manager ([COB-910/2]), and tells it. See
    /// [`BatteryControl::resume`].
    pub fn resume(&mut self, engine: &mut Engine, frame: Frame, now: Duration) -> bool {
        let changed = self.control.resume(frame, now);
        self.publish(engine, now);
        changed
    }

    /// When [`handle_timeout`](Self::handle_timeout) has to be called next.
    pub fn poll_timeout(&self) -> Duration {
        self.control
            .poll_timeout()
            .map_or(self.heartbeat.poll_timeout(), |at| {
                at.min(self.heartbeat.poll_timeout())
            })
    }

    /// Sends the heartbeat when it is due, and advances the state machine.
    pub fn handle_timeout(&mut self, engine: &mut Engine, now: Duration) -> Option<InverterEvent> {
        let beat = self.heartbeat.tick(engine, &self.device_diagnosis, now);
        let from = self.control.state();
        let active = Frame::ALL.map(|frame| self.control.is_setpoint_active(frame));
        self.control.handle_timeout(now);
        // A running duration is refreshed with the heartbeat, not on every call.
        if beat
            || from != self.control.state()
            || active != Frame::ALL.map(|frame| self.control.is_setpoint_active(frame))
        {
            self.publish(engine, now);
        }
        self.state_change(from)
    }

    /// Handles an event, accepting every write the state machine permits.
    pub fn handle_event(
        &mut self,
        engine: &mut Engine,
        event: &SpineEvent,
        now: Duration,
    ) -> Vec<InverterEvent> {
        self.handle_event_with(engine, event, now, |_| true)
    }

    /// Handles an event, asking `accept` whether the inverter can follow a change.
    ///
    /// It is asked only about changes that are valid now. A single refusal refuses the write
    /// they came in.
    pub fn handle_event_with(
        &mut self,
        engine: &mut Engine,
        event: &SpineEvent,
        now: Duration,
        accept: impl FnMut(&Change) -> bool,
    ) -> Vec<InverterEvent> {
        let from = self.control.state();
        let mut events = match event {
            SpineEvent::WriteRequested(write)
                if write.feature == self.setpoint || write.feature == self.device_configuration =>
            {
                // The engine may have given up on it, or on its peer, while the event was
                // queued.
                if !engine.can_answer_write(write.token, now) {
                    return Vec::new();
                }
                self.control.handle_timeout(now);
                let decided = self.decide(engine, write, now, accept);
                self.publish(engine, now);
                vec![decided]
            }
            _ => match self.manager.handle_event(engine, event, now) {
                Some(PartnerEvent::Identified(manager)) => {
                    vec![InverterEvent::ManagerIdentified { manager }]
                }
                Some(PartnerEvent::Heartbeat) => {
                    // The silence that ends here counts first.
                    self.control.handle_timeout(now);
                    self.control.on_heartbeat(now);
                    Vec::new()
                }
                None => return Vec::new(),
            },
        };
        if let Some(change) = self.state_change(from) {
            self.publish(engine, now);
            events.push(change);
        }
        events
    }

    fn state_change(&self, from: CobState) -> Option<InverterEvent> {
        let to = self.control.state();
        (from != to).then_some(InverterEvent::StateChanged { from, to })
    }

    fn decide(
        &mut self,
        engine: &mut Engine,
        write: &WriteRequest,
        now: Duration,
        mut accept: impl FnMut(&Change) -> bool,
    ) -> InverterEvent {
        let setpoints = write.feature == self.setpoint;
        let held = |control: &BatteryControl| {
            if setpoints {
                setpoint_data(control, now)
            } else {
                configuration_values(control)
            }
        };
        // Against what the inverter holds now, not when the write was queued.
        let changes = engine
            .resolve_pending_write(write.token, held(&self.control))
            .ok_or(NackReason::UnknownDataPoint)
            .and_then(|resolved| self.read_changes(write, &resolved));

        let request = write.request;
        let (changes, outcome) = match changes {
            Err(reason) => (Vec::new(), WriteOutcome::Rejected(reason)),
            Ok(changes) => {
                // On a copy, so that a write applies whole or not at all.
                let mut next = self.control.clone();
                let mut outcome = WriteOutcome::Accepted;
                for change in &changes {
                    let valid = next.clone().apply(change, true, now).is_accepted();
                    let accepted = valid && accept(change);
                    outcome = next.apply(change, accepted, now);
                    if !outcome.is_accepted() {
                        // Two refusals have an effect: of a mode, which ends `Init` and
                        // `Failsafe` ([COB-904/3], [COB-914/3]), and of a failsafe duration
                        // above the maximum ([COB-044/5]).
                        self.control.apply(change, accepted, now);
                        break;
                    }
                }
                if outcome.is_accepted() {
                    if engine
                        .accept_write_with(write.token, held(&next), now)
                        .is_ok()
                    {
                        self.control = next;
                    } else {
                        outcome = WriteOutcome::Rejected(NackReason::NotStored);
                    }
                    return InverterEvent::Decided {
                        request,
                        changes,
                        outcome,
                    };
                }
                (changes, outcome)
            }
        };
        engine.reject_write(write.token, outcome.error_number(), now);
        InverterEvent::Decided {
            request,
            changes,
            outcome,
        }
    }

    /// What a write asks for, in the order to apply it.
    fn read_changes(
        &self,
        write: &WriteRequest,
        resolved: &CmdData,
    ) -> Result<Vec<Change>, NackReason> {
        let mut changes = Vec::new();
        let named = match &write.data {
            CmdData::SetpointListData(list) => {
                let entries = list.setpoint_data.as_deref().unwrap_or_default();
                for entry in entries {
                    let frame = Frame::ALL
                        .into_iter()
                        .find(|frame| entry.setpoint_id == Some(frame.setpoint_id()))
                        .ok_or(NackReason::UnknownDataPoint)?;
                    let write = read_setpoint_write(resolved, frame.setpoint_id())
                        .ok_or(NackReason::NotFinite)?;
                    changes.push(Change::Setpoint(frame, write));
                }
                entries.len()
            }
            CmdData::DeviceConfigurationKeyValueListData(list) => {
                let entries = list
                    .device_configuration_key_value_data
                    .as_deref()
                    .unwrap_or_default();
                for entry in entries {
                    changes.extend(self.read_key(entry.key_id, write.partial, resolved)?);
                }
                entries.len()
            }
            _ => 0,
        };
        if named == 0 {
            return Err(NackReason::UnknownDataPoint);
        }
        // The mode first, because nothing else counts before it (§2.3).
        changes.sort_by_key(|change| !matches!(change, Change::ControlMode(_)));
        Ok(changes)
    }

    /// What one configuration key is to become. [`None`] for one a full write has to repeat
    /// and may not change.
    fn read_key(
        &self,
        key: Option<crate::model::DeviceConfigurationKeyId>,
        partial: bool,
        resolved: &CmdData,
    ) -> Result<Option<Change>, NackReason> {
        let key = key.ok_or(NackReason::UnknownDataPoint)?;
        let power = || read_configured_power(resolved, key).ok_or(NackReason::NotFinite);
        if key == CONTROL_MODE_KEY {
            let mode = read_control_mode(resolved, key).ok_or(NackReason::NotFinite)?;
            let repeated = !partial
                && mode == ControlMode::Auto
                && self.control.control_mode() == ControlMode::Auto;
            return Ok((!repeated).then_some(Change::ControlMode(mode)));
        }
        if key == FAILSAFE_DURATION_KEY {
            return read_failsafe_duration(resolved, key)
                .map(|duration| Some(Change::FailsafeDuration(duration)))
                .ok_or(NackReason::NotFinite);
        }
        if key == MAX_CHARGE_KEY {
            return Ok(Some(Change::MaxCharge(power()?)));
        }
        if key == MAX_DISCHARGE_KEY {
            return Ok(Some(Change::MaxDischarge(power()?)));
        }
        for frame in Frame::ALL {
            if key == frame.failsafe_key() {
                return Ok(Some(Change::Failsafe(frame, power()?)));
            }
            if key == frame.default_key() {
                let standing = self.control.config().frame(frame).default.canonical();
                return if power()? == standing {
                    Ok(None)
                } else {
                    Err(NackReason::NotChangeable)
                };
            }
        }
        Err(NackReason::UnknownDataPoint)
    }

    /// Publishes what the inverter offers and holds, and notifies what changed.
    fn publish(&self, engine: &mut Engine, now: Duration) {
        let config = self.control.config();
        for (address, description, function, data) in [
            (
                &self.setpoint,
                setpoint_descriptions(config),
                Function::SetpointListData,
                setpoint_data(&self.control, now),
            ),
            (
                &self.device_configuration,
                configuration_descriptions(config),
                Function::DeviceConfigurationKeyValueListData,
                configuration_values(&self.control),
            ),
        ] {
            let Some(feature) = engine.device_mut().resolve_mut(address) else {
                continue;
            };
            let _ = feature.set_data(description);
            if address == &self.setpoint {
                let _ = feature.set_data(setpoint_constraints(config));
            }
            if feature.set_data(data).unwrap_or(false) {
                engine.notify(address, &function, now);
            }
        }
    }
}

impl crate::usecases::signals::Signals for InverterActor {
    fn signals(&self, scope: ()) -> crate::usecases::signals::SignalSet {
        self.control.signals(scope)
    }
}
