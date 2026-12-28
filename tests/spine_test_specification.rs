//! `EEBus_SPINE_TestSpecification_V1.0.0`, run step by step.
//!
//! Each test sends the datagrams of the case it names, with the parameters of its `PAR_`
//! block, and checks the expected result of every step. The test tool speaks JSON, so what
//! a case says about the *wire* — an unknown element, a missing `scale` — is what is
//! exercised.

mod common;

use core::time::Duration;

use eebus::model::{CmdClassifier, CmdData, Datagram, ErrorNumber, FeatureAddress};
use eebus::spine::{Engine, LocalDevice, LocalEntity, LocalFeature};
use eebus::usecases::limitation::{self, Direction};

const TOOL: &str = "d:_i:11111_TestTool-1";
const DUT: &str = "d:_i:67890_HeatPump-1";

/// The primary NodeManagement instance, as an address on the wire.
fn nm(device: &str) -> String {
    address(device, 0, 0)
}

fn address(device: &str, entity: u32, feature: u32) -> String {
    format!(r#"[{{"device":"{device}"}},{{"entity":[{entity}]}},{{"feature":{feature}}}]"#)
}

/// One datagram of the test tool. What a case does not set is `PAR_default`.
#[derive(Clone)]
struct Message {
    version: &'static str,
    source: String,
    destination: String,
    counter: u64,
    reference: Option<u64>,
    classifier: &'static str,
    ack: Option<bool>,
    /// The elements of the `cmd`, comma separated.
    cmd: String,
}

fn message(counter: u64, classifier: &'static str, cmd: impl Into<String>) -> Message {
    Message {
        version: "1.3.0",
        source: nm(TOOL),
        destination: nm(DUT),
        counter,
        reference: None,
        classifier,
        ack: None,
        cmd: cmd.into(),
    }
}

/// A read, in the form most deployed stacks send: an empty instance of the function.
fn read(counter: u64, function: &str) -> Message {
    message(counter, "read", format!(r#"{{"{function}":[]}}"#))
}

/// A call or a write, which every case sends with `ackRequest`.
fn acknowledged(counter: u64, classifier: &'static str, cmd: impl Into<String>) -> Message {
    Message {
        ack: Some(true),
        ..message(counter, classifier, cmd)
    }
}

impl Message {
    fn json(&self) -> String {
        let mut header = format!(
            r#"{{"specificationVersion":"{}"}},{{"addressSource":{}}},{{"addressDestination":{}}},{{"msgCounter":{}}}"#,
            self.version, self.source, self.destination, self.counter
        );
        if let Some(reference) = self.reference {
            header += &format!(r#",{{"msgCounterReference":{reference}}}"#);
        }
        header += &format!(r#",{{"cmdClassifier":"{}"}}"#, self.classifier);
        if let Some(ack) = self.ack {
            header += &format!(r#",{{"ackRequest":{ack}}}"#);
        }
        format!(
            r#"{{"datagram":[{{"header":[{header}]}},{{"payload":[{{"cmd":[[{}]]}}]}}]}}"#,
            self.cmd
        )
    }

    fn decode(&self) -> Datagram {
        let json = self.json();
        eebus::model::from_json_str(&json).unwrap_or_else(|error| panic!("{error}: {json}"))
    }

    /// Sends this and returns everything the device answers.
    fn to(&self, dut: &mut Engine) -> Vec<Datagram> {
        dut.handle_datagram(&self.decode(), Duration::ZERO);
        sent_by(dut)
    }
}

fn sent_by(dut: &mut Engine) -> Vec<Datagram> {
    core::iter::from_fn(|| dut.poll_transmit()).collect()
}

/// A device that is a client of detailed discovery and has a NodeManagement to serve.
fn dut() -> Engine {
    use eebus::model::{DeviceType, EntityType, FeatureType, Role};

    let mut device =
        LocalDevice::new("i:67890", "HeatPump-1", DeviceType::HeatGenerationSystem).unwrap();
    device
        .add_entity(
            LocalEntity::new([1], EntityType::HeatPumpAppliance).with_feature(LocalFeature::new(
                1,
                FeatureType::Generic,
                Role::Client,
            )),
        )
        .unwrap();
    let mut engine = Engine::new(device);
    engine.add_use_case([1], 1, &eebus::usecases::lpc::CONTROLLABLE_SYSTEM);
    engine
}

fn data(datagram: &Datagram) -> &CmdData {
    datagram.payload.as_ref().unwrap().cmd.as_ref().unwrap()[0]
        .data
        .as_ref()
        .expect("a payload")
}

/// The one answer, which has to be a `resultData`.
fn result(answers: &[Datagram]) -> ErrorNumber {
    let [answer] = answers else {
        panic!("expected one answer, saw {answers:?}");
    };
    let CmdData::ResultData(result) = data(answer) else {
        panic!("expected a result, saw {answer:?}");
    };
    result.error_number.expect("an error number")
}

/// The one answer, which has to be a `reply`.
fn reply(answers: &[Datagram]) -> &CmdData {
    let [answer] = answers else {
        panic!("expected one answer, saw {answers:?}");
    };
    let header = answer.header.as_ref().unwrap();
    assert_eq!(header.cmd_classifier, Some(CmdClassifier::Reply));
    data(answer)
}

fn is_discovery(answers: &[Datagram]) -> bool {
    matches!(
        reply(answers),
        CmdData::NodeManagementDetailedDiscoveryData(_)
    )
}

const DISCOVERY: &str = "nodeManagementDetailedDiscoveryData";

/// Whether an address is a primary NodeManagement instance, whatever its device.
fn is_primary(address: Option<&FeatureAddress>) -> bool {
    address.is_some_and(eebus::spine::is_node_management)
}

// ---- 4.1 Compatibility ------------------------------------------------------------

/// `TC_SPINE_COMP_001`: a read of a function nobody has heard of.
#[test]
fn comp_001_an_unknown_function_is_rejected() {
    let unknown = Message {
        version: "1.999.999",
        ..read(1, "qXbRtYnWzKpLmVcDsGhJ")
    };
    assert_eq!(
        result(&unknown.to(&mut dut())),
        ErrorNumber::CommandNotSupported
    );

    let named = Message {
        cmd: r#"{"function":"qXbRtYnWzKpLmVcDsGhJ"}"#.into(),
        ..unknown
    };
    assert_eq!(
        result(&named.to(&mut dut())),
        ErrorNumber::CommandNotSupported
    );
}

/// `TC_SPINE_COMP_002`: a peer with a higher minor version.
#[test]
fn comp_002_a_future_minor_version_is_served() {
    let future = Message {
        version: "1.999.999",
        ..read(1, DISCOVERY)
    };
    assert!(is_discovery(&future.to(&mut dut())));
}

/// `TC_SPINE_COMP_003`: a discovery reply full of what a later version could introduce.
#[test]
fn comp_003_unknown_elements_and_types_are_ignored() {
    let mut dut = dut();
    let [request, _] = dut.start_discovery(Duration::ZERO);
    sent_by(&mut dut);

    let answers = Message {
        version: "1.999.999",
        reference: Some(request.get()),
        ..message(
            1,
            "reply",
            r#"{"nodeManagementDetailedDiscoveryData":[
                {"entityInformation":[[{"description":[
                    {"entityAddress":[{"entity":[99]}]},
                    {"entityType":"unsupportedEntityType"}]}]]},
                {"featureInformation":[[{"description":[
                    {"featureAddress":[{"entity":[99]},{"feature":99}]},
                    {"featureType":"unsupportedFeatureType"},
                    {"role":"server"},
                    {"notInAnySchema":"testData"}]}]]}]}"#,
        )
    }
    .to(&mut dut);

    assert!(answers.is_empty(), "{answers:?}");
    let peer = dut.peers().next().expect("the reply was taken up");
    assert_eq!(peer.entity(&[99]).expect("entity 99").features.len(), 1);
}

/// `TC_SPINE_COMP_004`: a reply that breaks the schema, with an acknowledgement asked for. A
/// connection drops what does not parse, and no error goes back.
#[test]
fn comp_004_an_invalid_reply_is_not_answered_with_an_error() {
    let mut dut = dut();
    let [request, _] = dut.start_discovery(Duration::ZERO);
    sent_by(&mut dut);
    let invalid = Message {
        reference: Some(request.get()),
        ..acknowledged(
            1,
            "reply",
            r#"{"nodeManagementDetailedDiscoveryData":[
                {"entityInformation":[[{"description":[
                    {"entityAddress":[{"entity":["InvalidStringValue"]}]}]}]]}]}"#,
        )
    };
    if let Ok(datagram) = eebus::model::from_json_str(&invalid.json()) {
        dut.handle_datagram(&datagram, Duration::ZERO);
    }
    for answer in sent_by(&mut dut) {
        assert!(result(&[answer]).is_success());
    }
    assert!(dut.peers().next().is_none(), "and nothing was taken up");
}

/// `TC_SPINE_COMP_005`: every version string this device sends, and the sub-revision.
#[test]
fn comp_005_versions_are_strictly_formatted() {
    let strict = |version: &str| {
        let parts: Vec<&str> = version.split('.').collect();
        parts.len() == 3
            && !parts[0].starts_with('0')
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    };
    let mut dut = dut();

    let answers = read(1, DISCOVERY).to(&mut dut);
    let header = answers[0].header.as_ref().unwrap();
    assert!(strict(
        header.specification_version.as_ref().unwrap().as_str()
    ));
    let CmdData::NodeManagementDetailedDiscoveryData(discovery) = reply(&answers) else {
        panic!("expected discovery");
    };
    let versions = discovery
        .specification_version_list
        .as_ref()
        .and_then(|l| l.specification_version.as_ref())
        .unwrap();
    assert!(!versions.is_empty() && versions.iter().all(|v| strict(v.as_str())));

    let answers = read(2, "nodeManagementUseCaseData").to(&mut dut);
    let CmdData::NodeManagementUseCaseData(use_cases) = reply(&answers) else {
        panic!("expected use cases");
    };
    let mut seen = 0;
    for support in use_cases
        .use_case_information
        .iter()
        .flatten()
        .flat_map(|i| i.use_case_support.iter().flatten())
    {
        assert!(strict(support.use_case_version.as_ref().unwrap().as_str()));
        assert!(
            support
                .use_case_document_sub_revision
                .as_ref()
                .is_some_and(|revision| !revision.is_empty())
        );
        seen += 1;
    }
    assert!(seen > 0);
}

/// `TC_SPINE_COMP_006`: malformed and unsupported versions are refused, and the leading
/// `v` that is in the field is tolerated.
#[test]
fn comp_006_version_format_variations() {
    let with = |version| {
        Message {
            version,
            ..read(1, DISCOVERY)
        }
        .to(&mut dut())
    };
    for refused in ["TS1.3.0", "V0.3.0", "v0.3.0", "0.3.0", "2.0.0"] {
        assert!(!result(&with(refused)).is_success(), "{refused}");
    }
    for tolerated in ["V1.3.0", "v1.3.0"] {
        assert!(is_discovery(&with(tolerated)), "{tolerated}");
    }
}

// ---- 4.2 Datagrams and message counters -------------------------------------------

/// `TC_SPINE_DATA_001`: this device's own counters ascend.
#[test]
fn data_001_counters_ascend() {
    let mut dut = dut();
    let counters: Vec<u64> = (1..=20)
        .map(|counter| {
            let answers = read(counter, DISCOVERY).to(&mut dut);
            assert!(is_discovery(&answers));
            answers[0]
                .header
                .as_ref()
                .unwrap()
                .msg_counter
                .unwrap()
                .get()
        })
        .collect();
    assert!(counters.is_sorted_by(|a, b| a < b), "{counters:?}");
}

/// `TC_SPINE_DATA_002`: a peer may skip counters.
#[test]
fn data_002_skipped_counters_are_accepted() {
    let mut dut = dut();
    for counter in [21_012, 123_321] {
        assert!(is_discovery(&read(counter, DISCOVERY).to(&mut dut)));
    }
}

/// `TC_SPINE_DATA_003`: a counter below the last one is a peer that restarted.
#[test]
fn data_003_a_counter_reset_is_processed() {
    let mut dut = dut();
    for counter in [123_456, 1_000, 2_000] {
        assert!(
            is_discovery(&read(counter, DISCOVERY).to(&mut dut)),
            "{counter}"
        );
    }
}

/// `TC_SPINE_DATA_004`: a reply names the read it answers.
#[test]
fn data_004_a_reply_references_its_request() {
    let mut dut = dut();
    for counter in (0..20).map(|i| 88_777 + 200 * i) {
        let answers = read(counter, DISCOVERY).to(&mut dut);
        assert!(is_discovery(&answers));
        let reference = answers[0].header.as_ref().unwrap().msg_counter_reference;
        assert_eq!(reference.map(|r| r.get()), Some(counter));
    }
}

/// `TC_SPINE_DATA_005`: a notification that asks for an acknowledgement gets one.
#[test]
fn data_005_a_notify_is_acknowledged() {
    let notify = acknowledged(
        1,
        "notify",
        r#"{"filter":[[{"cmdControl":[{"partial":[]}]}]]},
           {"nodeManagementDetailedDiscoveryData":[
               {"entityInformation":[[{"description":[
                   {"entityAddress":[{"entity":[0]}]},
                   {"entityType":"DeviceInformation"},
                   {"lastStateChange":"modified"}]}]]}]}"#,
    );
    assert_eq!(result(&notify.to(&mut dut())), ErrorNumber::None);
}

fn result_with_ack_request(counter: u64, reference: u64) -> Message {
    Message {
        reference: Some(reference),
        ..acknowledged(counter, "result", r#"{"resultData":[{"errorNumber":0}]}"#)
    }
}

/// `TC_SPINE_DATA_006`: a result is never answered, not even one that asks for it.
#[test]
fn data_006_a_result_is_not_answered() {
    let mut dut = dut();
    let answers = read(1, DISCOVERY).to(&mut dut);
    let reply = answers[0].header.as_ref().unwrap().msg_counter.unwrap();
    assert!(
        result_with_ack_request(2, reply.get())
            .to(&mut dut)
            .is_empty()
    );
}

/// `TC_SPINE_DATA_007`: a read is answered by its reply, whatever `ackRequest` says.
#[test]
fn data_007_ack_request_on_a_read_is_ignored() {
    let mut dut = dut();
    for (counter, ack) in [(1, false), (2, true)] {
        let read = Message {
            ack: Some(ack),
            ..read(counter, DISCOVERY)
        };
        // `reply` insists on exactly one answer.
        assert!(is_discovery(&read.to(&mut dut)));
    }
}

/// `TC_SPINE_DATA_008`: nor is the result that answers this device's own request.
#[test]
fn data_008_a_result_to_an_own_request_is_not_answered() {
    let mut dut = dut();
    let [request, _] = dut.start_discovery(Duration::ZERO);
    sent_by(&mut dut);
    assert!(
        result_with_ack_request(1, request.get())
            .to(&mut dut)
            .is_empty()
    );
}

// ---- 4.3 to 4.6 NodeManagement ----------------------------------------------------

fn relation_call(counter: u64, function: &str, element: &str, ends: (&str, &str)) -> Message {
    acknowledged(
        counter,
        "call",
        format!(
            r#"{{"{function}":[{{"{element}":[{{"clientAddress":{}}},{{"serverAddress":{}}}]}}]}}"#,
            ends.0, ends.1
        ),
    )
}

fn nm_subscription_request(counter: u64) -> Message {
    relation_call(
        counter,
        "nodeManagementSubscriptionRequestCall",
        "subscriptionRequest",
        (&nm(TOOL), &nm(DUT)),
    )
}

/// The primary NodeManagement subscriptions the device reports, read as step 2 of
/// `TC_SPINE_SUBS_001` does.
fn reported_nm_subscriptions(dut: &mut Engine, counter: u64) -> usize {
    let answers = read(counter, "nodeManagementSubscriptionData").to(dut);
    let CmdData::NodeManagementSubscriptionData(table) = reply(&answers) else {
        panic!("expected the subscription table");
    };
    table
        .subscription_entry
        .iter()
        .flatten()
        .filter(|entry| {
            is_primary(entry.client_address.as_ref()) && is_primary(entry.server_address.as_ref())
        })
        .count()
}

/// `TC_SPINE_FC_001`: a well-formed call sent anywhere but the primary NodeManagement.
#[test]
fn fc_001_a_call_to_another_destination_is_rejected() {
    let mut dut = dut();
    for feature in [0, 1] {
        let astray = Message {
            destination: address(DUT, 1, feature),
            ..nm_subscription_request(1)
        };
        assert!(!result(&astray.to(&mut dut)).is_success(), "[1]/{feature}");
    }
    assert!(dut.relations().subscriptions().is_empty());
}

/// `TC_SPINE_DDISC_001`: an unknown partner is asked who it is.
#[test]
fn ddisc_001_a_new_partner_is_sent_a_discovery_read() {
    let mut dut = dut();
    dut.start_discovery(Duration::ZERO);
    let first = &sent_by(&mut dut)[0];
    assert_eq!(
        first.header.as_ref().unwrap().cmd_classifier,
        Some(CmdClassifier::Read)
    );
    assert_eq!(data(first).key(), DISCOVERY);
}

/// `TC_SPINE_DDISC_002`: a partner that says nothing is tried again after thirty seconds,
/// within the two seconds of tolerance the specification grants.
#[test]
fn ddisc_002_a_silent_partner_is_tried_again_after_thirty_seconds() {
    let mut dut = dut();
    dut.start_discovery(Duration::ZERO);
    sent_by(&mut dut);
    let retried = loop {
        let at = dut.poll_timeout().expect("a retry is planned");
        dut.handle_timeout(at);
        if let Some(retry) = sent_by(&mut dut).first() {
            assert_eq!(data(retry).key(), DISCOVERY);
            break at.as_secs();
        }
    };
    assert!((30..=32).contains(&retried), "after {retried} s");
}

/// `TC_SPINE_BIND_001`: nobody may bind to NodeManagement.
#[test]
fn bind_001_a_binding_to_node_management_is_denied() {
    let mut dut = dut();
    let request = relation_call(
        1,
        "nodeManagementBindingRequestCall",
        "bindingRequest",
        (&nm(TOOL), &nm(DUT)),
    );
    assert!(!result(&request.to(&mut dut)).is_success());

    let answers = read(2, "nodeManagementBindingData").to(&mut dut);
    let CmdData::NodeManagementBindingData(table) = reply(&answers) else {
        panic!("expected the binding table");
    };
    assert_eq!(table.binding_entry, None);
}

/// `TC_SPINE_SUBS_001`: NodeManagement accepts subscriptions, and reports them.
#[test]
fn subs_001_a_node_management_subscription_is_granted_and_listed() {
    let mut dut = dut();
    assert_eq!(
        result(&nm_subscription_request(1).to(&mut dut)),
        ErrorNumber::None
    );
    assert_eq!(reported_nm_subscriptions(&mut dut, 2), 1);
}

/// `TC_SPINE_SUBS_002`: deleting twice is deleting once.
#[test]
fn subs_002_a_subscription_is_deleted_idempotently() {
    let mut dut = dut();
    nm_subscription_request(1).to(&mut dut);
    for counter in [2, 3] {
        let delete = relation_call(
            counter,
            "nodeManagementSubscriptionDeleteCall",
            "subscriptionDelete",
            (&nm(TOOL), &nm(DUT)),
        );
        assert_eq!(result(&delete.to(&mut dut)), ErrorNumber::None);
    }
    assert_eq!(reported_nm_subscriptions(&mut dut, 4), 0);
}

// ---- The cases that need a running limitation -------------------------------------

/// `PRE_SPINE_Scenario_LpcLpp_S1_S3`, with the test tool speaking as the Energy Guard.
struct Limitation {
    pair: common::Pair,
    counter: u64,
}

impl Limitation {
    fn established(direction: Direction) -> Self {
        let mut pair = common::Pair::with_direction(direction);
        pair.commission();
        Self {
            pair,
            counter: 700_000,
        }
    }

    fn device(&self) -> String {
        self.pair.device().as_str().into()
    }

    fn guard(&self) -> String {
        let client = self.pair.guard_client();
        client.device.unwrap().as_str().into()
    }

    /// Sends one message as the Energy Guard and returns what the device answers it with.
    fn send(&mut self, message: Message) -> Vec<Datagram> {
        self.counter += 1;
        let message = Message {
            counter: self.counter,
            ..message
        };
        // The pair's own Energy Guard stays out of it: the test tool is the guard now.
        let pair = &mut self.pair;
        pair.pump_engine
            .handle_datagram(&message.decode(), pair.now);
        while let Some(event) = pair.pump_engine.poll_event() {
            pair.pump
                .handle_event_with(&mut pair.pump_engine, &event, pair.now, |_, write| {
                    (pair.pump_policy)(write)
                });
        }
        sent_by(&mut pair.pump_engine)
            .into_iter()
            .filter(|datagram| {
                let reference = datagram.header.as_ref().unwrap().msg_counter_reference;
                reference.is_some_and(|r| r.get() == self.counter)
            })
            .collect()
    }

    /// `PAR_notifyAck`, which every one of these cases sends before its write.
    fn heartbeat(&mut self) -> ErrorNumber {
        let notify = Message {
            source: address(&self.guard(), 1, 2),
            destination: address(&self.device(), 1, 5),
            ..acknowledged(
                0,
                "notify",
                r#"{"deviceDiagnosisHeartbeatData":[{"timestamp":"2026-10-01T12:00:00Z"}]}"#,
            )
        };
        result(&self.send(notify))
    }

    /// A partial write that names its limit by a selector, as every `PAR_write` does.
    fn write(&mut self, version: &'static str, limit: &str) -> ErrorNumber {
        let id = limitation::limit_id(self.pair.direction).0;
        let write = Message {
            version,
            source: address(&self.guard(), 1, 1),
            destination: address(&self.device(), 1, 1),
            ..acknowledged(
                0,
                "write",
                format!(
                    r#"{{"filter":[[{{"cmdControl":[{{"partial":[]}}]}},
                        {{"loadControlLimitListDataSelectors":[{{"limitId":{id}}}]}}]]}},
                       {{"loadControlLimitListData":[{{"loadControlLimitData":[[{limit}]]}}]}}"#
                ),
            )
        };
        result(&self.send(write))
    }

    fn limit(&mut self) -> eebus::model::LoadControlLimitData {
        let read = Message {
            source: address(&self.guard(), 1, 1),
            destination: address(&self.device(), 1, 1),
            ..read(0, "loadControlLimitListData")
        };
        let answers = self.send(read);
        let CmdData::LoadControlLimitListData(list) = reply(&answers) else {
            panic!("expected the limits");
        };
        list.load_control_limit_data.as_ref().unwrap()[0].clone()
    }
}

