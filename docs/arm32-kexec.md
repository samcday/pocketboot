# ARM32 kexec

pocketboot can kexec from one 32-bit ARM kernel into another. This is tested in
QEMU and on the Samsung Galaxy S4 (jflte), which boots postmarketOS this way.

## Requirements

### pocketboot's own kernel

It must be built with `CONFIG_SMP=n`. Qualcomm's ARM32 code can't power CPU
cores off, so the other cores must not be started before the kexec. The kernel
you boot into can use all of them.

APQ8064 is already set up this way. MSM8926 and MSM8930 still build with SMP, so
they aren't ready.

### The kernel you boot into

- Little-endian ARMv7 Linux that boots with a device tree.
- A `zImage` recent enough to record its own size. It can be gzip-compressed or
  an EFI-stub zImage. `Image`, `Image.gz` and older zImages are rejected.
- `TEXT_OFFSET` of `0x8000` and a 64 KiB decompressor heap.
- Either `AUTO_ZRELADDR`, or a fixed `ZRELADDR` at the start of RAM plus
  `0x8000`. If RAM doesn't start on a 128 MiB boundary, `AUTO_ZRELADDR` needs
  Linux 5.12 or newer (or a backport), which reads the address from the device
  tree. The loader can't check this.
- The device tree and `/proc/iomem` must agree on where RAM starts, and that
  address must be a multiple of 2 MiB. Crash kernel memory overrides and nested
  or disabled memory nodes aren't supported.
- A decompressor with at most 64 KiB of BSS and a 4 KiB stack. The zImage
  doesn't record these, so check a new kernel with:

  ```sh
  python3 tools/arm32-kexec/check-decompressor.py \
      /path/to/kernel-build/arch/arm/boot/compressed/vmlinux
  ```

  The gzip kernels checked so far pass. Other compression settings may not.

The kernel, the room it needs to decompress, the initrd and the device tree must
all fit in the first 128 MiB of RAM. Linux doesn't require this. It's a cautious
limit, because `/proc/iomem` doesn't say how much memory the next kernel can
reach early on.

## What the loader does

1. Checks the zImage header and sizes.
2. Picks a device tree: the one you pass, or else the one appended to the
   zImage, or else the running one. Several appended trees are an error unless
   you pass one. The appended tree is cut off the image so it can't override the
   chosen one.
3. Reserves room for the kernel to decompress: its BSS, and the decompressor
   with its heap and stack after it moves itself. This area is zeroed so that
   stale RAM can't look like a device tree.
4. Copies the running kernel's memory map into the device tree, plus the
   firmware serial number if the tree has none.
   - Firmware's reserved regions are kept, except those the tree already marks
     `no-map`: listing them twice breaks `no-map` on older kernels.
   - Reserved entries already in the tree are kept as they are.
   - A tree whose root `#address-cells` or `#size-cells` differ from the running
     one's is rejected.
5. Sets the command line and the initrd addresses (always 64-bit, as Linux's own
   kexec writes them). Old initrd addresses are removed if there's no initrd.
6. Puts each segment on a page boundary, outside reserved memory. The device
   tree can be at most 2 MiB, is aligned to 1 MiB and goes last, because the
   kernel uses the last segment that looks like a device tree.

`/proc/iomem` doesn't list every reservation, so the loader never reuses memory
it isn't sure about, such as an old initrd's. If space runs out, it refuses to
load instead of overwriting something.

Linux then shuts down the caches and MMU and jumps straight into the zImage with
the device tree address in `r2`. pocketboot adds no trampoline of its own, and
nothing checks the segments' integrity on the way.

## Testing

```sh
cargo test --locked --manifest-path tools/arm32-kexec/Cargo.toml
bash tools/arm32-kexec/run.sh /path/to/linux LLVM=-19
```

The second command boots one kernel into another in QEMU three times: with the
running device tree, with one passed explicitly and with an appended one. See
[its README](../tools/arm32-kexec/README.md) for what you need to run it.

QEMU doesn't test caches, secondary CPUs, Qualcomm display and USB shutdown, or
the real boot chain. On a new phone, start with a serial console, a way to
recover and a kernel you know works. Don't replace a working bootloader just
because QEMU passed.
