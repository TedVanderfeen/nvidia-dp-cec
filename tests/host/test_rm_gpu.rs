// SPDX-License-Identifier: GPL-2.0-or-later
//! The shared RM logic (`shared/rm/gpu.rs`, `shared/rm/session.rs`) over `FakeRm`: GPU set-up as
//! RM attaches GPUs, the SLI share, set-up and event-arming failures, the GPU an event handle
//! names (design §9), teardown, display
//! discovery with its RM-call counts per scan (E2d), the RM EDID cache (F10), the AUX packing
//! with its rule-1/2 guards, and the system control ids per driver branch (§4.3.1, F64).

use crate::fake::FakeHost;
use crate::fake_rm::*;
use crate::shared::attach::{GpuWatch, Note};
use crate::shared::aux::{self, AuxBackend};
use crate::shared::dpcd::{DP_CEC_TUNNELING_CAPABILITY, DP_CEC_TUNNELING_CONTROL};
use crate::shared::host::{Level, PciAddr};
use crate::shared::rm::abi::*;
use crate::shared::rm::session::Session;
use crate::shared::rm::{parse_major, RmClient};
use crate::shared::scan::GpuDisplays;

/// The system control ids from 555 and before it, as the headers define them (the fake's table).
const NEW_SUPPORTED: u32 = system_ctrl_ids(555).0;
const NEW_CONNECT: u32 = system_ctrl_ids(555).1;
const OLD_SUPPORTED: u32 = system_ctrl_ids(550).0;
const OLD_CONNECT: u32 = system_ctrl_ids(550).1;

fn edid_buf() -> Box<Nv0073CtrlSpecificGetEdidV2Params> {
    Box::new(RmParams::zeroed())
}

/// One GPU (RM id 0x100, device 0, bus 1) with these displays.
fn one_gpu(major: u32, displays: Vec<FakeDisplay>) -> FakeRm {
    let mut g = FakeGpu::new(0x100, 0, 1);
    g.displays = displays;
    FakeRm::new(major, vec![g])
}

fn hdmi(id: u32) -> FakeDisplay {
    FakeDisplay { protocol: OR_PROTOCOL_TMDS_A, ..FakeDisplay::dp(id) }
}

/// A session with every GPU set up.
fn attached(rm: &FakeRm, host: &FakeHost) -> Box<Session<FakeRm>> {
    let s = rm.session();
    s.attach(&mut GpuWatch::new(), host);
    s
}

#[test]
fn system_ctrl_ids_per_major() {
    for major in [535, 545, 550, 554] {
        assert_eq!(SystemCtrl::for_major(major), SystemCtrl { get_supported: OLD_SUPPORTED, get_connect_state: OLD_CONNECT }, "{major}");
    }
    for major in [555, 560, 565, 620, 621] {
        assert_eq!(SystemCtrl::for_major(major), SystemCtrl { get_supported: NEW_SUPPORTED, get_connect_state: NEW_CONNECT }, "{major}");
    }
}

#[test]
fn driver_major_parses() {
    assert_eq!(parse_major(b"620.85.02"), Some(620));
    assert_eq!(parse_major(b"550.163.01"), Some(550));
    assert_eq!(parse_major(b"565.77"), Some(565));
    for bad in [&b""[..], b"620", b".85", b"620.85.02\n", b"v620.85", b"99999999999.1"] {
        assert_eq!(parse_major(bad), None, "{:?}", std::str::from_utf8(bad));
    }
}

#[test]
fn discovery_uses_the_running_branchs_control_ids() {
    for (major, (sup, cs), (other_sup, other_cs)) in
        [(550, (OLD_SUPPORTED, OLD_CONNECT), (NEW_SUPPORTED, NEW_CONNECT)), (620, (NEW_SUPPORTED, NEW_CONNECT), (OLD_SUPPORTED, OLD_CONNECT))]
    {
        let host = FakeHost::new();
        let rm = one_gpu(major, vec![FakeDisplay::dp(0x100)]);
        let s = attached(&rm, &host);
        assert_eq!(s.rm().driver_major(), major);
        let mut cache = GpuDisplays::new();
        assert_eq!(s.gpus()[0].connected_dp_displays(&mut cache, &host), Ok(0x100), "{major}");
        assert_eq!((rm.controls(sup), rm.controls(cs)), (1, 1), "{major}");
        // The other branch's ids are never sent: at 535-550, 0x730108 is GET_SCANLINE.
        assert_eq!((rm.controls(other_sup), rm.controls(other_cs)), (0, 0), "{major}");
    }
}

