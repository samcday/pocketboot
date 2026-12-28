# pocketboot

[LinuxBoot][] for pocket computers.

pocketboot builds a small Linux kernel plus Rust `/init` that fits in an
Android boot image, brings up enough hardware to find a real OS, then kexecs
into it.

It boots the default entry on its own. Hold or press volume-down, or the home
button if there is one, while it starts to get the boot menu.

## Screenshots

<p>
  <img src="docs/screenshots/boot-menu.png" alt="Boot menu on a Samsung Galaxy S4" width="240">
  <img src="docs/screenshots/charging.png" alt="Charging screen" width="240">
</p>

To take one of your own device:

```sh
fastboot oem screenshot && fastboot get_staged screenshot.png
```

The boot menu shows the device's serial number.

## Supported devices

| Device | Build name |
| --- | --- |
| DragonBoard 410c (kernel only, no boot image) | `qcom/apq8016-sbc` |
| Google Pixel 3a | [`qcom/sdm670-google-sargo`](https://github.com/samcday/pocketboot/releases/latest/download/qcom-sdm670-google-sargo.img) |
| Google Pixel 3 XL | [`qcom/sdm845-google-crosshatch`](https://github.com/samcday/pocketboot/releases/latest/download/qcom-sdm845-google-crosshatch.img) |
| OnePlus 6 | [`qcom/sdm845-oneplus-enchilada`](https://github.com/samcday/pocketboot/releases/latest/download/qcom-sdm845-oneplus-enchilada.img) |
| OnePlus 6T | [`qcom/sdm845-oneplus-fajita`](https://github.com/samcday/pocketboot/releases/latest/download/qcom-sdm845-oneplus-fajita.img) |
| Samsung Galaxy A5U (EUR) | [`qcom/msm8916-samsung-a5u-eur`](https://github.com/samcday/pocketboot/releases/latest/download/qcom-msm8916-samsung-a5u-eur.img) |
| Samsung Galaxy Express GT-I8730 | [`qcom/msm8930-samsung-expressltexx`](https://github.com/samcday/pocketboot/releases/latest/download/qcom-msm8930-samsung-expressltexx.img) |
| Samsung Galaxy J7 (2016) | [`exynos/exynos7870-j7xelte`](https://github.com/samcday/pocketboot/releases/latest/download/exynos-exynos7870-j7xelte.img) |
| Samsung Galaxy S4 GT-I9505 | [`qcom/apq8064-samsung-jflte`](https://github.com/samcday/pocketboot/releases/latest/download/qcom-apq8064-samsung-jflte.img) |
| Samsung Galaxy Tab A 9.7 (2015) | [`qcom/msm8916-samsung-gt510`](https://github.com/samcday/pocketboot/releases/latest/download/qcom-msm8916-samsung-gt510.img) |
| Sony Xperia M2 | [`qcom/msm8926-sony-xperia-yukon-eagle`](https://github.com/samcday/pocketboot/releases/latest/download/qcom-msm8926-sony-xperia-yukon-eagle.img) |
| Xiaomi Mi A2 Lite (needs your own kernel tree) | `qcom/msm8953-xiaomi-daisy` |

## Install

Click your device's build name above to download its image. You need an unlocked
bootloader, and flashing **replaces the current boot image**, so keep a copy of
it.

**Fastboot** (any brand except Samsung):

```sh
fastboot flash boot <image>.img
fastboot reboot
```

**Heimdall** (Samsung): power off, hold volume-down + home + power, press
volume-up to confirm, then:

```sh
heimdall flash --BOOT <image>.img
```

## Settings

Pocketboot keeps its settings in `pocketboot.conf` on the boot partition of the
installed system (`/boot/pocketboot.conf` on postmarketOS). Reinstalling the
system erases them.

To boot when a charger turns the device on, instead of showing the charging
screen:

```sh
fastboot oem boot-on-charger on   # or off
fastboot oem boot-on-charger      # shows the current value
```

It waits until the battery has 5%. Hold volume-down while plugging in the charger
to stay on the charging screen.

## Quickstart

Prebuilt boot images are attached to each
[release](https://github.com/samcday/pocketboot/releases).

To build yourself:

```sh
rustup target add aarch64-unknown-linux-musl

# Build a boot.img for a supported device
cargo xtask build
```

(You will need a bunch of undocumented cross-compile toolchain deps, sorry about that)

### Kernel sources

Builds prefer an explicit `KERNEL_TREE` argument, then an attached Delta kernel
worktree, then the device's configured remote and pinned revision. Explicit and
attached kernels are used as-is, without applying the configured patch series.

Configured kernels share a Git cache under `$XDG_CACHE_HOME/pocketboot/kernels/`
(normally `$HOME/.cache/pocketboot/kernels/` on Linux), keyed by remote URL. A
missing revision is fetched shallowly once; cached revisions need no upstream
connection, including from new checkouts or after `cargo clean`. Cache access is
locked across processes, and fetched revisions are retained across pin changes.

Mutable sources still live under `target/kernel/src/` (or `CARGO_TARGET_DIR`).
Each checkout gets a self-contained shallow repository from the local cache,
without sharing source edits, patches, or indexes. This avoids repeated upstream
downloads, not the disk space for each checkout's source snapshot. The sources
also work after the cache is removed or the checkout is moved. Existing source
trees are preserved; a pin change refuses to overwrite uncommitted work. The
legacy top-level `kernel` repository, when present, is still used to supply
worktrees instead of the host cache.

### Download cache

BusyBox archives are shared across checkouts under
`$XDG_CACHE_HOME/pocketboot/downloads/` (normally `$HOME/.cache/pocketboot/downloads/`).
`cached-path` manages downloads and locking; SHA-256 verification runs before use.
Each build looks up the latest release on busybox.net and, if that fails, uses
the last fetched list or a pinned release. Cached archives are not downloaded
again. A checksum mismatch triggers one refetch before failing. Unpacked sources
and build outputs stay under `target/` (or `CARGO_TARGET_DIR`), so `cargo clean`
preserves the download cache.

### Compiler caches

Compiler caches reuse compilation results between builds and worktrees on the
same machine. Each worktree must keep its own build outputs. Do not point different
Delta threads at one shared `CARGO_TARGET_DIR`.

If `sccache` is on `PATH`, enable it in the shell that runs your builds:

```sh
export SCCACHE_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/sccache"
export RUSTC_WRAPPER=sccache
```

`RUSTC_WRAPPER` covers Cargo's Rust compilations, including nested builds for
`/init` and preboot. `SCCACHE_DIR` also opts the kernel and BusyBox C builds into
sccache. Use your normal `cargo xtask build <vendor/device>` command afterward.
These exports affect the current shell, not other terminals or Delta agents.

PocketBoot does not configure remote cache storage. Existing settings in your
cache tools still apply. Use `sccache --show-stats` to see the active cache location.

If you prefer ccache for C compilation, set `CCACHE_DIR` instead:

```sh
export CCACHE_DIR="$(ccache --get-config cache_dir)"
```

When both cache directories are set, C builds use ccache. Rust still uses
`RUSTC_WRAPPER`, so ccache for C and sccache for Rust can run together.
If neither cache directory is set, PocketBoot does not add C compiler wrappers.
Unset a cache-directory variable to opt out. An empty value still counts as set.
Existing compiler wrappers on `PATH` still work.

The C wrappers preserve compiler selection. `BUSYBOX_CC` remains one executable
name or path, not a command such as `sccache gcc`. Explicit compiler paths bypass
the generated `PATH` wrappers. Compiler scripts are not themselves cached as
compiler binaries. A script can still call a wrapped real compiler from `PATH`.

Prefer the default `target/` directory, or the same relative `CARGO_TARGET_DIR`
in each worktree. sccache hashes `CARGO_*` environment values, so different
absolute target-directory values can prevent Rust cache hits.

Cache hits are not guaranteed for every build step. Rust dependencies can be
reused across worktrees, but some crate types and incremental compilations are
not cacheable. Build scripts, linking, archive creation, and boot-image assembly
still run as needed. Moving the kernel or BusyBox source directory can also
prevent compiler-cache hits.

Do not enable blanket `CCACHE_BASEDIR` or `SCCACHE_BASEDIRS` rewriting for this
workflow. Rewritten paths can change compiled file names or restore dependency
files that point into another worktree. Keep compiler checks and normal cache
correctness settings enabled.

To measure reuse, compare fresh worktrees with the same device, configuration,
toolchain, and build metadata. Record each build's time and cache statistics.
An unchanged incremental build measures build-system reuse, not compiler-cache
reuse. Do not clear a shared cache or reset its statistics for the comparison.

Dev docs will be forthcoming. For now, ask your favourite clanker for an explanation.

[LinuxBoot]: https://www.linuxboot.org/
