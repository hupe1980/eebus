//! Control of Battery (COB).
//!
//! The counterpart of [MOB](crate::usecases::mob): that one reads a battery, this one
//! drives it. An energy manager tells an inverter how much its battery should charge or
//! discharge — and, exactly as in [LPC](crate::usecases::lpc), the inverter falls back to
//! a safe value when the manager falls silent.
//!
//! Five scenarios, all mandatory for both actors: the two control modes, the configuration
//! parameters, the failsafe values, and the heartbeat that ties them together.
//!
//! # Two ways to say the same thing
//!
//! The specification's central idea is that a manager may control a battery in either of
//! two frames, and says which with the **Active Control Mode** ([COB-031]):
//!
//! * **`power`** — "charge at 3 kW". The setpoint is the battery's own power, and which
//!   one depends on the machine: a *battery inverter* has only an AC side, so
//!   [COB-011] sets AC power; a *hybrid inverter* also has PV strings on its DC bus, so
//!   [COB-012] sets DC power and the AC side is whatever the sun leaves over.
//! * **`pcc`** — "hold the grid connection at zero". The setpoint is the power at the
//!   *point of common coupling* ([COB-021]) and the inverter works out its own number from
//!   what it measures there. This is what self-consumption optimisation actually wants,
//!   and it is why the inverter rather than the manager does the arithmetic: the inverter
//!   can react in milliseconds and a manager on a network cannot.
//! * **`auto`** — the inverter's own business logic. A mode a manager is told about and may
//!   not set ([COB-910/1], [COB-030/3]).
//!
//! Each [`Frame`] has a setpoint, a default, a failsafe value and constraints of its own. A
//! number that is right in one is wrong in the other: 0 W at the battery idles it, 0 W at the
//! grid connection has it follow the house. A manager may write the setpoint of the frame
//! that is not in force, and it applies once that frame is (§2.3).
//!
//! Everything here follows the **passive sign convention** ([COB-001/1]): positive is
//! consumption, negative is production. A setpoint of −3 000 W is discharging at three
//! kilowatts, and a caller that gets the sign wrong charges when it meant to discharge.
//! The crate-wide table is [Sign conventions](crate#sign-conventions).
//!
//! Every power here is the exact [`ScaledNumber`] that was written or configured — the
//! value an inverter applies is the value the manager sent, digit for digit, and
//! [`ScaledNumber::to_i64`] says whether it is a whole number of watts without a float in
//! sight. `watts()` is the `f64` view, for arithmetic that can afford one.
//!
//! # The safety story
//!
//! The same shape as LPC, for the same reason. The manager's heartbeat is due every sixty
//! seconds; two minutes without one and the inverter enters `failsafe`, where it is driven
//! by the failsafe setpoints and every control-mode setpoint is deactivated ([COB-913],
//! [COB-009/2]). It stays there for at least the Failsafe Duration Minimum — two to
//! twenty-four hours ([COB-044/1]) — and then gives up on the manager and runs on its own.
//!
//! # Over the wire
//!
//! [`InverterActor`] and [`CemActor`] run both sides on an
//! [`Engine`](crate::spine::Engine). The state machine alone is [`BatteryControl`]:
//!
//! ```
//! use core::time::Duration;
//! use eebus::model::ScaledNumber;
//! use eebus::usecases::cob::{
//!     BatteryControl, Bounds, CobConfig, CobState, ControlMode, EffectiveControl, Frame,
//!     InverterKind, SetpointWrite,
//! };
//!
//! // A hybrid inverter with a 5 kW battery behind a 15 kW connection. Without a manager it
//! // idles the battery in one frame, and holds the grid connection at zero in the other.
//! let mut inverter = BatteryControl::new(
//!     CobConfig::new(
//!         InverterKind::Hybrid,
//!         Duration::from_secs(2 * 3_600),
//!         Bounds::new(-5_000, 5_000),
//!         Bounds::new(-15_000, 15_000),
//!     ),
//!     Duration::ZERO,
//! );
//! assert_eq!(inverter.state(), CobState::Init);
//!
//! // The manager establishes control: a heartbeat, then the mode.
//! let mut now = Duration::from_secs(10);
//! inverter.on_heartbeat(now);
//! now += Duration::from_secs(1);
//! assert!(inverter.on_control_mode(ControlMode::Power, true, now).is_accepted());
//! assert_eq!(inverter.state(), CobState::PowerControl);
//!
//! // …and then charges the battery at 3 kW. Positive is consumption.
//! now += Duration::from_secs(1);
//! assert!(
//!     inverter
//!         .on_setpoint(Frame::Power, &SetpointWrite::active(3_000), true, now)
//!         .is_accepted()
//! );
//! assert_eq!(inverter.effective().watts(), Some(3_000.0));
//!
//! // Two minutes of silence and the failsafe applies. [COB-913]
//! inverter.handle_timeout(now + Duration::from_secs(121));
//! assert_eq!(inverter.state(), CobState::Failsafe);
//! assert_eq!(inverter.effective(), EffectiveControl::Failsafe(ScaledNumber::whole(0)));
//! ```

mod cem;
mod inverter;

pub use cem::{CemActor, CemEvent, InverterPeer, RequireError, locate_all};
pub use inverter::{InverterActor, InverterEvent, InverterFeatures};

use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use core::time::Duration;

use crate::codec::ElementTag;
use crate::model::{
    CmdData, DeviceConfigurationKeyId, DeviceConfigurationKeyName, DeviceConfigurationKeyValueData,
    DeviceConfigurationKeyValueDescriptionData, DeviceConfigurationKeyValueDescriptionListData,
    DeviceConfigurationKeyValueListData, DeviceConfigurationKeyValueType,
    DeviceConfigurationKeyValueValue, EntityType, ErrorNumber, FeatureType, Filter, FilterElements,
    FilterSelectors, Function, IntoScaled, Role, ScaledNumber, ScopeType, SetpointConstraintsData,
    SetpointConstraintsListData, SetpointData, SetpointDataElements, SetpointDescriptionData,
    SetpointDescriptionListData, SetpointId, SetpointListData, SetpointListDataSelectors,
    SetpointType, TimePeriodElements, UnitOfMeasurement,
};
use crate::spine::{LocalFeature, Operations};
use crate::usecases::descriptor::{ActorRole, FunctionUse, Scenario, Support, UseCaseDescriptor};
use crate::usecases::monitoring::functions::{
    CLIENT_CONFIGURATION_WRITES, SERVER_CONFIGURATION_WRITEABLE,
};

/// The version this implementation speaks.
pub const VERSION: &str = "1.0.0";

/// The `useCaseName` on the wire.
pub const NAME: &str = "controlOfBattery";

/// The actor an inverter announces itself as.
pub const INVERTER_ACTOR: &str = "Inverter";

/// The actor an energy manager announces itself as.
pub const CEM_ACTOR: &str = "CEM";

/// How often the energy manager sends its heartbeat: "at least every 60 seconds"
/// ([COB-008]).
///
/// The cadence, not the tolerance — [`HEARTBEAT_TIMEOUT`] is twice it. Reported by the
/// descriptors as
/// [`Delivery::Periodic`](crate::usecases::descriptor::Delivery::Periodic).
pub const HEARTBEAT_PERIOD: Duration = Duration::from_secs(60);

/// No heartbeat for this long moves the inverter into the failsafe state ([COB-913]).
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(120);

/// A write on the Active Control Mode counts only if a heartbeat arrived within this
/// window before it ([COB-495]).
pub const WRITE_WINDOW: Duration = Duration::from_secs(60);

/// Without a heartbeat *and* a following control-mode write within this time, an inverter
/// that has just restarted stops waiting and runs on its own ([COB-905], [COB-916]).
pub const SETTLE_TIMEOUT: Duration = Duration::from_secs(120);

/// The permitted range for the Failsafe Duration Minimum ([COB-044/1], [COB-044/3]).
pub const FAILSAFE_DURATION_RANGE: core::ops::RangeInclusive<Duration> =
    Duration::from_secs(2 * 3_600)..=Duration::from_secs(24 * 3_600);

/// The `setpointId` this implementation gives the setpoint of the `power` mode.
pub const POWER_SETPOINT_ID: SetpointId = SetpointId(1);

/// The `setpointId` this implementation gives the setpoint of the `pcc` mode.
pub const PCC_SETPOINT_ID: SetpointId = SetpointId(2);

/// The `keyId` of the Active Control Mode.
pub const CONTROL_MODE_KEY: DeviceConfigurationKeyId = DeviceConfigurationKeyId(1);

/// The `keyName` the Active Control Mode is published under (COB Table 20).
///
/// This is the fixed half — the element the specification pins — and what an energy
/// manager resolves an inverter's own `keyId` from.
pub const CONTROL_MODE_KEY_NAME: DeviceConfigurationKeyName =
    DeviceConfigurationKeyName::BatteryActiveControlMode;

/// The `keyId` of the `power` mode's default setpoint.
pub const DEFAULT_POWER_KEY: DeviceConfigurationKeyId = DeviceConfigurationKeyId(2);

/// The `keyId` of the `pcc` mode's default setpoint.
pub const DEFAULT_PCC_KEY: DeviceConfigurationKeyId = DeviceConfigurationKeyId(3);

/// The `keyId` of the `power` mode's failsafe setpoint.
pub const FAILSAFE_POWER_KEY: DeviceConfigurationKeyId = DeviceConfigurationKeyId(4);

/// The `keyId` of the `pcc` mode's failsafe setpoint.
pub const FAILSAFE_PCC_KEY: DeviceConfigurationKeyId = DeviceConfigurationKeyId(5);

/// The `keyId` of the Failsafe Duration Minimum.
pub const FAILSAFE_DURATION_KEY: DeviceConfigurationKeyId = DeviceConfigurationKeyId(6);

/// The `keyId` of the greatest charge power in the `pcc` mode.
pub const MAX_CHARGE_KEY: DeviceConfigurationKeyId = DeviceConfigurationKeyId(7);

/// The `keyId` of the greatest discharge power in the `pcc` mode.
pub const MAX_DISCHARGE_KEY: DeviceConfigurationKeyId = DeviceConfigurationKeyId(8);

/// What kind of machine is being controlled ([COB-970]).
///
/// It decides which setpoint the `power` control mode uses, and the two are not
/// interchangeable: a hybrid inverter's AC output is its battery's DC power *plus*
/// whatever the strings are producing, so telling it an AC number would not say what the
/// battery should do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InverterKind {
    /// A battery inverter: an AC side and a battery, and nothing else ([COB-970/3]).
    Battery,
    /// A hybrid inverter: a battery *and* PV strings on the same DC bus ([COB-970/2]).
    Hybrid,
}

/// The point at which a setpoint applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Frame {
    /// The battery itself: its AC or DC power, by [`InverterKind`].
    Power,
    /// The grid connection point.
    Pcc,
}

impl Frame {
    /// Both, in the order this implementation numbers them.
    pub const ALL: [Self; 2] = [Self::Power, Self::Pcc];

    /// The `setpointId` this implementation gives the frame's setpoint.
    pub const fn setpoint_id(self) -> SetpointId {
        match self {
            Self::Power => POWER_SETPOINT_ID,
            Self::Pcc => PCC_SETPOINT_ID,
        }
    }

    /// The `keyId` this implementation gives the frame's default setpoint.
    pub const fn default_key(self) -> DeviceConfigurationKeyId {
        match self {
            Self::Power => DEFAULT_POWER_KEY,
            Self::Pcc => DEFAULT_PCC_KEY,
        }
    }

    /// The `keyId` this implementation gives the frame's failsafe setpoint.
    pub const fn failsafe_key(self) -> DeviceConfigurationKeyId {
        match self {
            Self::Power => FAILSAFE_POWER_KEY,
            Self::Pcc => FAILSAFE_PCC_KEY,
        }
    }
}

/// How an energy manager is controlling the battery right now ([COB-031]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ControlMode {
    /// `power`: the setpoint is the battery's own power ([COB-011], [COB-012]).
    Power,
    /// `pcc`: the setpoint is the power at the grid connection point ([COB-021]).
    ///
    /// The inverter works out its own number from what it measures there, which is what
    /// self-consumption optimisation wants: the inverter reacts in milliseconds and an
    /// energy manager on a network cannot.
    Pcc,
    /// `auto`: the inverter's own business logic ([COB-031/3]).
    Auto,
}

