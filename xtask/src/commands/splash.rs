use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use crate::Result;

use super::{ensure_file, preboot::objcopy_binary, target_dir};

pub(super) const TARGET: &str = "armv7a-none-eabi";
const PACKAGE: &str = "pocketsplash";

// Offsets in the zImage header, which pocketsplash/src/start.S copies.
const MAGIC_OFFSET: usize = 0x24;
const MAGIC: u32 = 0x016f_2818;
const END_OFFSET: usize = 0x2c;
const EXTENSION_MAGIC_OFFSET: usize = 0x34;
const EXTENSION_MAGIC: u32 = 0x4545_4545;
const EXTENSION_TABLE_OFFSET: usize = 0x38;
const KERNEL_SIZE_TAG: u32 = 0x5a53_4c4b;
/// Size pointer, BSS size, text offset and malloc size.
const KERNEL_SIZE_WORDS: usize = 4;

// Offsets in the pocketsplash header.
const SPLASH_KERNEL_SIZE_OFFSET: usize = 0x44;
const SPLASH_IMAGE_SIZE_OFFSET: usize = 0x58;

/// Builds pocketsplash and writes it to `output`, followed by the zImage.
pub(super) fn prepend(workspace_root: &Path, zimage: &Path, output: &Path) -> Result<PathBuf> {
    let splash = build(workspace_root)?;
    let splash = fs::read(&splash).map_err(|err| format!("read {}: {err}", splash.display()))?;
    let kernel = fs::read(zimage).map_err(|err| format!("read {}: {err}", zimage.display()))?;
    let image = combine(splash, &kernel)?;
    fs::write(output, image).map_err(|err| format!("write {}: {err}", output.display()))?;
    Ok(output.to_path_buf())
}

fn build(workspace_root: &Path) -> Result<PathBuf> {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .current_dir(workspace_root)
        .args(["build", "--release", "--target", TARGET, "-p", PACKAGE])
        .status()
        .map_err(|err| format!("spawn cargo build: {err}"))?;
    if !status.success() {
        return Err(format!("cargo build -p {PACKAGE} failed with {status}"));
    }

    let elf = target_dir(workspace_root)
        .join(TARGET)
        .join("release")
        .join(PACKAGE);
    ensure_file(&elf, "pocketsplash ELF")?;
    let binary = elf.with_extension("bin");
    objcopy_binary(&elf, &binary)?;
    Ok(binary)
}

fn combine(mut image: Vec<u8>, zimage: &[u8]) -> Result<Vec<u8>> {
    if read_u32(&image, MAGIC_OFFSET)? != MAGIC {
        return Err("pocketsplash has no zImage header".to_string());
    }
    if read_u32(zimage, MAGIC_OFFSET)? != MAGIC {
        return Err("the splash needs a zImage kernel".to_string());
    }
    let splash_size = read_u32(&image, SPLASH_IMAGE_SIZE_OFFSET)?;
    if image.len() > splash_size as usize {
        return Err("pocketsplash is larger than its header says".to_string());
    }

    let end = shift(read_u32(zimage, END_OFFSET)?, splash_size)?;
    write_u32(&mut image, END_OFFSET, end);

    let mut kernel_size = kernel_size_tag(zimage)?;
    kernel_size[0] = shift(kernel_size[0], splash_size)?;
    for (index, value) in kernel_size.into_iter().enumerate() {
        write_u32(&mut image, SPLASH_KERNEL_SIZE_OFFSET + index * 4, value);
    }

    image.resize(splash_size as usize, 0);
    image.extend_from_slice(zimage);
    Ok(image)
}

fn kernel_size_tag(zimage: &[u8]) -> Result<[u32; KERNEL_SIZE_WORDS]> {
    if read_u32(zimage, EXTENSION_MAGIC_OFFSET)? != EXTENSION_MAGIC {
        return Err("zImage has no extension table".to_string());
    }
    let mut tag = read_u32(zimage, EXTENSION_TABLE_OFFSET)? as usize;
    loop {
        let words = read_u32(zimage, tag)? as usize;
        if words == 0 {
            return Err("zImage has no kernel size tag".to_string());
        }
        if read_u32(zimage, tag + 4)? == KERNEL_SIZE_TAG {
            if words < 2 + KERNEL_SIZE_WORDS {
                return Err("zImage kernel size tag is too short".to_string());
            }
            let mut values = [0; KERNEL_SIZE_WORDS];
            for (index, value) in values.iter_mut().enumerate() {
                *value = read_u32(zimage, tag + 8 + index * 4)?;
            }
            return Ok(values);
        }
        tag += words * 4;
    }
}

fn shift(offset: u32, by: u32) -> Result<u32> {
    offset
        .checked_add(by)
        .ok_or_else(|| "zImage offset overflows u32".to_string())
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32> {
    data.get(offset..offset + 4)
        .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
        .ok_or_else(|| format!("image is too short to read offset 0x{offset:x}"))
}

fn write_u32(data: &mut [u8], offset: usize, value: u32) {
    data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(size: usize, words: &[(usize, u32)]) -> Vec<u8> {
        let mut image = vec![0; size];
        write_u32(&mut image, MAGIC_OFFSET, MAGIC);
        for &(offset, value) in words {
            write_u32(&mut image, offset, value);
        }
        image
    }

    #[test]
    fn combined_image_describes_the_inner_zimage() {
        let splash = image(0x100, &[(SPLASH_IMAGE_SIZE_OFFSET, 0x2000)]);
        let zimage = image(
            0x400,
            &[
                (END_OFFSET, 0x400),
                (EXTENSION_MAGIC_OFFSET, EXTENSION_MAGIC),
                (EXTENSION_TABLE_OFFSET, 0x80),
                (0x80, 6),
                (0x84, KERNEL_SIZE_TAG),
                (0x88, 0x300),
                (0x8c, 0x1234),
                (0x90, 0x8000),
                (0x94, 0x10000),
            ],
        );

        let combined = combine(splash, &zimage).unwrap();

        assert_eq!(&combined[0x2000..], zimage);
        assert_eq!(read_u32(&combined, END_OFFSET).unwrap(), 0x2400);
        let tag = [0x44, 0x48, 0x4c, 0x50].map(|offset| read_u32(&combined, offset).unwrap());
        assert_eq!(tag, [0x2300, 0x1234, 0x8000, 0x10000]);
    }

    #[test]
    fn rejects_kernels_without_a_zimage_header() {
        let splash = image(0x100, &[(SPLASH_IMAGE_SIZE_OFFSET, 0x2000)]);
        assert!(combine(splash, &[0; 0x400]).is_err());
    }
}
