# Architecture

## The gap

DisplayPort→HDMI adapters that implement **CEC-Tunneling-over-AUX** (VESA
DisplayPort 1.3+) expose the HDMI CEC line as a block of DPCD registers,
`0x3000`–`0x30FF`, reachable over the DP AUX channel. Linux drives them with
`drivers/gpu/drm/display/drm_dp_cec.c`, which needs the display driver's
`drm_dp_aux`. amdgpu, i915 and nouveau provide one. NVIDIA's driver, open or
closed, does not, and no in-kernel NVIDIA interface offers DP AUX access
except the Resource Manager (RM) entry point `nvidia_get_rm_ops()`. So
`/dev/cecN` never appears on NVIDIA GPUs.

## The module

`nvidia-dp-cec.ko` is one kernel module written in Rust plus a thin C shim.
For every adapter that reports CEC tunneling it registers a `cec_adapter`
with the kernel CEC framework:

- parent: the GPU's PCI device;
- capabilities as `drm_dp_cec` sets them, including monitor-all when the
  adapter supports snooping and several logical addresses when it supports
  them;
- connector info: the nvidia-drm DRM connector, matched by EDID;
- physical address: from the EDID, invalidated on unplug.

The kernel CEC framework does the CEC protocol (logical-address claiming,
core messages, retries, timing). The module moves messages between the
framework and the adapter's tunneling registers, as `drm_dp_cec.c` does for
other drivers. Userspace sees an ordinary CEC device, so SteamOS's cecd,
`cec-ctl`, `cec-compliance` and libcec need no changes.

Inside the module, Rust holds the logic: the RM client, adapter discovery,
the tunneling pump, adapter state and the helper protocol. The C shim makes
the calls the prebuilt kernel Rust bindings lack (CEC framework, DRM connector
lookup and hotplug, `symbol_get`) and contains no logic of its own.

## Backends

The backend is chosen once, at install time. With the RM backend only the
module is installed; with the helper backend the helper and its systemd
unit are installed too, together with `options nvidia_dp_cec backend=helper`
in modprobe.d. The SteamOS installer decides by itself and passes the
backend on the module's command line. On Arch the choice is whether to
install the `nvidia-dp-cec-helper` package, and `nvidia-dp-cec-check` (run by
a pacman hook) prints the decision. Either way it checks:

- the driver: the open kernel modules (`modinfo -F license nvidia` is
  `Dual MIT/GPL`) on a branch listed by `modinfo -F nvidia_branches` on the
  built module;
- the kernel: no kernel control-flow integrity (kCFI, `CONFIG_CFI`).

If both hold it picks the RM backend, otherwise the helper backend.

The module never switches backends at run time. Without the parameter
(e.g. a manual `insmod`) it uses the RM backend. With `backend=rm` on a
system that can't use it, the load fails and the kernel log names the cause
and says how to pick the backend again (on SteamOS re-run
`packaging/steamos/install.sh`, on Arch run `nvidia-dp-cec-check`): the closed driver's proprietary taint
(`EPERM`), nvidia.ko not loaded or too old (`ENOENT`), a driver branch the
module has not been checked against or a kCFI kernel (`EOPNOTSUPP`). Any
value other than `rm` or `helper` fails with `EINVAL`.

The module declares `softdep: pre: nvidia nvidia-drm`, so `modprobe` loads
the NVIDIA driver first.

### RM backend

Used with the open NVIDIA kernel modules 565 or newer, on a driver branch the
module has been checked against (565, 570, 575, 580, 590, 595, 610, 615, 620,
621; the module lists them in its `nvidia_branches` modinfo field).

- The module looks up `nvidia_get_rm_ops()` at load time with `symbol_get()`;
  it has no build-time or load-time dependency on nvidia.ko and never uses
  the closed driver.
- It allocates its own RM client per GPU and reads and writes the adapter
  registers with the RM's DP AUX control, the same path nvidia-modeset uses.
- It wakes on the driver's DisplayPort IRQ notification, with short polling
  only while a transmit is pending and a 1 s safety poll.
- The driver only lets it use a GPU once nvidia-drm has opened it. At boot
  the module can load before that; it then stays loaded, logs that it is
  waiting, checks again every 5 s, and sets the GPU up when it appears.
- Nothing runs in userspace.

Because the module holds a reference on nvidia.ko, unload `nvidia-dp-cec`
before unloading the NVIDIA driver, as with nvidia-modeset.

### Helper backend

Used with the closed driver (the only option for Maxwell, Pascal and Volta),
open drivers 535–560 or on a branch outside the RM backend's list, and
kernels with kernel control-flow integrity (kCFI). It never calls into the
NVIDIA driver from the kernel.

- The module exposes `/dev/nvidia-dp-cec`, a versioned control device
  (`include/uapi/nvidia-dp-cec.h`, version 1).
- The helper, `nvidia-dp-cec-helper run` (C, libc only, runs as root), does
  the AUX I/O through the RM ioctls on `/dev/nvidiactl` and relays CEC
  traffic to the module.
- If the helper stops, pending transmits fail and the adapters disappear
  after 5 s; a helper that reconnects within that time takes over the
  existing adapters.

The helper needs root because the driver only allows DP AUX access to
privileged callers. It opens the RM and the control device, then drops all
other privileges.

## Staying out of the driver's way

The NVIDIA driver runs link training and IRQ handling on the same AUX channel.
The module and the helper keep to these rules:

- They write only to the CEC tunneling block, `0x3000`–`0x30FF`; never to
  link, power-state or MST registers. Reads elsewhere are limited to
  capabilities and adapter identification.
- Each AUX transaction is a single RM call of at most 16 bytes, so the
  driver's own traffic interleaves freely.
- They never clear interrupt state the driver consumes; they use the
  tunneling block's own IRQ flags register.
- Raw AUX access is never exposed to userspace or other modules.
- On the RM backend, the RM structure layouts come from the headers of each
  supported driver branch, and the module refuses to use branches it has not
  been checked against.

## Further reading

- [`building.md`](building.md): building and loading.
- [`planning/implementation-tracker.md`](planning/implementation-tracker.md):
  findings (F*), decisions (D*) and milestones, with evidence.