impl ControlMode {
    /// The string that crosses the wire, as `value.string`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Power => "power",
            Self::Pcc => "pcc",
            Self::Auto => "auto",
        }
    }

    /// The frame whose setpoint this mode follows.
    pub const fn frame(self) -> Option<Frame> {
        match self {
            Self::Power => Some(Frame::Power),
            Self::Pcc => Some(Frame::Pcc),
            Self::Auto => None,
        }
    }

    /// Reads one off the wire.
    pub fn read(value: &str) -> Option<Self> {
        Some(match value {
            "power" => Self::Power,
            "pcc" => Self::Pcc,
            "auto" => Self::Auto,
            _ => return None,
        })
    }
}

/// The states of COB §2.4.2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CobState {
    /// Just (re)started: driven by the failsafe setpoints until the manager is heard from
    /// ([COB-901]).
    Init,
    /// Under control, in the `power` mode.
    PowerControl,
    /// Under control, in the `pcc` mode.
    PccControl,
    /// Under control, but running its own logic — the manager is heard from and is not
    /// setting a number ([COB-910/1]).
    AutoControl,
    /// Running its own logic with no manager at all ([COB-905]).
    AutoUncontrolled,
    /// The manager has gone quiet; the failsafe setpoints apply ([COB-913]).
    Failsafe,
}

impl CobState {
    /// The state's name as COB §2.4.2 writes it.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Init => "Init",
            Self::PowerControl => "Power Control State",
            Self::PccControl => "PCC Control State",
            Self::AutoControl => "Auto Control State",
            Self::AutoUncontrolled => "Auto Uncontrolled State",
            Self::Failsafe => "Failsafe State",
        }
    }

    /// Whether an energy manager is present and has established a mode.
    ///
    /// The states in which writes other than the Active Control Mode are evaluated (§2.3).
    pub const fn is_established(self) -> bool {
        matches!(
            self,
            Self::PowerControl | Self::PccControl | Self::AutoControl
        )
    }
}

impl core::fmt::Display for CobState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What is actually driving the inverter right now.
///
/// Four different things, and an application that treated them alike would misreport why
/// a battery is doing what it is doing — which, in a household that is being billed for
/// it, is the whole question.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EffectiveControl {
    /// The manager's setpoint, in watts, passive sign convention, exactly as written.
    Setpoint(ScaledNumber),
    /// The default setpoint, because the manager's is deactivated or expired ([COB-917]).
    Default(ScaledNumber),
    /// The failsafe setpoint, because the manager has gone quiet ([COB-913]).
    Failsafe(ScaledNumber),
    /// Nothing: the inverter is running its own logic.
    Autonomous,
}

impl EffectiveControl {
    /// The setpoint in watts, exactly, or [`None`] when the inverter is on its own.
    pub fn scaled(self) -> Option<ScaledNumber> {
        match self {
            Self::Setpoint(value) | Self::Default(value) | Self::Failsafe(value) => Some(value),
            Self::Autonomous => None,
        }
    }

    /// The setpoint in watts, or [`None`] when the inverter is on its own.
    pub fn watts(self) -> Option<f64> {
        self.scaled().and_then(|value| value.to_f64())
    }

    /// Whether the manager is the one deciding.
    pub fn is_controlled(self) -> bool {
        matches!(self, Self::Setpoint(_) | Self::Default(_))
    }
}

/// `3000 W (setpoint)`, `-500 W (default)`, `0 W (failsafe)`, `autonomous`.
impl core::fmt::Display for EffectiveControl {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Setpoint(value) => write!(f, "{value} W (setpoint)"),
            Self::Default(value) => write!(f, "{value} W (default)"),
            Self::Failsafe(value) => write!(f, "{value} W (failsafe)"),
            Self::Autonomous => f.write_str("autonomous"),
        }
    }
}

/// A write on a control-mode setpoint.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SetpointWrite {
    /// Whether the setpoint is in force ([COB-004/1]).
    pub is_active: bool,
    /// The setpoint in watts, exactly and in canonical form ([`ScaledNumber::canonical`]),
    /// passive sign convention: positive charges, negative discharges.
    pub value: ScaledNumber,
    /// How long the setpoint is valid ([COB-005/1]).
    ///
    /// The duration starts running when the write arrives, **whether or not the setpoint
    /// is activated** — the specification is explicit about that — and the setpoint is
    /// deactivated when it reaches zero ([COB-006/1]).
    pub duration: Option<Duration>,
}

impl SetpointWrite {
    /// An activated setpoint without a duration, passive sign convention: positive
    /// charges, negative discharges.
    ///
    /// Takes whatever the caller holds ([`IntoScaled`]): whole watts, an exact
    /// [`ScaledNumber`], or an `f64` kept to a milliwatt. NaN and ±∞ become an absent
    /// value, which the inverter refuses as [`NackReason::NotFinite`].
    ///
    /// ```
    /// use eebus::model::ScaledNumber;
    /// use eebus::usecases::cob::SetpointWrite;
    ///
    /// let discharge = SetpointWrite::active(ScaledNumber::new(-25_005, -1));
    /// assert_eq!(discharge, SetpointWrite::active(-2_500.5));
    /// assert_eq!(discharge.to_string(), "-2500.5 W");
    /// assert_eq!(SetpointWrite::active(4_000).scaled().to_i64(), Some(4_000));
    /// ```
    pub fn active(watts: impl IntoScaled) -> Self {
        Self {
            is_active: true,
            value: watts.into_scaled().canonical(),
            duration: None,
        }
    }

    /// An activated setpoint valid for `duration`.
    pub fn active_for(watts: impl IntoScaled, duration: Duration) -> Self {
        Self {
            duration: Some(duration),
            ..Self::active(watts)
        }
    }

    /// A deactivated setpoint, which hands the inverter back to its default.
    pub fn deactivated() -> Self {
        Self {
            is_active: false,
            value: ScaledNumber::whole(0),
            duration: None,
        }
    }

    /// The setpoint in watts; NaN when the value is absent or not representable.
    pub fn watts(&self) -> f64 {
        self.value.to_f64().unwrap_or(f64::NAN)
    }

    /// The setpoint in watts, exactly.
    pub fn scaled(&self) -> ScaledNumber {
        self.value
    }
}

/// `-2500.5 W`, `-2500.5 W for 900 s`, `deactivated`.
impl core::fmt::Display for SetpointWrite {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        crate::usecases::limitation::fmt_write(f, self.is_active, self.value, self.duration)
    }
}

/// Whether `value` is a quantity at all: present and representable.
fn is_quantity(value: &ScaledNumber) -> bool {
    value.to_f64().is_some()
}

/// What a write was answered with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WriteOutcome {
    /// Accepted: `ACK` ([COB-002/1]).
    Accepted,
    /// Refused: `NACK` ([COB-003/1]). The old setpoint stands.
    Rejected(NackReason),
}

impl WriteOutcome {
    /// True for an acceptance.
    pub fn is_accepted(self) -> bool {
        matches!(self, Self::Accepted)
    }

    /// The SPINE `errorNumber` this outcome is reported with.
    pub fn error_number(self) -> ErrorNumber {
        match self {
            Self::Accepted => ErrorNumber::None,
            Self::Rejected(_) => ErrorNumber::CommandRejected,
        }
    }
}

/// Why a write was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NackReason {
    /// The inverter cannot apply the value.
    #[error("the inverter cannot apply this setpoint")]
    CannotApply,
    /// The value is absent, or not a representable number.
    #[error("the setpoint is not a finite value")]
    NotFinite,
    /// A failsafe duration below two hours, or above what the inverter accepts at most
    /// ([COB-044/3], [COB-044/4]).
    #[error("the failsafe duration minimum is out of range")]
    DurationOutOfRange,
    /// A write that arrived without a recent heartbeat ([COB-495]).
    #[error("no heartbeat within the last 60 seconds")]
    NoRecentHeartbeat,
    /// Something else written before the Active Control Mode.
    ///
    /// §2.3: the heartbeat comes first, then the mode, and only then anything else.
    #[error("the active control mode has not been established")]
    ModeNotEstablished,
    /// A manager asked for `auto`, which only the inverter chooses ([COB-030/3]).
    #[error("only the inverter may choose the control mode `auto`")]
    AutoNotPermitted,
    /// The value is outside what the inverter publishes that it accepts ([COB-980]), or is
    /// a negative maximum ([COB-001/2]).
    #[error("the value is outside the inverter's constraints")]
    OutOfBounds,
    /// The write names a setpoint or a key this inverter does not serve, or none.
    #[error("the write names no value of this inverter")]
    UnknownDataPoint,
    /// A default setpoint, which a manager may not change ([COB-030/2]).
    #[error("only the inverter may change its default setpoints")]
    NotChangeable,
    /// The engine could not store it, so the manager was answered with an error.
    #[error("the write could not be stored")]
    NotStored,
}

/// What an inverter accepts as the setpoint of one frame ([COB-980]), in watts, passive sign
/// convention.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds {
    /// The lowest: how much it can discharge, or feed in.
    pub min: ScaledNumber,
    /// The highest.
    pub max: ScaledNumber,
    /// The step, where only some values can be followed. The inverter rounds to it.
    pub step: Option<ScaledNumber>,
}

impl Bounds {
    /// From the lowest setpoint, which is negative, to the highest.
    pub fn new(min: impl IntoScaled, max: impl IntoScaled) -> Self {
        Self {
            min: min.into_scaled().canonical(),
            max: max.into_scaled().canonical(),
            step: None,
        }
    }

    /// Declares the step.
    #[must_use]
    pub fn with_step(mut self, step: impl IntoScaled) -> Self {
        self.step = Some(step.into_scaled().canonical());
        self
    }

    fn contain(&self, value: &ScaledNumber) -> bool {
        match (value.to_f64(), self.min.to_f64(), self.max.to_f64()) {
            (Some(value), Some(min), Some(max)) => value >= min && value <= max,
            _ => false,
        }
    }
}

/// What an inverter is set up with for one frame, in watts, exactly.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameConfig {
    /// Applied while the manager's setpoint is deactivated ([COB-032] to [COB-034]).
    pub default: ScaledNumber,
    /// Applied while the manager is not to be relied on ([COB-041] to [COB-043]).
    pub failsafe: ScaledNumber,
    /// What a setpoint may be.
    pub bounds: Bounds,
}

/// How this inverter is set up.
#[derive(Clone, Debug, PartialEq)]
pub struct CobConfig {
    /// Which setpoint the `power` mode uses.
    pub kind: InverterKind,
    /// The Failsafe Duration Minimum ([COB-044]), between two and twenty-four hours.
    pub failsafe_duration: Duration,
    /// The longest Failsafe Duration Minimum a manager may set, twenty-four hours unless
    /// said otherwise ([COB-044/4]).
    pub failsafe_duration_max: Duration,
    /// The Active Control Mode last in force, which selects the failsafe setpoint after a
    /// restart ([COB-901]).
    pub control_mode: ControlMode,
    /// The most the battery may charge at in the `pcc` mode, positive ([COB-022], [COB-024]).
    pub max_charge: ScaledNumber,
    /// The most it may discharge at, positive as well ([COB-023], [COB-025]).
    pub max_discharge: ScaledNumber,
    frames: [FrameConfig; 2],
}

impl CobConfig {
    /// A configuration with everything that has no safe default: what the battery and the
    /// grid connection can take.
    ///
    /// Defaults and failsafe values start at nought, which idles the battery in one frame and
    /// holds the grid connection at zero in the other. The charge and discharge maxima start
    /// at the battery's own, and the Active Control Mode at `pcc` ([COB-903]).
    pub fn new(
        kind: InverterKind,
        failsafe_duration: Duration,
        power: Bounds,
        pcc: Bounds,
    ) -> Self {
        let zero = ScaledNumber::whole(0);
        let magnitude = |value: ScaledNumber, sign: f64| {
            value
                .to_f64()
                .and_then(|watts| ScaledNumber::from_f64((watts * sign).max(0.0), 3))
                .unwrap_or(zero)
        };
        Self {
            kind,
            failsafe_duration,
            failsafe_duration_max: *FAILSAFE_DURATION_RANGE.end(),
            control_mode: ControlMode::Pcc,
            max_charge: magnitude(power.max, 1.0),
            max_discharge: magnitude(power.min, -1.0),
            frames: [power, pcc].map(|bounds| FrameConfig {
                default: zero,
                failsafe: zero,
                bounds,
            }),
        }
    }

