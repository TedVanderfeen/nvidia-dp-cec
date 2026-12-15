// SPDX-License-Identifier: MIT
/*
 * Prints what the C compiler makes of include/uapi/nvidia-dp-cec.h: every
 * record's size and alignment, every field's offset, and every constant, one
 * "<kind> <name> <value>" line each. build.rs compiles and runs it; the test
 * test_uapi.rs compares the lines with shared/uapi.rs.
 */
#include <stddef.h>
#include <stdio.h>

#include "nvidia-dp-cec.h"

#define SIZE(t) printf("sizeof %s %zu\nalignof %s %zu\n", #t, sizeof(struct t), #t, _Alignof(struct t))
#define OFF(t, f) printf("offsetof %s.%s %zu\n", #t, #f, offsetof(struct t, f))
#define CONST(c) printf("const %s %llu\n", #c, (unsigned long long)(c))

int main(void)
{
	SIZE(nvdpcec_hello);
	OFF(nvdpcec_hello, version);

	SIZE(nvdpcec_adapter_add);
	OFF(nvdpcec_adapter_add, key);
	OFF(nvdpcec_adapter_add, name);
	OFF(nvdpcec_adapter_add, status);
	OFF(nvdpcec_adapter_add, caps);
	OFF(nvdpcec_adapter_add, flags);
	OFF(nvdpcec_adapter_add, drm_card_no);
	OFF(nvdpcec_adapter_add, drm_connector_id);
	OFF(nvdpcec_adapter_add, pci_domain);
	OFF(nvdpcec_adapter_add, pci_bus);
	OFF(nvdpcec_adapter_add, pci_devfn);
	OFF(nvdpcec_adapter_add, id);

	SIZE(nvdpcec_adapter_ref);
	OFF(nvdpcec_adapter_ref, id);

	SIZE(nvdpcec_phys_addr);
	OFF(nvdpcec_phys_addr, id);
	OFF(nvdpcec_phys_addr, phys_addr);
	OFF(nvdpcec_phys_addr, reserved);

	SIZE(nvdpcec_request);
	OFF(nvdpcec_request, type);
	OFF(nvdpcec_request, id);
	OFF(nvdpcec_request, value);
	OFF(nvdpcec_request, attempts);
	OFF(nvdpcec_request, len);
	OFF(nvdpcec_request, msg);
	OFF(nvdpcec_request, reserved);

	SIZE(nvdpcec_event);
	OFF(nvdpcec_event, type);
	OFF(nvdpcec_event, id);
	OFF(nvdpcec_event, status);
	OFF(nvdpcec_event, len);
	OFF(nvdpcec_event, msg);
	OFF(nvdpcec_event, reserved);

	CONST(NVDPCEC_UAPI_VERSION_MAJOR);
	CONST(NVDPCEC_UAPI_VERSION_MINOR);
	CONST(NVDPCEC_UAPI_VERSION);
	printf("string NVDPCEC_DEVICE_NAME %s\n", NVDPCEC_DEVICE_NAME);
	CONST(NVDPCEC_ORPHAN_GRACE_MS);
	CONST(NVDPCEC_MAX_MSG);
	CONST(NVDPCEC_PHYS_ADDR_INVALID);
	CONST(NVDPCEC_KEY_LEN);
	CONST(NVDPCEC_NAME_LEN);
	CONST(NVDPCEC_STATUS_LEN);
	CONST(NVDPCEC_CAP_SNOOPING);
	CONST(NVDPCEC_CAP_MULTIPLE_LA);
	CONST(NVDPCEC_ADD_HAS_CONNECTOR);
	CONST(NVDPCEC_ADD_REATTACH_ONLY);
	CONST(NVDPCEC_IOC_MAGIC);
	CONST(NVDPCEC_IOC_HELLO);
	CONST(NVDPCEC_IOC_ADD_ADAPTER);
	CONST(NVDPCEC_IOC_REMOVE_ADAPTER);
	CONST(NVDPCEC_IOC_SET_PHYS_ADDR);
	CONST(NVDPCEC_REQ_ENABLE);
	CONST(NVDPCEC_REQ_MONITOR_ALL);
	CONST(NVDPCEC_REQ_LOG_ADDR_MASK);
	CONST(NVDPCEC_REQ_TRANSMIT);
	CONST(NVDPCEC_EVT_RX);
	CONST(NVDPCEC_EVT_TX_DONE);
	CONST(NVDPCEC_TX_OK);
	CONST(NVDPCEC_TX_ERROR);
	CONST(NVDPCEC_TX_NACK);
	return 0;
}
