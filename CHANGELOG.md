# Changelog

What changes for users in each release. The release workflow publishes a version's section as its release notes.

## v0.2.1

Fixes for the optional, patched `cecd` for SteamOS. We checked it against the public CEC specification and corrected what didn't follow it. Without the patched `cecd`, nothing changes for you.

### Fixed in the patched `cecd`

**Which device is on screen**

- When the PC goes to sleep while the TV shows another device, it no longer tells the TV that its picture is gone. A TV could react to that by switching inputs.
- After waking the TV, the PC no longer claims to be on screen once another device has taken over.
- After the PC wakes the TV from Steam's main menu, putting the PC to sleep turns the TV off, if that is enabled in Steam. Before, the TV could stay on.
- Behind a receiver or an HDMI switch with CEC, the PC notices when it is selected.

**What the PC answers**

- It accepts a late answer from the TV, for example about the volume, instead of telling the TV that it isn't supported.
- It ignores key presses from devices without a CEC address, and no longer sends refusals to every device at once.
- It announces itself as a playback device. Before, it left its device type empty.

**Starting**

- The patched `cecd` also starts with debug logging on. Before, SteamOS's own `cecd` started instead.

### Updating

To update the patched `cecd`, pass `--patch-cecd` again:

```bash
curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh | bash -s -- --patch-cecd
```

### Known limits

- Pressing the volume buttons in quick succession can lose a press. SteamOS's audio system drops a press that comes while the last one is still being sent.
- Waking the TV within about half a minute of turning it off can fail. On our TCL TV it once restarted the TV, which took about 16 seconds. This is the TV's own fault; wait a little before waking it again.

## v0.2.0

The main addition is an optional, patched `cecd` for SteamOS, which fixes problems with the TV remote and with waking and turning off the TV. The other changes are small.

### New: a patched `cecd` for SteamOS (optional)

`cecd` is Valve's service that turns Steam's HDMI-CEC settings and the TV remote's keys into CEC messages. SteamOS 3.9 comes with version 0.3.0. This release holds Valve's newer 0.4.0 with twelve fixes of ours. **It is off by default:** only `--patch-cecd` installs it.

```bash
curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh | bash -s -- --patch-cecd
```

**TV remote**

- Keys no longer arrive late and all together while the PC is waking the TV. Steam wakes the TV each time its main menu opens, which held up every key for about two seconds.
- A key no longer stays pressed when the TV's "key released" message is lost.
- `cecd` no longer keeps a CPU core busy after a key press when its `uinput_debounce` setting is in use.

**Sleep and wake**

- After a resume, waking the TV comes before every other message, so the TV turns on sooner.
- If the TV stays silent after a resume, the wake is sent again, up to three times. Some TVs ignore a wake shortly after they were turned off.
- The PC goes to sleep only once the message that turns off the TV is sent (it waits 3 seconds at most). Before, the PC could fall asleep first and leave the TV on.

**Reliability**

- `cecd` no longer loses the TV, or stops following changes to its settings, after a burst of system messages.
- The TV gets the PC's name as soon as it is ready, instead of showing a placeholder such as "Playback_1".
- CEC messages of the maximum length (16 bytes) are accepted instead of failing with an error.
- `cecd` no longer leaks an open file each time a CEC adapter disappears and comes back, which happens at every resume.

**How it is installed**

- SteamOS's own files stay untouched, and the setup is made to survive SteamOS updates.
- SteamOS's `cecd` takes over by itself when it is newer than the patched one, or when the patched one doesn't run.
- To update it, pass `--patch-cecd` again. Without the option, the installer leaves an installed one as it is.
- `--unpatch-cecd` removes it and changes nothing else. `--uninstall` removes it too.

More in the [install guide](https://github.com/TedVanderfeen/nvidia-dp-cec/blob/main/docs/install.md#patched-cecd). Please report problems with the patched `cecd` [here](https://github.com/TedVanderfeen/nvidia-dp-cec/issues), not to Valve.

### Changed

- The daemon checks the adapter less often while a message is being sent: it now waits until the message should be finished, instead of asking every 20 ms from the start.
- `nvidia-dp-cecd status` also says which `cecd` starts, where the patched one is installed.
- The installer refuses combinations of `--probe`, `--uninstall`, `--patch-cecd` and `--unpatch-cecd` before it downloads anything.

### Updating

- The update re-creates `/dev/cecN` once, so CEC is gone for a moment. `cecd` finds it again by itself.
- Without `--patch-cecd`, your `cecd` stays as it is.

### Known limits

- The patched `cecd` was tested on real hardware with one setup: SteamOS 3.9.10, an RTX 5060, a Chrontel CH7218 adapter and a TCL TV.
- With that adapter, a message sent about a second after the TV turns on is sometimes lost. The kernel sends it again about a second later.

### Files

- `nvidia-dp-cec-x86_64.tar.gz` and its `.sha256`: the release itself, which the installer downloads.
- `cecd-nvidia-dp-cec-source.tar.xz`: the complete source of the patched `cecd` (LGPL-2.1-or-later). You don't need it to install.
