//! Changing one entry of a peer's list, for both kinds of peer: one that merges a partial
//! write, and one that replaces its list with what it is sent.

use core::time::Duration;

use eebus::model::{
    Cmd, CmdClassifier, CmdData, Datagram, DeviceType, EntityType, FeatureAddress, FeatureType,
    Filter, Function, Header, LoadControlLimitData, LoadControlLimitId, LoadControlLimitListData,
    MsgCounter, Payload, Role, ScaledNumber, TimePeriod,
};
use eebus::spine::{Engine, LocalDevice, LocalEntity, LocalFeature, Operations};
use eebus::usecases::limitation::{self, Direction, LimitWrite};
use eebus::usecases::{WriteError, publish_entries, write_entries};

const NOW: Duration = Duration::from_secs(1);
const OURS: LoadControlLimitId = LoadControlLimitId(7);
const FOREIGN: LoadControlLimitId = LoadControlLimitId(9);

struct Pair {
    client_engine: Engine,
    client: FeatureAddress,
    server_engine: Engine,
    server: FeatureAddress,
}

impl Pair {
    fn new(operations: Operations) -> Self {
        let mut device =
            LocalDevice::new("i:1", "Manager-1", DeviceType::EnergyManagementSystem).unwrap();
        device
            .add_entity(
                LocalEntity::new([1], EntityType::CEM).with_feature(LocalFeature::new(
                    1,
                    FeatureType::Generic,
                    Role::Client,
                )),
            )
            .unwrap();
        let client = device.address_of(&[1], 1);
        let client_engine = Engine::new(device);

        let mut device = LocalDevice::new("i:2", "Battery-1", DeviceType::Inverter).unwrap();
        device
            .add_entity(
                LocalEntity::new([1], EntityType::Inverter).with_feature(
                    LocalFeature::new(1, FeatureType::LoadControl, Role::Server)
                        .with_function(Function::LoadControlLimitListData, operations),
                ),
            )
            .unwrap();
        let server = device.address_of(&[1], 1);
        let mut server_engine = Engine::new(device);
        publish_entries(
            &mut server_engine,
            &server,
            limits(vec![held(OURS, 3_000), held(FOREIGN, 9_000)]),
        );

        let mut pair = Self {
            client_engine,
            client,
            server_engine,
            server,
        };
        let theirs = eebus::spine::node_management(pair.server_engine.device().address());
        let ours = eebus::spine::node_management(pair.client_engine.device().address());
        pair.client_engine.read(
            &theirs,
            &ours,
            Function::NodeManagementDetailedDiscoveryData,
            NOW,
        );
        pair.settle();
        pair.client_engine
            .request_binding(&pair.client, &pair.server, NOW);
        pair.client_engine
            .request_subscription(&pair.client, &pair.server, NOW);
        pair.settle();
        pair
    }

    fn settle(&mut self) -> usize {
        let mut sent = 0;
        loop {
            let mut moved = false;
            while let Some(datagram) = self.client_engine.poll_transmit() {
                self.server_engine.handle_datagram(&datagram, NOW);
                (sent, moved) = (sent + 1, true);
            }
            while let Some(datagram) = self.server_engine.poll_transmit() {
                self.client_engine.handle_datagram(&datagram, NOW);
                moved = true;
            }
            if !moved {
                return sent;
            }
        }
    }

    fn read(&mut self) {
        self.client_engine.read(
            &self.server,
            &self.client,
            Function::LoadControlLimitListData,
            NOW,
        );
        self.settle();
    }

    fn limit(&mut self, limit: &LimitWrite) -> Result<(), WriteError> {
        write_entries(
            &mut self.client_engine,
            &self.client,
            &self.server,
            limitation::limit_write_data(limit, OURS, Direction::Consumption),
            limitation::limit_withdrawals(limit, OURS),
            NOW,
        )?;
        self.settle();
        Ok(())
    }

    fn entry(&self, id: LoadControlLimitId) -> LoadControlLimitData {
        let feature = self.server_engine.device().resolve(&self.server).unwrap();
        let Some(CmdData::LoadControlLimitListData(list)) =
            feature.data(&Function::LoadControlLimitListData)
        else {
            panic!("the limits are gone");
        };
        let mut entries = list.load_control_limit_data.iter().flatten();
        entries
            .find(|entry| entry.limit_id == Some(id))
            .expect("the entry is there")
            .clone()
    }
}

