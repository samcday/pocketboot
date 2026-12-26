# pocketsplash

Shows the pocketboot logo while the kernel decompresses, on 32-bit Qualcomm
phones with an MDP4 display (APQ8064).

The bootloader leaves the display on, still showing its own logo from a
framebuffer in RAM. This small program runs before the zImage, reads the
framebuffer's address from the display controller and draws at the bottom of the
screen, below the bootloader's logo. It does not set up or wait for the display.
If the display is off, or the framebuffer overlaps the kernel, it just starts
the kernel.

The splash stays until the kernel's own display driver starts.

It is on for every APQ8064 device, through `splash = true` under `[kernel]` in the
SoC config. A device can turn it off with `splash = false` in its own `[kernel]`
table. Building it needs `rustup target add armv7a-none-eabi`; `cargo xtask build`
then puts it in front of the zImage.

`splash.png` must be 8-bit RGB without alpha, and no larger than the screen. It
is centred on the bottom edge and never scaled, so keep it narrow enough for
480-pixel screens. Its margins are part of the image.
