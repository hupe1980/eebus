//! The selectors of functions that are one value rather than a list.
//!
//! SPINE's complex classes nest lists inside one value and give each such function a
//! selectors type of its own shape (Protocol Specification §5.3.4.7.1), so what one selects
//! is written down here rather than generated.

use alloc::vec::Vec;

use super::rfe::{PartSelectors, RestrictError};
use super::{
    NodeManagementDetailedDiscoveryData, NodeManagementDetailedDiscoveryDataSelectors,
    NodeManagementUseCaseData, NodeManagementUseCaseDataSelectors, PowerSequenceId,
    SmartEnergyManagementPsData, SmartEnergyManagementPsDataSelectors,
    SmartEnergyManagementPsPowerSequence,
};
use crate::codec::Merge;

/// An element a selector leaves unset constrains nothing.
fn meets<T: PartialEq>(wanted: Option<&T>, found: Option<&T>) -> bool {
    wanted.is_none() || wanted == found
}

/// Partial detailed discovery (§7.1.3, Table 12): "where is your `LoadControl` feature?".
///
/// The function holds the device, its entities and its features side by side, and a selector
/// addresses each separately. A part it does not mention stays whole: a client asking about
/// entities still needs to know whose entities they are.
impl PartSelectors for NodeManagementDetailedDiscoveryDataSelectors {
    type Target = NodeManagementDetailedDiscoveryData;

    fn retain(selectors: &[&Self], target: &mut Self::Target) -> Result<(), RestrictError> {
        if let Some(device) = &target.device_information {
            let description = device.description.as_ref();
            let picked = selectors.iter().any(|selector| {
                selector.device_information.as_ref().is_none_or(|wanted| {
                    meets(
                        wanted
                            .device_address
                            .as_ref()
                            .and_then(|a| a.device.as_ref()),
                        description
                            .and_then(|d| d.device_address.as_ref())
                            .and_then(|a| a.device.as_ref()),
                    ) && meets(
                        wanted.device_type.as_ref(),
                        description.and_then(|d| d.device_type.as_ref()),
                    )
                })
            });
            if !picked {
                target.device_information = None;
            }
        }

        if let Some(entities) = &mut target.entity_information {
            entities.retain(|entity| {
                let description = entity.description.as_ref();
                selectors.iter().any(|selector| {
                    selector.entity_information.as_ref().is_none_or(|wanted| {
                        meets(
                            wanted
                                .entity_address
                                .as_ref()
                                .and_then(|a| a.entity.as_ref()),
                            description
                                .and_then(|d| d.entity_address.as_ref())
                                .and_then(|a| a.entity.as_ref()),
                        ) && meets(
                            wanted.entity_type.as_ref(),
                            description.and_then(|d| d.entity_type.as_ref()),
                        )
                    })
                })
            });
        }

        if let Some(features) = &mut target.feature_information {
            features.retain(|feature| {
                let description = feature.description.as_ref();
                let address = description.and_then(|d| d.feature_address.as_ref());
                selectors.iter().any(|selector| {
                    selector.feature_information.as_ref().is_none_or(|wanted| {
                        let place = wanted.feature_address.as_ref();
                        meets(
                            place.and_then(|a| a.entity.as_ref()),
                            address.and_then(|a| a.entity.as_ref()),
                        ) && meets(
                            place.and_then(|a| a.feature.as_ref()),
                            address.and_then(|a| a.feature.as_ref()),
                        ) && meets(
                            wanted.feature_type.as_ref(),
                            description.and_then(|d| d.feature_type.as_ref()),
                        )
                    })
                })
            });
        }
        Ok(())
    }
}

/// Partial use-case discovery (§7.5.3): "do you play the Controllable System?".
///
/// A match on an element of the nested `useCaseSupport` list selects the whole surrounding
/// `useCaseInformation` (§5.3.4.7.1).
impl PartSelectors for NodeManagementUseCaseDataSelectors {
    type Target = NodeManagementUseCaseData;

    fn retain(selectors: &[&Self], target: &mut Self::Target) -> Result<(), RestrictError> {
        let Some(entries) = &mut target.use_case_information else {
            return Ok(());
        };
        entries.retain(|entry| {
            selectors.iter().any(|selector| {
                let Some(wanted) = &selector.use_case_information else {
                    return true;
                };
                meets(wanted.address.as_ref(), entry.address.as_ref())
                    && meets(wanted.actor.as_ref(), entry.actor.as_ref())
                    && wanted.use_case_support.as_ref().is_none_or(|wanted| {
                        entry.use_case_support.iter().flatten().any(|support| {
                            meets(
                                wanted.use_case_name.as_ref(),
                                support.use_case_name.as_ref(),
                            ) && meets(
                                wanted.use_case_version.as_ref(),
                                support.use_case_version.as_ref(),
                            ) && wanted.scenario_support.as_ref().is_none_or(|scenario| {
                                support
                                    .scenario_support
                                    .iter()
                                    .flatten()
                                    .any(|supported| supported == scenario)
                            })
                        })
                    })
            })
        });
        Ok(())
    }
}