    /// What is set up for one frame.
    pub fn frame(&self, frame: Frame) -> &FrameConfig {
        &self.frames[frame as usize]
    }

    fn frame_mut(&mut self, frame: Frame) -> &mut FrameConfig {
        &mut self.frames[frame as usize]
    }

    /// Sets a frame's failsafe setpoint, in watts ([`IntoScaled`]).
    #[must_use]
    pub fn with_failsafe(mut self, frame: Frame, watts: impl IntoScaled) -> Self {
        self.frame_mut(frame).failsafe = watts.into_scaled().canonical();
        self
    }

    /// Sets a frame's default setpoint, in watts ([`IntoScaled`]).
    #[must_use]
    pub fn with_default(mut self, frame: Frame, watts: impl IntoScaled) -> Self {
        self.frame_mut(frame).default = watts.into_scaled().canonical();
        self
    }

    /// Refuses a longer Failsafe Duration Minimum than this ([COB-044/4]).
    ///
    /// Kept between what is configured and twenty-four hours, as the rule asks.
    #[must_use]
    pub fn with_failsafe_duration_max(mut self, max: Duration) -> Self {
        self.failsafe_duration_max = max
            .max(self.failsafe_duration)
            .min(*FAILSAFE_DURATION_RANGE.end());
        self
    }

    /// Restores the Active Control Mode that was in force before a restart.
    #[must_use]
    pub fn with_control_mode(mut self, mode: ControlMode) -> Self {
        self.control_mode = mode;
        self
    }

    /// The `keyName` of a frame's default setpoint on this machine.
    pub fn default_key_name(&self, frame: Frame) -> DeviceConfigurationKeyName {
        match (frame, self.kind) {
            (Frame::Pcc, _) => DeviceConfigurationKeyName::DefaultPccPower,
            (_, InverterKind::Battery) => DeviceConfigurationKeyName::DefaultAcPower,
            (_, InverterKind::Hybrid) => DeviceConfigurationKeyName::DefaultDcPower,
        }
    }

    /// The `keyName` of a frame's failsafe setpoint on this machine.
    pub fn failsafe_key_name(&self, frame: Frame) -> DeviceConfigurationKeyName {
        match (frame, self.kind) {
            (Frame::Pcc, _) => DeviceConfigurationKeyName::FailsafePccPowerSetpoint,
            (_, InverterKind::Battery) => DeviceConfigurationKeyName::FailsafeAcPowerSetpoint,
            (_, InverterKind::Hybrid) => DeviceConfigurationKeyName::FailsafeDcPowerSetpoint,
        }
    }

    /// The `keyName`s of the greatest charge and discharge power on this machine.
    pub fn maximum_key_names(&self) -> [DeviceConfigurationKeyName; 2] {
        match self.kind {
            InverterKind::Battery => [
                DeviceConfigurationKeyName::MaxAcChargePower,
                DeviceConfigurationKeyName::MaxAcDischargePower,
            ],
            InverterKind::Hybrid => [
                DeviceConfigurationKeyName::MaxDcChargePower,
                DeviceConfigurationKeyName::MaxDcDischargePower,
            ],
        }
    }

    /// The `scopeType` of a frame's setpoint ([COB-011], [COB-012], [COB-021]).
    pub const fn scope(&self, frame: Frame) -> ScopeType {
        match (frame, self.kind) {
            (Frame::Pcc, _) => ScopeType::PccPower,
            (_, InverterKind::Battery) => ScopeType::BatteryAcPower,
            (_, InverterKind::Hybrid) => ScopeType::BatteryDcPower,
        }
    }
}

/// One thing a manager can change on an inverter: what a [`CemActor`] requires and what an
/// [`InverterActor`] is asked to accept.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    /// The Active Control Mode ([COB-031]).
    ControlMode(ControlMode),
    /// The setpoint of a frame ([COB-011], [COB-012], [COB-021]).
    Setpoint(Frame, SetpointWrite),
    /// The most the battery may charge at in the `pcc` mode, positive ([COB-022], [COB-024]).
    MaxCharge(ScaledNumber),
    /// The most it may discharge at, positive as well ([COB-023], [COB-025]).
    MaxDischarge(ScaledNumber),
    /// The failsafe setpoint of a frame ([COB-041] to [COB-043]).
    Failsafe(Frame, ScaledNumber),
    /// The Failsafe Duration Minimum ([COB-044]).
    FailsafeDuration(Duration),
}

impl Change {
    /// What it changes, in the order the changes of one manager go out once it is in control:
    /// the mode last, so that a frame comes into force with its new setpoint.
    const fn slot(&self) -> u8 {
        match self {
            Self::MaxCharge(_) => 0,
            Self::MaxDischarge(_) => 1,
            Self::Failsafe(Frame::Power, _) => 2,
            Self::Failsafe(Frame::Pcc, _) => 3,
            Self::FailsafeDuration(_) => 4,
            Self::Setpoint(Frame::Power, _) => 5,
            Self::Setpoint(Frame::Pcc, _) => 6,
            Self::ControlMode(_) => 7,
        }
    }
}

/// The manager's setpoint for one frame.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Held {
    write: SetpointWrite,
    /// When its duration runs out.
    expiry: Option<Duration>,
}

/// The Inverter actor of Control of Battery.
///
/// The state machine of §2.4, driven the same way as everything else in this crate: give
/// it a monotonic instant and tell it what happened.
#[derive(Clone, Debug)]
pub struct BatteryControl {
    config: CobConfig,
    state: CobState,
    /// The manager's setpoints, by [`Frame`].
    setpoints: [Option<Held>; 2],
    last_heartbeat: Option<Duration>,
    entered_state_at: Duration,
    /// When a heartbeat arrived in a state waiting for a control-mode write to follow.
    awaiting_mode_since: Option<Duration>,
}

impl BatteryControl {
    /// Starts in `Init`, driven by the failsafe setpoints ([COB-901]).
    pub fn new(config: CobConfig, now: Duration) -> Self {
        Self {
            config,
            state: CobState::Init,
            setpoints: [None; 2],
            last_heartbeat: None,
            entered_state_at: now,
            awaiting_mode_since: None,
        }
    }

    /// The current state.
    pub fn state(&self) -> CobState {
        self.state
    }

    /// The configuration.
    pub fn config(&self) -> &CobConfig {
        &self.config
    }

    /// The Active Control Mode, as published ([COB-031]).
    ///
    /// Not the same as the [`state`](Self::state): in `Init` and `Failsafe` it is the mode
    /// last in force, which says whose failsafe setpoint applies.
    pub fn control_mode(&self) -> ControlMode {
        self.config.control_mode
    }

    /// The manager's setpoint for a frame, if one has been accepted.
    pub fn setpoint(&self, frame: Frame) -> Option<SetpointWrite> {
        self.setpoints[frame as usize].map(|held| held.write)
    }

    /// What is actually driving the inverter right now.
    pub fn effective(&self) -> EffectiveControl {
        match (self.state, self.config.control_mode.frame()) {
            // In `auto`, the grid connection's (§2.6.4.1).
            (CobState::Init | CobState::Failsafe, frame) => {
                EffectiveControl::Failsafe(self.config.frame(frame.unwrap_or(Frame::Pcc)).failsafe)
            }
            (CobState::PowerControl | CobState::PccControl, Some(frame)) => {
                match self.setpoint(frame) {
                    Some(setpoint) if setpoint.is_active => {
                        EffectiveControl::Setpoint(setpoint.value)
                    }
                    // [COB-917]: a number, and not "do nothing".
                    _ => EffectiveControl::Default(self.config.frame(frame).default),
                }
            }
            _ => EffectiveControl::Autonomous,
        }
    }

    /// The most the battery may charge and discharge at, both positive, while it follows the
    /// grid connection. [`None`] in every other state, where neither applies (§2.1.2.2).
    pub fn battery_maxima(&self) -> Option<(ScaledNumber, ScaledNumber)> {
        (self.state == CobState::PccControl)
            .then_some((self.config.max_charge, self.config.max_discharge))
    }

    /// Whether a frame's setpoint is activated, which is what `setpointListData` reports
    /// ([COB-009]). It stays activated while another mode is in force.
    pub fn is_setpoint_active(&self, frame: Frame) -> bool {
        self.setpoint(frame)
            .is_some_and(|setpoint| setpoint.is_active)
    }

    /// Records a heartbeat from the energy manager.
    ///
    /// **A heartbeat on its own never establishes control**, exactly as in LPC: it opens
    /// the sixty-second window in which a write on the Active Control Mode counts, and
    /// nothing more ([COB-495]).
    pub fn on_heartbeat(&mut self, now: Duration) {
        self.last_heartbeat = Some(now);
        if matches!(self.state, CobState::Failsafe | CobState::AutoUncontrolled)
            && self.awaiting_mode_since.is_none()
        {
            self.awaiting_mode_since = Some(now);
        }
    }

    /// Applies a write on the Active Control Mode ([COB-031]).
    ///
    /// `accepted` is the inverter's own answer to "can I run in this mode?", which only
    /// the inverter can give. `auto` is refused whatever it says ([COB-030/3]).
    ///
    /// A refusal leaves the mode as it is ([COB-906]), except in `Init` and `Failsafe`: a
    /// manager that has been heard from ends those either way, and the inverter then runs its
    /// own logic with the manager present ([COB-904/3], [COB-914/3]).
    pub fn on_control_mode(
        &mut self,
        mode: ControlMode,
        accepted: bool,
        now: Duration,
    ) -> WriteOutcome {
        self.handle_timeout(now);

        if !self.state.is_established() && !self.heartbeat_is_recent(now) {
            return WriteOutcome::Rejected(NackReason::NoRecentHeartbeat);
        }
        self.awaiting_mode_since = None;

        let refusal = match mode.frame() {
            None => NackReason::AutoNotPermitted,
            Some(_) if !accepted => NackReason::CannotApply,
            Some(frame) => {
                self.take_control(frame, now);
                return WriteOutcome::Accepted;
            }
        };
        if matches!(self.state, CobState::Init | CobState::Failsafe) {
            self.enter(CobState::AutoControl, now);
        }
        WriteOutcome::Rejected(refusal)
    }

    /// The inverter deciding for itself, while the manager is still there ([COB-910/1]).
    ///
    /// Does nothing, and returns `false`, outside the two controlled states.
    pub fn go_autonomous(&mut self, now: Duration) -> bool {
        let controlled = matches!(self.state, CobState::PowerControl | CobState::PccControl);
        if controlled {
            self.enter(CobState::AutoControl, now);
        }
        controlled
    }

    /// The inverter handing itself back to the manager ([COB-910/2]).
    ///
    /// What it SHOULD do once its reason for [`go_autonomous`](Self::go_autonomous) has
    /// passed. Does nothing, and returns `false`, outside `Auto Control`.
    pub fn resume(&mut self, frame: Frame, now: Duration) -> bool {
        let autonomous = self.state == CobState::AutoControl;
        if autonomous {
            self.take_control(frame, now);
        }
        autonomous
    }

    fn take_control(&mut self, frame: Frame, now: Duration) {
        self.enter(
            match frame {
                Frame::Power => CobState::PowerControl,
                Frame::Pcc => CobState::PccControl,
            },
            now,
        );
    }

