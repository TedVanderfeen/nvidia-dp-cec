/* SPDX-License-Identifier: MIT */
/*
 * Minimal NVIDIA Resource Manager (RM) userspace ABI used by the helper.
 *
 * Every declaration mirrors NVIDIA open-gpu-kernel-modules (MIT-licensed SDK
 * headers). Paths below are relative to that tree. Every struct here is
 * byte-identical in tags 535.247.01, 550.163.01, 570.195.03, 580.105.08,
 * 590.48.01 and 620.85.02. NVOS64_PARAMETERS gained paramsSize in 535.43.02,
 * so 535 is the minimum supported driver branch (tracker F3, D15). The
 * static_asserts at the bottom pin the x86_64 sizes.
 */
#ifndef NVRM_NVRM_H
#define NVRM_NVRM_H

#include <assert.h>
#include <stdint.h>

#define NVRM_MIN_DRIVER_MAJOR 535

/* src/nvidia/arch/nvalloc/unix/include/nv-ioctl-numbers.h */
#define NV_IOCTL_MAGIC 'F'
#define NV_IOCTL_BASE 200
#define NV_ESC_CARD_INFO         (NV_IOCTL_BASE + 0)
#define NV_ESC_REGISTER_FD       (NV_IOCTL_BASE + 1)
#define NV_ESC_ALLOC_OS_EVENT    (NV_IOCTL_BASE + 6)
#define NV_ESC_CHECK_VERSION_STR (NV_IOCTL_BASE + 10)
#define NV_ESC_ATTACH_GPUS_TO_FD (NV_IOCTL_BASE + 12)

/* src/nvidia/arch/nvalloc/unix/include/nv_escape.h */
#define NV_ESC_RM_FREE    0x29
#define NV_ESC_RM_CONTROL 0x2A
#define NV_ESC_RM_ALLOC   0x2B
#define NV_ESC_RM_GET_EVENT_DATA 0x52

/* src/common/sdk/nvidia/inc/nvstatuscodes.h */
#define NV_OK                            0x00000000u
#define NV_ERR_INSUFFICIENT_PERMISSIONS  0x0000001Bu
#define NV_ERR_TIMEOUT                   0x00000065u
#define NV_ERR_TIMEOUT_RETRY             0x00000066u

/* kernel-open/common/inc/nv-ioctl.h: nv_pci_info_t, nv_ioctl_card_info_t */
struct nv_pci_info {
	uint32_t domain;
	uint8_t bus;
	uint8_t slot;
	uint8_t function;
	uint16_t vendor_id;
	uint16_t device_id;
};

struct nv_ioctl_card_info {
	uint8_t valid;
	struct nv_pci_info pci_info;
	uint32_t gpu_id;
	uint16_t interrupt_line;
	uint64_t reg_address;
	uint64_t reg_size;
	uint64_t fb_address;
	uint64_t fb_size;
	uint32_t minor_number;
	uint8_t dev_name[10];
};

/* kernel-open/common/inc/nv-ioctl.h: nv_ioctl_rm_api_version_t */
#define NV_RM_API_VERSION_STRING_LENGTH 64
#define NV_RM_API_VERSION_CMD_STRICT 0
#define NV_RM_API_VERSION_REPLY_RECOGNIZED 1
struct nv_ioctl_rm_api_version {
	uint32_t cmd;
	uint32_t reply;
	char version_string[NV_RM_API_VERSION_STRING_LENGTH];
};

/* kernel-open/common/inc/nv-ioctl.h: nv_ioctl_register_fd_t */
struct nv_ioctl_register_fd {
	int ctl_fd;
};

/*
 * kernel-open/common/inc/nv-ioctl.h: nv_ioctl_alloc_os_event_t. Issued on the
 * file that should be signalled; fd only names it in later NV01_EVENT_OS_EVENT
 * allocations.
 */
struct nv_ioctl_alloc_os_event {
	uint32_t h_client;
	uint32_t h_device;
	uint32_t fd;
	uint32_t status;
};

/* src/common/sdk/nvidia/inc/nvos.h: NvUnixEvent, NVOS41_PARAMETERS (get event data) */
struct nv_unix_event {
	uint32_t h_object;
	uint32_t notify_index;
	uint32_t info32;
	uint16_t info16;
};

struct nvos41_parameters {
	uint64_t p_event;
	uint32_t more_events;
	uint32_t status;
};

/* src/common/sdk/nvidia/inc/nvos.h: NVOS00_PARAMETERS (free) */
struct nvos00_parameters {
	uint32_t h_root;
	uint32_t h_object_parent;
	uint32_t h_object_old;
	uint32_t status;
};

/* src/common/sdk/nvidia/inc/nvos.h: NVOS64_PARAMETERS (alloc) */
struct nvos64_parameters {
	uint32_t h_root;
	uint32_t h_object_parent;
	uint32_t h_object_new;
	uint32_t h_class;
	uint64_t p_alloc_parms;
	uint64_t p_rights_requested;
	uint32_t params_size;
	uint32_t flags;
	uint32_t status;
};

