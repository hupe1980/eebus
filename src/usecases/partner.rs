//! Who controls an actor: the one client that holds every binding, and its heartbeat.
//!
//! LPC, LPP and COB share the rule. The controlled side falls back to safe values when the
//! controlling side goes quiet, so it has to know whose silence counts: that of the entity
//! bound to both of its writeable features, and of nobody else on the network.

use core::time::Duration;

use crate::model::{CmdData, FeatureAddress, FeatureType, Function, Role};
use crate::spine::{Engine, SpineEvent, same_entity, same_feature};

/// What an event meant for the partner.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PartnerEvent {
    /// One entity holds both bindings now.
    Identified(FeatureAddress),
    /// Its heartbeat arrived.
    Heartbeat,
}

#[derive(Debug)]
pub(crate) struct Partner {
    /// The two features it has to be bound to.
    served: [FeatureAddress; 2],
    /// The client-role `DeviceDiagnosis` its heartbeat is subscribed to from (SPINE §5.3.6:
    /// a subscription runs client → server, and `spine-go` refuses any other).
    diagnosis_client: FeatureAddress,
    /// Who holds each binding.
    bound: [Option<FeatureAddress>; 2],
    client: Option<FeatureAddress>,
    /// Its heartbeat feature, once subscribed to.
    diagnosis: Option<FeatureAddress>,
    discovery_asked: bool,
}

impl Partner {
    pub(crate) fn new(served: [FeatureAddress; 2], diagnosis_client: FeatureAddress) -> Self {
        Self {
            served,
            diagnosis_client,
            bound: [None, None],
            client: None,
            diagnosis: None,
            discovery_asked: false,
        }
    }

    /// The client feature it binds with.
    pub(crate) fn client(&self) -> Option<&FeatureAddress> {
        self.client.as_ref()
    }

    pub(crate) fn handle_event(
        &mut self,
        engine: &mut Engine,
        event: &SpineEvent,
        now: Duration,
    ) -> Option<PartnerEvent> {
        match event {
            // `resolved`, not `data`: a notification may be partial, and a heartbeat that
            // carries only its counter still has the timeout the peer announced.
            SpineEvent::DataNotified {
                feature, resolved, ..
            }
            | SpineEvent::ReplyReceived {
                feature, resolved, ..
            } => (self
                .diagnosis
                .as_ref()
                .is_some_and(|partner| same_feature(partner, feature))
                && matches!(resolved, CmdData::DeviceDiagnosisHeartbeatData(_)))
            .then_some(PartnerEvent::Heartbeat),
            SpineEvent::BindingGranted { client, server } => {
                let event = self.on_binding(client, server);
                self.follow_heartbeat(engine, now);
                event
            }
            // Its own features arrived: the subscription can now be addressed.
            SpineEvent::DiscoveryUpdated { .. } => {
                self.follow_heartbeat(engine, now);
                None
            }
            SpineEvent::BindingReleased { client, server } => {
                let index = self
                    .served
                    .iter()
                    .position(|own| same_feature(own, server))?;
                if self.bound[index]
                    .take_if(|bound| same_feature(bound, client))
                    .is_some()
                {
                    self.forget();
                }
                None
            }
            SpineEvent::PeerRemoved { device } => {
                for binding in &mut self.bound {
                    binding.take_if(|client| client.device.as_ref() == Some(device));
                }
                if self
                    .client
                    .as_ref()
                    .and_then(|client| client.device.as_ref())
                    == Some(device)
                {
                    self.forget();
                }
                None
            }
            _ => None,
        }
    }

    fn forget(&mut self) {
        self.client = None;
        self.diagnosis = None;
        self.discovery_asked = false;
    }

    fn on_binding(
        &mut self,
        client: &FeatureAddress,
        server: &FeatureAddress,
    ) -> Option<PartnerEvent> {
        let index = self.served.iter().position(|own| own == server)?;
        self.bound[index] = Some(client.clone());

        // The engine binds features installed together to one entity; this says so.
        let [Some(a), Some(b)] = &self.bound else {
            return None;
        };
        if self.client.is_some() || !same_entity(a, b) {
            return None;
        }
        self.client = Some(a.clone());
        Some(PartnerEvent::Identified(a.clone()))
    }

    /// Subscribes to the partner's heartbeat as soon as its address is known.
    fn follow_heartbeat(&mut self, engine: &mut Engine, now: Duration) {
        let Some(client) = self.client.as_ref().filter(|_| self.diagnosis.is_none()) else {
            return;
        };
        let Some(device) = client.device.clone() else {
            return;
        };
        let entity = crate::spine::entity_path(client);
        let diagnosis = engine
            .peer(&device)
            .and_then(|remote| remote.entity(&entity))
            .and_then(|entity| entity.feature(&FeatureType::DeviceDiagnosis, Role::Server))
            .map(|feature| feature.address.clone());

        if let Some(diagnosis) = diagnosis {
            engine.request_subscription(&self.diagnosis_client, &diagnosis, now);
            self.diagnosis = Some(diagnosis);
        } else if !self.discovery_asked {
            // The answer comes back here as `DiscoveryUpdated`. Asked once: a partner that
            // serves no `DeviceDiagnosis` will not grow one, and asking on every update
            // would answer its own reply forever.
            self.discovery_asked = true;
            let source = crate::spine::node_management(engine.device().address());
            let destination = crate::spine::node_management(&device);
            engine.read(
                &destination,
                &source,
                Function::NodeManagementDetailedDiscoveryData,
                now,
            );
        }
    }
}