    /// Applies a write on a frame's setpoint ([COB-011], [COB-012], [COB-021]).
    ///
    /// `accepted` is the inverter's own answer. A refusal leaves the old setpoint standing
    /// ([COB-003/1]). The setpoint of a frame that is not in force is stored, and applies
    /// once it is (§2.3).
    pub fn on_setpoint(
        &mut self,
        frame: Frame,
        write: &SetpointWrite,
        accepted: bool,
        now: Duration,
    ) -> WriteOutcome {
        self.handle_timeout(now);
        if let Err(refusal) = self.evaluable(&write.value) {
            return WriteOutcome::Rejected(refusal);
        }
        // Table 35: a deactivated setpoint's value is ignored.
        if write.is_active && !self.config.frame(frame).bounds.contain(&write.value) {
            return WriteOutcome::Rejected(NackReason::OutOfBounds);
        }
        if !accepted {
            return WriteOutcome::Rejected(NackReason::CannotApply);
        }

        self.setpoints[frame as usize] = Some(Held {
            write: SetpointWrite {
                value: write.value.canonical(),
                is_active: write.is_active && write.duration != Some(Duration::ZERO),
                ..*write
            },
            // [COB-005/1]: the duration starts running on receipt, whether or not the
            // setpoint is activated.
            expiry: write.duration.map(|duration| now.saturating_add(duration)),
        });
        WriteOutcome::Accepted
    }

    /// Applies one change a manager asks for. `accepted` is the inverter's own answer.
    pub fn apply(&mut self, change: &Change, accepted: bool, now: Duration) -> WriteOutcome {
        let mut next = self.clone();
        let outcome = match *change {
            Change::ControlMode(mode) => return self.on_control_mode(mode, accepted, now),
            Change::Setpoint(frame, write) => {
                return self.on_setpoint(frame, &write, accepted, now);
            }
            Change::MaxCharge(value) => next.on_max_charge(value, now),
            Change::MaxDischarge(value) => next.on_max_discharge(value, now),
            Change::Failsafe(frame, value) => next.on_failsafe_setpoint(frame, value, now),
            Change::FailsafeDuration(duration) => next.on_failsafe_duration(duration, now),
        };
        if outcome.is_accepted() && !accepted {
            self.handle_timeout(now);
            return WriteOutcome::Rejected(NackReason::CannotApply);
        }
        *self = next;
        outcome
    }

    /// Applies a write on the Failsafe Duration Minimum ([COB-044]).
    ///
    /// One above the inverter's maximum is refused, and the maximum is what applies
    /// afterwards ([COB-044/5]).
    pub fn on_failsafe_duration(&mut self, duration: Duration, now: Duration) -> WriteOutcome {
        self.handle_timeout(now);
        if !self.state.is_established() {
            return WriteOutcome::Rejected(NackReason::ModeNotEstablished);
        }
        let max = self.config.failsafe_duration_max;
        if duration > max {
            self.config.failsafe_duration = max;
        }
        if duration > max || duration < *FAILSAFE_DURATION_RANGE.start() {
            return WriteOutcome::Rejected(NackReason::DurationOutOfRange);
        }
        self.config.failsafe_duration = duration;
        WriteOutcome::Accepted
    }

    /// Applies a write on a frame's failsafe setpoint ([COB-041] to [COB-043]), exactly as
    /// written — read it with [`read_configured_power`].
    pub fn on_failsafe_setpoint(
        &mut self,
        frame: Frame,
        value: ScaledNumber,
        now: Duration,
    ) -> WriteOutcome {
        self.handle_timeout(now);
        if let Err(refusal) = self.evaluable(&value) {
            return WriteOutcome::Rejected(refusal);
        }
        if !self.config.frame(frame).bounds.contain(&value) {
            return WriteOutcome::Rejected(NackReason::OutOfBounds);
        }
        self.config.frame_mut(frame).failsafe = value.canonical();
        WriteOutcome::Accepted
    }

    /// Applies a write on the greatest charge power ([COB-022], [COB-024]).
    pub fn on_max_charge(&mut self, value: ScaledNumber, now: Duration) -> WriteOutcome {
        self.on_maximum(value, now, |config| &mut config.max_charge)
    }

    /// Applies a write on the greatest discharge power ([COB-023], [COB-025]).
    pub fn on_max_discharge(&mut self, value: ScaledNumber, now: Duration) -> WriteOutcome {
        self.on_maximum(value, now, |config| &mut config.max_discharge)
    }

    fn on_maximum(
        &mut self,
        value: ScaledNumber,
        now: Duration,
        field: impl Fn(&mut CobConfig) -> &mut ScaledNumber,
    ) -> WriteOutcome {
        self.handle_timeout(now);
        if let Err(refusal) = self.evaluable(&value) {
            return WriteOutcome::Rejected(refusal);
        }
        if value.to_f64().is_none_or(|watts| watts < 0.0) {
            return WriteOutcome::Rejected(NackReason::OutOfBounds);
        }
        *field(&mut self.config) = value.canonical();
        WriteOutcome::Accepted
    }

    /// Whether a write of a power is evaluated at all, in this state and with this value.
    fn evaluable(&self, value: &ScaledNumber) -> Result<(), NackReason> {
        if !self.state.is_established() {
            Err(NackReason::ModeNotEstablished)
        } else if !is_quantity(value) {
            Err(NackReason::NotFinite)
        } else {
            Ok(())
        }
    }

    /// Advances the timers.
    pub fn handle_timeout(&mut self, now: Duration) {
        // [COB-913]: no heartbeat for 120 seconds, from any controlled state.
        if self.state.is_established()
            && now.saturating_sub(self.last_heartbeat.unwrap_or(self.entered_state_at))
                >= HEARTBEAT_TIMEOUT
        {
            // [COB-009/2]: every control-mode setpoint is deactivated on the way in.
            self.setpoints = [None; 2];
            self.enter(CobState::Failsafe, now);
            return;
        }

        // [COB-006/1]: an expired duration deactivates the setpoint. The state does not
        // change — the manager is still in control, and the default applies.
        for held in self.setpoints.iter_mut().flatten() {
            if held.expiry.is_some_and(|expiry| now >= expiry) {
                held.write.is_active = false;
            }
        }

        match self.state {
            // [COB-905]: nothing heard in the settle window after a restart.
            CobState::Init if now.saturating_sub(self.entered_state_at) >= SETTLE_TIMEOUT => {
                self.enter(CobState::AutoUncontrolled, now);
            }
            CobState::Failsafe => {
                // [COB-915]: the Failsafe Duration Minimum ran out. [COB-916]: heartbeats
                // resumed but no control-mode write followed.
                let minimum_elapsed =
                    now.saturating_sub(self.entered_state_at) >= self.config.failsafe_duration;
                let heard_but_not_controlling = self
                    .awaiting_mode_since
                    .is_some_and(|since| now.saturating_sub(since) >= SETTLE_TIMEOUT);
                if minimum_elapsed || heard_but_not_controlling {
                    self.enter(CobState::AutoUncontrolled, now);
                }
            }
            _ => {}
        }
    }

    /// When [`handle_timeout`](Self::handle_timeout) should next be called.
    ///
    /// # Invariant
    ///
    /// [`None`] is returned in exactly one state, [`CobState::AutoUncontrolled`], where
    /// nothing is pending. Everywhere else a deadline is due and the answer is [`Some`] —
    /// which matters, because a caller that waits on this value would otherwise never
    /// reach the failsafe of [COB-913].
    pub fn poll_timeout(&self) -> Option<Duration> {
        let mut next: Option<Duration> = None;
        let mut consider = |deadline: Duration| {
            next = Some(next.map_or(deadline, |current: Duration| current.min(deadline)));
        };

        match self.state {
            CobState::PowerControl | CobState::PccControl | CobState::AutoControl => {
                consider(self.last_heartbeat.unwrap_or(self.entered_state_at) + HEARTBEAT_TIMEOUT);
                for held in self.setpoints.iter().flatten() {
                    if let Some(expiry) = held.expiry.filter(|_| held.write.is_active) {
                        consider(expiry);
                    }
                }
            }
            CobState::Init => consider(self.entered_state_at + SETTLE_TIMEOUT),
            CobState::Failsafe => {
                consider(self.entered_state_at + self.config.failsafe_duration);
                if let Some(since) = self.awaiting_mode_since {
                    consider(since + SETTLE_TIMEOUT);
                }
            }
            CobState::AutoUncontrolled => {}
        }
        next
    }

    fn heartbeat_is_recent(&self, now: Duration) -> bool {
        self.last_heartbeat
            .is_some_and(|hb| now.saturating_sub(hb) < WRITE_WINDOW)
    }

    fn enter(&mut self, state: CobState, now: Duration) {
        if self.state == state {
            return;
        }
        self.state = state;
        // `Init` and `Failsafe` keep the mode, which selects their failsafe setpoint.
        self.config.control_mode = match state {
            CobState::PowerControl => ControlMode::Power,
            CobState::PccControl => ControlMode::Pcc,
            CobState::AutoControl | CobState::AutoUncontrolled => ControlMode::Auto,
            CobState::Init | CobState::Failsafe => self.config.control_mode,
        };
        self.entered_state_at = now;
        self.awaiting_mode_since = None;
    }
}

impl crate::usecases::signals::Signals for BatteryControl {
    /// What a tester reads off an inverter.
    fn signals(&self, _: ()) -> crate::usecases::signals::SignalSet {
        use crate::usecases::signals::{Signal, SignalSet, SignalValue};
        use alloc::borrow::Cow;

        let watts = |name, value: Option<ScaledNumber>| {
            Signal::new(
                name,
                SignalValue::number(value.and_then(|watts| watts.to_f64())),
            )
            .in_unit("W")
        };
        let setpoint = |frame| {
            self.setpoint(frame)
                .filter(|setpoint| setpoint.is_active)
                .map(|setpoint| setpoint.value)
        };
        let failsafe = |frame| Some(self.config.frame(frame).failsafe);

        SignalSet::new()
            .with(Signal::new(
                "cob:state",
                SignalValue::Text(Cow::Borrowed(self.state.as_str())),
            ))
            .with(Signal::new(
                "cob:controlMode",
                SignalValue::Text(Cow::Borrowed(self.control_mode().as_str())),
            ))
            .with(watts("cob:effective", self.effective().scaled()))
            .with(watts("cob:powerSetpoint", setpoint(Frame::Power)))
            .with(watts("cob:pccSetpoint", setpoint(Frame::Pcc)))
            .with(watts("cob:powerFailsafe", failsafe(Frame::Power)))
            .with(watts("cob:pccFailsafe", failsafe(Frame::Pcc)))
            .with(Signal::new(
                "cob:failsafeDuration",
                SignalValue::Seconds(self.config.failsafe_duration.as_secs_f64()),
            ))
            .with(Signal::new(
                "cob:lastHeartbeat",
                SignalValue::seconds(self.last_heartbeat),
            ))
            .with(Signal::new(
                "cob:nextDeadline",
                SignalValue::seconds(self.poll_timeout()),
            ))
    }
}

// ---- what the inverter publishes ---------------------------------------------------

/// Builds the `Setpoint` feature scenarios 1 and 2 are served from.
///
/// Writes are deferred: whether a setpoint can be applied is the inverter's decision, and
/// that decision is the acknowledgement.
pub fn setpoint_feature(address: u32) -> LocalFeature {
    LocalFeature::new(address, FeatureType::Setpoint, Role::Server)
        .with_deferred_writes()
        .with_function(Function::SetpointDescriptionListData, Operations::read())
        .with_function(Function::SetpointConstraintsListData, Operations::read())
        .with_function(Function::SetpointListData, Operations::read_write())
}

/// Builds the `DeviceConfiguration` feature scenarios 2, 3 and 4 are served from.
pub fn device_configuration_feature(address: u32) -> LocalFeature {
    LocalFeature::new(address, FeatureType::DeviceConfiguration, Role::Server)
        .with_deferred_writes()
        .with_function(
            Function::DeviceConfigurationKeyValueDescriptionListData,
            Operations::read(),
        )
        .with_function(
            Function::DeviceConfigurationKeyValueListData,
            Operations::read_write(),
        )
}

/// Builds the `DeviceDiagnosis` feature that carries the heartbeat (scenario 5).
///
/// Both actors serve one: the inverter beats for the manager as well ([COB-052]). Drive it
/// with a [`HeartbeatProducer`](crate::spine::HeartbeatProducer) of
/// [`HEARTBEAT_PERIOD`].
pub fn device_diagnosis_feature(address: u32) -> LocalFeature {
    LocalFeature::new(address, FeatureType::DeviceDiagnosis, Role::Server)
        .with_function(Function::DeviceDiagnosisHeartbeatData, Operations::read())
}