#[test]
fn attach_sets_up_a_gpu() {
    let host = FakeHost::new();
    let mut g = FakeGpu::new(0x100, 0, 1);
    g.pci = (2, 0x41, 3);
    let rm = FakeRm::new(620, vec![g]);
    let s = rm.session();
    let mut watch = GpuWatch::new();
    let att = s.attach(&mut watch, &host);
    assert_eq!(att.added, 0..1);
    assert_eq!(att.note, Some(Note::Ready));

    let gpu = &s.gpus()[0];
    assert_eq!(gpu.gpu_id(), 0x100);
    assert_eq!(gpu.pci(), PciAddr { domain: 2, bus: 0x41, devfn: 3 << 3 });
    assert!(gpu.owns_display());
    assert_eq!(gpu.events_armed(), (true, true));

    // Client controls on the client's path, objects on the GPU's own path.
    let calls = rm.calls();
    let gpu_path = Path::Gpu(0x100);
    assert!(matches!(calls[0], Call::Control { path: Path::Client, h_object: H_CLIENT, cmd: NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, status: NV_OK }));
    assert!(matches!(calls[1], Call::Control { path: Path::Client, h_object: H_CLIENT, cmd: NV0000_CTRL_CMD_GPU_GET_PCI_INFO, status: NV_OK }));
    assert_eq!(calls[2], Call::OpenGpu(0x100));
    assert!(matches!(calls[3], Call::Alloc { path, h_parent: H_CLIENT, class: NV01_DEVICE_0, result: Ok(_) } if path == gpu_path));
    assert!(matches!(calls[4], Call::Alloc { path, class: NV04_DISPLAY_COMMON, result: Ok(_), .. } if path == gpu_path));
    assert!(matches!(calls[5], Call::Alloc { path, class: NV20_SUBDEVICE_0, result: Ok(_), .. } if path == gpu_path));
    assert_eq!(calls.len(), 10, "{calls:?}");
    assert!(calls[6..].iter().all(|c| match c {
        Call::Alloc { path, .. } | Call::Control { path, .. } => *path == gpu_path,
        _ => false,
    }));

    assert_eq!(rm.objects_of(NV01_DEVICE_0).len(), 1);
    assert_eq!(rm.objects_of(NV04_DISPLAY_COMMON).len(), 1);
    let (h_subdev, sub) = rm.objects_of(NV20_SUBDEVICE_0)[0];
    assert_eq!(sub.instance, 0);
    let mut events: Vec<_> = rm.objects_of(FAKE_EVENT_CLASS).into_iter().map(|(_, o)| o).collect();
    events.sort_by_key(|o| o.notify_index);
    assert_eq!(events.len(), 2);
    for (o, idx) in events.iter().zip([NV2080_NOTIFIERS_HOTPLUG, NV2080_NOTIFIERS_DP_IRQ]) {
        assert_eq!((o.parent, o.notify_index, o.armed), (h_subdev, idx, true));
        // `data` is what the client named for GPU index 0 (FakeRm::event_target).
        assert_eq!(o.data, u64::from(idx));
    }
    assert_eq!(rm.keeps.get(), 2);

    // Known GPUs are not set up again.
    rm.clear_calls();
    let att = s.attach(&mut watch, &host);
    assert_eq!((att.added, att.note), (1..1, None));
    assert!(rm.calls().is_empty());
}

