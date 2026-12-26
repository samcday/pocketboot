use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

use abootimg_oxide::{HeaderV0, HeaderV0Versioned, OsVersionPatch};
use flate2::{Compression, write::GzEncoder};
use sha1::{Digest, Sha1};

use crate::Result;

use super::{
    FeatureSet, KernelDevice,
    config::{self, BootImgConfig, DtbhConfig, PrebootConfig, QcdtConfig},
    ensure_file,
    kernel::{kernel_arch, kernel_dtb_path, kernel_dtb_stem},
    target_dir, workspace_root,
};
use super::{preboot, splash};

#[cfg(test)]
use super::config::DEFAULT_BOOTIMG_KERNEL_IMAGE;

const ANDROID_BOOT_MAGIC: &[u8; 8] = b"ANDROID!";
const SEANDROID_ENFORCE: &[u8] = b"SEANDROIDENFORCE";
const DTBH_MAGIC: &[u8; 4] = b"DTBH";
const DTBH_VERSION: u32 = 2;
const DTBH_RECORD_SPACE: u32 = 0x20;
const ARM64_IMAGE_MIN_SIZE: usize = 64;
const ARM64_IMAGE_TEXT_OFFSET: usize = 8;
const ARM64_IMAGE_BASE_ALIGNMENT: u64 = 0x20_0000;
const ARM64_IMAGE_SIZE_OFFSET: usize = 16;
const ARM64_IMAGE_MAGIC_OFFSET: usize = 56;
const ARM64_IMAGE_MAGIC: &[u8; 4] = b"ARM\x64";

#[derive(clap::Args, Debug)]
pub(crate) struct BootImgArgs {
    #[arg(value_name = "VENDOR/DEVICE")]
    pub(super) device: KernelDevice,
    #[arg(short, long, value_name = "PATH")]
    pub(super) output: Option<PathBuf>,
}

pub(crate) fn run(args: BootImgArgs) -> Result<()> {
    bootimg(args)
}

fn bootimg(args: BootImgArgs) -> Result<()> {
    let workspace_root = workspace_root()?;
    let target_dir = target_dir(&workspace_root);

    let device_config = config::load_device_config(&workspace_root, &args.device)?;
    let arch = kernel_arch(&device_config.kernel)?;
    let dtb_stem = kernel_dtb_stem(&device_config.kernel, &args.device)?;
    let out_dir = target_dir
        .join("kernel")
        .join(&args.device.vendor)
        .join(&args.device.stem);
    let dtb = kernel_dtb_path(
        &workspace_root,
        &out_dir,
        &arch,
        &args.device,
        &device_config.kernel,
        &dtb_stem,
    );
    let output = args.output.unwrap_or_else(|| out_dir.join("boot.img"));
    let config = device_config.bootimg.as_ref().ok_or_else(|| {
        format!(
            "missing [bootimg] table in {}",
            device_config.device_path.display()
        )
    })?;
    let payload_image = bootimg_kernel_image(config, &device_config.device_path, &out_dir, &arch)?;
    ensure_file(&payload_image, "kernel image")?;
    ensure_file(&dtb, "device tree blob")?;
    let with_splash = device_config.kernel.splash == Some(true);
    let image = if let Some(preboot) = &config.preboot {
        stage_preboot_kernel(
            &workspace_root,
            &args.device,
            preboot,
            &payload_image,
            &out_dir.join("pocketpreboot-kernel.img"),
        )?
    } else if with_splash {
        if arch != "arm" || config.kernel_image != "zImage" {
            return Err(format!(
                "{}: splash requires an ARM32 zImage",
                device_config.device_path.display()
            ));
        }
        splash::prepend(
            &workspace_root,
            &payload_image,
            &out_dir.join("pocketsplash-zImage"),
        )?
    } else {
        payload_image.clone()
    };
    let image = finalize_kernel_image(config, &image, &out_dir)?;
    write_bootimg(config, &device_config.device_path, &image, &dtb, &output)?;

    println!("wrote {}", output.display());
    println!("image {}", image.display());
    if config.preboot.is_some() || with_splash {
        println!("payload {}", payload_image.display());
    }
    println!("dtb {}", dtb.display());
    println!("config {}", device_config.device_path.display());
    Ok(())
}

/// Apply the requested outer format after preboot placement and runtime padding.
/// Without preboot, the selected kernel artifact already has its final format.
fn finalize_kernel_image(config: &BootImgConfig, image: &Path, out_dir: &Path) -> Result<PathBuf> {
    if config.preboot.is_some() && config.kernel_image == "Image.gz" {
        gzip_kernel(image, &out_dir.join("pocketpreboot-kernel.img.gz"))
    } else {
        Ok(image.to_path_buf())
    }
}

fn gzip_kernel(image: &Path, output: &Path) -> Result<PathBuf> {
    let mut source = File::open(image).map_err(|err| format!("open {}: {err}", image.display()))?;
    let destination =
        File::create(output).map_err(|err| format!("create {}: {err}", output.display()))?;
    let mut encoder = GzEncoder::new(destination, Compression::best());
    std::io::copy(&mut source, &mut encoder)
        .map_err(|err| format!("compress {}: {err}", image.display()))?;
    encoder
        .finish()
        .map_err(|err| format!("finish {}: {err}", output.display()))?;
    Ok(output.to_path_buf())
}

