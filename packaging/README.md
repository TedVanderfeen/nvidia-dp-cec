# Packaging

Packages, install scripts and what they install (tracker D22). User documentation: [`docs/install.md`](../docs/install.md). Tasks: `docs/planning/implementation-tracker.md`, section "M4".

| File | Contents |
|---|---|
| `arch/PKGBUILD` | Arch Linux split package, built with `makepkg` in `arch/` from the committed `HEAD`: `nvidia-dp-cec-dkms` (module source for DKMS, modules-load.d, `nvidia-dp-cec-check`, volume template unit) and `nvidia-dp-cec-helper` (helper, its unit, udev rule, `backend=helper` in modprobe.d). No `.SRCINFO`: it is not on the AUR, and its version follows `HEAD` |
| `arch/dkms.conf` | DKMS configuration (`@PKGVER@` filled in by the PKGBUILD) |
| `arch/*.install`, `arch/90-nvidia-dp-cec-check.hook` | Scriptlets; the pacman hook runs `nvidia-dp-cec-check` after DKMS builds the module and after every `nvidia*` package change |
| `arch/90-nvidia-dp-cec-helper.rules` | Starts the helper when the module's control device appears |
| `arch/nvidia-dp-cec-volume@.service` | TV volume drop-in (tracker F48) for the user named by the instance, present only while the module is loaded |
| `steamos/install.sh`, `steamos/uninstall.sh` | SteamOS (as `deck`): Valve's headers package, podman build (`steamos/Containerfile`, `--refresh-image` rebuilds it), module and helper under `/home/.nvidia-dp-cec`, `steamos/nvidia-dp-cec-load.service`. `install.sh` is also the rebuild after an OS update. Both take `--dry-run` |
| `common.sh` | Shared by the SteamOS scripts: dry-run, stopping cecd, unloading, units, volume drop-in |
| `backend.sh` | The backend decision (tracker D21), sourced by `common.sh` and `nvidia-dp-cec-check` |
| `nvidia-dp-cec-check` | Prints which backend applies for each installed kernel and whether the installed configuration matches |
| `nvidia-dp-cec-helper.service` | Hardened unit for the helper backend (`@HELPER@` filled in; the Arch package also sets `RestartSec=5`) |
| `nvidia-dp-cec-volume.service`, `90-nvidia-dp-cec-volume.conf` | SteamOS's WirePlumber drop-in unit for TV volume, and the drop-in both use |

Check the scripts with `shellcheck -x packaging/*.sh packaging/nvidia-dp-cec-check packaging/steamos/*.sh packaging/arch/PKGBUILD tools/kernel-rustc.sh` and `shellcheck -s bash packaging/arch/*.install` from the repository root, and the package with `namcap`.