#[test]
fn gpus_attached_later_are_set_up_then() {
    let host = FakeHost::new();
    let rm = FakeRm::new(620, vec![FakeGpu::new(0x100, 0, 1), FakeGpu::new(0x200, 1, 2)]);
    rm.with(|s| s.attached.clear());
    let s = rm.session();
    let mut watch = GpuWatch::new();
    let att = s.attach(&mut watch, &host);
    assert_eq!((att.added, att.note), (0..0, Some(Note::Waiting)));
    assert!(s.gpus().is_empty());

    rm.with(|s| s.attached.push(0x200));
    let att = s.attach(&mut watch, &host);
    assert_eq!((att.added, att.note), (0..1, Some(Note::Appeared)));
    rm.with(|s| s.attached.insert(0, 0x100));
    let att = s.attach(&mut watch, &host);
    assert_eq!((att.added, att.note), (1..2, None));
    let ids: Vec<u32> = s.gpus().iter().map(|g| g.gpu_id()).collect();
    assert_eq!(ids, [0x200, 0x100]);
    // Each GPU's events name its index in `gpus()`.
    let mut data: Vec<u64> = rm.objects_of(FAKE_EVENT_CLASS).into_iter().map(|(_, o)| o.data).collect();
    data.sort_unstable();
    let dp = u64::from(NV2080_NOTIFIERS_DP_IRQ);
    let hp = u64::from(NV2080_NOTIFIERS_HOTPLUG);
    assert_eq!(data, [hp, dp, 1 << 8 | hp, 1 << 8 | dp]);
}

#[test]
fn failed_gpu_listing_is_logged_once_per_run_of_failures() {
    let host = FakeHost::new();
    let rm = one_gpu(620, vec![]);
    rm.with(|s| s.gpu_ids_status = Some(0x65));
    let s = rm.session();
    let mut watch = GpuWatch::new();
    assert_eq!(s.attach(&mut watch, &host).note, Some(Note::CheckFailed));
    assert_eq!(s.attach(&mut watch, &host).note, None);
    assert_eq!(host.logs.borrow().len(), 1);
    assert!(host.logged(Level::Warn, "GET_ATTACHED_IDS failed (status 0x65); retrying at every scan"));
    rm.with(|s| s.gpu_ids_status = None);
    let att = s.attach(&mut watch, &host);
    assert_eq!((att.added, att.note), (0..1, Some(Note::Ready)));
}

#[test]
fn a_stop_during_open_gpu_logs_nothing_and_tries_no_further_gpu() {
    // The daemon's wait for /dev/nvidiaN ended by SIGTERM: open_gpu answers -EINTR.
    let host = FakeHost::new();
    let rm = FakeRm::new(620, vec![FakeGpu::new(0x100, 0, 1), FakeGpu::new(0x200, 1, 2)]);
    rm.with(|s| {
        s.open_refused.push(0x100);
        s.open_refused_with = -crate::shared::rm::EINTR;
    });
    let s = rm.session();
    let att = s.attach(&mut GpuWatch::new(), &host);
    assert_eq!((att.added, att.note), (0..0, None));
    // No "open_gpu failed", no "skipped", no waiting note: the shell reports the stop.
    assert!(host.logs.borrow().is_empty(), "{:?}", host.logs.borrow());
    assert!(!rm.calls().contains(&Call::OpenGpu(0x200)));
    assert!(rm.with(|s| s.open.is_empty()));
}

#[test]
fn gpu_without_display_is_closed_and_not_tried_again() {
    let host = FakeHost::new();
    let mut g = FakeGpu::new(0x100, 0, 1);
    g.has_display = false;
    let rm = FakeRm::new(620, vec![g]);
    let s = rm.session();
    let mut watch = GpuWatch::new();
    let att = s.attach(&mut watch, &host);
    assert_eq!((att.added, att.note), (0..0, Some(Note::Waiting)));
    assert!(host.logged(Level::Info, &format!("GPU 0x100: no display (status {NV_ERR_NOT_SUPPORTED:#x})")));
    assert!(rm.with(|s| s.objects.is_empty() && s.open.is_empty()));
    assert_eq!(rm.calls().last(), Some(&Call::CloseGpu(0x100)));
    rm.clear_calls();
    s.attach(&mut watch, &host);
    assert!(rm.calls().is_empty());
}