fn bootimg_kernel_image(
    config: &BootImgConfig,
    config_path: &Path,
    out_dir: &Path,
    arch: &str,
) -> Result<PathBuf> {
    let mut components = Path::new(&config.kernel_image).components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(_)), None) => {
            let payload = if config.preboot.is_some() {
                match config.kernel_image.as_str() {
                    "Image" | "Image.gz" => "Image",
                    _ => {
                        return Err(format!(
                            "{}: preboot requires kernel_image = Image or Image.gz",
                            config_path.display()
                        ));
                    }
                }
            } else {
                &config.kernel_image
            };
            Ok(out_dir.join(format!("arch/{arch}/boot")).join(payload))
        }
        _ => Err(format!(
            "{}: kernel_image must be a file name under arch/{arch}/boot",
            config_path.display()
        )),
    }
}

fn stage_preboot_kernel(
    workspace_root: &Path,
    device: &KernelDevice,
    config: &PrebootConfig,
    kernel: &Path,
    output: &Path,
) -> Result<PathBuf> {
    let preboot = preboot::build_device_preboot(
        workspace_root,
        device,
        preboot::DEFAULT_TARGET,
        None,
        FeatureSet::default(),
    )?;
    let mut staged = fs::read(&preboot.binary)
        .map_err(|err| format!("read {}: {err}", preboot.binary.display()))?;
    let preboot_image_size = arm64_image_size(&staged, "pocketpreboot image")?;
    set_preboot_text_offset(&mut staged, config.load_addr)?;

    let kernel = fs::read(kernel).map_err(|err| format!("read {}: {err}", kernel.display()))?;
    let payload_offset =
        preboot_payload_offset(config.load_addr, preboot_image_size, config.payload_align)?;
    append_preboot_payload(&mut staged, &kernel, payload_offset)?;

    fs::write(output, &staged).map_err(|err| format!("write {}: {err}", output.display()))?;
    println!("preboot {}", preboot.binary.display());
    println!("preboot-features {}", preboot.features);
    println!("preboot-payload-offset 0x{payload_offset:x}");
    Ok(output.to_path_buf())
}

fn set_preboot_text_offset(image: &mut [u8], load_addr: u64) -> Result<()> {
    arm64_image_size(image, "pocketpreboot image")?;
    if load_addr & 0xfff != 0 {
        return Err("preboot load address must be page-aligned".into());
    }
    // lk2nd and legacy kexec honor the ARM64 header's offset from a 2 MiB
    // base. It must describe the same placement used to pad the inner kernel,
    // even when a stock loader instead follows the Android header address.
    let offset = load_addr & (ARM64_IMAGE_BASE_ALIGNMENT - 1);
    image[ARM64_IMAGE_TEXT_OFFSET..ARM64_IMAGE_TEXT_OFFSET + 8]
        .copy_from_slice(&offset.to_le_bytes());
    Ok(())
}

fn append_preboot_payload(
    staged: &mut Vec<u8>,
    kernel: &[u8],
    payload_offset: usize,
) -> Result<()> {
    let kernel_image_size = arm64_image_size(kernel, "preboot payload kernel")?;
    let kernel_image_size = usize::try_from(kernel_image_size)
        .map_err(|_| "preboot payload image_size does not fit usize".to_string())?;
    let combined_size = payload_offset
        .checked_add(kernel_image_size.max(kernel.len()))
        .ok_or_else(|| "preboot payload runtime footprint overflows usize".to_string())?;
    if payload_offset < staged.len() {
        return Err(format!(
            "preboot payload offset 0x{payload_offset:x} is inside pocketpreboot file size 0x{:x}",
            staged.len()
        ));
    }
    // Keep the outer image_size unchanged: pocketpreboot uses it to find the
    // aligned payload. Make the file cover the inner Image's complete runtime
    // extent instead, so a loader reserving max(image_size, file length) cannot
    // place the next DTB/trampoline in the inner kernel's otherwise absent BSS.
    staged.resize(payload_offset, 0);
    staged.extend_from_slice(kernel);
    staged.resize(combined_size, 0);
    Ok(())
}

fn preboot_payload_offset(load_addr: u64, image_size: u64, payload_align: u64) -> Result<usize> {
    let end = load_addr
        .checked_add(image_size)
        .ok_or_else(|| "preboot image end address overflows u64".to_string())?;
    let payload_addr = align_up_u64(end, payload_align)?;
    let offset = payload_addr
        .checked_sub(load_addr)
        .ok_or_else(|| "preboot payload offset underflows u64".to_string())?;
    usize::try_from(offset).map_err(|_| format!("preboot payload offset is too large: {offset}"))
}

fn align_up_u64(value: u64, alignment: u64) -> Result<u64> {
    if alignment == 0 || !alignment.is_power_of_two() {
        return Err(format!(
            "preboot payload_align must be a non-zero power of two: 0x{alignment:x}"
        ));
    }

    let mask = alignment - 1;
    value
        .checked_add(mask)
        .map(|value| value & !mask)
        .ok_or_else(|| "aligned address overflows u64".to_string())
}

fn arm64_image_size(image: &[u8], description: &str) -> Result<u64> {
    if image.len() < ARM64_IMAGE_MIN_SIZE {
        return Err(format!(
            "{description} is smaller than an arm64 Image header: {} < {ARM64_IMAGE_MIN_SIZE}",
            image.len()
        ));
    }
    if &image[ARM64_IMAGE_MAGIC_OFFSET..ARM64_IMAGE_MAGIC_OFFSET + ARM64_IMAGE_MAGIC.len()]
        != ARM64_IMAGE_MAGIC
    {
        return Err(format!("{description} is not a raw arm64 Image"));
    }

    let image_size = u64::from_le_bytes(
        image[ARM64_IMAGE_SIZE_OFFSET..ARM64_IMAGE_SIZE_OFFSET + 8]
            .try_into()
            .unwrap(),
    );
    if image_size == 0 {
        return Err(format!(
            "{description} arm64 Image header has zero image_size"
        ));
    }
    Ok(image_size)
}