/// `TC_SPINE_BIND_002`: once the binding is gone, so is the permission to write.
#[test]
fn bind_002_a_write_after_the_binding_is_released_is_rejected() {
    let mut lab = Limitation::established(Direction::Consumption);
    let ends = (address(&lab.guard(), 1, 1), address(&lab.device(), 1, 1));
    let delete = Message {
        source: nm(&lab.guard()),
        ..relation_call(
            0,
            "nodeManagementBindingDeleteCall",
            "bindingDelete",
            (&ends.0, &ends.1),
        )
    };
    assert_eq!(result(&lab.send(delete)), ErrorNumber::None);
    assert_eq!(lab.heartbeat(), ErrorNumber::None);
    assert_eq!(
        lab.write(
            "1.3.0",
            r#"{"isLimitActive":true},{"value":[{"number":4200},{"scale":0}]}"#
        ),
        ErrorNumber::BindingRequired
    );

    let read = Message {
        source: nm(&lab.guard()),
        ..read(0, "nodeManagementBindingData")
    };
    let answers = lab.send(read);
    let CmdData::NodeManagementBindingData(table) = reply(&answers) else {
        panic!("expected the binding table");
    };
    let load_control = lab.pair.pump_load_control();
    assert!(
        table
            .binding_entry
            .iter()
            .flatten()
            .all(|entry| entry.server_address.as_ref() != Some(&load_control))
    );
}