#[test]
fn set_up_failures_skip_the_gpu_and_release_it() {
    let cases: [(&dyn Fn(&FakeRm), &str); 5] = [
        (&|rm| rm.fail(Op::Control(NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2), 0x1f), "GPU 0x100: GET_ID_INFO_V2 failed (status 0x1f)"),
        (&|rm| rm.fail(Op::Control(NV0000_CTRL_CMD_GPU_GET_PCI_INFO), 0x1f), "GPU 0x100: GET_PCI_INFO failed (status 0x1f)"),
        (&|rm| rm.with(|s| s.open_refused.push(0x100)), &format!("GPU 0x100: open_gpu failed ({OPEN_GPU_ERR})")),
        (&|rm| rm.fail(Op::Alloc(NV01_DEVICE_0), 0x1f), "GPU 0x100: device allocation failed (status 0x1f)"),
        (&|rm| rm.fail(Op::Alloc(NV20_SUBDEVICE_0), 0x1f), "GPU 0x100: subdevice allocation failed (status 0x1f)"),
    ];
    for (inject, msg) in cases {
        let host = FakeHost::new();
        let rm = one_gpu(620, vec![FakeDisplay::dp(0x100)]);
        inject(&rm);
        let s = rm.session();
        let mut watch = GpuWatch::new();
        let att = s.attach(&mut watch, &host);
        assert_eq!((att.added, att.note), (0..0, Some(Note::Waiting)), "{msg}");
        assert!(host.logged(Level::Warn, msg), "{msg}: {:?}", host.logs.borrow());
        assert!(host.logged(Level::Warn, "GPU 0x100: skipped"), "{msg}");
        // Nothing stays allocated or open; the GPU is not tried again.
        assert!(rm.with(|s| s.objects.is_empty() && s.open.is_empty()), "{msg}");
        assert_eq!(rm.keeps.get(), 0);
        rm.clear_calls();
        s.attach(&mut watch, &host);
        assert!(rm.calls().is_empty(), "{msg}");
    }
}

#[test]
fn sli_gpus_share_the_device_and_list_displays_once() {
    let host = FakeHost::new();
    let mut a = FakeGpu::new(0x100, 0, 1);
    a.displays = vec![FakeDisplay::dp(0x100)];
    let mut b = FakeGpu::new(0x200, 0, 2);
    b.sub_device_instance = 1;
    let rm = FakeRm::new(620, vec![a, b]);
    let s = attached(&rm, &host);
    assert_eq!(s.gpus().len(), 2);
    assert!(s.gpus()[0].owns_display());
    assert!(!s.gpus()[1].owns_display());
    assert_eq!(s.gpus()[1].events_armed(), (true, true));
    assert_eq!(rm.objects_of(NV01_DEVICE_0).len(), 1);
    assert_eq!(rm.objects_of(NV04_DISPLAY_COMMON).len(), 1);
    let mut subs: Vec<u32> = rm.objects_of(NV20_SUBDEVICE_0).into_iter().map(|(_, o)| o.instance).collect();
    subs.sort_unstable();
    assert_eq!(subs, [0, 1]);
    assert_eq!(rm.objects_of(FAKE_EVENT_CLASS).len(), 4);
}

#[test]
fn event_arming_failures_leave_that_event_unarmed() {
    // The client has no event object for GPU 0's DP IRQ.
    let host = FakeHost::new();
    let rm = one_gpu(620, vec![]);
    rm.with(|s| s.no_events.push((0, crate::shared::rm::EventKind::DpIrq)));
    let s = attached(&rm, &host);
    assert_eq!(s.gpus()[0].events_armed(), (false, true));
    assert!(host.logs.borrow().is_empty());

    // RM refuses the event objects.
    let host = FakeHost::new();
    let rm = one_gpu(620, vec![]);
    rm.fail(Op::Alloc(FAKE_EVENT_CLASS), 0x1f);
    let s = attached(&rm, &host);
    assert_eq!(s.gpus()[0].events_armed(), (false, false));
    assert!(host.logged(Level::Warn, &format!("GPU 0x100: event {NV2080_NOTIFIERS_DP_IRQ} allocation failed (status 0x1f)")));
    assert!(host.logged(Level::Warn, &format!("GPU 0x100: event {NV2080_NOTIFIERS_HOTPLUG} allocation failed (status 0x1f)")));
    assert_eq!(rm.keeps.get(), 0);

    // RM refuses SET_NOTIFICATION: the event object is freed again.
    let host = FakeHost::new();
    let rm = one_gpu(620, vec![]);
    rm.fail(Op::Control(NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION), 0x1f);
    let s = attached(&rm, &host);
    assert_eq!(s.gpus()[0].events_armed(), (false, false));
    assert!(host.logged(Level::Warn, &format!("GPU 0x100: enabling event {NV2080_NOTIFIERS_DP_IRQ} failed (status 0x1f)")));
    assert!(rm.objects_of(FAKE_EVENT_CLASS).is_empty());
    assert_eq!(rm.keeps.get(), 0);
    // The GPU itself is usable.
    rm.heal(Op::Control(NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION));
    assert_eq!(s.gpus()[0].connected_dp_displays(&mut GpuDisplays::new(), &host), Ok(0));
}

