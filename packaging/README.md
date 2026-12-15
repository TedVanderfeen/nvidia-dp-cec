# Packaging

Install scripts and what they install. User documentation: [`docs/install.md`](../docs/install.md). Tasks: `docs/planning/implementation-tracker.md`, section "M4".

| File | Contents |
|---|---|
| `install.sh`, `uninstall.sh` | Distributions with a toolchain and headers (root): DKMS or a plain install, modules-load.d, modprobe.d backend, helper, volume drop-in |
| `steamos/install.sh`, `steamos/uninstall.sh` | SteamOS (as `deck`): Valve's headers package, podman build (`steamos/Containerfile`), module and helper under `/home/.nvidia-dp-cec`, `steamos/nvidia-dp-cec-load.service`. `install.sh` is also the rebuild after an OS update |
| `common.sh` | Shared by the four scripts: backend decision, dry-run, stopping cecd, unloading, units, volume drop-in |
| `dkms.conf` | DKMS configuration (`@PKGVER@` filled in by `install.sh`) |
| `nvidia-dp-cec-helper.service` | Hardened unit for the helper backend |
| `nvidia-dp-cec-volume.service`, `90-nvidia-dp-cec-volume.conf` | WirePlumber drop-in for TV volume (tracker F48), present only while the module is loaded |

Every script takes `--dry-run`. Check them with `shellcheck -x packaging/*.sh packaging/steamos/*.sh` from the repository root.