fn write_bootimg(
    config: &BootImgConfig,
    config_path: &Path,
    image: &Path,
    dtb: &Path,
    output: &Path,
) -> Result<()> {
    if config.page_size == 0 || !config.page_size.is_power_of_two() {
        return Err("boot image page_size must be a non-zero power of two".to_string());
    }
    if config.qcdt.is_some() && config.dtbh.is_some() {
        return Err(format!(
            "{}: qcdt and dtbh are mutually exclusive",
            config_path.display()
        ));
    }
    if config.append_dtb && (config.qcdt.is_some() || config.dtbh.is_some()) {
        return Err(format!(
            "{}: append_dtb cannot be combined with qcdt or dtbh",
            config_path.display()
        ));
    }

    match config.header_version {
        0 => write_bootimg_v0(config, config_path, image, dtb, output)?,
        2 => write_bootimg_v2(config, config_path, image, dtb, output)?,
        version => {
            return Err(format!(
                "boot image header version {version} is not supported yet; expected 0 or 2"
            ));
        }
    }
    check_bootimg_size(config, config_path, output)
}

fn check_bootimg_size(config: &BootImgConfig, config_path: &Path, output: &Path) -> Result<()> {
    let Some(max_size) = config.max_size else {
        return Ok(());
    };
    let size = fs::metadata(output)
        .map_err(|err| format!("stat {}: {err}", output.display()))?
        .len();
    if size > max_size {
        return Err(format!(
            "{}: boot image is {size} bytes, over max_size {max_size} set in {}",
            output.display(),
            config_path.display()
        ));
    }
    Ok(())
}

fn write_bootimg_v2(
    config: &BootImgConfig,
    config_path: &Path,
    image: &Path,
    dtb: &Path,
    output: &Path,
) -> Result<()> {
    if config.qcdt.is_some() {
        return Err(format!(
            "{}: qcdt requires boot image header_version = 0",
            config_path.display()
        ));
    }
    if config.dtbh.is_some() {
        return Err(format!(
            "{}: dtbh requires boot image header_version = 0",
            config_path.display()
        ));
    }
    if config.ramdisk_size != 0 {
        return Err(format!(
            "{}: ramdisk_size is only supported for header_version = 0",
            config_path.display()
        ));
    }
    if config.append_seandroid_enforce {
        return Err(format!(
            "{}: append_seandroid_enforce is only supported for header_version = 0",
            config_path.display()
        ));
    }
    if config.append_dtb {
        return Err(format!(
            "{}: append_dtb is only supported for header_version = 0",
            config_path.display()
        ));
    }

    let kernel_size = file_size_u32(image, "kernel image")?;
    let dtb_size = file_size_u32(dtb, "device tree blob")?;
    let hash_digest = bootimg_hash_digest(image, dtb)?;
    let kernel_addr = boot_addr_u32(config.base, config.kernel_offset, "kernel_addr")?;
    let ramdisk_addr = boot_addr_u32(config.base, config.ramdisk_offset, "ramdisk_addr")?;
    let second_bootloader_addr =
        boot_addr_u32(config.base, config.second_offset, "second_bootloader_addr")?;
    let tags_addr = boot_addr_u32(config.base, config.tags_offset, "tags_addr")?;
    let dtb_addr = config
        .base
        .checked_add(config.dtb_offset)
        .ok_or_else(|| "dtb_addr overflows u64".to_string())?;

    let header = HeaderV0 {
        kernel_size,
        kernel_addr,
        ramdisk_size: 0,
        ramdisk_addr,
        second_bootloader_size: 0,
        second_bootloader_addr,
        tags_addr,
        page_size: config.page_size,
        osversionpatch: OsVersionPatch(0),
        board_name: fixed_bytes(&config.board, "board", config_path)?,
        hash_digest,
        cmdline: Box::new(fixed_bytes(&config.cmdline, "cmdline", config_path)?),
        versioned: HeaderV0Versioned::V2 {
            recovery_dtbo_size: 0,
            recovery_dtbo_addr: 0,
            dtb_size,
            dtb_addr,
        },
    };

    if let Some(parent) = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|err| format!("create {}: {err}", parent.display()))?;
    }

    let mut output_file =
        File::create(output).map_err(|err| format!("create {}: {err}", output.display()))?;
    let mut kernel_file =
        File::open(image).map_err(|err| format!("open {}: {err}", image.display()))?;
    let mut dtb_file = File::open(dtb).map_err(|err| format!("open {}: {err}", dtb.display()))?;
    header
        .full_write(
            &mut output_file,
            Some(&mut kernel_file),
            None::<&mut File>,
            None::<&mut File>,
            None::<&mut File>,
            Some(&mut dtb_file),
        )
        .map_err(|err| format!("write {}: {err}", output.display()))?;
    output_file
        .set_len(header.boot_image_size() as u64)
        .map_err(|err| format!("truncate {}: {err}", output.display()))?;
    output_file
        .flush()
        .map_err(|err| format!("flush {}: {err}", output.display()))?;
    Ok(())
}

