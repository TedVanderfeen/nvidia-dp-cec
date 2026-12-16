#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-or-later
"""Read-only feasibility probe for DP AUX access through the NVIDIA Resource
Manager (RM) from userspace.

Allocates RM client -> device -> NV04_DISPLAY_COMMON on /dev/nvidiactl, lists
the GPU's displays, and for every connected DisplayPort display reads a few
DPCD ranges (including the CEC-Tunneling-over-AUX block at 0x3000) with
NV0073_CTRL_CMD_DP_AUXCH_CTRL. Nothing is written to the sink.

Must run as root: the AUX control is RMCTRL_FLAGS_PRIVILEGED.
Struct layouts: open-gpu-kernel-modules SDK headers, as in daemon/src/nvctl.rs and
daemon/src/rm/abi.rs (535 -> 620; NVOS64_PARAMETERS gained paramsSize in 535.43.02, and
NV_ESC_RM_ALLOC takes it on every branch since).
Limitation: probes RM device instance 0 only.

    sudo ./nvaux-probe.py            # list displays + DPCD reads
    sudo ./nvaux-probe.py --bench 200   # also time N 1-byte AUX reads
"""
import argparse, ctypes as C, fcntl, os, re, sys, time

def IOWR(nr, size): return (3 << 30) | (size << 16) | (ord('F') << 8) | nr
NV_IOCTL_BASE = 200
NV_ESC_CARD_INFO, NV_ESC_REGISTER_FD = NV_IOCTL_BASE + 0, NV_IOCTL_BASE + 1
NV_ESC_CHECK_VERSION_STR, NV_ESC_ATTACH_GPUS_TO_FD = NV_IOCTL_BASE + 10, NV_IOCTL_BASE + 12
NV_ESC_RM_CONTROL, NV_ESC_RM_ALLOC = 0x2A, 0x2B
NV01_ROOT_CLIENT, NV01_DEVICE_0, NV04_DISPLAY_COMMON = 0x41, 0x80, 0x73
CMD_OR_GET_INFO, CMD_AUXCH_CTRL = 0x73028B, 0x731341
AUX_TYPE_AUX, AUX_READ = 1 << 3, 1
REPLY = {0: "ACK", 1: "NACK", 2: "DEFER", 3: "TIMEOUT", 4: "I2CNACK", 8: "I2CDEFER"}
PROTOCOL = {1: "TMDS_A", 2: "TMDS_B", 5: "DUAL_TMDS", 8: "DP_A", 9: "DP_B"}
OR_TYPE_SOR, DP_PROTOCOLS = 2, (8, 9)

def system_ctrl_ids(major):
    """(GET_SUPPORTED, GET_CONNECT_STATE) ids for driver branch `major`.

    ctrl0073system.h renumbered both in 555: 0x730120/0x730122 at 535.43.02 ...
    550.163.01 (0x730108 is GET_SCANLINE there), 0x730107/0x730108 at 555.42.02 ...
    620.85.02 (SystemCtrl in daemon/src/rm/abi.rs)."""
    return (0x730120, 0x730122) if major < 555 else (0x730107, 0x730108)

class PciInfo(C.Structure):
    _fields_ = [("domain", C.c_uint32), ("bus", C.c_uint8), ("slot", C.c_uint8),
                ("function", C.c_uint8), ("vendor_id", C.c_uint16), ("device_id", C.c_uint16)]
class CardInfo(C.Structure):
    _fields_ = [("valid", C.c_uint8), ("pci", PciInfo), ("gpu_id", C.c_uint32),
                ("interrupt_line", C.c_uint16), ("reg_address", C.c_uint64), ("reg_size", C.c_uint64),
                ("fb_address", C.c_uint64), ("fb_size", C.c_uint64), ("minor_number", C.c_uint32),
                ("dev_name", C.c_uint8 * 10)]
class ApiVersion(C.Structure):
    _fields_ = [("cmd", C.c_uint32), ("reply", C.c_uint32), ("versionString", C.c_char * 64)]
class NVOS64(C.Structure):
    _fields_ = [("hRoot", C.c_uint32), ("hObjectParent", C.c_uint32), ("hObjectNew", C.c_uint32),
                ("hClass", C.c_uint32), ("pAllocParms", C.c_uint64), ("pRightsRequested", C.c_uint64),
                ("paramsSize", C.c_uint32), ("flags", C.c_uint32), ("status", C.c_uint32)]
