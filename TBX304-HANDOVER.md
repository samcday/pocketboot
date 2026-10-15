# TB-X304 PocketBoot handover

## Status and separation from kernel work

This is a frozen work-in-progress snapshot, not a boot-validated release.
Continue PocketBoot work independently of the kernel bring-up.
Treat the kernel as a pinned input, not another worktree to modify while
debugging PocketBoot behavior.

The published branch is `samcday/pocketboot:wip/tbx304`.
It contains one snapshot commit above
`1f5b3f66f2f5cc5e7ab51a12029c61876ffb1c4b`.
That is the original PocketBoot base for this effort, not the newer remote
`main`. No unrelated main-branch updates were imported.

The userspace USB-role experiment is excluded.
`src/` matches that base exactly, including `src/cmdline.rs`,
`src/gadget.rs`, `src/main.rs`, and the existing bootflow and kexec code.
The ignored `pocketboot.usb_role=device` argument was also removed.
No replacement role-selection behavior was implemented.

This is an important validation boundary: the earlier successful tablet
images included that role request. They do not prove that USB enumerates with
this snapshot. Do not flash this snapshot or call it a tested replacement.

The kernel pin is
`b2ef8168bdaf00a86f7464a80f26deff5bbb04b5`, published separately on
[`samcday/linux:wip/tbx304`](https://github.com/samcday/linux/tree/wip/tbx304).
Its [kernel-only handover](https://github.com/samcday/linux/blob/b2ef8168bdaf00a86f7464a80f26deff5bbb04b5/TBX304-HANDOVER.md)
owns device-tree wiring, clock prerequisites, hardware evidence, and upstream
submission. This PocketBoot report does not approve those kernel changes.

## Exact PocketBoot diff

Apart from this report, the snapshot adds three files or file changes:

1. [Device configuration](configs/device/qcom/msm8917-lenovo-tbx304x.toml#L1):
   Add the experimental F/L target, immutable kernel pin, touch and storage
   drivers, framebuffer console, and Android boot-image parameters.
2. [SoC configuration](configs/soc/qcom/msm8917.toml#L1):
   Add MSM8917/APQ8017 sizing, Qualcomm firmware/resource providers,
   ChipIdea USB, the PHY, pinctrl, PMIC, and regulator support.
3. [Configuration contract test](xtask/src/commands/config.rs#L623):
   Assert the merged settings, DTB stem, built-in driver policy, and boot-image
   parameters for this target.

The functional diff is 166 added lines relative to the preserved base.
There are no new generic runtime functions, workflow changes, filesystem
fallbacks, panel helpers, or reboot mechanisms in this snapshot.

The previous published PocketBoot snapshot was
`5f7faceff28e35d9bd58c95ed6fe80e6d4cfabcd` on `wip/tbx304-touch-ci`.
That revision contains the old USB-role implementation and its tests.
It remains a historical reference, not code to import automatically.
The old kernel snapshot was
`ae9e8d65b8215f4af6b999c5f865a4b4f7b960cb`.

During consolidation, an old kernel-only split removed runtime additions
and conflicted with the newer contract test.
The conflict was resolved in favor of the touch/storage-aware contract.
Sam then requested separate snapshots and rejected restoring the USB-role
experiment. The snapshot therefore retains the base runtime, not that
experiment.

Raw review reports, build directories, device captures, and diagnostic
programs are not included in the commit.
Do not repeat broad merges of the old review worktrees.

## Build inputs and output

The target name is `qcom/msm8917-lenovo-tbx304x`.
The same board description covers Sam's APQ8017 TB-X304F and Ishant's
MSM8917 TB-X304L.
The DTB stem is `msm8917-lenovo-tbx304x`.

Kernel-source selection is: explicit argument, attached Delta kernel through
`CDPATH`, then configured source.
An attached dirty kernel can override the pin.
Record the selected source path and revision before comparing results.

From a normal shell without attached-kernel discovery, use:

```sh
cargo xtask build qcom/msm8917-lenovo-tbx304x
```

To select an approved kernel checkout explicitly, use:

```sh
cargo xtask build qcom/msm8917-lenovo-tbx304x /absolute/path/to/linux
```

These are build instructions, not claims that the final frozen image was
built or booted during handover.
The output is
`${CARGO_TARGET_DIR:-target}/kernel/qcom/msm8917-lenovo-tbx304x/boot.img`.
The effective kernel configuration is in the same directory as `.config`.
The generated DTB is under `arch/arm64/boot/dts/qcom/`.

The wrapper is Android boot-image v0 with 2048-byte pages.
Its kernel payload is `Image.gz` followed by the DTB.
The base is `0x80000000`, kernel offset `0x80000`, tags offset `0x3400000`,
and ramdisk offset `0x3600000`.
The built-in initramfs carries the Rust `/init`.
The wrapper has no separate ramdisk payload.

The normal target expects lk2nd's ARM64 framebuffer handoff through
`lk2nd.pass-simplefb`.
Stock aboot does not provide the same working framebuffer handoff.
Do not equate these boot paths.

## Kernel configuration facts that matter to PocketBoot

The target enables `MODULES`, but every selected platform driver is built in.
No loadable-driver package is part of this target.
The distinction is intentional: no `.ko` files does not imply
`CONFIG_MODULES=n`.

The working minimal builds did not enable `QCOM_A53PLL` or
`QCOM_CLK_APCS_MSM8916`.
The frozen recipe still does not request those symbols.
Successful minimal boots therefore did not exercise the disputed clock
driver. Changes to that kernel workaround belong in the kernel attempt,
with an independently recorded configuration and test plan.

Keep the following configuration details explicit:

1. `QCOM_SOC` enables a hidden dependency needed by the selected SoC providers.
2. `PM_DEVFREQ` selects the hidden `PM_OPP` support needed by RPM tables.
3. Goodix touch needs `I2C_QUP`, `TOUCHSCREEN_GOODIX`, and `FW_LOADER`.
4. Storage needs `MMC_SDHCI`, `MMC_SDHCI_PLTFM`, and `MMC_SDHCI_MSM`.
5. This platform uses ChipIdea MSM and `PHY_QCOM_USB_HS_28NM`, not DWC3/QUSB2.
6. The explicit raw `USB_CHIPIDEA_HOST=n` value handles a hidden symbol
   during strict configuration merging.

The command line retains `deferred_probe_timeout=5`.
It contains no `fw_devlink=off` workaround.
The kernel handover explains why timeout, driver availability, and
device-link cycles are distinct questions.

## Historical hardware results and image identity

These results refer to earlier images, not the new role-request-free runtime.
The successful F/L boot images combined the old PocketBoot runtime with
specific kernel and framebuffer variants.

| Image | SHA256 | What was established |
| --- | --- | --- |
| Original CI touch image | `67147dbdf629ee42f7d8fc78b6c0e42a126800d657206c34352d13862ccc9021` | lk2nd boot evidence on both variants. F touch confirmed |
| Direct-stock display control | `2652e47c43a4bb16e346cee57c91ae9fe906c724778d83f0a242d49ace9a09d7` | F display/touch worked, but persistent blue-screen failure also occurred |
| F storage candidate on desktop | `323f8cb8e3652081eaf06083d069c69d38405e2fea6d7ebb527154401df82472` | RAM boot, visible UI, HS400 eMMC, all 48 partitions, valid primary GPT read |
| Equivalent F experiment built on laptop | `0e62ce6e084334255df0077e49e9491fc79d405d6caf66c0ca2957e28ea5cea4` | Host build and DT checks. Do not substitute its hash for the desktop trial |
| L storage candidate | `d0f4f2bea63fe814b5420dca6cc87cd1dc3984af43031b825d060fe34cdac93a` | lk2nd RAM boot, HS400 eMMC, SDHC card enumeration, SD boot-file reads |
| Temporary Mobian experiment | `756d7f676367eb3433280ced9378008fc6c7efc47861e8e4c369a7f8f173a6af` | User-reported SD-to-Mobian boot with extra temporary bootflow changes |

F eMMC was `QE13MB`, 30,535,680 sectors, with 48 partitions.
L eMMC was `HAG4a2`, 30,777,344 sectors, with 48 partitions.
Both boot areas and RPMB registered.
The F primary-GPT read was 17,408 bytes. Both CRC checks passed.
Its hash matched
`d71622f41619be3ac060171252de68dee0a818c322fae22ebea6ce809f8b86f2`.
Linux eMMC write counters remained zero.

The L SD card was a high-speed 14.8 GiB `SU16G` with two partitions.
The F storage trial found the SD host but no card.
Physical insertion on F was not confirmed.
No eMMC write, eMMC OS-boot, card hotplug, or suspend/resume test was completed.

The old CI image came from
[run 37923309130](https://github.com/samcday/pocketboot/actions/runs/37923309130),
artifact `bootimg-qcom-msm8917-lenovo-tbx304x`.
[PR #69](https://github.com/samcday/pocketboot/pull/69) still points at the
older `wip/tbx304-touch-ci` work. It was not updated by this freeze.
Its description and artifacts are historical, not evidence for `wip/tbx304`.
No new pull request was opened.

## USB and recovery boundaries

The old implementation accepted `pocketboot.usb_role=device` and wrote
`device` to a uniquely matched USB role-switch attribute after gadget bind.
It required an exact controller match and failed on ambiguity.
That mechanism and its eight tests are excluded from this snapshot.
Do not restore it merely because older images booted with it.

USB enumeration without that request remains an open PocketBoot test.
If it fails, capture the UDC, role-switch state, probe results, and image
identity before choosing a runtime policy.
Do not hide the difference by changing the kernel during the same test.

PocketBoot exposes both ADB and fastboot at the same time.
Its ADB state is `recovery`, not `device`.
One test incorrectly used `adb wait-for-device` and timed out while ADB
already worked. The corrected wait is:

```sh
timeout 45 adb -s "$SERIAL" wait-for-recovery
adb -s "$SERIAL" shell cat /proc/partitions
```

Select `SERIAL` from the owner-approved target. Confirm the host and device
identity before any device operation.
An empty local device list is not proof that a tablet on another host is off.

Fastboot products distinguish the entry path:

- Stock bootloader: `MSM8917`.
- The tested L-unit lk2nd: `lk2nd-msm8952`.
- PocketBoot itself: `pocketboot`.

PocketBoot's own `fastboot boot` is not equivalent to stock fastboot.
Source inspection of [kernel preparation](src/kexec.rs#L124-L179) found a
multi-member gzip reader, while this target appends a DTB after `Image.gz`.
The [Android boot reader](src/fastboot/commands/boot.rs#L43-L90) does not
extract that appended DTB as a separate tree.
Treat self-booting this wrapper as an unresolved compatibility issue.
The storage tests RAM-booted through stock fastboot or lk2nd instead.

Earlier `reboot bootloader` attempts with a valid installed boot image
returned to PocketBoot, not stock fastboot.
The kernel-side IMEM restart-cookie work is separate and not included here.
Keep a confirmed physical-key recovery route.
Do not erase a boot partition to manufacture a recovery path.

## SD boot discovery is not storage-driver validation

PocketBoot initially reported no boot entries even though the SD card
enumerated and its boot files were readable.
The card had an extlinux configuration and a matching Lenovo DTB.
That failure was above the storage-driver boundary.

The later Mobian experiment discovered
`Mobian GNU/Linux 7.1.3-msm89x7+` and selected
`dtbs/7.1.3-msm89x7+/qcom/msm8917-lenovo-tbx304x.dtb`.
Ishant reported a successful OS boot.
No running-Mobian log was collected, and that test did not exercise BLS.

The temporary build integrated PR #38 at
`8bc0265cd63311f36fcc26080327509a55e122a7` and an extra filesystem change.
Its ext4 boot partition carried the EFI System Partition GUID.
The extra change tried vfat, ext4, and ext2 for that role.
The FAT attempt failed, then ext4 mounted read-only without journal replay.
The reported local commits were `fdf6e40` and `bd7a807` on `tmp/tbx304-pr38`.
Do not assume those unpublished local commits exist on another machine.

This snapshot does not add that temporary integration or fallback.
The current [ESP filesystem policy](src/bootflow.rs#L1031-L1032) still tries
only vfat for ESP, and ext4/ext2/vfat for XBOOTLDR or nested partitions.
The existing [ext filesystem mount policy](src/bootflow.rs#L1083-L1088)
uses `noload` to prevent journal replay during read-only discovery.
Do not weaken that safety property while changing discovery.

## Display ownership and excluded experiments

The normal target relies on lk2nd enabling the kernel framebuffer node.
Direct-stock tests used a separate DT-only overlay:
enable `/chosen/framebuffer@90001000`, reserve 3,072,000 bytes at
`0x90001000` with `no-map`, and link the framebuffer through `memory-region`.
The repacker preserved the compressed kernel and built-in initramfs.
That overlay is not part of the normal build or this source snapshot.

The blue-screen failure remains unresolved.
The separate investigation found identical menu pixels in RAM in blue and
healthy states. Its sampled DSI error flags did not distinguish those states.
Do not label this as a fixed UI, framebuffer-address, or charger-mode bug.
The kernel handover contains the technical evidence and remaining experiment.

Sam moved the display investigation to MimoCode in another harness.
Obtain explicit device ownership before resets, power cycles, or tests.
The reported portable diagnostic archive has SHA256
`7c8353057b2e766e42001ed80d3af16fd69858d53f503e36889879ac4d9a9d98`.
The bundle and its display helper programs are not in this snapshot.

A dump-only ramoops reservation was prepared but never booted.
It is not active in the installed control image and is not included here.
Do not access its proposed RAM range as if the current kernel reserved it.
Do not add reboot, display, or persistent-log experiments to the next
PocketBoot runtime patch without a separate decision.

## Validation at freeze

The following checks passed after removing the USB-role runtime experiment
and resolving the contract-test conflict:

```sh
cargo fmt --all -- --check
cargo test --workspace --locked
git diff --check
git diff --exit-code 1f5b3f66f2f5cc5e7ab51a12029c61876ffb1c4b -- src
```

The workspace suite passed 256 tests: 178 PocketBoot tests, one pocketpreboot
test, 74 xtask unit tests, and three kernel-source integration tests.
The old count of 264 included the eight removed USB-role tests.
The current target retains its device contract test.

No final frozen boot image, CI run, or hardware boot was validated here.
Earlier builds and hardware results used the runtime described in the
historical-image section. Host tests do not close the new USB-enumeration gap.

## Next PocketBoot-only attempt

1. Start from this branch and inspect its three-file functional diff.
2. Keep the kernel pin fixed while testing PocketBoot behavior.
3. Confirm the intended USB-role policy before implementing runtime changes.
4. Use a known boot path and a physically verified recovery route.
5. Record image hash, kernel source, effective configuration, and bootloader.
6. Separate USB enumeration from block discovery and from OS handoff.
7. Test the real SD layout before changing filesystem-selection policy.
8. Keep each runtime change small, independently tested, and reviewable.

Do not infer a kernel fix from a userspace workaround, or vice versa.
Do not merge or send the kernel series from the PocketBoot workstream.
Neither repository is ready for landing based on this handover alone.
