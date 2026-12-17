// Copied into eebus-go's examples/evse by tests/interop/Dockerfile.
//
// It composes eebus-go's own public API, nothing else: the LPP Controllable System that
// eebus-go ships (usecases/cs/lpp) on the example's one entity, next to its LPC, and the
// approvals the example leaves out. No protocol behaviour is written here: what answers the
// Energy Guard is eebus-go.
//
// Why each part is needed:
//
//   - LPP on the same entity as LPC is the shape a device that plays both takes, and the
//     one where the two use cases share their failsafe duration key ([LPP-TS-041]).
//   - eebus-go holds a write of a failsafe value until the application approves it
//     (ConfigurationWriteApprovalRequired). The example handles only limit approvals, so a
//     failsafe write would wait out spine-go's approval timeout and be denied.

package main

import (
	"fmt"
	"log"
	"time"

	"github.com/enbility/eebus-go/api"
	ucapi "github.com/enbility/eebus-go/usecases/api"
	"github.com/enbility/eebus-go/usecases/cs/lpp"
	spineapi "github.com/enbility/spine-go/api"
)

var uclpp *lpp.LPP

// addLPP adds eebus-go's LPP Controllable System to the example's entity.
func (h *evse) addLPP(localEntity spineapi.EntityLocalInterface) {
	uclpp = lpp.NewLPP(localEntity, h.OnLPPEvent)
	if err := h.myService.AddUseCase(uclpp); err != nil {
		log.Fatal(err)
	}
	_ = uclpp.SetProductionNominalMax(10000)
	_ = uclpp.SetProductionLimit(ucapi.LoadLimit{Value: 0, IsChangeable: true, IsActive: false})
	_ = uclpp.SetFailsafeProductionActivePowerLimit(10000, true)
	_ = uclpp.SetFailsafeDurationMinimum(2*time.Hour, true)
}

// approveLPCConfigurations approves every pending failsafe write of the example's LPC.
func (h *evse) approveLPCConfigurations() {
	for msgCounter := range h.uclpc.PendingDeviceConfigurations() {
		fmt.Println("Approving LPC configuration write with msgCounter", msgCounter)
		h.uclpc.ApproveOrDenyDeviceConfiguration(msgCounter, true, "")
	}
}

// OnLPPEvent mirrors the example's OnLPCEvent: approve any write.
func (h *evse) OnLPPEvent(ski string, device spineapi.DeviceRemoteInterface, entity spineapi.EntityRemoteInterface, event api.EventType) {
	if !h.isConnected {
		return
	}

	switch event {
	case lpp.LimitWriteApprovalRequired:
		for msgCounter, write := range uclpp.PendingProductionLimits() {
			fmt.Println("Approving production write with msgCounter", msgCounter, "and limit", write.Value, "W")
			uclpp.ApproveOrDenyProductionLimit(msgCounter, true, "")
		}
	case lpp.ConfigurationWriteApprovalRequired:
		for msgCounter := range uclpp.PendingDeviceConfigurations() {
			fmt.Println("Approving LPP configuration write with msgCounter", msgCounter)
			uclpp.ApproveOrDenyDeviceConfiguration(msgCounter, true, "")
		}
	case lpp.DataUpdateLimit:
		if currentLimit, err := uclpp.ProductionLimit(); err == nil {
			fmt.Println("New production limit set to", currentLimit.Value, "W")
		}
	}
}