#[test]
fn event_handles_name_their_gpu() {
    let host = FakeHost::new();
    let rm = FakeRm::new(620, vec![FakeGpu::new(0x100, 0, 1), FakeGpu::new(0x200, 1, 2)]);
    rm.with(|s| s.no_events.push((1, crate::shared::rm::EventKind::Hotplug)));
    let s = attached(&rm, &host);
    // The fake's event data is (GPU index << 8 | notifier): every armed event object's handle
    // names the GPU it was allocated for.
    let events = rm.objects_of(FAKE_EVENT_CLASS);
    assert_eq!(events.len(), 3);
    for (h, o) in events {
        assert_eq!(s.gpu_for_event(h), Some((o.data >> 8) as usize), "handle {h:#x}");
    }
    // Any other handle names no GPU: another object, an unknown one, and 0 (GPU 1's unarmed
    // hotplug event).
    let (h_subdev, _) = rm.objects_of(NV20_SUBDEVICE_0)[0];
    assert_eq!(s.gpu_for_event(h_subdev), None);
    assert_eq!(s.gpu_for_event(0xdead_beef), None);
    assert_eq!(s.gpu_for_event(0), None);
}

#[test]
fn an_event_freed_after_a_failed_set_notification_names_no_gpu() {
    let host = FakeHost::new();
    let rm = one_gpu(620, vec![]);
    rm.fail(Op::Control(NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION), 0x1f);
    let s = attached(&rm, &host);
    let freed: Vec<u32> = rm
        .calls()
        .iter()
        .filter_map(|c| match *c {
            Call::Alloc { class, result: Ok(h), .. } if class == FAKE_EVENT_CLASS => Some(h),
            _ => None,
        })
        .collect();
    assert_eq!(freed.len(), 2);
    assert!(freed.iter().all(|&h| s.gpu_for_event(h).is_none()));
}

#[test]
fn drop_frees_the_client_then_closes_every_gpu() {
    let host = FakeHost::new();
    let rm = FakeRm::new(620, vec![FakeGpu::new(0x100, 0, 1), FakeGpu::new(0x200, 1, 2)]);
    let s = attached(&rm, &host);
    assert_eq!(rm.keeps.get(), 4);
    rm.clear_calls();
    drop(s);
    assert_eq!(
        rm.calls(),
        [
            Call::Free { path: Path::Client, h_parent: H_CLIENT, h_object: H_CLIENT, status: NV_OK },
            Call::CloseGpu(0x100),
            Call::CloseGpu(0x200),
        ]
    );
    assert!(rm.with(|s| s.client_freed && s.open.is_empty()));
    assert_eq!(rm.keeps.get(), 0);
}