/// Builds the client-role `DeviceDiagnosis` feature an inverter subscribes to its manager's
/// heartbeat from: SPINE §5.3.6 runs a subscription from a client feature.
pub fn device_diagnosis_client_feature(address: u32) -> LocalFeature {
    LocalFeature::new(address, FeatureType::DeviceDiagnosis, Role::Client)
}

/// The descriptions of both setpoints (Table 33).
pub fn setpoint_descriptions(config: &CobConfig) -> CmdData {
    CmdData::SetpointDescriptionListData(SetpointDescriptionListData {
        setpoint_description_data: Some(
            Frame::ALL
                .iter()
                .map(|frame| SetpointDescriptionData {
                    setpoint_id: Some(frame.setpoint_id()),
                    setpoint_type: Some(SetpointType::ValueAbsolute),
                    unit: Some(UnitOfMeasurement::W),
                    scope_type: Some(config.scope(*frame)),
                    ..Default::default()
                })
                .collect(),
        ),
    })
}

/// What both setpoints may be (Table 34).
pub fn setpoint_constraints(config: &CobConfig) -> CmdData {
    CmdData::SetpointConstraintsListData(SetpointConstraintsListData {
        setpoint_constraints_data: Some(
            Frame::ALL
                .iter()
                .map(|frame| {
                    let bounds = config.frame(*frame).bounds;
                    SetpointConstraintsData {
                        setpoint_id: Some(frame.setpoint_id()),
                        setpoint_range_min: Some(bounds.min),
                        setpoint_range_max: Some(bounds.max),
                        setpoint_step_size: bounds.step,
                    }
                })
                .collect(),
        ),
    })
}

/// Both setpoints, as `setpointListData` (Table 35).
///
/// A setpoint with a duration carries what is left of it at `now`: a later partial write that
/// leaves `endTime` out keeps the one that is running (§3.4.1.4).
pub fn setpoint_data(control: &BatteryControl, now: Duration) -> CmdData {
    CmdData::SetpointListData(SetpointListData {
        setpoint_data: Some(
            Frame::ALL
                .iter()
                .map(|frame| SetpointData {
                    setpoint_id: Some(frame.setpoint_id()),
                    is_setpoint_changeable: Some(true),
                    is_setpoint_active: Some(control.is_setpoint_active(*frame)),
                    value: Some(
                        control
                            .setpoint(*frame)
                            .map_or(ScaledNumber::whole(0), |setpoint| setpoint.value),
                    ),
                    time_period: control.setpoints[*frame as usize]
                        .and_then(|held| held.expiry?.checked_sub(now))
                        .filter(|left| !left.is_zero())
                        .map(end_time),
                    ..Default::default()
                })
                .collect(),
        ),
    })
}

/// Reads one setpoint out of a `setpointListData` payload.
///
/// `id` is the identifier on the device the payload belongs to: [`Frame::setpoint_id`] on an
/// inverter built with this crate. An inverter asks for each frame its write names.
///
/// **Give this the resolved state, not a partial update** — the same rule as everywhere
/// else in this crate: an absent `isSetpointActive` reads as *not active*, which is right
/// for a complete value and wrong for a fragment.
pub fn read_setpoint_write(data: &CmdData, id: SetpointId) -> Option<SetpointWrite> {
    let CmdData::SetpointListData(list) = data else {
        return None;
    };
    let entry = list
        .setpoint_data
        .as_ref()?
        .iter()
        .find(|e| e.setpoint_id == Some(id))?;

    // Exactly as written: a value that is not a representable number is a broken write
    // (NACK), never a substituted zero. Only an absent value — a deactivation carries
    // none — reads as zero.
    let value = match entry.value {
        Some(value) if is_quantity(&value) => value.canonical(),
        Some(_) => return None,
        None => ScaledNumber::whole(0),
    };
    // §3.1.8.2, in the same words LPC uses: "Durations used within this Use Case SHALL be
    // presented as relative times. The same holds for the `endTime` Element used for the
    // validity duration ([COB-005/1])". A present `endTime` that is not a duration is a
    // broken write, and reading it as [`None`] would mean "no duration" — a setpoint meant
    // to expire applied until something else replaced it. Refusing produces a NACK.
    let duration = match entry.time_period.as_ref().and_then(|p| p.end_time.as_ref()) {
        Some(end_time) => Some(end_time.as_duration()?),
        None => None,
    };

    Some(SetpointWrite {
        is_active: entry.is_setpoint_active.unwrap_or(false),
        value,
        duration,
    })
}

/// The `setpointListData` write an energy manager sends ([COB-011], [COB-012], [COB-021]).
///
/// The CEM side of [`read_setpoint_write`], and its inverse: whatever goes in comes out of
/// the inverter's reader unchanged. `id` is the **inverter's** `setpointId`, resolved from
/// its `setpointDescriptionListData`; it is [`Frame::setpoint_id`] only when the inverter
/// numbers its setpoints the way this crate does. The duration goes out as a relative
/// `endTime` ([COB-005/1]).
///
/// Send it with [`write_entries`](crate::usecases::write_entries), together with the
/// [`setpoint_withdrawals`]. [`CemActor`] does all of this.
///
/// ```
/// use core::time::Duration;
/// use eebus::model::ScaledNumber;
/// use eebus::usecases::cob::{self, SetpointWrite};
///
/// let write = SetpointWrite::active_for(ScaledNumber::whole(-3_000), Duration::from_secs(900));
/// let payload = cob::setpoint_write_data(&write, cob::POWER_SETPOINT_ID);
/// assert_eq!(cob::read_setpoint_write(&payload, cob::POWER_SETPOINT_ID), Some(write));
/// ```
pub fn setpoint_write_data(write: &SetpointWrite, id: SetpointId) -> CmdData {
    CmdData::SetpointListData(SetpointListData {
        setpoint_data: Some(vec![SetpointData {
            setpoint_id: Some(id),
            is_setpoint_active: Some(write.is_active),
            value: Some(write.value),
            time_period: write.duration.map(end_time),
            ..Default::default()
        }]),
    })
}

/// What a write of `write` has to withdraw: the old `endTime`, where `write` has no duration
/// (§3.4.1.4). An element left out of a partial write is unchanged, so the duration of the
/// setpoint before would end this one.
pub fn setpoint_withdrawals(write: &SetpointWrite, id: SetpointId) -> Vec<Filter> {
    if write.duration.is_some() {
        return Vec::new();
    }
    vec![
        Filter::delete()
            .select(FilterSelectors::SetpointListDataSelectors(
                SetpointListDataSelectors {
                    setpoint_id: Some(id),
                },
            ))
            .covering(FilterElements::SetpointDataElements(SetpointDataElements {
                time_period: Some(TimePeriodElements {
                    end_time: Some(ElementTag),
                    ..Default::default()
                }),
                ..Default::default()
            })),
    ]
}

/// A duration as the relative `endTime` it crosses the wire as ([COB-005/1]).
fn end_time(duration: Duration) -> crate::model::TimePeriod {
    crate::model::TimePeriod {
        end_time: Some(crate::model::format_iso8601_duration(duration).into()),
        ..Default::default()
    }
}

/// The configuration keys of scenarios 2, 3 and 4 (Table 36).
pub fn configuration_descriptions(config: &CobConfig) -> CmdData {
    use DeviceConfigurationKeyValueType::{Duration, ScaledNumber, String};
    let [max_charge, max_discharge] = config.maximum_key_names();
    CmdData::DeviceConfigurationKeyValueDescriptionListData(
        DeviceConfigurationKeyValueDescriptionListData {
            device_configuration_key_value_description_data: Some(
                [
                    (CONTROL_MODE_KEY, CONTROL_MODE_KEY_NAME, String),
                    (
                        DEFAULT_POWER_KEY,
                        config.default_key_name(Frame::Power),
                        ScaledNumber,
                    ),
                    (
                        DEFAULT_PCC_KEY,
                        config.default_key_name(Frame::Pcc),
                        ScaledNumber,
                    ),
                    (
                        FAILSAFE_POWER_KEY,
                        config.failsafe_key_name(Frame::Power),
                        ScaledNumber,
                    ),
                    (
                        FAILSAFE_PCC_KEY,
                        config.failsafe_key_name(Frame::Pcc),
                        ScaledNumber,
                    ),
                    (
                        FAILSAFE_DURATION_KEY,
                        DeviceConfigurationKeyName::FailsafeDurationMinimum,
                        Duration,
                    ),
                    (MAX_CHARGE_KEY, max_charge, ScaledNumber),
                    (MAX_DISCHARGE_KEY, max_discharge, ScaledNumber),
                ]
                .into_iter()
                .map(
                    |(key, name, value_type)| DeviceConfigurationKeyValueDescriptionData {
                        key_id: Some(key),
                        key_name: Some(name),
                        unit: (value_type == ScaledNumber).then_some(UnitOfMeasurement::W),
                        value_type: Some(value_type),
                        ..Default::default()
                    },
                )
                .collect(),
            ),
        },
    )
}

/// The current configuration values (Table 37).
///
/// The defaults are the one thing a manager may not change ([COB-030/2]).
pub fn configuration_values(control: &BatteryControl) -> CmdData {
    let config = control.config();
    let watts = |value| DeviceConfigurationKeyValueValue {
        scaled_number: Some(value),
        ..Default::default()
    };
    let mode = DeviceConfigurationKeyValueValue {
        string: Some(control.control_mode().as_str().into()),
        ..Default::default()
    };
    let duration = DeviceConfigurationKeyValueValue {
        duration: Some(crate::model::format_iso8601_duration(
            config.failsafe_duration,
        )),
        ..Default::default()
    };
    let [power, pcc] = &config.frames;
    CmdData::DeviceConfigurationKeyValueListData(DeviceConfigurationKeyValueListData {
        device_configuration_key_value_data: Some(
            [
                (CONTROL_MODE_KEY, mode, true),
                (DEFAULT_POWER_KEY, watts(power.default), false),
                (DEFAULT_PCC_KEY, watts(pcc.default), false),
                (FAILSAFE_POWER_KEY, watts(power.failsafe), true),
                (FAILSAFE_PCC_KEY, watts(pcc.failsafe), true),
                (FAILSAFE_DURATION_KEY, duration, true),
                (MAX_CHARGE_KEY, watts(config.max_charge), true),
                (MAX_DISCHARGE_KEY, watts(config.max_discharge), true),
            ]
            .into_iter()
            .map(|(key, value, changeable)| DeviceConfigurationKeyValueData {
                key_id: Some(key),
                value: Some(value),
                is_value_changeable: Some(changeable),
            })
            .collect(),
        ),
    })
}

/// Reads the Active Control Mode out of a `deviceConfigurationKeyValueListData`.
///
/// `key` is the identifier **on the device the payload came from**: this inverter's own
/// [`CONTROL_MODE_KEY`] when reading back what it published, and the peer's — from
/// [`addressing::find_key_id`](crate::usecases::addressing::find_key_id) with
/// [`CONTROL_MODE_KEY_NAME`] — when an energy manager reads an inverter it did not build.
pub fn read_control_mode(data: &CmdData, key: DeviceConfigurationKeyId) -> Option<ControlMode> {
    let CmdData::DeviceConfigurationKeyValueListData(list) = data else {
        return None;
    };
    list.device_configuration_key_value_data
        .iter()
        .flatten()
        .find(|entry| entry.key_id == Some(key))
        .and_then(|entry| entry.value.as_ref())
        .and_then(|value| value.string.as_ref())
        .and_then(|value| ControlMode::read(value.as_str()))
}

/// Reads a power configuration value — a default, a failsafe setpoint or a maximum —
/// exactly.
///
/// `key` is the identifier on the device the payload came from: [`Frame::failsafe_key`] and
/// its siblings on an inverter built with this crate, a resolved `keyId` otherwise.
/// [`None`] when the key is absent or its value is not a representable number, which the
/// inverter answers with a NACK rather than a substituted zero.
pub fn read_configured_power(
    data: &CmdData,
    key: DeviceConfigurationKeyId,
) -> Option<ScaledNumber> {
    let CmdData::DeviceConfigurationKeyValueListData(list) = data else {
        return None;
    };
    list.device_configuration_key_value_data
        .iter()
        .flatten()
        .find(|entry| entry.key_id == Some(key))
        .and_then(|entry| entry.value.as_ref())
        .and_then(|value| value.scaled_number)
        .filter(is_quantity)
        .map(ScaledNumber::canonical)
}

