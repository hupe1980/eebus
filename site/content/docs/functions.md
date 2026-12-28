+++
title = "Which functions can be exchanged in part"
description = "Every SPINE function by whether eebus serves a filtered read, a partial write and a filtered delete on it: the generated Restricted Function Exchange table."
weight = 65
[extra]
seo_title = "SPINE restricted function exchange, function by function"
group = "Protocol"
+++

This table lists the Restricted Function Exchange variations this crate implements. It is **generated from the same source the compiler reads**, by `cargo xtask rfe-table`, so it cannot drift from what the engine does.

Of the **142** functions the SPINE payload defines, **125** can be exchanged in part: 78 are lists of identified entries and 47 are single values.

## What the columns mean

Nothing in the XML Schemas links a data type to its selectors and elements filters — the link is a naming convention, which the generator resolves. **Selectors** choose which entries of a list a command addresses; **elements** choose which parts of them. A function with both can be read, written and deleted at either granularity; one with neither is exchanged whole.

This table is also what `possibleOperations` is derived from. A feature announces `read.partial` only for a function listed here, and a filtered request for anything else is answered `errorNumber` 8 rather than approximately — see [Conformance](@/docs/conformance.md).

A **delete** is a restricted exchange too: its `selectors` choose the entries and its `elements` choose the parts of them to remove, and a command may carry a delete filter and a partial-update filter at once. See [Restricted Function Exchange](@/docs/spine.md#restricted-function-exchange).

## Exchangeable in part

| Function | Shape | Addressable by |
|---|---|---|
| `actuatorLevelData` | value | elements |
| `actuatorLevelDescriptionData` | value | elements |
| `actuatorSwitchData` | value | elements |
| `actuatorSwitchDescriptionData` | value | elements |
| `alarmListData` | list | entries and elements |
| `billConstraintsListData` | list | entries and elements |
| `billDescriptionListData` | list | entries and elements |
| `billListData` | list | entries and elements |
| `bindingManagementDeleteCall` | value | elements |
| `bindingManagementEntryListData` | list | entries and elements |
| `bindingManagementRequestCall` | value | elements |
| `commodityListData` | list | entries and elements |
| `dataTunnelingCall` | value | elements |
| `deviceClassificationManufacturerData` | value | elements |
| `deviceClassificationUserData` | value | elements |
| `deviceConfigurationKeyValueConstraintsListData` | list | entries and elements |
| `deviceConfigurationKeyValueDescriptionListData` | list | entries and elements |
| `deviceConfigurationKeyValueListData` | list | entries and elements |
| `deviceDiagnosisHeartbeatData` | value | elements |
| `deviceDiagnosisServiceData` | value | elements |
| `deviceDiagnosisStateData` | value | elements |
| `directControlDescriptionData` | value | elements |
| `electricalConnectionCharacteristicListData` | list | entries and elements |
| `electricalConnectionDescriptionListData` | list | entries and elements |
| `electricalConnectionParameterDescriptionListData` | list | entries and elements |
| `electricalConnectionPermittedValueSetListData` | list | entries and elements |
| `electricalConnectionStateListData` | list | entries and elements |
| `hvacOperationModeDescriptionListData` | list | entries and elements |
| `hvacOverrunDescriptionListData` | list | entries and elements |
| `hvacOverrunListData` | list | entries and elements |
| `hvacSystemFunctionDescriptionListData` | list | entries and elements |
| `hvacSystemFunctionListData` | list | entries and elements |
| `hvacSystemFunctionOperationModeRelationListData` | list | entries and elements |
| `hvacSystemFunctionPowerSequenceRelationListData` | list | entries and elements |
| `hvacSystemFunctionSetpointRelationListData` | list | entries and elements |
| `identificationListData` | list | entries and elements |
| `incentiveDescriptionListData` | list | entries and elements |
| `incentiveListData` | list | entries and elements |
| `incentiveTableConstraintsData` | value | elements |
| `incentiveTableData` | value | elements |
| `incentiveTableDescriptionData` | value | elements |
| `loadControlLimitConstraintsListData` | list | entries and elements |
| `loadControlLimitDescriptionListData` | list | entries and elements |
| `loadControlLimitListData` | list | entries and elements |
| `loadControlNodeData` | value | elements |
| `measurementConstraintsListData` | list | entries and elements |
| `measurementDescriptionListData` | list | entries and elements |
| `measurementListData` | list | entries and elements |
| `measurementSeriesListData` | list | entries and elements |
| `measurementThresholdRelationListData` | list | entries and elements |
| `networkManagementAbortCall` | value | elements |
| `networkManagementAddNodeCall` | value | elements |
| `networkManagementDiscoverCall` | value | elements |
| `networkManagementJoiningModeData` | value | elements |
| `networkManagementModifyNodeCall` | value | elements |
| `networkManagementProcessStateData` | value | elements |
| `networkManagementRemoveNodeCall` | value | elements |
| `networkManagementReportCandidateData` | value | elements |
| `networkManagementScanNetworkCall` | value | elements |
| `nodeManagementBindingDeleteCall` | value | elements |
| `nodeManagementBindingRequestCall` | value | elements |
| `nodeManagementDetailedDiscoveryData` | value | entries and elements |
| `nodeManagementSubscriptionDeleteCall` | value | elements |
| `nodeManagementSubscriptionRequestCall` | value | elements |
| `nodeManagementUseCaseData` | value | entries and elements |
| `operatingConstraintsDurationListData` | list | entries and elements |
| `operatingConstraintsInterruptListData` | list | entries and elements |
| `operatingConstraintsPowerDescriptionListData` | list | entries and elements |
| `operatingConstraintsPowerLevelListData` | list | entries and elements |
| `operatingConstraintsPowerRangeListData` | list | entries and elements |
| `operatingConstraintsResumeImplicationListData` | list | entries and elements |
| `powerSequenceAlternativesRelationListData` | list | entries and elements |
| `powerSequenceDescriptionListData` | list | entries and elements |
| `powerSequenceNodeScheduleInformationData` | value | elements |
| `powerSequencePriceCalculationRequestCall` | value | elements |
| `powerSequencePriceListData` | list | entries and elements |
| `powerSequenceScheduleConfigurationRequestCall` | value | elements |
| `powerSequenceScheduleConstraintsListData` | list | entries and elements |
| `powerSequenceScheduleListData` | list | entries and elements |
| `powerSequenceSchedulePreferenceListData` | list | entries and elements |
| `powerSequenceStateListData` | list | entries and elements |
| `powerTimeSlotScheduleConstraintsListData` | list | entries and elements |
| `powerTimeSlotScheduleListData` | list | entries and elements |
| `powerTimeSlotValueListData` | list | entries and elements |
| `sensingDescriptionData` | value | elements |
| `sessionIdentificationListData` | list | entries and elements |
| `sessionMeasurementRelationListData` | list | entries and elements |
| `setpointConstraintsListData` | list | entries and elements |
| `setpointDescriptionListData` | list | entries and elements |
| `setpointListData` | list | entries and elements |
| `smartEnergyManagementPsConfigurationRequestCall` | value | elements |
| `smartEnergyManagementPsData` | value | entries and elements |
| `smartEnergyManagementPsPriceCalculationRequestCall` | value | elements |
| `stateInformationListData` | list | entries and elements |
| `subscriptionManagementDeleteCall` | value | elements |
| `subscriptionManagementEntryListData` | list | entries and elements |
| `subscriptionManagementRequestCall` | value | elements |
| `supplyConditionDescriptionListData` | list | entries and elements |
| `supplyConditionListData` | list | entries and elements |
| `supplyConditionThresholdRelationListData` | list | entries and elements |
| `tariffBoundaryRelationListData` | list | entries and elements |
| `tariffDescriptionListData` | list | entries and elements |
| `tariffListData` | list | entries and elements |
| `tariffOverallConstraintsData` | value | elements |
| `tariffTierRelationListData` | list | entries and elements |
| `taskManagementJobDescriptionListData` | list | entries and elements |
| `taskManagementJobListData` | list | entries and elements |
| `taskManagementJobRelationListData` | list | entries and elements |
| `taskManagementOverviewData` | value | elements |
| `thresholdConstraintsListData` | list | entries and elements |
| `thresholdDescriptionListData` | list | entries and elements |
| `thresholdListData` | list | entries and elements |
| `tierBoundaryDescriptionListData` | list | entries and elements |
| `tierBoundaryListData` | list | entries and elements |
| `tierDescriptionListData` | list | entries and elements |
| `tierIncentiveRelationListData` | list | entries and elements |
| `tierListData` | list | entries and elements |
| `timeDistributorData` | value | elements |
| `timeDistributorEnquiryCall` | value | elements |
| `timeInformationData` | value | elements |
| `timePrecisionData` | value | elements |
| `timeSeriesConstraintsListData` | list | entries and elements |
| `timeSeriesDescriptionListData` | list | entries and elements |
| `timeSeriesListData` | list | entries and elements |
| `timeTableListData` | list | entries and elements |

## Whole function only

These **17** functions cannot be narrowed: the schemas give no filter for them, or none that can be matched against identified entries. A feature serving one announces `read` without `partial`, and a peer that sends a filter for it is answered `errorNumber` 8, so no client acts on a reply it thinks was filtered.

- `directControlActivityListData`
- `loadControlEventListData`
- `loadControlStateListData`
- `messagingListData`
- `networkManagementDeviceDescriptionListData`
- `networkManagementEntityDescriptionListData`
- `networkManagementFeatureDescriptionListData`
- `nodeManagementBindingData`
- `nodeManagementDestinationListData`
- `nodeManagementSubscriptionData`
- `resultData`
- `sensingListData`
- `smartEnergyManagementPsPriceData`
- `specificationVersionListData`
- `timeTableConstraintsListData`
- `timeTableDescriptionListData`
- `useCaseInformationListData`
