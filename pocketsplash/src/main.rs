//! Draws the splash at the bottom of the framebuffer the bootloader left on
//! screen, then starts the zImage appended to this image.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(target_os = "none")]
use core::ops::Range;

#[cfg(target_os = "none")]
mod mdp4;

#[cfg(target_os = "none")]
mod splash {
    include!(concat!(env!("OUT_DIR"), "/splash.rs"));
}

#[cfg(target_os = "none")]
core::arch::global_asm!(include_str!("start.S"));

#[cfg(target_os = "none")]
const ZIMAGE_END_OFFSET: usize = 0x2c;
/// More than a device tree or the bootloader's ATAGS ever take.
#[cfg(target_os = "none")]
const BOOT_DATA_MAX: usize = 2 << 20;

/// `image` is where this image is loaded and `boot_data` is the bootloader's r2.
#[cfg(target_os = "none")]
#[unsafe(no_mangle)]
extern "C" fn pocketsplash_main(image: usize, boot_data: usize) {
    let Some(framebuffer) = mdp4::active_framebuffer() else {
        return;
    };
    if framebuffer.width < splash::WIDTH || framebuffer.height < splash::HEIGHT {
        return;
    }
    if overlaps_kernel(&framebuffer.addresses(), image, boot_data) {
        return;
    }

    let left = (framebuffer.width - splash::WIDTH) / 2;
    let top = framebuffer.height - splash::HEIGHT;
    framebuffer.clear_below(top);
    let (mut x, mut y) = (0, 0);
    for &(count, color) in &splash::RUNS {
        let end = x + usize::from(count);
        if color != [0; 3] {
            for column in x..end {
                framebuffer.set_pixel(left + column, top + y, color);
            }
        }
        x = end;
        if x == splash::WIDTH {
            x = 0;
            y += 1;
        }
    }
}

/// Whether drawing could damage the zImage, the device tree after it or the
/// boot data. The boot image's ramdisk is only a placeholder.
#[cfg(target_os = "none")]
fn overlaps_kernel(framebuffer: &Range<usize>, image: usize, boot_data: usize) -> bool {
    let image_size = unsafe { ((image + ZIMAGE_END_OFFSET) as *const u32).read_volatile() };
    let device_tree = image + image_size as usize;
    [
        image..device_tree + BOOT_DATA_MAX,
        boot_data..boot_data.saturating_add(BOOT_DATA_MAX),
    ]
    .iter()
    .any(|used| framebuffer.start < used.end && used.start < framebuffer.end)
}

#[cfg(target_os = "none")]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

#[cfg(not(target_os = "none"))]
fn main() {}