/// Power sequences by `sequenceId`, which OHPCF selects its partial writes and its delete
/// notifications by. The other selectors of this function reach further into a sequence and
/// are not supported.
impl PartSelectors for SmartEnergyManagementPsDataSelectors {
    type Target = SmartEnergyManagementPsData;

    fn retain(selectors: &[&Self], target: &mut Self::Target) -> Result<(), RestrictError> {
        let wanted = sequence_ids(selectors)?;
        keep_sequences(target, |id| wanted.contains(&id));
        Ok(())
    }

    fn remove(selectors: &[&Self], target: &mut Self::Target) -> Result<(), RestrictError> {
        let unwanted = sequence_ids(selectors)?;
        keep_sequences(target, |id| !unwanted.contains(&id));
        Ok(())
    }

    /// Gives the update's sequence the selected `sequenceId`, which it may omit.
    fn address(
        selectors: &[&Self],
        stored: &Self::Target,
        update: &mut Self::Target,
    ) -> Result<(), RestrictError> {
        let [id] = sequence_ids(selectors)?[..] else {
            return Err(RestrictError::Unsupported);
        };
        let held = stored
            .alternatives
            .iter()
            .flatten()
            .flat_map(|alternative| alternative.power_sequence.iter().flatten())
            .any(|sequence| sequence_id(sequence) == Some(id));
        if !held {
            return Err(RestrictError::Unaddressed);
        }
        for sequence in update
            .alternatives
            .iter_mut()
            .flatten()
            .flat_map(|alternative| alternative.power_sequence.iter_mut().flatten())
        {
            let named = &mut sequence.description.get_or_insert_default().sequence_id;
            if *named.get_or_insert(id) != id {
                return Err(RestrictError::Unaddressed);
            }
        }
        Ok(())
    }
}

fn sequence_ids(
    selectors: &[&SmartEnergyManagementPsDataSelectors],
) -> Result<Vec<PowerSequenceId>, RestrictError> {
    selectors
        .iter()
        .map(|selector| match selector {
            SmartEnergyManagementPsDataSelectors {
                power_sequence_description: Some(wanted),
                alternatives_relation: None,
                power_time_slot_schedule: None,
                power_time_slot_value: None,
            } => wanted.sequence_id.ok_or(RestrictError::Unsupported),
            _ => Err(RestrictError::Unsupported),
        })
        .collect()
}

/// Merges the sequences a partial notification carries into the ones already known, so that
/// `update` names every offer and every element of it.
///
/// `alternatives` is a list inside one value, which the generic merge replaces. A compressor
/// that notifies only a new state would lose its power and its schedule that way, and every
/// other offer. A sequence without an identifier applies to all of them (§5.3.4.6).
pub(crate) fn complete_sequences(
    stored: &SmartEnergyManagementPsData,
    update: &mut SmartEnergyManagementPsData,
) {
    let Some(changes) = update.alternatives.take() else {
        return;
    };
    let mut known = stored.alternatives.clone().unwrap_or_default();
    for mut change in changes {
        let mut new = change.power_sequence.take().unwrap_or_default();
        new.retain(|sequence| {
            let wanted = sequence_id(sequence);
            let mut unknown = true;
            for held in known
                .iter_mut()
                .flat_map(|alternative| alternative.power_sequence.iter_mut().flatten())
                .filter(|held| wanted.is_none() || sequence_id(held) == wanted)
            {
                held.merge(sequence.clone());
                unknown = false;
            }
            unknown
        });
        if !new.is_empty() {
            change.power_sequence = Some(new);
            known.push(change);
        }
    }
    update.alternatives = Some(known);
}

fn sequence_id(sequence: &SmartEnergyManagementPsPowerSequence) -> Option<PowerSequenceId> {
    sequence.description.as_ref()?.sequence_id
}