#[test]
fn scans_cache_supported_and_or_info_per_connect_mask() {
    let host = FakeHost::new();
    let rm = one_gpu(620, vec![FakeDisplay::dp(0x100), hdmi(0x200), FakeDisplay { connected: false, ..FakeDisplay::dp(0x400) }]);
    let s = attached(&rm, &host);
    let gpu = &s.gpus()[0];
    let mut cache = GpuDisplays::new();
    let counts = |rm: &FakeRm| (rm.controls(NEW_SUPPORTED), rm.controls(NEW_CONNECT), rm.controls(NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO));

    // First scan: everything, OR_GET_INFO for the two connected displays; HDMI is not DP.
    assert_eq!(gpu.connected_dp_displays(&mut cache, &host), Ok(0x100));
    assert_eq!(counts(&rm), (1, 1, 2));
    // Steady state: GET_CONNECT_STATE only.
    rm.clear_calls();
    assert_eq!(gpu.connected_dp_displays(&mut cache, &host), Ok(0x100));
    assert_eq!(rm.calls().len(), 1);
    assert_eq!(counts(&rm), (0, 1, 0));

    // A connect mask change re-queries GET_SUPPORTED and every OR_GET_INFO.
    rm.with(|s| s.gpus[0].displays[2].connected = true);
    rm.clear_calls();
    assert_eq!(gpu.connected_dp_displays(&mut cache, &host), Ok(0x500));
    assert_eq!(counts(&rm), (1, 1, 3));

    // A changed GET_SUPPORTED mask asks for the connect state again.
    rm.with(|s| s.gpus[0].displays.push(FakeDisplay::dp(0x800)));
    cache.hotplug();
    rm.clear_calls();
    assert_eq!(gpu.connected_dp_displays(&mut cache, &host), Ok(0xd00));
    assert_eq!(counts(&rm), (1, 1, 4));
    rm.with(|s| s.gpus[0].displays.push(FakeDisplay::dp(0x1000)));
    rm.with(|s| s.gpus[0].displays[3].connected = false);
    rm.clear_calls();
    assert_eq!(gpu.connected_dp_displays(&mut cache, &host), Ok(0x1500));
    assert_eq!(counts(&rm), (1, 2, 4));
    assert!(host.logs.borrow().is_empty());
}

#[test]
fn failed_display_controls_are_logged_and_retried() {
    let host = FakeHost::new();
    let rm = one_gpu(620, vec![FakeDisplay::dp(0x100), FakeDisplay::dp(0x200)]);
    let s = attached(&rm, &host);
    let gpu = &s.gpus()[0];
    let mut cache = GpuDisplays::new();

    rm.fail(Op::Control(NEW_SUPPORTED), 0x1f);
    assert_eq!(gpu.connected_dp_displays(&mut cache, &host), Err(0x1f));
    assert!(host.logged(Level::Warn, "GPU 0x100: GET_SUPPORTED failed (status 0x1f)"));
    rm.heal(Op::Control(NEW_SUPPORTED));
    rm.fail(Op::Control(NEW_CONNECT), 0x1f);
    assert_eq!(gpu.connected_dp_displays(&mut cache, &host), Err(0x1f));
    assert!(host.logged(Level::Warn, "GPU 0x100: GET_CONNECT_STATE failed (status 0x1f)"));
    rm.heal(Op::Control(NEW_CONNECT));

    // A failed OR_GET_INFO drops that display and keeps nothing, so the next scan asks again.
    rm.fail(Op::Control(NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO), 0x1f);
    assert_eq!(gpu.connected_dp_displays(&mut cache, &host), Ok(0));
    assert!(host.logged(Level::Warn, "display 0x100: OR_GET_INFO failed (status 0x1f)"));
    assert!(host.logged(Level::Warn, "display 0x200: OR_GET_INFO failed (status 0x1f)"));
    rm.heal(Op::Control(NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO));
    rm.clear_calls();
    assert_eq!(gpu.connected_dp_displays(&mut cache, &host), Ok(0x300));
    assert_eq!(rm.controls(NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO), 2);
}

#[test]
fn edid_comes_from_rms_cache() {
    let host = FakeHost::new();
    let edid: Vec<u8> = (0..=255).collect();
    let rm = one_gpu(620, vec![FakeDisplay { edid: edid.clone(), ..FakeDisplay::dp(0x100) }, FakeDisplay::dp(0x200)]);
    let s = attached(&rm, &host);
    let gpu = &s.gpus()[0];
    let mut buf = edid_buf();
    // FakeRm panics on a GET_EDID_V2 without COPY_CACHE_YES (F10).
    assert_eq!(gpu.edid(0x100, &mut buf), &edid[..]);
    assert!(gpu.edid(0x200, &mut buf).is_empty());
    rm.fail(Op::Control(NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2), 0x1f);
    assert!(gpu.edid(0x100, &mut buf).is_empty());
}