fn write_bootimg_v0(
    config: &BootImgConfig,
    config_path: &Path,
    image: &Path,
    dtb: &Path,
    output: &Path,
) -> Result<()> {
    let mut kernel = fs::read(image).map_err(|err| format!("read {}: {err}", image.display()))?;
    let dtb = fs::read(dtb).map_err(|err| format!("read {}: {err}", dtb.display()))?;
    let ramdisk = vec![0; config.ramdisk_size as usize];
    if config.append_dtb {
        kernel.extend_from_slice(&dtb);
    }
    let vendor_dt = match (&config.qcdt, &config.dtbh) {
        (Some(qcdt), None) => build_qcdt(qcdt, config.page_size, &dtb, config_path)?,
        (None, Some(dtbh)) => build_dtbh(dtbh, config.page_size, &dtb, config_path)?,
        (None, None) => Vec::new(),
        (Some(_), Some(_)) => {
            return Err(format!(
                "{}: qcdt and dtbh are mutually exclusive",
                config_path.display()
            ));
        }
    };

    let kernel_size = u32_len(kernel.len(), "kernel image", image)?;
    let ramdisk_size = u32_len(ramdisk.len(), "ramdisk", config_path)?;
    let vendor_dt_size = u32_len(vendor_dt.len(), "vendor DT", config_path)?;
    let kernel_addr = boot_addr_u32(config.base, config.kernel_offset, "kernel_addr")?;
    let ramdisk_addr = boot_addr_u32(config.base, config.ramdisk_offset, "ramdisk_addr")?;
    let second_bootloader_addr =
        boot_addr_u32(config.base, config.second_offset, "second_bootloader_addr")?;
    let tags_addr = boot_addr_u32(config.base, config.tags_offset, "tags_addr")?;
    let page_size = usize::try_from(config.page_size)
        .map_err(|_| format!("{}: page_size does not fit usize", config_path.display()))?;

    let mut header = Vec::new();
    header.extend_from_slice(ANDROID_BOOT_MAGIC);
    write_u32_le(&mut header, kernel_size);
    write_u32_le(&mut header, kernel_addr);
    write_u32_le(&mut header, ramdisk_size);
    write_u32_le(&mut header, ramdisk_addr);
    write_u32_le(&mut header, 0);
    write_u32_le(&mut header, second_bootloader_addr);
    write_u32_le(&mut header, tags_addr);
    write_u32_le(&mut header, config.page_size);
    write_u32_le(&mut header, vendor_dt_size);
    write_u32_le(&mut header, 0);
    header.extend_from_slice(&fixed_bytes::<16>(&config.board, "board", config_path)?);

    let cmdline = fixed_bytes::<{ 512 + 1024 }>(&config.cmdline, "cmdline", config_path)?;
    header.extend_from_slice(&cmdline[..512]);
    header.extend_from_slice(&bootimg_hash_digest_v0(&kernel, &ramdisk, &vendor_dt));
    header.extend_from_slice(&cmdline[512..]);
    pad_vec_to(&mut header, page_size)?;

    let mut bootimg = header;
    append_padded(&mut bootimg, &kernel, page_size)?;
    append_padded(&mut bootimg, &ramdisk, page_size)?;
    append_padded(&mut bootimg, &vendor_dt, page_size)?;
    if config.append_seandroid_enforce {
        bootimg.extend_from_slice(SEANDROID_ENFORCE);
    }

    if let Some(parent) = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|err| format!("create {}: {err}", parent.display()))?;
    }
    fs::write(output, bootimg).map_err(|err| format!("write {}: {err}", output.display()))
}

fn build_qcdt(
    config: &QcdtConfig,
    page_size: u32,
    dtb: &[u8],
    config_path: &Path,
) -> Result<Vec<u8>> {
    if config.entries.is_empty() {
        return Err(format!("{}: qcdt.entries is empty", config_path.display()));
    }

    let page_size = usize::try_from(page_size)
        .map_err(|_| format!("{}: page_size does not fit usize", config_path.display()))?;
    let record_size = 24usize;
    let header_size = 12usize
        .checked_add(
            record_size
                .checked_mul(config.entries.len())
                .ok_or_else(|| "QCDT record table size overflows usize".to_string())?,
        )
        .ok_or_else(|| "QCDT header size overflows usize".to_string())?;
    let dtb_offset = align_up_usize(header_size, page_size)?;
    let dtb_size = align_up_usize(dtb.len(), page_size)?;
    let dtb_offset_u32 = u32_len(dtb_offset, "QCDT DTB offset", config_path)?;
    let dtb_size_u32 = u32_len(dtb_size, "QCDT DTB size", config_path)?;

    let mut qcdt = Vec::with_capacity(
        dtb_offset
            .checked_add(dtb_size)
            .ok_or_else(|| "QCDT size overflows usize".to_string())?,
    );
    qcdt.extend_from_slice(b"QCDT");
    write_u32_le(&mut qcdt, 2);
    write_u32_le(
        &mut qcdt,
        u32_len(config.entries.len(), "QCDT entry count", config_path)?,
    );

    for entry in &config.entries {
        write_u32_le(&mut qcdt, entry.msm_id[0]);
        write_u32_le(&mut qcdt, entry.board_id[0]);
        write_u32_le(&mut qcdt, entry.board_id[1]);
        write_u32_le(&mut qcdt, entry.msm_id[1]);
        write_u32_le(&mut qcdt, dtb_offset_u32);
        write_u32_le(&mut qcdt, dtb_size_u32);
    }

    pad_vec_to(&mut qcdt, page_size)?;
    qcdt.extend_from_slice(dtb);
    pad_vec_to(&mut qcdt, page_size)?;
    Ok(qcdt)
}