/// A write of a failsafe setpoint or a maximum that an energy manager sends, the inverse of
/// [`read_configured_power`].
///
/// `key` is the **inverter's** `keyId`, resolved from its descriptions with
/// [`CobConfig::failsafe_key_name`] or [`CobConfig::maximum_key_names`]. An inverter refuses
/// a write to its defaults ([COB-030/2]).
pub fn configured_power_payload(value: ScaledNumber, key: DeviceConfigurationKeyId) -> CmdData {
    key_value_payload(
        key,
        DeviceConfigurationKeyValueValue {
            scaled_number: Some(value),
            ..Default::default()
        },
    )
}

/// Reads the Failsafe Duration Minimum out of a `deviceConfigurationKeyValueListData`.
///
/// `key` is the identifier on the device the payload came from. [`None`] when the key is
/// absent or its value is not a duration.
pub fn read_failsafe_duration(data: &CmdData, key: DeviceConfigurationKeyId) -> Option<Duration> {
    let CmdData::DeviceConfigurationKeyValueListData(list) = data else {
        return None;
    };
    list.device_configuration_key_value_data
        .iter()
        .flatten()
        .find(|entry| entry.key_id == Some(key))
        .and_then(|entry| entry.value.as_ref()?.duration.as_deref())
        .and_then(crate::model::parse_iso8601_duration)
}

/// The write of a Failsafe Duration Minimum, the inverse of [`read_failsafe_duration`].
pub fn failsafe_duration_payload(duration: Duration, key: DeviceConfigurationKeyId) -> CmdData {
    key_value_payload(
        key,
        DeviceConfigurationKeyValueValue {
            duration: Some(crate::model::format_iso8601_duration(duration)),
            ..Default::default()
        },
    )
}

fn key_value_payload(
    key: DeviceConfigurationKeyId,
    value: DeviceConfigurationKeyValueValue,
) -> CmdData {
    CmdData::DeviceConfigurationKeyValueListData(DeviceConfigurationKeyValueListData {
        device_configuration_key_value_data: Some(vec![DeviceConfigurationKeyValueData {
            key_id: Some(key),
            value: Some(value),
            ..Default::default()
        }]),
    })
}

/// A control-mode write an energy manager sends.
///
/// `key` is the **inverter's** `keyId` for the Active Control Mode, from its
/// `deviceConfigurationKeyValueDescriptionListData`. It is not [`CONTROL_MODE_KEY`]
/// unless the inverter happens to number its keys the way this crate numbers its own:
/// COB Table 20 spells it `<k1#(1..1)>`, and a `DeviceConfiguration` feature carries every
/// configuration key the inverter has. Writing a control mode into another key is a write
/// the inverter accepts and applies.
pub fn control_mode_payload(mode: ControlMode, key: DeviceConfigurationKeyId) -> CmdData {
    key_value_payload(
        key,
        DeviceConfigurationKeyValueValue {
            string: Some(mode.as_str().to_string().into()),
            ..Default::default()
        },
    )
}

// ---- descriptors -------------------------------------------------------------------

const INVERTER_ENTITIES: &[EntityType] = &[EntityType::Inverter];
const CEM_ENTITIES: &[EntityType] = &[EntityType::CEM];

// Scenario 2 is scenario 1's functions and the charge and discharge maxima, which are
// configuration keys.
const SERVER_PCC: &[FunctionUse] = &[
    FunctionUse::server(FeatureType::Setpoint, Function::SetpointDescriptionListData),
    FunctionUse::server(FeatureType::Setpoint, Function::SetpointConstraintsListData),
    FunctionUse::server_writeable(FeatureType::Setpoint, Function::SetpointListData),
    FunctionUse::server(
        FeatureType::DeviceConfiguration,
        Function::DeviceConfigurationKeyValueDescriptionListData,
    ),
    FunctionUse::server_writeable(
        FeatureType::DeviceConfiguration,
        Function::DeviceConfigurationKeyValueListData,
    ),
];

const SERVER_SETPOINTS: &[FunctionUse] = SERVER_PCC.split_at(3).0;

const CLIENT_PCC: &[FunctionUse] = &[
    FunctionUse::client(FeatureType::Setpoint, Function::SetpointDescriptionListData),
    FunctionUse::client(FeatureType::Setpoint, Function::SetpointConstraintsListData),
    FunctionUse::client_writes(FeatureType::Setpoint, Function::SetpointListData),
    FunctionUse::client(
        FeatureType::DeviceConfiguration,
        Function::DeviceConfigurationKeyValueDescriptionListData,
    ),
    FunctionUse::client_writes(
        FeatureType::DeviceConfiguration,
        Function::DeviceConfigurationKeyValueListData,
    ),
];

const CLIENT_SETPOINTS: &[FunctionUse] = CLIENT_PCC.split_at(3).0;

// [COB-008]: the heartbeat is the one function here that arrives on a clock, so it is
// the one whose silence is a fact rather than a value that has not changed.
// Both actors send one ([COB-051], [COB-052]) and both read the other's.
const HEARTBEAT: &[FunctionUse] = &[
    FunctionUse::server(
        FeatureType::DeviceDiagnosis,
        Function::DeviceDiagnosisHeartbeatData,
    )
    .periodic(HEARTBEAT_PERIOD),
    FunctionUse::client(
        FeatureType::DeviceDiagnosis,
        Function::DeviceDiagnosisHeartbeatData,
    )
    .periodic(HEARTBEAT_PERIOD),
];

const NAMES: [&str; 5] = [
    "Control mode \"Power\"",
    "Control mode \"PCC\"",
    "Configuration parameters",
    "Failsafe values",
    "Heartbeat",
];

/// The inverter: the actor that is controlled.
pub static INVERTER: UseCaseDescriptor = UseCaseDescriptor {
    name: NAME,
    actor: INVERTER_ACTOR,
    role: ActorRole::Server,
    version: VERSION,
    document_sub_revision: "release",
    entity_types: INVERTER_ENTITIES,
    counterpart: CEM_ACTOR,
    scenarios: &[
        Scenario {
            number: 1,
            name: NAMES[0],
            support: Support::Mandatory,
            functions: SERVER_SETPOINTS,
        },
        Scenario {
            number: 2,
            name: NAMES[1],
            support: Support::Mandatory,
            functions: SERVER_PCC,
        },
        Scenario {
            number: 3,
            name: NAMES[2],
            support: Support::Mandatory,
            functions: SERVER_CONFIGURATION_WRITEABLE,
        },
        Scenario {
            number: 4,
            name: NAMES[3],
            support: Support::Mandatory,
            functions: SERVER_CONFIGURATION_WRITEABLE,
        },
        Scenario {
            number: 5,
            name: NAMES[4],
            support: Support::Mandatory,
            functions: HEARTBEAT,
        },
    ],
};