#[test]
fn aux_is_one_rm_call_per_transaction() {
    let host = FakeHost::new();
    let rm = one_gpu(620, vec![FakeDisplay::dp(0x100), FakeDisplay::dp(0x200)]);
    rm.with(|s| {
        let d = &mut s.gpus[0].displays[1].dpcd;
        for i in 0..16 {
            d.set(DP_CEC_TUNNELING_CAPABILITY + i, 0xa0 + i as u8);
        }
    });
    let s = attached(&rm, &host);
    let gpu = &s.gpus()[0];
    rm.clear_calls();

    // A read of 16 bytes: one control, the data of the addressed display.
    let mut buf = [0u8; 16];
    aux::read(&mut gpu.aux(0x200, &host), DP_CEC_TUNNELING_CAPABILITY, &mut buf).unwrap();
    assert_eq!(buf[..], (0xa0..0xb0).collect::<Vec<u8>>()[..]);
    assert_eq!(rm.controls(NV0073_CTRL_CMD_DP_AUXCH_CTRL), 1);
    // 17 bytes: two transactions (aux chunks by 16).
    let mut long = [0u8; 17];
    aux::read(&mut gpu.aux(0x200, &host), DP_CEC_TUNNELING_CAPABILITY, &mut long).unwrap();
    assert_eq!(rm.controls(NV0073_CTRL_CMD_DP_AUXCH_CTRL), 3);
    // A write inside the tunneling block reaches the display.
    aux::write(&mut gpu.aux(0x200, &host), DP_CEC_TUNNELING_CONTROL, &[0x03]).unwrap();
    assert_eq!(rm.with(|s| s.gpus[0].displays[1].dpcd.writes.clone()), [(DP_CEC_TUNNELING_CONTROL, vec![0x03])]);
    assert_eq!(rm.controls(NV0073_CTRL_CMD_DP_AUXCH_CTRL), 4);

    // The rule-1/2 guards refuse without calling RM.
    let mut a = gpu.aux(0x200, &host);
    for (write, addr, len) in [(true, 0x0100, 1), (true, 0x30ff, 2), (true, 0x2fff, 2), (false, 0x3000, 0), (false, 0x3000, 17), (true, 0x3000, 17)] {
        let mut data = vec![0u8; len];
        let r = a.xfer(write, addr, &mut data);
        assert_eq!((r.status, r.done), (NV_ERR_INVALID_ARGUMENT, 0), "{write} {addr:#x} {len}");
    }
    assert_eq!(rm.controls(NV0073_CTRL_CMD_DP_AUXCH_CTRL), 4);

    // A deferred transaction is retried after a sleep on the caller's clock.
    rm.with(|s| s.gpus[0].displays[1].dpcd.script(&[crate::fake::DEFER]));
    aux::read(&mut gpu.aux(0x200, &host), DP_CEC_TUNNELING_CAPABILITY, &mut buf[..1]).unwrap();
    assert_eq!(rm.controls(NV0073_CTRL_CMD_DP_AUXCH_CTRL), 6);
    assert_eq!(host.slept_us.get(), u64::from(aux::RETRY_SLEEP_US));
}

#[test]
fn aux_replies_are_passed_through() {
    let host = FakeHost::new();
    let rm = one_gpu(620, vec![FakeDisplay::dp(0x100)]);
    rm.with(|s| {
        let d = &mut s.gpus[0].displays[0].dpcd;
        d.set(0x3000, 0x55);
        d.script(&[crate::fake::DEFER, crate::fake::Step { status: NV_OK, reply_type: NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK, done: Some(1), retry_ms: 3 }]);
    });
    let s = attached(&rm, &host);
    let mut a = s.gpus()[0].aux(0x100, &host);
    let mut data = [0xeeu8; 2];
    let r = a.xfer(false, 0x3000, &mut data);
    assert_eq!((r.status, r.reply_type, r.done), (NV_OK, NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER, 0));
    // A deferred read leaves the buffer alone.
    assert_eq!(data, [0xee, 0xee]);
    let r = a.xfer(false, 0x3000, &mut data);
    assert_eq!((r.status, r.reply_type, r.done, r.retry_ms), (NV_OK, NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK, 1, 3));
    assert_eq!(data[0], 0x55);
}