/// `TC_SPINE_RTS_004`: an unknown element beside a selected and identified limit.
#[test]
fn rts_004_a_write_with_an_unknown_element_is_accepted() {
    for direction in [Direction::Consumption, Direction::Production] {
        let mut lab = Limitation::established(direction);
        assert_eq!(lab.heartbeat(), ErrorNumber::None);
        assert_eq!(
            lab.write(
                "1.999.999",
                &format!(
                    r#"{{"limitId":{}}},{{"isLimitActive":false}},{{"notInAnySchema":"testData"}}"#,
                    limitation::limit_id(direction).0
                )
            ),
            ErrorNumber::None
        );
        assert_eq!(lab.limit().is_limit_active, Some(false));
    }
}

/// `TC_SPINE_RTS_005`: a selected limit written without its scale keeps the stored one.
#[test]
fn rts_005_a_missing_scale_is_merged() {
    for (direction, sign) in [(Direction::Consumption, 1), (Direction::Production, -1)] {
        let mut lab = Limitation::established(direction);
        assert_eq!(lab.heartbeat(), ErrorNumber::None);
        let opening = format!(
            r#"{{"isLimitActive":true}},{{"value":[{{"number":{}}},{{"scale":2}}]}}"#,
            sign * 42
        );
        assert_eq!(lab.write("1.3.0", &opening), ErrorNumber::None);
        let scale = lab.limit().value.unwrap().scale.unwrap();

        let number = sign * 3_000;
        assert_eq!(
            lab.write(
                "1.3.0",
                &format!(r#"{{"isLimitActive":true}},{{"value":[{{"number":{number}}}]}}"#)
            ),
            ErrorNumber::None
        );
        let limit = lab.limit();
        assert_eq!(limit.is_limit_active, Some(true));
        assert_eq!(
            limit.value.unwrap().to_f64(),
            Some(number as f64 * 10_f64.powi(scale.get().into()))
        );
    }
}

/// `PRE_SPINE_Scenario_LpcLpp_S1_S3` between the two actors of this crate: the bindings, the
/// heartbeats, the failsafe values, and a limit that is applied.
fn completes_the_scenario(pair: &mut common::Pair) {
    pair.forget_history();
    pair.trace.clear();
    pair.commission();
    let device = pair.device();
    let limit = limitation::LimitWrite::active(4_000.0);
    pair.guard
        .require(&device, pair.direction, Some(limit))
        .expect("a valid limit");
    for _ in 0..12 {
        pair.advance(Duration::from_secs(10));
    }
    assert!(pair.guard.is_ready(&device, pair.direction));
    assert_eq!(pair.accepted().last(), Some(&limit));
    let system = pair.pump.system(pair.direction).unwrap();
    assert_eq!(
        system.effective_limit(),
        limitation::EffectiveLimit::active(4_000.0)
    );
    let accepted = |report: &limitation::GuardEvent| {
        matches!(report, limitation::GuardEvent::FailsafeAccepted { .. })
    };
    assert!(pair.reports.iter().any(accepted), "scenario 2");
}

/// Commissions an appliance and a guard, with what is on the wire changed by `edit`.
fn completes_with(edit: fn(&'static str, String) -> String) {
    for direction in [Direction::Consumption, Direction::Production] {
        let mut pair = common::Pair::with_direction(direction);
        pair.on_the_wire = edit;
        completes_the_scenario(&mut pair);
    }
}

/// Replaces what has to be there to be replaced, in the messages that carry it.
fn replaced(json: String, marker: &str, from: &str, to: &str) -> String {
    if !json.contains(marker) {
        return json;
    }
    assert!(json.contains(from), "{from} in {json}");
    json.replace(from, to)
}

fn from_the_future(json: String) -> String {
    json.replace(
        r#""specificationVersion":"1.3.0""#,
        r#""specificationVersion":"1.999.999""#,
    )
}

/// `TC_SPINE_ENTITY_001`: the Controllable System comes back on another entity, with other
/// limit identifiers. The Energy Guard finds both again and keeps nothing it knew.
#[test]
fn entity_001_a_moved_controllable_system_is_found_again() {
    fn renumbered(from: &'static str, json: String) -> String {
        let own = [Direction::Consumption, Direction::Production]
            .map(|direction| limitation::limit_id(direction).0);
        own.into_iter().fold(json, |json, id| {
            let (here, there) = (
                format!(r#""limitId":{id}}}"#),
                format!(r#""limitId":{}}}"#, id + 70),
            );
            match from {
                "pump" => json.replace(&here, &there),
                _ => json.replace(&there, &here),
            }
        })
    }
    for direction in [Direction::Consumption, Direction::Production] {
        let mut pair = common::Pair::with_direction(direction);
        completes_the_scenario(&mut pair);
        pair.move_pump(1 + 51);
        pair.on_the_wire = renumbered;
        completes_the_scenario(&mut pair);
        let moved: Vec<String> = pair
            .wire()
            .into_iter()
            .filter(|line| line.contains(r#""cmdClassifier":"write""#))
            .collect();
        assert!(!moved.is_empty());
        let elsewhere = moved.iter().find(|l| !l.contains(r#""entity":[52]"#));
        assert_eq!(elsewhere, None);
    }
}

/// `TC_SPINE_ENTITY_002`: the Energy Guard comes back on another entity, and the Controllable
/// System subscribes to the heartbeat there.
#[test]
fn entity_002_a_moved_energy_guard_is_subscribed_to_again() {
    for direction in [Direction::Consumption, Direction::Production] {
        let mut pair = common::Pair::with_direction(direction);
        completes_the_scenario(&mut pair);
        pair.move_guard(1 + 37);
        completes_the_scenario(&mut pair);
        let heartbeat = pair.guard_engine.device().address_of(&[38], 2);
        let relations = pair.guard_engine.relations().subscriptions();
        assert!(relations.iter().any(|held| held.server == heartbeat));
    }
}

/// `TC_SPINE_RTS_001`: the Energy Guard's client feature has a type nobody would expect.
#[test]
fn rts_001_an_arbitrary_client_feature_type_is_tolerated() {
    completes_with(|from, json| match from {
        "box" => replaced(
            json,
            r#""featureInformation""#,
            r#""featureType":"Generic""#,
            r#""featureType":"DeviceClassification""#,
        ),
        _ => json,
    });
}

/// `TC_SPINE_RTS_002`: nor does a type of a future release matter.
#[test]
fn rts_002_an_unknown_client_feature_type_is_tolerated() {
    completes_with(|from, json| match from {
        "box" => from_the_future(replaced(
            json,
            r#""featureInformation""#,
            r#""featureType":"Generic""#,
            r#""featureType":"unsupportedFeatureType""#,
        )),
        _ => json,
    });
}

/// `TC_SPINE_RTS_003`: of two Energy Guards on one device, the heartbeat of the one that
/// binds is subscribed to.
#[test]
fn rts_003_the_binding_says_which_guard_to_subscribe_to() {
    use eebus::model::{DeviceType, EntityType};
    use eebus::spine::node_management;

    let mut pair = common::Pair::new();
    let mut tool =
        LocalDevice::new("i:11111", "TestTool-1", DeviceType::ElectricitySupplySystem).unwrap();
    for entity in [1, 2] {
        tool.add_entity(
            LocalEntity::new([entity], EntityType::GridGuard)
                .with_feature(limitation::client_feature(1))
                .with_feature(limitation::device_diagnosis_feature(2)),
        )
        .unwrap();
    }
    let mut tool = Engine::new(tool);
    for entity in [1, 2] {
        tool.add_use_case([entity], 1, &eebus::usecases::lpc::ENERGY_GUARD);
    }
    let tool_nm = node_management(tool.device().address());
    let pump_nm = node_management(pair.pump_engine.device().address());
    let now = Duration::ZERO;
    for function in [
        eebus::model::Function::NodeManagementDetailedDiscoveryData,
        eebus::model::Function::NodeManagementUseCaseData,
    ] {
        pair.pump_engine.read(&tool_nm, &pump_nm, function, now);
    }
    // The second entity is client A of the case.
    let client = tool.device().address_of(&[2], 1);
    for feature in [1, 2] {
        let server = pair.pump_engine.device().address_of(&[1], feature);
        tool.request_binding(&client, &server, now);
    }
    for _ in 0..32 {
        for datagram in sent_by(&mut tool) {
            pair.pump_engine.handle_datagram(&datagram, now);
        }
        while let Some(event) = pair.pump_engine.poll_event() {
            pair.pump.handle_event(&mut pair.pump_engine, &event, now);
        }
        for datagram in sent_by(&mut pair.pump_engine) {
            tool.handle_datagram(&datagram, now);
        }
    }
    let heartbeats: Vec<&FeatureAddress> = tool
        .relations()
        .subscriptions()
        .iter()
        .map(|held| &held.server)
        .filter(|server| !is_primary(Some(server)))
        .collect();
    assert_eq!(heartbeats, [&tool.device().address_of(&[2], 2)]);
}

/// `TC_SPINE_RTC_001`: a standard element the use case does not ask for.
#[test]
fn rtc_001_an_extra_element_in_a_limit_description_is_ignored() {
    completes_with(|from, json| match from {
        "pump" => replaced(
            json,
            r#""loadControlLimitDescriptionData""#,
            r#""scopeType":"activePowerLimit"}"#,
            r#""scopeType":"activePowerLimit"},{"label":"testLabel"}"#,
        ),
        _ => json,
    });
}

/// `TC_SPINE_RTC_002`: and one of a future release.
#[test]
fn rtc_002_an_unknown_element_in_a_limit_description_is_ignored() {
    completes_with(|from, json| match from {
        "pump" => from_the_future(replaced(
            json,
            r#""loadControlLimitDescriptionData""#,
            r#""scopeType":"activePowerLimit"}"#,
            r#""scopeType":"activePowerLimit"},{"notInAnySchema":"testData"}"#,
        )),
        _ => json,
    });
}

/// `TC_SPINE_RTC_003`, 030-complete-the-engine/SR-024: `useCaseAvailable` of a server actor
/// says nothing, so a Controllable System that sends `false` is limited all the same.
#[test]
fn rtc_003_the_availability_flag_of_a_server_actor_is_ignored() {
    completes_with(|from, json| match from {
        "pump" => replaced(
            json,
            r#""useCaseSupport""#,
            r#"{"scenarioSupport""#,
            r#"{"useCaseAvailable":false},{"scenarioSupport""#,
        ),
        _ => json,
    });
}