fn build_dtbh(
    config: &DtbhConfig,
    page_size: u32,
    dtb: &[u8],
    config_path: &Path,
) -> Result<Vec<u8>> {
    if config.entries.is_empty() {
        return Err(format!("{}: dtbh.entries is empty", config_path.display()));
    }

    let page_size = usize::try_from(page_size)
        .map_err(|_| format!("{}: page_size does not fit usize", config_path.display()))?;
    let record_size = 32usize;
    let header_size = 12usize
        .checked_add(
            record_size
                .checked_mul(config.entries.len())
                .ok_or_else(|| "DTBH record table size overflows usize".to_string())?,
        )
        .and_then(|size| size.checked_add(4))
        .ok_or_else(|| "DTBH header size overflows usize".to_string())?;
    let table_size = align_up_usize(header_size, page_size)?;
    let dtb_size = align_up_usize(dtb.len(), page_size)?;
    let dtb_size_u32 = u32_len(dtb_size, "DTBH DTB size", config_path)?;
    let payload_size = dtb_size
        .checked_mul(config.entries.len())
        .ok_or_else(|| "DTBH payload size overflows usize".to_string())?;

    let mut dtbh = Vec::with_capacity(
        table_size
            .checked_add(payload_size)
            .ok_or_else(|| "DTBH size overflows usize".to_string())?,
    );
    dtbh.extend_from_slice(DTBH_MAGIC);
    write_u32_le(&mut dtbh, DTBH_VERSION);
    write_u32_le(
        &mut dtbh,
        u32_len(config.entries.len(), "DTBH entry count", config_path)?,
    );

    let mut dtb_offset = table_size;
    for entry in &config.entries {
        write_u32_le(&mut dtbh, entry.chip);
        write_u32_le(&mut dtbh, config.platform);
        write_u32_le(&mut dtbh, config.subtype);
        write_u32_le(&mut dtbh, entry.hw_rev);
        write_u32_le(&mut dtbh, entry.hw_rev_end);
        write_u32_le(
            &mut dtbh,
            u32_len(dtb_offset, "DTBH DTB offset", config_path)?,
        );
        write_u32_le(&mut dtbh, dtb_size_u32);
        write_u32_le(&mut dtbh, DTBH_RECORD_SPACE);
        dtb_offset = dtb_offset
            .checked_add(dtb_size)
            .ok_or_else(|| "DTBH DTB offset overflows usize".to_string())?;
    }
    write_u32_le(&mut dtbh, 0);
    pad_vec_to(&mut dtbh, page_size)?;

    for _ in &config.entries {
        dtbh.extend_from_slice(dtb);
        pad_vec_to(&mut dtbh, page_size)?;
    }

    Ok(dtbh)
}

fn file_size_u32(path: &Path, description: &str) -> Result<u32> {
    let size = fs::metadata(path)
        .map_err(|err| format!("stat {}: {err}", path.display()))?
        .len();
    u32::try_from(size).map_err(|_| format!("{description} is too large: {}", path.display()))
}

fn bootimg_hash_digest(image: &Path, dtb: &Path) -> Result<[u8; 32]> {
    let mut kernel_file =
        File::open(image).map_err(|err| format!("open {}: {err}", image.display()))?;
    let mut dtb_file = File::open(dtb).map_err(|err| format!("open {}: {err}", dtb.display()))?;

    HeaderV0::compute_hash_digest::<File, Sha1>(
        Some(&mut kernel_file),
        None::<&mut File>,
        None::<&mut File>,
        None::<&mut File>,
        Some(&mut dtb_file),
    )
    .map_err(|err| format!("compute boot image hash digest: {err}"))
}

fn bootimg_hash_digest_v0(kernel: &[u8], ramdisk: &[u8], vendor_dt: &[u8]) -> [u8; 32] {
    let mut hasher = Sha1::new();
    update_bootimg_hash(&mut hasher, kernel);
    update_bootimg_hash(&mut hasher, ramdisk);
    update_bootimg_hash(&mut hasher, &[]);
    if !vendor_dt.is_empty() {
        update_bootimg_hash(&mut hasher, vendor_dt);
    }

    let digest = hasher.finalize();
    let mut output = [0; 32];
    output[..digest.len()].copy_from_slice(&digest);
    output
}

fn update_bootimg_hash(hasher: &mut Sha1, payload: &[u8]) {
    hasher.update(payload);
    hasher.update((payload.len() as u32).to_le_bytes());
}

fn append_padded(output: &mut Vec<u8>, payload: &[u8], alignment: usize) -> Result<()> {
    if payload.is_empty() {
        return Ok(());
    }

    output.extend_from_slice(payload);
    pad_vec_to(output, alignment)
}

fn pad_vec_to(output: &mut Vec<u8>, alignment: usize) -> Result<()> {
    let padded_len = align_up_usize(output.len(), alignment)?;
    output.resize(padded_len, 0);
    Ok(())
}

fn align_up_usize(value: usize, alignment: usize) -> Result<usize> {
    let pad = (alignment - (value % alignment)) % alignment;
    value
        .checked_add(pad)
        .ok_or_else(|| "aligned size overflows usize".to_string())
}

fn u32_len(value: usize, description: &str, context: &Path) -> Result<u32> {
    u32::try_from(value).map_err(|_| {
        format!(
            "{description} is too large near {}: {value} bytes",
            context.display()
        )
    })
}

fn write_u32_le(output: &mut Vec<u8>, value: u32) {
    output.extend_from_slice(&value.to_le_bytes());
}

fn boot_addr_u32(base: u64, offset: u64, name: &str) -> Result<u32> {
    let value = base
        .checked_add(offset)
        .ok_or_else(|| format!("{name} overflows u64"))?;
    u32::try_from(value).map_err(|_| format!("{name} does not fit in u32: 0x{value:x}"))
}