/* src/common/sdk/nvidia/inc/nvos.h: NVOS54_PARAMETERS (control) */
struct nvos54_parameters {
	uint32_t h_client;
	uint32_t h_object;
	uint32_t cmd;
	uint32_t flags;
	uint64_t params;
	uint32_t params_size;
	uint32_t status;
};

/* Classes: src/common/sdk/nvidia/inc/nvos.h, class/cl0080.h, class/cl0073.h */
#define NV01_ROOT_CLIENT    0x00000041u
#define NV01_DEVICE_0       0x00000080u
#define NV04_DISPLAY_COMMON 0x00000073u
#define NV20_SUBDEVICE_0    0x00002080u
#define NV01_EVENT_OS_EVENT 0x00000079u /* src/nvidia/generated/g_allclasses.h */

/* src/common/sdk/nvidia/inc/class/cl2080.h */
struct nv2080_alloc_parameters {
	uint32_t sub_device_id;
};

/* src/common/sdk/nvidia/inc/class/cl0005.h; data carries the OS event fd */
struct nv0005_alloc_parameters {
	uint32_t h_parent_client;
	uint32_t h_src_resource;
	uint32_t h_class;
	uint32_t notify_index;
	uint64_t data;
};

/* src/common/sdk/nvidia/inc/class/cl2080_notification.h */
#define NV2080_NOTIFIERS_HOTPLUG 1u /* display connect/disconnect */
#define NV2080_NOTIFIERS_DP_IRQ 7u /* DisplayPort IRQ_HPD (short pulse) */

/* src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080event.h */
#define NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION 0x20800301u
#define NV2080_CTRL_EVENT_SET_NOTIFICATION_ACTION_REPEAT 0x00000002u
struct nv2080_ctrl_event_set_notification_params {
	uint32_t event;
	uint32_t action;
	uint8_t b_notify_state;
	uint32_t info32;
	uint16_t info16;
};

/* src/common/sdk/nvidia/inc/class/cl0080.h */
struct nv0080_alloc_parameters {
	uint32_t device_id;
	uint32_t h_client_share;
	uint32_t h_target_client;
	uint32_t h_target_device;
	uint32_t flags;
	uint64_t va_space_size;
	uint64_t va_start_internal;
	uint64_t va_limit_internal;
	uint32_t va_mode;
};

/* src/common/sdk/nvidia/inc/ctrl/ctrl0000/ctrl0000gpu.h (on the client) */
#define NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 0x00000205u
struct nv0000_ctrl_gpu_get_id_info_v2_params {
	uint32_t gpu_id;
	uint32_t gpu_flags;
	uint32_t device_instance;
	uint32_t sub_device_instance;
	uint32_t sli_status;
	uint32_t board_id;
	uint32_t gpu_instance;
	int32_t numa_id;
};

/*
 * src/common/sdk/nvidia/inc/ctrl/ctrl0073/ctrl0073system.h
 *
 * GET_SUPPORTED and GET_CONNECT_STATE were renumbered in 555 (tracker F64):
 * - 0x730120/0x730122 at 535.43.02, 535.309.01, 545.23.06, 545.29.06,
 *   550.40.07 and 550.163.01. There 0x730108 is GET_SCANLINE.
 * - 0x730107/0x730108 at 555.42.02, 555.58.02, 560.28.03, 560.35.03,
 *   620.70.06 and 620.85.02.
 * Their parameter structs and the CONNECT_STATE flag bits are identical at all
 * of these tags. rm_system_ctrl_for_major() picks the pair.
 */
#define NV0073_CTRL_SYSTEM_RENUMBERED_MAJOR 555u
#define NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED_R535     0x00730120u
#define NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE_R535 0x00730122u
#define NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED_R555     0x00730107u
#define NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE_R555 0x00730108u

struct nv0073_ctrl_system_get_supported_params {
	uint32_t sub_device_instance;
	uint32_t display_mask;
	uint32_t display_mask_ddc;
};

#define NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_METHOD_CACHED  0x00000001u
#define NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_DDC_DISABLE    (1u << 4)
#define NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_LOAD_DISABLE   (1u << 5)
struct nv0073_ctrl_system_get_connect_state_params {
	uint32_t sub_device_instance;
	uint32_t flags;
	uint32_t display_mask;
	uint32_t retry_time_ms;
};

/* src/common/sdk/nvidia/inc/ctrl/ctrl0073/ctrl0073specific.h */
#define NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO 0x0073028bu
#define NV0073_CTRL_SPECIFIC_OR_TYPE_SOR 0x00000002u
#define NV0073_CTRL_SPECIFIC_OR_PROTOCOL_SOR_DP_A 0x00000008u
#define NV0073_CTRL_SPECIFIC_OR_PROTOCOL_SOR_DP_B 0x00000009u
struct nv0073_ctrl_specific_or_get_info_params {
	uint32_t sub_device_instance;
	uint32_t display_id;
	uint32_t index;
	uint32_t type;
	uint32_t protocol;
	uint32_t dither_type;
	uint32_t dither_algo;
	uint32_t location;
	uint32_t root_port_id;
	uint32_t dcb_index;
	uint64_t vbios_address;
	uint8_t b_is_lit_by_vbios;
	uint8_t b_is_disp_dynamic;
};