fn held(id: LoadControlLimitId, watts: i64) -> LoadControlLimitData {
    LoadControlLimitData {
        limit_id: Some(id),
        is_limit_changeable: Some(true),
        is_limit_active: Some(true),
        time_period: Some(TimePeriod {
            end_time: Some("PT10M".into()),
            ..Default::default()
        }),
        value: Some(ScaledNumber::whole(watts)),
    }
}

fn limits(entries: Vec<LoadControlLimitData>) -> CmdData {
    CmdData::LoadControlLimitListData(LoadControlLimitListData {
        load_control_limit_data: Some(entries),
    })
}

fn end_time(entry: &LoadControlLimitData) -> Option<Duration> {
    entry.time_period.as_ref()?.end_time.as_ref()?.as_duration()
}

/// 031-list-writes/SR-021: LPC §3.4.1.4, the same call for either kind of peer.
#[test]
fn an_open_ended_limit_withdraws_the_end_time_of_the_last_one() {
    for operations in [Operations::read_write(), Operations::read_write_full()] {
        let mut pair = Pair::new(operations);
        pair.read();
        pair.limit(&LimitWrite::active(4_200)).unwrap();

        let ours = pair.entry(OURS);
        assert_eq!(end_time(&ours), None, "{operations:?}");
        assert_eq!(ours.value, Some(ScaledNumber::whole(4_200)));
        assert_eq!(ours.is_limit_changeable, Some(true), "{operations:?}");
        assert_eq!(pair.entry(FOREIGN), held(FOREIGN, 9_000), "{operations:?}");
    }
}

#[test]
fn a_timed_limit_replaces_the_end_time() {
    for operations in [Operations::read_write(), Operations::read_write_full()] {
        let mut pair = Pair::new(operations);
        pair.read();
        let hour = Duration::from_secs(3_600);
        pair.limit(&LimitWrite::active_for(4_200, hour)).unwrap();
        assert_eq!(end_time(&pair.entry(OURS)), Some(hour), "{operations:?}");
    }
}

/// 031-list-writes/SR-020: a list that was never read is not overwritten.
#[test]
fn a_whole_list_is_not_written_before_it_was_read() {
    let unread = WriteError::ListNotRead(Function::LoadControlLimitListData);
    let mut pair = Pair::new(Operations::read_write_full());
    assert_eq!(pair.limit(&LimitWrite::active(4_200)), Err(unread));
    assert_eq!(pair.settle(), 0, "nothing was sent");
    assert_eq!(pair.entry(OURS), held(OURS, 3_000));

    pair.read();
    pair.limit(&LimitWrite::active(4_200)).unwrap();
    assert_eq!(pair.entry(FOREIGN), held(FOREIGN, 9_000));

    // A peer that merges needs no list.
    let mut pair = Pair::new(Operations::read_write());
    pair.limit(&LimitWrite::active(4_200)).unwrap();
    assert_eq!(pair.entry(FOREIGN), held(FOREIGN, 9_000));
}

/// 031-list-writes/SR-020: a partial notification shows one entry, not that there is no other.
#[test]
fn a_list_known_in_part_counts_as_unread() {
    let mut pair = Pair::new(Operations::read_write_full());
    let update = Cmd::with_data(limits(vec![held(OURS, 2_000)])).with_filter(Filter::partial());
    let notification = Datagram {
        header: Some(Header {
            specification_version: Some("1.3.0".into()),
            address_source: Some(pair.server.clone()),
            address_destination: Some(pair.client.clone()),
            msg_counter: Some(MsgCounter(1_000)),
            cmd_classifier: Some(CmdClassifier::Notify),
            ..Default::default()
        }),
        payload: Some(Payload {
            cmd: Some(vec![update]),
        }),
    };
    pair.client_engine.handle_datagram(&notification, NOW);
    let function = Function::LoadControlLimitListData;
    assert!(
        pair.client_engine
            .remote_data(&pair.server, &function)
            .is_some(),
        "something is known"
    );
    assert_eq!(
        pair.limit(&LimitWrite::active(4_200)),
        Err(WriteError::ListNotRead(function))
    );
    assert_eq!(pair.entry(FOREIGN), held(FOREIGN, 9_000));
}
