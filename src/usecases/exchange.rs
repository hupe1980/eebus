//! What every actor needs from the engine around one list of a peer's or of its own.
//!
//! * [`write_entries`] writes some entries of a peer's list and leaves the rest standing,
//!   whether or not the peer supports partial writes.
//! * [`publish_entries`] does the same for a list this device serves, so that several use
//!   cases can share the one feature their specifications give them.
//! * `Presence` says when a followed unit has gone and when it is back.

use core::time::Duration;

use crate::model::{CmdData, FeatureAddress, Function, MsgCounter, NetworkManagementStateChange};
use crate::spine::{Engine, SpineEvent};
use crate::usecases::UnitId;

/// Writes the entries `data` names into a peer's list, leaving every other entry as it is.
///
/// A partial write where the peer accepts one. A peer whose detailed discovery offers
/// `write` without `partial` (the Porsche Mobile Charger Connect does) takes a **full**
/// write only, and a full write replaces the list: an entry left out is an entry deleted.
/// Such a peer is sent its own list back, as last read or notified, with `data` merged in.
/// Read the list before the first write; with nothing read yet the write carries `data`
/// alone.
///
/// A feature that declares no operations at all is taken to accept a partial write.
pub fn write_entries(
    engine: &mut Engine,
    client: &FeatureAddress,
    target: &FeatureAddress,
    data: CmdData,
    now: Duration,
) -> MsgCounter {
    let function = Function::from(data.key());
    if accepts_partial_write(engine, target, &function) {
        return engine.write(target, client, data, true, now);
    }
    let whole = engine
        .remote_data(target, &function)
        .cloned()
        .and_then(|mut held| held.apply(data.clone(), true).is_ok().then_some(held))
        .unwrap_or(data);
    engine.write(target, client, whole, false, now)
}

/// Whether a peer's feature takes a partial write of `function`.
pub(crate) fn accepts_partial_write(
    engine: &Engine,
    target: &FeatureAddress,
    function: &Function,
) -> bool {
    target
        .device
        .as_ref()
        .and_then(|device| engine.peer(device)?.feature_at(target))
        .and_then(|feature| {
            feature
                .functions
                .iter()
                .find(|known| known.function.as_ref() == Some(function))
        })
        .and_then(|known| known.possible_operations.as_ref()?.write.as_ref())
        .is_none_or(|write| write.partial.is_some())
}

/// Stores the entries `data` names in a list this device serves, replacing each entry
/// whole and leaving the others, and says whether anything changed.
///
/// A specification gives an entity one feature of each type, so a car's `Measurement`,
/// and `ElectricalConnection` lists are each filled by several use cases.
/// [`LocalFeature::set_data`](crate::spine::LocalFeature::set_data) replaces the whole list,
/// the other use cases' entries included.
pub fn publish_entries(engine: &mut Engine, feature: &FeatureAddress, data: CmdData) -> bool {
    let Some(feature) = engine.device_mut().resolve_mut(feature) else {
        return false;
    };
    let function = Function::from(data.key());
    let Some(stored) = feature.data(&function).cloned() else {
        return feature.set_data(data).unwrap_or(false);
    };
    if data.entry_count() == 0 {
        return false;
    }
    let mut next = stored.clone();
    if next.delete_restricted(&data, &[], None).is_err() {
        return feature.set_data(data).unwrap_or(false);
    }
    // What was stored under the identifiers `data` names, to tell a change from a repeat.
    let mut before = stored;
    if next.entry_count() > 0 {
        let _ = before.delete_restricted(&next, &[], None);
    }
    if before == data || next.apply(data, true).is_err() {
        return false;
    }
    feature.set_data(next).unwrap_or(false)
}

/// Merges descriptions into a list this device serves, element by element.
///
/// For two use cases describing one thing: the current OPEV limits on a phase is the one
/// EVCEM measures, and each knows elements of it the other does not.
pub(crate) fn describe_entries(engine: &mut Engine, feature: &FeatureAddress, data: CmdData) {
    let Some(feature) = engine.device_mut().resolve_mut(feature) else {
        return;
    };
    let merged = feature
        .data(&Function::from(data.key()))
        .cloned()
        .and_then(|mut held| held.apply(data.clone(), true).is_ok().then_some(held))
        .unwrap_or(data);
    let _ = feature.set_data(merged);
}

/// What a discovery event means for a unit an actor is following.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Presence {
    /// Its features are gone, or its device is. What was learned from it is stale.
    Gone,
    /// Its features are there again. The subscriptions, the binding and the readings did
    /// not survive, so the exchange starts over.
    Back,
}

impl Presence {
    /// Reads `event` for the unit serving `features`; `live` is what the actor believes.
    ///
    /// An entity may be removed and re-added at the same address within one batch of
    /// datagrams, in which case discovery already shows it again by the time the removal
    /// is handled. The removal is then only visible in the notification itself, and that
    /// is [`Back`](Self::Back) too.
    pub(crate) fn of<'a>(
        engine: &Engine,
        event: &SpineEvent,
        unit: &UnitId,
        mut features: impl Iterator<Item = &'a FeatureAddress>,
        live: bool,
    ) -> Option<Self> {
        let mut serves_all = || {
            engine
                .peer(&unit.device)
                .is_some_and(|remote| features.all(|feature| remote.feature_at(feature).is_some()))
        };
        match event {
            SpineEvent::PeerRemoved { device } if *device == unit.device => {
                live.then_some(Self::Gone)
            }
            SpineEvent::DiscoveryUpdated { device } if *device == unit.device => {
                match (live, serves_all()) {
                    (true, false) => Some(Self::Gone),
                    (false, true) => Some(Self::Back),
                    _ => None,
                }
            }
            SpineEvent::DataNotified {
                feature,
                data: CmdData::NodeManagementDetailedDiscoveryData(update),
                ..
            } if live && feature.device.as_ref() == Some(&unit.device) => {
                let removed = update
                    .entity_information
                    .iter()
                    .flatten()
                    .filter_map(|entry| entry.description.as_ref())
                    .filter(|entry| {
                        entry.last_state_change == Some(NetworkManagementStateChange::Removed)
                    })
                    .filter_map(|entry| entry.entity_address.as_ref()?.entity.as_ref())
                    .any(|path| {
                        path.len() <= unit.entity.len()
                            && path
                                .iter()
                                .map(|e| e.get())
                                .zip(&unit.entity)
                                .all(|(a, b)| a == *b)
                    });
                if !removed {
                    return None;
                }
                Some(if serves_all() { Self::Back } else { Self::Gone })
            }
            _ => None,
        }
    }
}
