# Building

Building by hand, for development. To install, use the install scripts
([`install.md`](install.md)): they build the module the same way (DKMS on
distributions that have it, a container on SteamOS) and pick the backend.

## Tests

```bash
make test
```

Builds the helper with `-Wall -Wextra -Werror` and runs its unit tests
against a fake adapter; no GPU needed. When `cargo` is installed it also runs
the module's Rust logic tests on the host (`make test-rust`).

## Helper

```bash
make            # build/nvidia-dp-cec-helper
make static     # the same, statically linked, for systems without a toolchain
```

The helper needs only libc at runtime, so a static build copies to SteamOS or
any other distribution as a single file. Commands (all need root):

|Command|Purpose|
|---|---|
|`probe`|List connected DisplayPort displays and whether their adapter supports CEC tunneling. Read-only; the default|
|`run`|Service for the helper backend: register adapters with the module and relay CEC traffic until stopped|
|`bench`|Measure the CPU cost of polling the adapter. Read-only|
|`test-tx`|Debug: ask the TV for its power status through the first CEC-capable adapter, then restore the adapter's state|

`-v` turns on debug logging.

## Kernel module

```bash
make -C kmod [KDIR=/lib/modules/<release>/build] [W=1]
```

Builds `kmod/nvidia-dp-cec.ko`. `KDIR` defaults to the running kernel's
headers.

The kernel headers must come from a 6.17 or newer kernel built with
`CONFIG_RUST=y` and include its Rust metadata: `$KDIR/rust/` must contain
`.rmeta` files. SteamOS's and CachyOS's header packages do, and so do
Ubuntu's (26.04) with `linux-lib-rust-<release>` installed: its
`linux-headers-<release>/rust` links to that package's files.

### The Rust toolchain

A kernel's Rust metadata only loads with the identical rustc build that built
the kernel, down to the distribution's version suffix; a different rustc
release, or the same release from rustup, fails. The kmod Makefile runs
`tools/kernel-rustc.sh KDIR` to find the right one:

- the system `rustc`, or a versioned `rustc-X.Y` of the kernel's release
  (Ubuntu's `rustc-1.93` package installs `/usr/bin/rustc-1.93`), when it
  reports exactly the kernel's `CONFIG_RUSTC_VERSION_TEXT`;
- otherwise it fetches the kernel's toolchain and extracts it into
  `${XDG_CACHE_HOME:-~/.cache}/nvidia-dp-cec/toolchains/`, with the LLVM
  library of the kernel's `CONFIG_RUSTC_LLVM_VERSION` when the system has a
  different one. Nothing is installed system-wide.
  - Kernels built with Arch Linux's rust package (Arch, CachyOS, SteamOS):
    the matching `rust` and `llvm-libs` packages, from pacman's package
    cache when they are there, else from archive.archlinux.org. Needs
    `curl`, `zstd` and `tar`; the signatures are checked against pacman's
    keyring (`/etc/pacman.d/gnupg`).
  - Kernels built with Fedora's rust package (Fedora, Bazzite): `rust` and
    `llvm-libs` from Fedora's Koji (kojipkgs.fedoraproject.org). Needs
    `curl` and `bsdtar` (or `cpio` and `zstd`); the RPM signatures are
    checked against the Fedora release's key in `/etc/pki/rpm-gpg` with
    `gpgv`. Bazzite's headers also lack the Rust metadata, so this alone
    does not make the module build there (see [install.md](install.md)).
  - Other kernels, where apt offers `rustc-X.Y` of the kernel's release
    (Ubuntu): `rustc-X.Y`, `libstd-rust-X.Y` and `libllvmN`, with
    `apt-get download`, which checks them against apt's signed package
    lists, and `dpkg-deb`. No root needed.

  Without `gpg` or the keyring (for example when building for SteamOS on
  another distribution) the signature check only warns, as it does for a
  signing key that is missing from the keyring or that it does not trust:
  archived packages can be signed by keys that have since been retired. A
  key that has expired since it signed passes with a note. A bad signature,
  a revoked key, or a key that had already expired when it signed stops the
  build.

  Each run deletes the toolchains that no kernel in `/usr/lib/modules` uses,
  except the two used last. DKMS builds with `XDG_CACHE_HOME=/var/cache`,
  so root's toolchains live in `/var/cache/nvidia-dp-cec/toolchains/`.

On other kernels it stops with an error; install the matching rustc and pass
it with `RUSTC=/path/to/rustc`.

Clang-built kernels (`CONFIG_CC_IS_CLANG=y`) get `LLVM=1` automatically.

### Building for another kernel

Point `KDIR` at that kernel's header tree. SteamOS has no headers in
`/usr/lib/modules/$(uname -r)/build`; use the matching
`linux-neptune-*-headers` package from Valve's repository, extracted on the
build machine, as `KDIR`.

## Loading by hand

`insmod` does not load dependencies: load the modules listed by
`modinfo -F depends kmod/nvidia-dp-cec.ko` with `modprobe` first, and the
NVIDIA driver (`nvidia`, `nvidia-drm`) for the RM backend. With Secure
Boot enforcing module signatures, sign the module with your own key (MOK,
[`install.md`](install.md#secure-boot)) before loading it.

The `backend` parameter is `rm` (the default) or `helper`; the module never
falls back from one to the other, and the installer chooses it from the
driver ([`install.md`](install.md#the-backend)).

```bash
sudo insmod kmod/nvidia-dp-cec.ko               # backend=rm: in-kernel RM
sudo insmod kmod/nvidia-dp-cec.ko backend=helper
sudo ./build/nvidia-dp-cec-helper run           # helper backend only
```

The module logs to `dmesg`. Each CEC-capable adapter appears as `/dev/cecN`:

```bash
cec-ctl -d0 --playback                          # claim a logical address
cec-ctl -d0 --to 0 --give-device-power-status   # ask the TV
```

On SteamOS, cecd configures the device itself, following the HDMI-CEC
options in Steam's settings.

Unload with `sudo rmmod nvidia_dp_cec`; it must be unloaded before the NVIDIA
driver.