fn fixed_bytes<const N: usize>(value: &str, field: &str, context: &Path) -> Result<[u8; N]> {
    let bytes = value.as_bytes();
    if bytes.len() > N {
        return Err(format!(
            "{field} is too long for Android boot header near {}: {} > {N} bytes",
            context.display(),
            bytes.len()
        ));
    }

    let mut output = [0; N];
    output[..bytes.len()].copy_from_slice(bytes);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::super::config::{DtbhEntry, QcdtEntry};
    use super::*;

    #[test]
    fn qcdt_records_point_to_page_aligned_dtb() {
        let qcdt = build_qcdt(
            &QcdtConfig {
                entries: vec![QcdtEntry {
                    msm_id: [206, 0],
                    board_id: [0xce08ff01, 1],
                }],
            },
            16,
            b"dtb",
            Path::new("test.toml"),
        )
        .unwrap();

        assert_eq!(&qcdt[..4], b"QCDT");
        assert_eq!(u32_at(&qcdt, 4), 2);
        assert_eq!(u32_at(&qcdt, 8), 1);
        assert_eq!(u32_at(&qcdt, 12), 206);
        assert_eq!(u32_at(&qcdt, 16), 0xce08ff01);
        assert_eq!(u32_at(&qcdt, 20), 1);
        assert_eq!(u32_at(&qcdt, 24), 0);
        assert_eq!(u32_at(&qcdt, 28), 48);
        assert_eq!(u32_at(&qcdt, 32), 16);
        assert_eq!(&qcdt[48..51], b"dtb");
        assert_eq!(qcdt.len(), 64);
    }

    #[test]
    fn dtbh_records_point_to_page_aligned_dtb() {
        let dtbh = build_dtbh(
            &DtbhConfig {
                platform: 0x50a6,
                subtype: 0x217584da,
                entries: vec![DtbhEntry {
                    chip: 7870,
                    hw_rev: 0,
                    hw_rev_end: 255,
                }],
            },
            16,
            b"dtb",
            Path::new("test.toml"),
        )
        .unwrap();

        assert_eq!(&dtbh[..4], b"DTBH");
        assert_eq!(u32_at(&dtbh, 4), 2);
        assert_eq!(u32_at(&dtbh, 8), 1);
        assert_eq!(u32_at(&dtbh, 12), 7870);
        assert_eq!(u32_at(&dtbh, 16), 0x50a6);
        assert_eq!(u32_at(&dtbh, 20), 0x217584da);
        assert_eq!(u32_at(&dtbh, 24), 0);
        assert_eq!(u32_at(&dtbh, 28), 255);
        assert_eq!(u32_at(&dtbh, 32), 48);
        assert_eq!(u32_at(&dtbh, 36), 16);
        assert_eq!(u32_at(&dtbh, 40), 0x20);
        assert_eq!(u32_at(&dtbh, 44), 0);
        assert_eq!(&dtbh[48..51], b"dtb");
        assert_eq!(dtbh.len(), 64);
    }

    #[test]
    fn preboot_payload_offset_aligns_from_load_address() {
        assert_eq!(
            preboot_payload_offset(0x4008_0000, 0x4100, 0x20_0000).unwrap(),
            0x18_0000
        );
    }

    #[test]
    fn preboot_header_keeps_payload_at_expected_address_for_arm64_loaders() {
        // lk2nd normalizes to a 2 MiB base before adding the Image text_offset.
        // The A5 previously advertised zero, moving its payload 32 KiB early.
        for load_addr in [0x8000_8000u64, 0x8008_0000, 0x8000_0000, 0x4008_0000] {
            let mut shim = arm64_image(0x8f000);
            set_preboot_text_offset(&mut shim, load_addr).unwrap();
            let offset = u64::from_le_bytes(shim[8..16].try_into().unwrap());
            let actual_load = (load_addr & !0x1f_ffff) + offset;
            let payload_offset = preboot_payload_offset(load_addr, 0x8f000, 0x20_0000).unwrap();
            assert_eq!(actual_load, load_addr);
            assert_eq!(
                actual_load + payload_offset as u64,
                align_up_u64(actual_load + 0x8f000, 0x20_0000).unwrap()
            );
            assert_eq!(arm64_image_size(&shim, "shim").unwrap(), 0x8f000);
        }
    }

    #[test]
    fn preboot_text_offset_rejects_unaligned_placement() {
        let mut shim = arm64_image(0x4100);
        let before = shim.clone();
        assert!(set_preboot_text_offset(&mut shim, 0x8000_8001).is_err());
        assert_eq!(shim, before);
    }

    #[test]
    fn preboot_payload_padding_keeps_entry_header_and_protects_inner_bss() {
        let load_addr = 0x4008_0000;
        let mut staged = arm64_image(0x4100);
        let shim_header = staged.clone();
        let kernel = arm64_image(0x10000);
        let payload_offset = preboot_payload_offset(load_addr, 0x4100, 0x20_0000).unwrap();

        append_preboot_payload(&mut staged, &kernel, payload_offset).unwrap();

        // The preboot entry still discovers the original aligned payload.
        assert_eq!(&staged[..shim_header.len()], shim_header);
        assert_eq!(
            preboot_payload_offset(
                load_addr,
                arm64_image_size(&staged, "shim").unwrap(),
                0x20_0000
            )
            .unwrap(),
            payload_offset
        );
        assert_eq!(
            &staged[payload_offset..payload_offset + kernel.len()],
            kernel
        );
        // The file length seen by kexec includes BSS absent from the kernel file.
        assert_eq!(staged.len(), payload_offset + 0x10000);
        assert!(
            staged[payload_offset + kernel.len()..]
                .iter()
                .all(|byte| *byte == 0)
        );
        assert_eq!(
            load_addr + staged.len() as u64,
            load_addr + payload_offset as u64 + 0x10000
        );
    }

    #[test]
    fn preboot_payload_padding_preserves_file_bytes_beyond_image_size() {
        let mut staged = arm64_image(0x1000);
        let mut kernel = arm64_image(64);
        kernel.extend_from_slice(&[0xa5; 128]);
        append_preboot_payload(&mut staged, &kernel, 0x1000).unwrap();
        assert_eq!(staged.len(), 0x1000 + kernel.len());
        assert_eq!(&staged[0x1000..], kernel);
    }

    #[test]
    fn preboot_payload_padding_rejects_overflow_before_changing_image() {
        let mut staged = arm64_image(0x1000);
        let before = staged.clone();
        let err = append_preboot_payload(&mut staged, &arm64_image(0x1000), usize::MAX - 0x100)
            .unwrap_err();
        assert!(err.contains("runtime footprint overflows"));
        assert_eq!(staged, before);
    }

    #[test]
    fn arm64_image_size_reads_header() {
        let image = arm64_image(0xa60000);

        assert_eq!(arm64_image_size(&image, "test image").unwrap(), 0xa60000);
    }

    #[test]
    fn gzip_preserves_preboot_placement_and_runtime_padding() {
        use std::io::Read;
        let dir = unique_test_dir("preboot-gzip");
        fs::create_dir_all(&dir).unwrap();
        let mut wrapped = arm64_image(0x1000);
        let kernel = arm64_image(0x3000);
        append_preboot_payload(&mut wrapped, &kernel, 0x2000).unwrap();
        let source = dir.join("Image");
        let config = BootImgConfig {
            kernel_image: "Image.gz".into(),
            preboot: Some(PrebootConfig {
                load_addr: 0x80080000,
                payload_align: 0x200000,
            }),
            ..Default::default()
        };
        fs::write(&source, &wrapped).unwrap();
        let output = finalize_kernel_image(&config, &source, &dir).unwrap();
        let first = fs::read(&output).unwrap();
        let mut restored = Vec::new();
        flate2::read::GzDecoder::new(first.as_slice())
            .read_to_end(&mut restored)
            .unwrap();
        assert_eq!(restored, wrapped);
        assert_eq!(restored.len(), 0x5000);
        assert_eq!(&restored[0x2000..0x2000 + kernel.len()], kernel.as_slice());
        assert_eq!(fs::read(&source).unwrap(), wrapped);
        finalize_kernel_image(&config, &source, &dir).unwrap();
        assert_eq!(fs::read(&output).unwrap(), first);

        let dtb = dir.join("test.dtb");
        fs::write(&dtb, b"dtb").unwrap();
        let boot = dir.join("boot.img");
        write_bootimg_v0(&config, Path::new("test.toml"), &output, &dtb, &boot).unwrap();
        let android = fs::read(&boot).unwrap();
        assert_eq!(u32_at(&android, 8) as usize, first.len());
        let start = config.page_size as usize;
        assert_eq!(&android[start..start + first.len()], first.as_slice());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn preboot_always_selects_uncompressed_payload() {
        let out = Path::new("kernel-output");
        let mut config = device_bootimg_config("qcom/msm8916-samsung-a5u-eur");
        for format in ["Image", "Image.gz"] {
            config.kernel_image = format.into();
            assert_eq!(
                bootimg_kernel_image(&config, Path::new("test.toml"), out, "arm64").unwrap(),
                out.join("arch/arm64/boot/Image")
            );
        }
        for unsupported in ["Image.lz4", "zImage", "../Image", "/Image"] {
            config.kernel_image = unsupported.into();
            assert!(bootimg_kernel_image(&config, Path::new("test.toml"), out, "arm64").is_err());
        }
    }

    #[test]
    fn uncompressed_preboot_envelope_is_preserved() {
        let dir = unique_test_dir("preboot-raw");
        fs::create_dir_all(&dir).unwrap();
        let source = dir.join("pocketpreboot-kernel.img");
        let mut wrapped = arm64_image(0x1000);
        append_preboot_payload(&mut wrapped, &arm64_image(0x3000), 0x2000).unwrap();
        fs::write(&source, &wrapped).unwrap();
        let config = device_bootimg_config("exynos/exynos7870-j7xelte");
        assert_eq!(
            finalize_kernel_image(&config, &source, &dir).unwrap(),
            source
        );
        assert_eq!(fs::read(&source).unwrap(), wrapped);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn non_preboot_kernel_formats_are_passed_through() {
        let dir = unique_test_dir("kernel-format-passthrough");
        fs::create_dir_all(dir.join("arch/arm64/boot")).unwrap();
        for format in ["Image", "Image.gz", "zImage"] {
            let config = BootImgConfig {
                kernel_image: format.into(),
                ..Default::default()
            };
            let expected = dir.join("arch/arm64/boot").join(format);
            let selected =
                bootimg_kernel_image(&config, Path::new("test.toml"), &dir, "arm64").unwrap();
            assert_eq!(selected, expected);
            fs::write(&selected, b"already formatted kernel").unwrap();
            let finalized = finalize_kernel_image(&config, &selected, &dir).unwrap();
            assert_eq!(finalized, selected);
            assert_eq!(fs::read(finalized).unwrap(), b"already formatted kernel");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn samsung_a5u_eur_config_is_legacy_qcdt() {
        let config = device_bootimg_config("qcom/msm8916-samsung-a5u-eur");

        let qcdt = config.qcdt.unwrap();
        assert_eq!(config.header_version, 0);
        assert_eq!(config.page_size, 2048);
        assert_eq!(config.base, 0x80000000);
        // Stock MSM8916 ABL forces this address for an ARM64 payload.
        let stock_arm64_load = 0x80080000;
        assert_eq!(config.base + config.kernel_offset, stock_arm64_load);
        let preboot = config.preboot.as_ref().unwrap();
        assert_eq!(preboot.load_addr, stock_arm64_load);
        assert_eq!(
            preboot_payload_offset(preboot.load_addr, 0x8f000, preboot.payload_align).unwrap(),
            0x180000
        );
        assert_eq!(config.kernel_image, "Image.gz");
        assert_eq!(config.ramdisk_size, 1);
        assert!(config.append_seandroid_enforce);
        assert_eq!(qcdt.entries.len(), 1);
        assert_eq!(qcdt.entries[0].msm_id, [206, 0]);
        assert_eq!(qcdt.entries[0].board_id, [0xce08ff01, 1]);
    }

    #[test]
    fn samsung_j7xelte_config_is_legacy_dtbh() {
        let config = device_bootimg_config("exynos/exynos7870-j7xelte");

        assert_eq!(config.header_version, 0);
        assert_eq!(config.page_size, 2048);
        assert_eq!(config.base, 0x10000000);
        assert_eq!(config.kernel_image, "Image");
        let preboot = config.preboot.unwrap();
        assert_eq!(preboot.load_addr, 0x40080000);
        assert_eq!(preboot.payload_align, 0x200000);
        assert!(config.qcdt.is_none());
        let dtbh = config.dtbh.unwrap();
        assert_eq!(dtbh.platform, 0x50a6);
        assert_eq!(dtbh.subtype, 0x217584da);
        assert_eq!(dtbh.entries.len(), 1);
        assert_eq!(dtbh.entries[0].chip, 7870);
        assert_eq!(dtbh.entries[0].hw_rev, 0);
        assert_eq!(dtbh.entries[0].hw_rev_end, 255);
    }

    #[test]
    fn daisy_config_is_legacy_appended_dtb() {
        let config = device_bootimg_config("qcom/msm8953-xiaomi-daisy");

        assert_eq!(config.header_version, 0);
        assert_eq!(config.page_size, 2048);
        assert_eq!(config.base, 0x80000000);
        assert_eq!(config.kernel_image, DEFAULT_BOOTIMG_KERNEL_IMAGE);
        assert!(config.append_dtb);
        assert!(config.qcdt.is_none());
        assert!(config.dtbh.is_none());
    }

    #[test]
    fn appended_dtb_is_written_in_kernel_payload() {
        let temp_dir = unique_test_dir("appended-dtb");
        let kernel_path = temp_dir.join("Image.gz");
        let dtb_path = temp_dir.join("board.dtb");
        let output_path = temp_dir.join("boot.img");
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(&kernel_path, b"kernel").unwrap();
        fs::write(&dtb_path, b"dtb").unwrap();

        let config = BootImgConfig {
            header_version: 0,
            page_size: 2048,
            append_dtb: true,
            ..Default::default()
        };
        write_bootimg_v0(
            &config,
            Path::new("test.toml"),
            &kernel_path,
            &dtb_path,
            &output_path,
        )
        .unwrap();

        let bootimg = fs::read(&output_path).unwrap();
        assert_eq!(u32_at(&bootimg, 8), 9);
        assert_eq!(u32_at(&bootimg, 40), 0);
        assert_eq!(&bootimg[2048..2057], b"kerneldtb");

        fs::remove_dir_all(temp_dir).unwrap();
    }

    #[test]
    fn max_size_rejects_oversized_boot_images() {
        let temp_dir = unique_test_dir("max-size");
        let kernel_path = temp_dir.join("zImage");
        let dtb_path = temp_dir.join("board.dtb");
        let output_path = temp_dir.join("boot.img");
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(&kernel_path, b"kernel").unwrap();
        fs::write(&dtb_path, b"dtb").unwrap();

        let mut config = BootImgConfig {
            header_version: 0,
            page_size: 2048,
            append_dtb: true,
            max_size: Some(3 * 2048),
            ..Default::default()
        };
        write_bootimg(
            &config,
            Path::new("test.toml"),
            &kernel_path,
            &dtb_path,
            &output_path,
        )
        .unwrap();

        config.max_size = Some(2048);
        let err = write_bootimg(
            &config,
            Path::new("test.toml"),
            &kernel_path,
            &dtb_path,
            &output_path,
        )
        .unwrap_err();
        assert!(err.contains("over max_size 2048"), "{err}");

        fs::remove_dir_all(temp_dir).unwrap();
    }

    fn u32_at(data: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
    }

    fn unique_test_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("pocketboot-{name}-{}-{nanos}", std::process::id()))
    }

    fn arm64_image(image_size: u64) -> Vec<u8> {
        let mut image = vec![0; ARM64_IMAGE_MIN_SIZE];
        image[ARM64_IMAGE_SIZE_OFFSET..ARM64_IMAGE_SIZE_OFFSET + 8]
            .copy_from_slice(&image_size.to_le_bytes());
        image[ARM64_IMAGE_MAGIC_OFFSET..ARM64_IMAGE_MAGIC_OFFSET + ARM64_IMAGE_MAGIC.len()]
            .copy_from_slice(ARM64_IMAGE_MAGIC);
        image
    }

    fn device_bootimg_config(device_id: &str) -> BootImgConfig {
        let workspace_root = super::super::workspace_root().unwrap();
        let device = super::super::KernelDevice::parse(device_id).unwrap();
        super::super::config::load_device_config(&workspace_root, &device)
            .unwrap()
            .bootimg
            .unwrap()
    }
}