class NVOS54(C.Structure):
    _fields_ = [("hClient", C.c_uint32), ("hObject", C.c_uint32), ("cmd", C.c_uint32),
                ("flags", C.c_uint32), ("params", C.c_uint64), ("paramsSize", C.c_uint32),
                ("status", C.c_uint32)]
class Nv0080Alloc(C.Structure):
    _fields_ = [("deviceId", C.c_uint32), ("hClientShare", C.c_uint32), ("hTargetClient", C.c_uint32),
                ("hTargetDevice", C.c_uint32), ("flags", C.c_uint32), ("vaSpaceSize", C.c_uint64),
                ("vaStartInternal", C.c_uint64), ("vaLimitInternal", C.c_uint64), ("vaMode", C.c_uint32)]
class GetSupported(C.Structure):
    _fields_ = [("subDeviceInstance", C.c_uint32), ("displayMask", C.c_uint32), ("displayMaskDDC", C.c_uint32)]
class ConnectState(C.Structure):
    _fields_ = [("subDeviceInstance", C.c_uint32), ("flags", C.c_uint32), ("displayMask", C.c_uint32),
                ("retryTimeMs", C.c_uint32)]
class OrInfo(C.Structure):
    _fields_ = [("subDeviceInstance", C.c_uint32), ("displayId", C.c_uint32), ("index", C.c_uint32),
                ("type", C.c_uint32), ("protocol", C.c_uint32), ("ditherType", C.c_uint32),
                ("ditherAlgo", C.c_uint32), ("location", C.c_uint32), ("rootPortId", C.c_uint32),
                ("dcbIndex", C.c_uint32), ("vbiosAddress", C.c_uint64), ("bIsLitByVbios", C.c_uint8),
                ("bIsDispDynamic", C.c_uint8)]
class AuxCtrl(C.Structure):
    _fields_ = [("subDeviceInstance", C.c_uint32), ("displayId", C.c_uint32), ("bAddrOnly", C.c_uint8),
                ("cmd", C.c_uint32), ("addr", C.c_uint32), ("data", C.c_uint8 * 16), ("size", C.c_uint32),
                ("replyType", C.c_uint32), ("retryTimeMs", C.c_uint32)]

assert C.sizeof(NVOS64) == 48 and C.sizeof(NVOS54) == 32 and C.sizeof(AuxCtrl) == 48
assert C.sizeof(CardInfo) == 72 and C.sizeof(OrInfo) == 56

def ioctl(fd, nr, obj):
    fcntl.ioctl(fd, IOWR(nr, C.sizeof(obj)), obj, True)