/// Drops the sequences `keep` turns down, and the alternatives that leaves empty.
fn keep_sequences(data: &mut SmartEnergyManagementPsData, keep: impl Fn(PowerSequenceId) -> bool) {
    let Some(alternatives) = &mut data.alternatives else {
        return;
    };
    alternatives.retain_mut(|alternative| {
        let Some(sequences) = &mut alternative.power_sequence else {
            return true;
        };
        sequences.retain(|sequence| sequence_id(sequence).is_none_or(&keep));
        !sequences.is_empty()
    });
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::model::EntityType;

    /// Discovery's selectors can cut a read down. What else a command might do with them is
    /// refused, so that nothing is acknowledged and then not done.
    #[test]
    fn discovery_selectors_are_for_reading_only() {
        type Selectors = NodeManagementDetailedDiscoveryDataSelectors;
        let selectors = Selectors::default();
        let stored = NodeManagementDetailedDiscoveryData::default();
        let mut target = stored.clone();
        assert_eq!(
            Selectors::remove(&[&selectors], &mut target),
            Err(RestrictError::Unsupported)
        );
        assert_eq!(
            Selectors::address(&[&selectors], &stored, &mut target),
            Err(RestrictError::Unsupported)
        );
        assert_eq!(target, stored);
    }

    /// §7.1.3: each part a selector mentions is cut down, and the others stay whole.
    #[test]
    fn discovery_is_cut_down_by_device_and_by_entity() {
        type Selectors = NodeManagementDetailedDiscoveryDataSelectors;
        let stored: NodeManagementDetailedDiscoveryData = read(
            r#"[{"deviceInformation":[{"description":[
                    {"deviceAddress":[{"device":"d:_i:1_A"}]},{"deviceType":"ChargingStation"}]}]},
                {"entityInformation":[
                    [{"description":[{"entityAddress":[{"entity":[1]}]},{"entityType":"EVSE"}]}],
                    [{"description":[{"entityAddress":[{"entity":[1,1]}]},{"entityType":"EV"}]}]]}]"#,
        );
        let cut = |selectors: &[&str]| {
            let selectors: Vec<Selectors> = selectors.iter().map(|text| read(text)).collect();
            let mut target = stored.clone();
            Selectors::retain(&selectors.iter().collect::<Vec<_>>(), &mut target).unwrap();
            let entities = target.entity_information.unwrap_or_default();
            (
                target.device_information.is_some(),
                entities
                    .iter()
                    .filter_map(|entity| entity.description.as_ref()?.entity_type.clone())
                    .collect::<Vec<_>>(),
            )
        };
        let (evse, ev) = (EntityType::EVSE, EntityType::EV);

        let ev_only = r#"[{"entityInformation":[{"entityType":"EV"}]}]"#;
        let first = r#"[{"entityInformation":[{"entityAddress":[{"entity":[1]}]}]}]"#;
        assert_eq!(cut(&[ev_only]), (true, vec![ev.clone()]));
        assert_eq!(cut(&[first]), (true, vec![evse.clone()]));
        assert_eq!(
            cut(&[ev_only, first]),
            (true, vec![evse.clone(), ev.clone()])
        );

        let all = vec![evse, ev];
        for (selector, kept) in [
            (
                r#"[{"deviceInformation":[{"deviceType":"ChargingStation"}]}]"#,
                true,
            ),
            (
                r#"[{"deviceInformation":[{"deviceType":"Inverter"}]}]"#,
                false,
            ),
            (
                r#"[{"deviceInformation":[{"deviceAddress":[{"device":"d:_i:1_A"}]}]}]"#,
                true,
            ),
            (
                r#"[{"deviceInformation":[{"deviceAddress":[{"device":"d:_i:1_B"}]}]}]"#,
                false,
            ),
        ] {
            assert_eq!(cut(&[selector]), (kept, all.clone()), "{selector}");
        }
    }

    /// §7.5.3: a scenario selects the use cases that support it.
    #[test]
    fn use_cases_are_selected_by_scenario() {
        type Selectors = NodeManagementUseCaseDataSelectors;
        let stored: NodeManagementUseCaseData = read(
            r#"[{"useCaseInformation":[[{"actor":"CEM"},
                {"useCaseSupport":[[{"scenarioSupport":[1,2]}]]}]]}]"#,
        );
        for (scenario, kept) in [(2, 1), (3, 0)] {
            let selector: Selectors = read(&alloc::format!(
                r#"[{{"useCaseInformation":[{{"useCaseSupport":[{{"scenarioSupport":{scenario}}}]}}]}}]"#
            ));
            let mut target = stored.clone();
            Selectors::retain(&[&selector], &mut target).unwrap();
            assert_eq!(
                target.use_case_information.unwrap().len(),
                kept,
                "{scenario}"
            );
        }
    }

    /// A read of one offer returns that offer; a selector that reaches further is refused.
    #[test]
    fn a_power_sequence_is_read_by_its_identifier() {
        type Selectors = SmartEnergyManagementPsDataSelectors;
        let stored: SmartEnergyManagementPsData = read(
            r#"[{"alternatives":[
                [{"powerSequence":[[{"description":[{"sequenceId":1}]}]]}],
                [{"powerSequence":[[{"description":[{"sequenceId":2}]}]]}]]}]"#,
        );
        let one: Selectors = read(r#"[{"powerSequenceDescription":[{"sequenceId":2}]}]"#);
        let mut target = stored.clone();
        Selectors::retain(&[&one], &mut target).unwrap();
        assert_eq!(
            target.alternatives,
            Some(stored.alternatives.clone().unwrap()[1..].to_vec())
        );

        let mut target = stored.clone();
        assert_eq!(
            Selectors::retain(&[&Selectors::default()], &mut target),
            Err(RestrictError::Unsupported)
        );
        assert_eq!(target, stored);
    }

    fn read<T: serde::de::DeserializeOwned>(text: &str) -> T {
        crate::codec::from_slice(text.as_bytes()).expect(text)
    }
}
