//! Reads the framebuffer set up by the bootloader from the MDP4 display
//! controller, like lk2nd's cont-splash code.

use core::ops::Range;

const MMCC_AHB_EN: usize = 0x0400_0008;
const MDP_AHB_CLK_EN: u32 = 1 << 10;
const MMCC_MDP_CC: usize = 0x0400_00c0;
const MDP_CLK_EN: u32 = 1 << 0;

const MDP: usize = 0x0510_0000;
const MDP_DISPLAY_STATUS: usize = MDP + 0x18;
const MDP_LAYERMIXER_IN_CFG: usize = MDP + 0x10100;

const RGB1_OUT_SIZE: usize = MDP + 0x40008;
const RGB1_ADDR: usize = MDP + 0x40010;
const RGB1_STRIDE: usize = MDP + 0x40040;
const RGB1_FORMAT: usize = MDP + 0x40050;

const DMA_P_CONFIG: usize = MDP + 0x90000;
const DMA_P_SIZE: usize = MDP + 0x90004;
const DMA_P_ADDR: usize = MDP + 0x90008;
const DMA_P_STRIDE: usize = MDP + 0x9000c;

const RAM_START: usize = 0x8020_0000;

pub struct Framebuffer {
    base: usize,
    stride: usize,
    bytes_per_pixel: usize,
    pub width: usize,
    pub height: usize,
}

pub fn active_framebuffer() -> Option<Framebuffer> {
    // Reading MDP registers without their clocks hangs the phone. They are
    // off when another kernel started us with kexec.
    if read(MMCC_AHB_EN) & MDP_AHB_CLK_EN == 0 || read(MMCC_MDP_CC) & MDP_CLK_EN == 0 {
        return None;
    }
    if read(MDP_DISPLAY_STATUS) == 0 {
        return None;
    }

    let rgb1_active = read(MDP_LAYERMIXER_IN_CFG) != 0 && read(RGB1_ADDR) != 0;
    let (base, size, stride, bytes_per_pixel) = if rgb1_active {
        (
            read(RGB1_ADDR),
            read(RGB1_OUT_SIZE),
            read(RGB1_STRIDE),
            ((read(RGB1_FORMAT) >> 9) & 3) as usize + 1,
        )
    } else {
        let bytes_per_pixel = match (read(DMA_P_CONFIG) >> 25) & 3 {
            0 => 3,
            1 => 2,
            2 => 4,
            _ => return None,
        };
        (
            read(DMA_P_ADDR),
            read(DMA_P_SIZE),
            read(DMA_P_STRIDE),
            bytes_per_pixel,
        )
    };

    let framebuffer = Framebuffer {
        base: base as usize,
        stride: (stride & 0xffff) as usize,
        bytes_per_pixel,
        width: (size & 0xffff) as usize,
        height: (size >> 16) as usize,
    };
    // A kernel's display driver leaves IOMMU addresses here, not RAM.
    let valid = framebuffer.base >= RAM_START
        && framebuffer.base.is_multiple_of(4)
        && framebuffer.stride.is_multiple_of(4)
        && framebuffer.stride >= framebuffer.width * bytes_per_pixel
        && (2..=4).contains(&bytes_per_pixel)
        && framebuffer
            .base
            .checked_add(framebuffer.stride * framebuffer.height)
            .is_some();
    valid.then_some(framebuffer)
}

impl Framebuffer {
    pub fn addresses(&self) -> Range<usize> {
        self.base..self.base + self.stride * self.height
    }

    /// Makes the screen black from row `top` down. Every store goes straight
    /// to RAM with the caches off, so write eight words at a time.
    pub fn clear_below(&self, top: usize) {
        let start = self.base + top * self.stride;
        let end = self.addresses().end;
        let blocks_end = start + ((end - start) & !31);
        if blocks_end != start {
            unsafe {
                core::arch::asm!(
                    "2:",
                    "stmia {address}!, {{r0-r5, r8, r12}}",
                    "cmp {address}, {end}",
                    "blo 2b",
                    address = inout(reg) start => _,
                    end = in(reg) blocks_end,
                    in("r0") 0,
                    in("r1") 0,
                    in("r2") 0,
                    in("r3") 0,
                    in("r4") 0,
                    in("r5") 0,
                    in("r8") 0,
                    in("r12") 0,
                    options(nostack),
                );
            }
        }
        for address in (blocks_end..end).step_by(4) {
            unsafe { (address as *mut u32).write_volatile(0) };
        }
    }

    pub fn set_pixel(&self, x: usize, y: usize, [red, green, blue]: [u8; 3]) {
        let address = self.base + y * self.stride + x * self.bytes_per_pixel;
        unsafe {
            if self.bytes_per_pixel == 2 {
                let color =
                    u16::from(red >> 3) << 11 | u16::from(green >> 2) << 5 | u16::from(blue >> 3);
                (address as *mut u16).write_volatile(color);
            } else {
                let pixel = address as *mut u8;
                pixel.write_volatile(blue);
                pixel.add(1).write_volatile(green);
                pixel.add(2).write_volatile(red);
            }
        }
    }
}

fn read(register: usize) -> u32 {
    unsafe { (register as *const u32).read_volatile() }
}