class RM:
    def __init__(self):
        self.ctl = os.open("/dev/nvidiactl", os.O_RDWR | os.O_CLOEXEC)
        with open("/proc/driver/nvidia/version") as f:
            ver = re.search(r"\b\d+\.\d+(\.\d+)?\b", f.readline()).group(0)
        v = ApiVersion(cmd=0, versionString=ver.encode())
        ioctl(self.ctl, NV_ESC_CHECK_VERSION_STR, v)
        if v.reply != 1:
            sys.exit(f"RM API version check rejected {ver!r}")
        self.cmd_get_supported, self.cmd_get_connect_state = system_ctrl_ids(int(ver.split(".")[0]))
        cards = (CardInfo * 32)()
        ioctl(self.ctl, NV_ESC_CARD_INFO, cards)
        card = next((c for c in cards if c.valid), None)
        if card is None:
            sys.exit("no NVIDIA GPU found")
        print(f"driver {ver}, GPU {card.pci.vendor_id:04x}:{card.pci.device_id:04x} at "
              f"{card.pci.domain:04x}:{card.pci.bus:02x}:{card.pci.slot:02x}.{card.pci.function}")
        ids = (C.c_uint32 * 1)(card.gpu_id)
        ioctl(self.ctl, NV_ESC_ATTACH_GPUS_TO_FD, ids)
        self.dev = os.open(f"/dev/nvidia{card.minor_number}", os.O_RDWR | os.O_CLOEXEC)
        ioctl(self.dev, NV_ESC_REGISTER_FD, (C.c_int * 1)(self.ctl))
        self.client = self.alloc(0, 0, NV01_ROOT_CLIENT, None)
        self.device = self.alloc(self.client, self.client, NV01_DEVICE_0,
                                 Nv0080Alloc(deviceId=0, hClientShare=self.client))
        self.disp = self.alloc(self.client, self.device, NV04_DISPLAY_COMMON, None)

    def alloc(self, root, parent, cls, params):
        p = NVOS64(hRoot=root, hObjectParent=parent, hClass=cls,
                   pAllocParms=C.addressof(params) if params is not None else 0,
                   paramsSize=C.sizeof(params) if params is not None else 0)
        ioctl(self.ctl, NV_ESC_RM_ALLOC, p)
        if p.status:
            sys.exit(f"alloc class {cls:#x} failed: status {p.status:#x}")
        return p.hObjectNew

    def control(self, cmd, params):
        p = NVOS54(hClient=self.client, hObject=self.disp, cmd=cmd,
                   params=C.addressof(params), paramsSize=C.sizeof(params))
        ioctl(self.ctl, NV_ESC_RM_CONTROL, p)
        return p.status

    def aux_read(self, display_id, addr, length):
        a = AuxCtrl(displayId=display_id, addr=addr, size=length - 1, cmd=AUX_TYPE_AUX | AUX_READ)
        st = self.control(CMD_AUXCH_CTRL, a)
        return st, REPLY.get(a.replyType, hex(a.replyType)), bytes(a.data[:a.size])

def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--bench", type=int, metavar="N", help="time N 1-byte reads of DPCD 0x3004")
    args = ap.parse_args()
    if os.geteuid() != 0:
        print("warning: not root; privileged RM controls (OR info, AUX) will fail with 0x1b", file=sys.stderr)

    rm = RM()
    sup = GetSupported()
    st = rm.control(rm.cmd_get_supported, sup)
    print(f"GET_SUPPORTED status={st:#x} displayMask={sup.displayMask:#x}")
    # cached state only: no DDC/EDID probe, no load detection
    cs = ConnectState(flags=1 | 1 << 4 | 1 << 5, displayMask=sup.displayMask)
    st = rm.control(rm.cmd_get_connect_state, cs)
    print(f"GET_CONNECT_STATE(cached) status={st:#x} connected={cs.displayMask:#x}")

    dp = []
    for d in (1 << i for i in range(32) if sup.displayMask >> i & 1):
        o = OrInfo(displayId=d)
        st = rm.control(CMD_OR_GET_INFO, o)
        conn = bool(cs.displayMask & d)
        print(f"  display {d:#010x} status={st:#x} or_type={o.type} "
              f"protocol={PROTOCOL.get(o.protocol, hex(o.protocol))} connected={conn}")
        if st == 0 and o.type == OR_TYPE_SOR and o.protocol in DP_PROTOCOLS and conn:
            dp.append(d)

    for d in dp:
        print(f"DP display {d:#x}:")
        for addr, n, what in [(0x0000, 16, "receiver caps (DPCD rev at [0])"),
                              (0x0080, 4, "downstream port 0 caps"),
                              (0x0400, 12, "sink OUI / device ID"),
                              (0x0500, 12, "branch (adapter) OUI / device ID"),
                              (0x3000, 5, "CEC tunneling 0x3000-0x3004")]:
            st, rep, data = rm.aux_read(d, addr, n)
            print(f"  {addr:#06x} {what:34s} status={st:#x} reply={rep} data={data.hex(' ')}")
        if args.bench:
            lat = []
            for _ in range(args.bench):
                t = time.perf_counter()
                st, rep, _ = rm.aux_read(d, 0x3004, 1)
                lat.append((time.perf_counter() - t) * 1e3)
                if st or rep != "ACK":
                    sys.exit(f"bench read failed: status={st:#x} reply={rep}")
            lat.sort()
            print(f"  bench {args.bench}x 1-byte read: min {lat[0]:.3f} ms, median {lat[len(lat) // 2]:.3f} ms, "
                  f"p99 {lat[min(len(lat) - 1, int(len(lat) * 0.99))]:.3f} ms, max {lat[-1]:.3f} ms")

if __name__ == "__main__":
    main()
