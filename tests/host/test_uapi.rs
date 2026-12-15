// SPDX-License-Identifier: MIT
//! The uapi 0.3 mirror (`shared/uapi.rs`) against `include/uapi/nvidia-dp-cec.h` as the host C
//! compiler sees it (`uapi_offsets.c`, built and run by `build.rs`): every record's size and
//! alignment, every field offset of design §4.1, every constant and ioctl number.

use std::collections::BTreeMap;
use std::mem::{align_of, offset_of, size_of};

use crate::shared::uapi::*;

/// What the C program printed: `"<kind> <name>"` → value.
fn c_view() -> BTreeMap<String, String> {
    include_str!(concat!(env!("OUT_DIR"), "/uapi_offsets.txt"))
        .lines()
        .map(|l| {
            let (key, value) = l.rsplit_once(' ').expect("<kind> <name> <value>");
            (key.to_owned(), value.to_owned())
        })
        .collect()
}

/// The same lines from the Rust mirror.
fn rust_view() -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    m.insert("string NVDPCEC_DEVICE_NAME".to_owned(), NVDPCEC_DEVICE_NAME.to_owned());
    let mut put = |key: String, value: u64| {
        assert!(m.insert(key.clone(), value.to_string()).is_none(), "{key} twice");
    };
    macro_rules! size {
        ($t:ty, $c:literal) => {
            put(format!("sizeof {}", $c), size_of::<$t>() as u64);
            put(format!("alignof {}", $c), align_of::<$t>() as u64);
        };
    }
    macro_rules! off {
        ($t:ty, $c:literal, $f:ident) => {
            off!($t, $c, $f, stringify!($f))
        };
        ($t:ty, $c:literal, $f:ident, $cf:expr) => {
            put(format!("offsetof {}.{}", $c, $cf), offset_of!($t, $f) as u64)
        };
    }
    macro_rules! konst {
        ($($c:ident),*) => {
            $(put(format!("const {}", stringify!($c)), u64::from($c as u32));)*
        };
    }
    size!(NvdpcecHello, "nvdpcec_hello");
    off!(NvdpcecHello, "nvdpcec_hello", version);

    size!(NvdpcecAdapterAdd, "nvdpcec_adapter_add");
    off!(NvdpcecAdapterAdd, "nvdpcec_adapter_add", key);
    off!(NvdpcecAdapterAdd, "nvdpcec_adapter_add", name);
    off!(NvdpcecAdapterAdd, "nvdpcec_adapter_add", status);
    off!(NvdpcecAdapterAdd, "nvdpcec_adapter_add", caps);
    off!(NvdpcecAdapterAdd, "nvdpcec_adapter_add", flags);
    off!(NvdpcecAdapterAdd, "nvdpcec_adapter_add", drm_card_no);
    off!(NvdpcecAdapterAdd, "nvdpcec_adapter_add", drm_connector_id);
    off!(NvdpcecAdapterAdd, "nvdpcec_adapter_add", pci_domain);
    off!(NvdpcecAdapterAdd, "nvdpcec_adapter_add", pci_bus);
    off!(NvdpcecAdapterAdd, "nvdpcec_adapter_add", pci_devfn);
    off!(NvdpcecAdapterAdd, "nvdpcec_adapter_add", id);

    size!(NvdpcecAdapterRef, "nvdpcec_adapter_ref");
    off!(NvdpcecAdapterRef, "nvdpcec_adapter_ref", id);

    size!(NvdpcecPhysAddr, "nvdpcec_phys_addr");
    off!(NvdpcecPhysAddr, "nvdpcec_phys_addr", id);
    off!(NvdpcecPhysAddr, "nvdpcec_phys_addr", phys_addr);
    off!(NvdpcecPhysAddr, "nvdpcec_phys_addr", reserved);

    size!(NvdpcecRequest, "nvdpcec_request");
    off!(NvdpcecRequest, "nvdpcec_request", type_, "type");
    off!(NvdpcecRequest, "nvdpcec_request", id);
    off!(NvdpcecRequest, "nvdpcec_request", value);
    off!(NvdpcecRequest, "nvdpcec_request", attempts);
    off!(NvdpcecRequest, "nvdpcec_request", len);
    off!(NvdpcecRequest, "nvdpcec_request", msg);
    off!(NvdpcecRequest, "nvdpcec_request", reserved);

    size!(NvdpcecEvent, "nvdpcec_event");
    off!(NvdpcecEvent, "nvdpcec_event", type_, "type");
    off!(NvdpcecEvent, "nvdpcec_event", id);
    off!(NvdpcecEvent, "nvdpcec_event", status);
    off!(NvdpcecEvent, "nvdpcec_event", len);
    off!(NvdpcecEvent, "nvdpcec_event", msg);
    off!(NvdpcecEvent, "nvdpcec_event", reserved);

    konst!(
        NVDPCEC_UAPI_VERSION_MAJOR,
        NVDPCEC_UAPI_VERSION_MINOR,
        NVDPCEC_UAPI_VERSION,
        NVDPCEC_ORPHAN_GRACE_MS,
        NVDPCEC_MAX_MSG,
        NVDPCEC_PHYS_ADDR_INVALID,
        NVDPCEC_KEY_LEN,
        NVDPCEC_NAME_LEN,
        NVDPCEC_STATUS_LEN,
        NVDPCEC_CAP_SNOOPING,
        NVDPCEC_CAP_MULTIPLE_LA,
        NVDPCEC_ADD_HAS_CONNECTOR,
        NVDPCEC_ADD_REATTACH_ONLY,
        NVDPCEC_IOC_MAGIC,
        NVDPCEC_IOC_HELLO,
        NVDPCEC_IOC_ADD_ADAPTER,
        NVDPCEC_IOC_REMOVE_ADAPTER,
        NVDPCEC_IOC_SET_PHYS_ADDR,
        NVDPCEC_REQ_ENABLE,
        NVDPCEC_REQ_MONITOR_ALL,
        NVDPCEC_REQ_LOG_ADDR_MASK,
        NVDPCEC_REQ_TRANSMIT,
        NVDPCEC_EVT_RX,
        NVDPCEC_EVT_TX_DONE,
        NVDPCEC_TX_OK,
        NVDPCEC_TX_ERROR,
        NVDPCEC_TX_NACK
    );
    m
}

#[test]
fn mirror_matches_what_the_c_compiler_makes_of_the_header() {
    let (c, rust) = (c_view(), rust_view());
    for (key, value) in &rust {
        assert_eq!(c.get(key), Some(value), "{key}: C {:?}, Rust {value}", c.get(key));
    }
    let extra: Vec<&String> = c.keys().filter(|k| !rust.contains_key(*k)).collect();
    assert!(extra.is_empty(), "printed by uapi_offsets.c but not checked: {extra:?}");
}

#[test]
fn interface_alpha_0_3_is_3_on_the_wire() {
    assert_eq!((NVDPCEC_UAPI_VERSION_MAJOR, NVDPCEC_UAPI_VERSION_MINOR, NVDPCEC_UAPI_VERSION), (0, 3, 3));
}

#[test]
fn ioctl_numbers_are_the_documented_ones() {
    // Design §4.1: the numbers the header comments carry.
    assert_eq!(NVDPCEC_IOC_HELLO, 0x4004_4e01);
    assert_eq!(NVDPCEC_IOC_ADD_ADAPTER, 0xc100_4e07);
    assert_eq!(NVDPCEC_IOC_REMOVE_ADAPTER, 0x4004_4e08);
    assert_eq!(NVDPCEC_IOC_SET_PHYS_ADDR, 0x4008_4e09);
}