#define NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2 0x00730245u
#define NV0073_CTRL_SPECIFIC_GET_EDID_MAX_EDID_BYTES 2048u
#define NV0073_CTRL_SPECIFIC_GET_EDID_FLAGS_COPY_CACHE_YES 0x00000001u
struct nv0073_ctrl_specific_get_edid_v2_params {
	uint32_t sub_device_instance;
	uint32_t display_id;
	uint32_t buffer_size;
	uint32_t flags;
	uint8_t edid_buffer[NV0073_CTRL_SPECIFIC_GET_EDID_MAX_EDID_BYTES];
};

/* src/common/sdk/nvidia/inc/ctrl/ctrl0073/ctrl0073dp.h */
#define NV0073_CTRL_CMD_DP_AUXCH_CTRL 0x00731341u
#define NV0073_CTRL_DP_AUXCH_MAX_DATA_SIZE 16u
#define NV0073_CTRL_DP_AUXCH_CMD_TYPE_AUX       (1u << 3)
#define NV0073_CTRL_DP_AUXCH_CMD_REQ_TYPE_WRITE 0x00000000u
#define NV0073_CTRL_DP_AUXCH_CMD_REQ_TYPE_READ  0x00000001u
#define NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK      0x00000000u
#define NV0073_CTRL_DP_AUXCH_REPLYTYPE_NACK     0x00000001u
#define NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER    0x00000002u
#define NV0073_CTRL_DP_AUXCH_REPLYTYPE_TIMEOUT  0x00000003u
#define NV0073_CTRL_DP_AUXCH_REPLYTYPE_I2CNACK  0x00000004u
#define NV0073_CTRL_DP_AUXCH_REPLYTYPE_I2CDEFER 0x00000008u
struct nv0073_ctrl_dp_auxch_ctrl_params {
	uint32_t sub_device_instance;
	uint32_t display_id;
	uint8_t b_addr_only;
	uint32_t cmd;
	uint32_t addr;
	uint8_t data[NV0073_CTRL_DP_AUXCH_MAX_DATA_SIZE];
	uint32_t size;        /* in: bytes - 1; out: bytes transferred */
	uint32_t reply_type;
	uint32_t retry_time_ms;
};

static_assert(sizeof(struct nv_pci_info) == 12, "nv_pci_info_t");
static_assert(sizeof(struct nv_ioctl_card_info) == 72, "nv_ioctl_card_info_t");
static_assert(sizeof(struct nv_ioctl_rm_api_version) == 72, "nv_ioctl_rm_api_version_t");
static_assert(sizeof(struct nv_ioctl_alloc_os_event) == 16, "nv_ioctl_alloc_os_event_t");
static_assert(sizeof(struct nv_unix_event) == 16, "NvUnixEvent");
static_assert(sizeof(struct nvos41_parameters) == 16, "NVOS41_PARAMETERS");
static_assert(sizeof(struct nv2080_alloc_parameters) == 4, "NV2080_ALLOC_PARAMETERS");
static_assert(sizeof(struct nv0005_alloc_parameters) == 24, "NV0005_ALLOC_PARAMETERS");
static_assert(sizeof(struct nv2080_ctrl_event_set_notification_params) == 20, "NV2080_CTRL_EVENT_SET_NOTIFICATION_PARAMS");
static_assert(sizeof(struct nvos00_parameters) == 16, "NVOS00_PARAMETERS");
static_assert(sizeof(struct nvos64_parameters) == 48, "NVOS64_PARAMETERS");
static_assert(sizeof(struct nvos54_parameters) == 32, "NVOS54_PARAMETERS");
static_assert(sizeof(struct nv0080_alloc_parameters) == 56, "NV0080_ALLOC_PARAMETERS");
static_assert(sizeof(struct nv0000_ctrl_gpu_get_id_info_v2_params) == 32, "NV0000_CTRL_GPU_GET_ID_INFO_V2_PARAMS");
static_assert(sizeof(struct nv0073_ctrl_system_get_supported_params) == 12, "NV0073_CTRL_SYSTEM_GET_SUPPORTED_PARAMS");
static_assert(sizeof(struct nv0073_ctrl_system_get_connect_state_params) == 16, "NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_PARAMS");
static_assert(sizeof(struct nv0073_ctrl_specific_or_get_info_params) == 56, "NV0073_CTRL_SPECIFIC_OR_GET_INFO_PARAMS");
static_assert(sizeof(struct nv0073_ctrl_specific_get_edid_v2_params) == 2064, "NV0073_CTRL_SPECIFIC_GET_EDID_V2_PARAMS");
static_assert(sizeof(struct nv0073_ctrl_dp_auxch_ctrl_params) == 48, "NV0073_CTRL_DP_AUXCH_CTRL_PARAMS");

#endif /* NVRM_NVRM_H */
