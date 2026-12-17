//! The types an application ends up importing anyway.
//!
//! ```
//! use eebus::prelude::*;
//!
//! let mut device = LocalDevice::new("i:46925", "HeatPump-1", DeviceType::HeatGenerationSystem)?;
//! device.add_entity(
//!     LocalEntity::new([1], EntityType::HeatPumpAppliance)
//!         .with_feature(limitation::load_control_feature(1)),
//! )?;
//! let engine = Engine::new(device);
//! # let _ = engine;
//!
//! let limit = LimitWrite::active(4_200);   // also 4_200.5, or a ScaledNumber
//! assert_eq!(limit.scaled(), 4_200.into_scaled());
//! assert_eq!(lpp::DIRECTION, Direction::Production);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Nothing here is unavailable elsewhere; the module saves a dozen `use` lines. Use-case
//! modules are re-exported as modules, not glob-imported, because names such as
//! `lpc::ENERGY_GUARD`/`lpp::ENERGY_GUARD` and `limitation::GuardEvent`/
//! `emobility::opev::GuardEvent` collide.

pub use crate::model::{
    AddressDevice, CmdData, DeviceType, EntityType, ErrorNumber, FeatureAddress, FeatureType,
    Function, IntoScaled, Role, ScaledNumber,
};
pub use crate::ship::{OwnKeys, PeerKeys, Ski, Trust};
pub use crate::spine::{
    Engine, HeartbeatMonitor, HeartbeatProducer, LocalDevice, LocalEntity, LocalFeature,
    Operations, SpineEvent, device_address, feature_address, node_management,
};
pub use crate::usecases::{ActorRole, Delivery, UseCaseDescriptor};

pub use crate::usecases::{emobility, limitation, lpc, lpp, mgcp, monitoring, mpc};
// The limitation types every LPC/LPP application maps to and from; their names collide with
// nothing else here.
pub use crate::usecases::limitation::{
    Direction, EffectiveLimit, Failsafe, FailsafeValues, LimitWrite, NextFailsafeWrite, NextWrite,
};

#[cfg(feature = "cert")]
#[cfg_attr(docsrs, doc(cfg(feature = "cert")))]
pub use crate::cert::{self, CertParams, Identity};

#[cfg(feature = "tls")]
#[cfg_attr(docsrs, doc(cfg(feature = "tls")))]
pub use crate::tls::ShipTls;

#[cfg(feature = "runtime")]
#[cfg_attr(docsrs, doc(cfg(feature = "runtime")))]
pub use crate::runtime::{Hub, HubEvent, Node, TrustStore};

#[cfg(feature = "mdns")]
#[cfg_attr(docsrs, doc(cfg(feature = "mdns")))]
pub use crate::mdns::{Discovered, Mdns};