/// The energy manager: the actor that controls.
pub static CEM: UseCaseDescriptor = UseCaseDescriptor {
    name: NAME,
    actor: CEM_ACTOR,
    role: ActorRole::Client,
    version: VERSION,
    document_sub_revision: "release",
    entity_types: CEM_ENTITIES,
    counterpart: INVERTER_ACTOR,
    scenarios: &[
        Scenario {
            number: 1,
            name: NAMES[0],
            support: Support::Mandatory,
            functions: CLIENT_SETPOINTS,
        },
        Scenario {
            number: 2,
            name: NAMES[1],
            support: Support::Mandatory,
            functions: CLIENT_PCC,
        },
        Scenario {
            number: 3,
            name: NAMES[2],
            support: Support::Mandatory,
            functions: CLIENT_CONFIGURATION_WRITES,
        },
        Scenario {
            number: 4,
            name: NAMES[3],
            support: Support::Mandatory,
            functions: CLIENT_CONFIGURATION_WRITES,
        },
        Scenario {
            number: 5,
            name: NAMES[4],
            support: Support::Mandatory,
            functions: HEARTBEAT,
        },
    ],
};

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn config(kind: InverterKind) -> CobConfig {
        CobConfig::new(
            kind,
            secs(2 * 3_600),
            Bounds::new(-5_000, 5_000),
            Bounds::new(-15_000, 15_000),
        )
    }

    fn hybrid() -> BatteryControl {
        BatteryControl::new(
            config(InverterKind::Hybrid)
                .with_default(Frame::Power, -500.0)
                .with_default(Frame::Pcc, 100.0)
                .with_failsafe(Frame::Power, 200.0),
            Duration::ZERO,
        )
    }

    /// §3.1.8.2: a validity duration that is not a relative time makes the write unusable.
    ///
    /// Reading it as absent would be the dangerous half of the mistake — absent means "no
    /// expiry", so a setpoint meant to lapse would be held until something else replaced
    /// it. The schema's `AbsoluteOrRelativeTimeType` union permits the timestamp this
    /// refuses, which is exactly why a CEM sends one in good faith.
    #[test]
    fn cob_005_a_validity_duration_that_is_not_a_relative_time_is_refused() {
        let with_end_time = |end_time: &str| {
            CmdData::SetpointListData(SetpointListData {
                setpoint_data: Some(alloc::vec![SetpointData {
                    setpoint_id: Some(POWER_SETPOINT_ID),
                    is_setpoint_active: Some(true),
                    value: ScaledNumber::from_f64(-2_000.0, 3),
                    time_period: Some(crate::model::TimePeriod {
                        end_time: Some(end_time.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
            })
        };

        for unreadable in ["2026-09-05T10:00:00Z", "", "P1M"] {
            assert_eq!(
                read_setpoint_write(&with_end_time(unreadable), POWER_SETPOINT_ID),
                None,
                "{unreadable:?} is not a relative time"
            );
        }
        assert_eq!(
            read_setpoint_write(&with_end_time("PT2H"), POWER_SETPOINT_ID)
                .expect("a well-formed write")
                .duration,
            Some(secs(7_200)),
        );
    }

    /// Transition 0 and [COB-901]: a restart is driven by the failsafe setpoints, not by
    /// nothing and not by the last thing it was told.
    #[test]
    fn cob_901_a_restart_starts_on_the_failsafe_setpoint() {
        let inverter = hybrid();
        assert_eq!(inverter.state(), CobState::Init);
        assert_eq!(
            inverter.effective(),
            EffectiveControl::Failsafe(ScaledNumber::whole(0)),
            "[COB-903]: the grid connection's, not the battery's 200 W"
        );
        assert_eq!(inverter.control_mode(), ControlMode::Pcc);
        assert!(!inverter.is_setpoint_active(Frame::Power));
    }

    /// Transitions 1, 2 and 3, and the rule underneath them: a heartbeat opens the window
    /// and the *control-mode write* establishes control.
    #[test]
    fn cob_904_the_control_mode_write_is_what_establishes_control() {
        let mut inverter = hybrid();

        // Heartbeats alone change nothing.
        for second in 1..=30 {
            inverter.on_heartbeat(secs(second));
        }
        assert_eq!(inverter.state(), CobState::Init);

        // A write with no recent heartbeat is not evaluated.
        let mut stale = hybrid();
        assert_eq!(
            stale.on_control_mode(ControlMode::Power, true, secs(5)),
            WriteOutcome::Rejected(NackReason::NoRecentHeartbeat)
        );
        assert_eq!(stale.state(), CobState::Init);

        // Transition 1.
        assert!(
            inverter
                .on_control_mode(ControlMode::Power, true, secs(31))
                .is_accepted()
        );
        assert_eq!(inverter.state(), CobState::PowerControl);

        // Transition 3: refusing the first mode ends `Init` all the same.
        let mut refuses = hybrid();
        refuses.on_heartbeat(secs(10));
        assert_eq!(
            refuses.on_control_mode(ControlMode::Pcc, false, secs(11)),
            WriteOutcome::Rejected(NackReason::CannotApply)
        );
        assert_eq!(refuses.state(), CobState::AutoControl);
    }

    /// [COB-917]: a deactivated setpoint hands the inverter to its *default*, which is a
    /// number. Not zero, and not the last thing the manager said.
    #[test]
    fn cob_917_a_deactivated_setpoint_falls_back_to_the_default() {
        let mut inverter = hybrid();
        inverter.on_heartbeat(secs(10));
        inverter.on_control_mode(ControlMode::Power, true, secs(11));
        assert_eq!(
            inverter.effective(),
            EffectiveControl::Default(ScaledNumber::whole(-500))
        );

        assert!(
            inverter
                .on_setpoint(
                    Frame::Power,
                    &SetpointWrite::active(3_000.0),
                    true,
                    secs(12)
                )
                .is_accepted()
        );
        assert_eq!(
            inverter.effective(),
            EffectiveControl::Setpoint(ScaledNumber::whole(3_000))
        );

        assert!(
            inverter
                .on_setpoint(Frame::Power, &SetpointWrite::deactivated(), true, secs(13))
                .is_accepted()
        );
        assert_eq!(
            inverter.effective(),
            EffectiveControl::Default(ScaledNumber::whole(-500)),
            "the default, not nought and not the old setpoint"
        );
    }

    /// [COB-005/1] and [COB-006/1]: the duration runs from the write and deactivates the
    /// setpoint, leaving the state alone — the manager is still in control.
    #[test]
    fn cob_006_an_expired_duration_deactivates_without_losing_control() {
        let mut inverter = hybrid();
        inverter.on_heartbeat(secs(10));
        inverter.on_control_mode(ControlMode::Power, true, secs(11));
        inverter.on_setpoint(
            Frame::Power,
            &SetpointWrite::active_for(3_000.0, secs(60)),
            true,
            secs(12),
        );
        assert_eq!(
            inverter.effective(),
            EffectiveControl::Setpoint(ScaledNumber::whole(3_000))
        );

        // Keep the heartbeat alive, or the failsafe would fire first.
        inverter.on_heartbeat(secs(70));
        inverter.handle_timeout(secs(72));
        assert_eq!(inverter.state(), CobState::PowerControl, "still controlled");
        assert_eq!(
            inverter.effective(),
            EffectiveControl::Default(ScaledNumber::whole(-500))
        );
        assert!(!inverter.is_setpoint_active(Frame::Power));
    }

    /// Transitions 7, 10 and 13: two minutes of silence, from any controlled state, and the
    /// failsafe setpoint of the frame that was in force.
    #[test]
    fn cob_913_silence_moves_every_controlled_state_to_failsafe() {
        for (mode, failsafe) in [
            (ControlMode::Power, 200),
            (ControlMode::Pcc, 0),
            (ControlMode::Auto, 0),
        ] {
            let mut inverter = hybrid();
            inverter.on_heartbeat(secs(10));
            match mode {
                // Only the inverter gets there, and from `Init` by refusing.
                ControlMode::Auto => inverter.on_control_mode(ControlMode::Pcc, false, secs(11)),
                _ => inverter.on_control_mode(mode, true, secs(11)),
            };

            inverter.handle_timeout(secs(10) + HEARTBEAT_TIMEOUT - secs(1));
            assert_ne!(inverter.state(), CobState::Failsafe, "not yet, {mode:?}");

            inverter.handle_timeout(secs(10) + HEARTBEAT_TIMEOUT);
            assert_eq!(inverter.state(), CobState::Failsafe, "{mode:?}");
            assert_eq!(inverter.control_mode(), mode, "the mode is kept");
            assert_eq!(
                inverter.effective(),
                EffectiveControl::Failsafe(ScaledNumber::whole(failsafe))
            );
            assert!(
                Frame::ALL.iter().all(|f| inverter.setpoint(*f).is_none()),
                "[COB-009/2]: every setpoint is deactivated on the way in"
            );
        }
    }

    fn controlled(mode: ControlMode) -> BatteryControl {
        let mut inverter = hybrid();
        inverter.on_heartbeat(secs(10));
        assert!(inverter.on_control_mode(mode, true, secs(11)).is_accepted());
        inverter
    }

    /// §2.3: a setpoint of the frame that is not in force is stored, and is not applied in
    /// the other one. −3 kW at the grid connection is not −3 kW at the battery.
    #[test]
    fn each_frame_has_a_setpoint_of_its_own() {
        let mut inverter = controlled(ControlMode::Power);
        let write = |watts: i64| SetpointWrite::active(watts);
        assert!(
            inverter
                .on_setpoint(Frame::Power, &write(3_000), true, secs(12))
                .is_accepted()
        );
        assert!(
            inverter
                .on_setpoint(Frame::Pcc, &write(-3_000), true, secs(12))
                .is_accepted()
        );
        assert_eq!(inverter.effective().watts(), Some(3_000.0));

        inverter.on_control_mode(ControlMode::Pcc, true, secs(13));
        assert_eq!(inverter.effective().watts(), Some(-3_000.0));

        // Published under two identifiers, each with its own value.
        let published = setpoint_data(&inverter, secs(13));
        for (id, watts) in [(POWER_SETPOINT_ID, 3_000), (PCC_SETPOINT_ID, -3_000)] {
            assert_eq!(read_setpoint_write(&published, id), Some(write(watts)));
        }
    }

    /// §2.3, the note on switching to `Auto Control State`: activated setpoints stay
    /// activated there, and new ones are taken.
    #[test]
    fn a_setpoint_written_in_auto_control_applies_afterwards() {
        let mut inverter = controlled(ControlMode::Pcc);
        assert!(inverter.go_autonomous(secs(12)));
        assert_eq!(inverter.effective(), EffectiveControl::Autonomous);
        let write = SetpointWrite::active(1_000);
        assert!(
            inverter
                .on_setpoint(Frame::Pcc, &write, true, secs(13))
                .is_accepted()
        );
        assert!(inverter.is_setpoint_active(Frame::Pcc));
        assert_eq!(inverter.effective(), EffectiveControl::Autonomous);

        assert!(inverter.resume(Frame::Pcc, secs(14)), "[COB-910/2]");
        assert_eq!(inverter.effective().watts(), Some(1_000.0));
    }

    /// [COB-906]: outside `Init` and `Failsafe` a refused mode changes nothing.
    #[test]
    fn cob_906_a_refused_mode_leaves_the_current_one_in_force() {
        let mut inverter = controlled(ControlMode::Power);
        assert_eq!(
            inverter.on_control_mode(ControlMode::Pcc, false, secs(12)),
            WriteOutcome::Rejected(NackReason::CannotApply)
        );
        assert_eq!(inverter.state(), CobState::PowerControl);

        // [COB-914/3]: in `Failsafe` it ends the state.
        inverter.handle_timeout(secs(200));
        assert_eq!(inverter.state(), CobState::Failsafe);
        inverter.on_heartbeat(secs(201));
        inverter.on_control_mode(ControlMode::Pcc, false, secs(202));
        assert_eq!(inverter.state(), CobState::AutoControl);
    }

    /// [COB-030/3]: `auto` is the inverter's to choose, whatever it answers.
    #[test]
    fn cob_030_a_manager_may_not_set_auto() {
        let mut inverter = controlled(ControlMode::Power);
        assert_eq!(
            inverter.on_control_mode(ControlMode::Auto, true, secs(12)),
            WriteOutcome::Rejected(NackReason::AutoNotPermitted)
        );
        assert_eq!(inverter.state(), CobState::PowerControl);
    }

    /// [COB-030/2], Table 37: a manager may change everything except the defaults.
    #[test]
    fn cob_030_the_defaults_are_not_changeable() {
        let CmdData::DeviceConfigurationKeyValueListData(list) = configuration_values(&hybrid())
        else {
            panic!("the configuration values");
        };
        let fixed: Vec<_> = list
            .device_configuration_key_value_data
            .iter()
            .flatten()
            .filter(|entry| entry.is_value_changeable == Some(false))
            .filter_map(|entry| entry.key_id)
            .collect();
        assert_eq!(fixed, [DEFAULT_POWER_KEY, DEFAULT_PCC_KEY]);
    }

    /// [COB-980], Table 34: both setpoints have a range, and a setpoint outside is refused.
    #[test]
    fn cob_980_the_constraints_are_published_and_hold() {
        let mut inverter = controlled(ControlMode::Power);
        let CmdData::SetpointConstraintsListData(list) = setpoint_constraints(inverter.config())
        else {
            panic!("the constraints");
        };
        let maxima: Vec<_> = list
            .setpoint_constraints_data
            .iter()
            .flatten()
            .map(|entry| (entry.setpoint_id, entry.setpoint_range_max))
            .collect();
        assert_eq!(
            maxima,
            [
                (Some(POWER_SETPOINT_ID), Some(ScaledNumber::whole(5_000))),
                (Some(PCC_SETPOINT_ID), Some(ScaledNumber::whole(15_000))),
            ]
        );
        let write = SetpointWrite::active(-6_000);
        assert_eq!(
            inverter.on_setpoint(Frame::Power, &write, true, secs(12)),
            WriteOutcome::Rejected(NackReason::OutOfBounds)
        );
        assert!(
            inverter
                .on_setpoint(Frame::Pcc, &write, true, secs(12))
                .is_accepted()
        );
    }

    /// [COB-022] to [COB-025]: pre-configured to what the battery can do, positive in both
    /// directions, and applied in the `pcc` mode only.
    #[test]
    fn cob_022_the_battery_maxima_apply_at_the_grid_connection_only() {
        let mut inverter = controlled(ControlMode::Pcc);
        let nominal = ScaledNumber::whole(5_000);
        assert_eq!(inverter.battery_maxima(), Some((nominal, nominal)));

        let written = ScaledNumber::whole(2_000);
        assert!(inverter.on_max_discharge(written, secs(12)).is_accepted());
        assert_eq!(inverter.battery_maxima(), Some((nominal, written)));
        assert_eq!(
            read_configured_power(&configuration_values(&inverter), MAX_DISCHARGE_KEY),
            Some(written)
        );
        assert_eq!(
            inverter.on_max_charge(ScaledNumber::whole(-1), secs(12)),
            WriteOutcome::Rejected(NackReason::OutOfBounds)
        );

        inverter.on_control_mode(ControlMode::Power, true, secs(13));
        assert_eq!(inverter.battery_maxima(), None);
    }

    /// Transitions 14 and 17, and the rule that a setpoint may not be written before the
    /// mode: an inverter that took one would apply a grid number to its battery.
    #[test]
    fn cob_914_the_mode_comes_before_the_setpoint() {
        let mut inverter = hybrid();
        inverter.on_heartbeat(secs(10));
        inverter.on_control_mode(ControlMode::Power, true, secs(11));
        inverter.handle_timeout(secs(10) + HEARTBEAT_TIMEOUT);
        assert_eq!(inverter.state(), CobState::Failsafe);

        // A setpoint on its own is refused, and the state does not move.
        let now = secs(10) + HEARTBEAT_TIMEOUT + secs(1);
        assert_eq!(
            inverter.on_setpoint(Frame::Power, &SetpointWrite::active(1_000.0), true, now),
            WriteOutcome::Rejected(NackReason::ModeNotEstablished)
        );
        assert_eq!(inverter.state(), CobState::Failsafe);

        // Heartbeat, then the mode, then the setpoint.
        inverter.on_heartbeat(now);
        assert!(
            inverter
                .on_control_mode(ControlMode::Power, true, now + secs(1))
                .is_accepted()
        );
        assert_eq!(inverter.state(), CobState::PowerControl);
        assert!(
            inverter
                .on_setpoint(
                    Frame::Power,
                    &SetpointWrite::active(1_000.0),
                    true,
                    now + secs(2)
                )
                .is_accepted()
        );
    }

    /// [COB-915] and [COB-916]: two ways out of the failsafe state, both ending in
    /// `Auto Uncontrolled`.
    #[test]
    fn cob_915_and_916_the_failsafe_state_is_not_forever() {
        // The duration runs out.
        let mut inverter = hybrid();
        inverter.on_heartbeat(secs(10));
        inverter.on_control_mode(ControlMode::Power, true, secs(11));
        let entered = secs(10) + HEARTBEAT_TIMEOUT;
        inverter.handle_timeout(entered);
        inverter.handle_timeout(entered + secs(2 * 3_600) - secs(1));
        assert_eq!(inverter.state(), CobState::Failsafe);
        inverter.handle_timeout(entered + secs(2 * 3_600));
        assert_eq!(inverter.state(), CobState::AutoUncontrolled);

        // Or the manager beats but never writes a mode.
        let mut quiet = hybrid();
        quiet.on_heartbeat(secs(10));
        quiet.on_control_mode(ControlMode::Power, true, secs(11));
        quiet.handle_timeout(entered);
        quiet.on_heartbeat(entered + secs(1));
        quiet.handle_timeout(entered + secs(1) + SETTLE_TIMEOUT);
        assert_eq!(quiet.state(), CobState::AutoUncontrolled);
    }

    /// The invariant a caller's event loop rests on.
    #[test]
    fn the_deadline_is_none_only_when_nothing_is_pending() {
        let mut inverter = hybrid();
        let mut steps = 0;
        while let Some(deadline) = inverter.poll_timeout() {
            assert_ne!(inverter.state(), CobState::AutoUncontrolled);
            inverter.handle_timeout(deadline);
            steps += 1;
            assert!(
                steps <= 8,
                "the deadlines did not settle: {}",
                inverter.state()
            );
        }
        assert_eq!(inverter.state(), CobState::AutoUncontrolled);
    }

    /// [COB-001/1]: passive sign convention, and a caller that gets it wrong charges when
    /// it meant to discharge.
    #[test]
    fn cob_001_positive_is_consumption_and_negative_is_production() {
        let mut inverter = hybrid();
        inverter.on_heartbeat(secs(10));
        inverter.on_control_mode(ControlMode::Power, true, secs(11));

        inverter.on_setpoint(
            Frame::Power,
            &SetpointWrite::active(3_000.0),
            true,
            secs(12),
        );
        assert_eq!(inverter.effective().watts(), Some(3_000.0), "charging");

        inverter.on_setpoint(
            Frame::Power,
            &SetpointWrite::active(-3_000.0),
            true,
            secs(13),
        );
        assert_eq!(inverter.effective().watts(), Some(-3_000.0), "discharging");
    }

    /// A fractional setpoint is published as it was set, not truncated to whole watts.
    #[test]
    fn a_fractional_setpoint_is_published_untruncated() {
        let mut inverter = hybrid();
        inverter.on_heartbeat(secs(10));
        inverter.on_control_mode(ControlMode::Power, true, secs(11));
        inverter.on_setpoint(
            Frame::Power,
            &SetpointWrite::active(-2_500.5),
            true,
            secs(12),
        );
        let CmdData::SetpointListData(list) = setpoint_data(&inverter, secs(13)) else {
            panic!("a setpoint list");
        };
        let value = list
            .setpoint_data
            .iter()
            .flatten()
            .next()
            .and_then(|s| s.value);
        assert_eq!(value, Some(ScaledNumber::new(-25_005, -1)));
    }

    /// The setpoint a `power` mode writes depends on the machine, and the two are not
    /// interchangeable ([COB-011] against [COB-012]). The grid connection's does not.
    #[test]
    fn cob_011_and_012_the_machine_decides_which_setpoint_power_mode_uses() {
        let battery = config(InverterKind::Battery);
        let hybrid = config(InverterKind::Hybrid);
        assert_eq!(battery.scope(Frame::Power), ScopeType::BatteryAcPower);
        assert_eq!(hybrid.scope(Frame::Power), ScopeType::BatteryDcPower);
        assert_eq!(battery.scope(Frame::Pcc), hybrid.scope(Frame::Pcc));

        let names = |config: &CobConfig| -> Vec<alloc::string::String> {
            let CmdData::DeviceConfigurationKeyValueDescriptionListData(list) =
                configuration_descriptions(config)
            else {
                panic!("the key descriptions");
            };
            list.device_configuration_key_value_description_data
                .iter()
                .flatten()
                .filter_map(|entry| Some(entry.key_name.as_ref()?.as_str().into()))
                .collect()
        };
        assert_eq!(
            names(&hybrid),
            [
                "batteryActiveControlMode",
                "defaultDcPower",
                "defaultPccPower",
                "failsafeDcPowerSetpoint",
                "failsafePccPowerSetpoint",
                "failsafeDurationMinimum",
                "maxDcChargePower",
                "maxDcDischargePower",
            ]
        );
        assert_eq!(names(&battery)[1], "defaultAcPower");
        assert_eq!(names(&battery)[6], "maxAcChargePower");
    }

    /// The setpoint round-trips through the wire form.
    #[test]
    fn a_setpoint_survives_the_round_trip() {
        let mut inverter = hybrid();
        inverter.on_heartbeat(secs(10));
        inverter.on_control_mode(ControlMode::Power, true, secs(11));
        inverter.on_setpoint(
            Frame::Power,
            &SetpointWrite::active(-2_500.0),
            true,
            secs(12),
        );

        let published = setpoint_data(&inverter, secs(13));
        let read = read_setpoint_write(&published, POWER_SETPOINT_ID).expect("a setpoint");
        assert_eq!(read.scaled(), ScaledNumber::whole(-2_500));
        assert!(read.is_active);

        // The inverter's own key, resolved from what it published rather than assumed.
        let key = crate::usecases::addressing::find_key_id(
            &configuration_descriptions(inverter.config()),
            &CONTROL_MODE_KEY_NAME,
        )
        .expect("the inverter describes its control-mode key");
        let mode = control_mode_payload(ControlMode::Pcc, key);
        assert_eq!(read_control_mode(&mode, key), Some(ControlMode::Pcc));
    }

    /// 021-trustworthy-edges/SR-020: an unrepresentable value is a broken write, never a
    /// zero, and the previous setpoint stands.
    #[test]
    fn an_unrepresentable_setpoint_is_refused_and_the_old_one_stands() {
        let mut inverter = hybrid();
        inverter.on_heartbeat(secs(10));
        inverter.on_control_mode(ControlMode::Power, true, secs(11));
        inverter.on_setpoint(
            Frame::Power,
            &SetpointWrite::active(-1_000.0),
            true,
            secs(12),
        );

        let overflowing = CmdData::SetpointListData(SetpointListData {
            setpoint_data: Some(vec![SetpointData {
                setpoint_id: Some(POWER_SETPOINT_ID),
                is_setpoint_active: Some(true),
                value: Some(ScaledNumber::new(i64::MAX, i16::MAX)),
                ..Default::default()
            }]),
        });
        assert_eq!(
            read_setpoint_write(&overflowing, POWER_SETPOINT_ID),
            None,
            "NACK, not zero"
        );

        let outcome = inverter.on_setpoint(
            Frame::Power,
            &SetpointWrite::active(ScaledNumber::new(i64::MAX, i16::MAX)),
            true,
            secs(13),
        );
        assert_eq!(outcome, WriteOutcome::Rejected(NackReason::NotFinite));
        assert_eq!(
            inverter.effective(),
            EffectiveControl::Setpoint(ScaledNumber::whole(-1_000))
        );
        assert_eq!(
            SetpointWrite::active(f64::NAN).scaled().to_f64(),
            None,
            "a NaN is no quantity"
        );
    }

    /// 021-trustworthy-edges/SR-021: the default and failsafe setpoints go out exactly as
    /// configured, and a CEM's write on either key reads back exactly.
    #[test]
    fn configured_power_is_published_and_read_exactly() {
        let config = config(InverterKind::Hybrid)
            .with_default(Frame::Power, ScaledNumber::new(1_234_567, -3))
            .with_failsafe(Frame::Pcc, -500.0);
        let mut inverter = BatteryControl::new(config, secs(0));
        let published = configuration_values(&inverter);
        assert_eq!(
            read_configured_power(&published, DEFAULT_POWER_KEY),
            Some(ScaledNumber::new(1_234_567, -3))
        );
        assert_eq!(
            read_configured_power(&published, FAILSAFE_PCC_KEY),
            Some(ScaledNumber::whole(-500))
        );

        let write = configured_power_payload(ScaledNumber::new(-15, 2), FAILSAFE_PCC_KEY);
        let value = read_configured_power(&write, FAILSAFE_PCC_KEY).expect("a value");
        assert_eq!(value, ScaledNumber::whole(-1_500));

        // Evaluated once a mode is established, and for the frame it names.
        assert_eq!(
            inverter.on_failsafe_setpoint(Frame::Pcc, value, secs(1)),
            WriteOutcome::Rejected(NackReason::ModeNotEstablished)
        );
        inverter.on_heartbeat(secs(1));
        inverter.on_control_mode(ControlMode::Pcc, true, secs(2));
        assert!(
            inverter
                .on_failsafe_setpoint(Frame::Pcc, value, secs(3))
                .is_accepted()
        );
        assert_eq!(inverter.config().frame(Frame::Pcc).failsafe, value);
        assert_eq!(
            inverter.config().frame(Frame::Power).failsafe,
            ScaledNumber::whole(0)
        );

        let unrepresentable =
            configured_power_payload(ScaledNumber::new(1, i16::MAX), FAILSAFE_PCC_KEY);
        assert_eq!(
            read_configured_power(&unrepresentable, FAILSAFE_PCC_KEY),
            None
        );
    }

    /// 021-trustworthy-edges/SR-021: what the CEM builds is what the inverter reads.
    #[test]
    fn the_cem_write_round_trips_through_the_inverter_reader() {
        for write in [
            SetpointWrite::active_for(ScaledNumber::whole(4_000), secs(900)),
            SetpointWrite::active(ScaledNumber::new(-25_005, -1)),
            SetpointWrite::deactivated(),
        ] {
            let payload = setpoint_write_data(&write, POWER_SETPOINT_ID);
            assert_eq!(
                read_setpoint_write(&payload, POWER_SETPOINT_ID),
                Some(write)
            );
        }
    }

    /// [COB-044/3]: two to twenty-four hours, and nothing else.
    #[test]
    fn cob_044_the_failsafe_duration_has_a_range() {
        let mut inverter = hybrid();
        inverter.on_heartbeat(secs(10));
        inverter.on_control_mode(ControlMode::Power, true, secs(11));

        assert!(
            inverter
                .on_failsafe_duration(secs(4 * 3_600), secs(12))
                .is_accepted()
        );
        assert_eq!(inverter.config().failsafe_duration, secs(4 * 3_600));

        assert_eq!(
            inverter.on_failsafe_duration(secs(3_600), secs(13)),
            WriteOutcome::Rejected(NackReason::DurationOutOfRange)
        );
        assert_eq!(
            inverter.on_failsafe_duration(secs(25 * 3_600), secs(14)),
            WriteOutcome::Rejected(NackReason::DurationOutOfRange)
        );
        assert_eq!(
            inverter.config().failsafe_duration,
            secs(24 * 3_600),
            "[COB-044/5]: refused for being too long, so the longest it accepts"
        );
    }

    #[test]
    fn the_descriptors_say_what_table_2_says() {
        assert_eq!(INVERTER.use_case_name().as_str(), NAME);
        assert_eq!(INVERTER.use_case_actor().as_str(), "Inverter");
        assert_eq!(CEM.use_case_actor().as_str(), "CEM");
        assert_eq!(
            INVERTER.required_scenarios().collect::<Vec<_>>(),
            [1, 2, 3, 4, 5]
        );
        assert_eq!(
            CEM.required_scenarios().collect::<Vec<_>>(),
            [1, 2, 3, 4, 5]
        );

        // [COB-051], [COB-052], Tables 14 and 38: each serves a heartbeat and reads one.
        for descriptor in [&INVERTER, &CEM] {
            let heartbeat = descriptor.scenario(5).expect("the heartbeat").functions;
            let roles: Vec<_> = heartbeat.iter().map(|function| function.role).collect();
            assert_eq!(roles, [Role::Server, Role::Client]);
        }

        // The manager writes both the setpoint and the configuration, so it binds to both.
        let binding: Vec<_> = CEM.features_needing_binding().collect();
        assert_eq!(
            binding,
            [&FeatureType::Setpoint, &FeatureType::DeviceConfiguration]
        );
    }
}
