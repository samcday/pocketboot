use std::{
    cmp::Ordering,
    collections::HashMap,
    ffi::CString,
    fs::{self, File, OpenOptions},
    future::Future,
    io::{self, Seek, SeekFrom, Write},
    mem,
    os::{fd::AsRawFd, unix::fs::FileExt},
    path::{Component, Path, PathBuf},
};

use crate::{
    kexec::{self, KexecImage},
    runtime,
};

const SYS_BLOCK: &str = "/sys/block";
const DEV: &str = "/dev";
const DEV_LOOP_CONTROL: &str = "/dev/loop-control";
const BOOT_MOUNT_ROOT: &str = "/run/pocketboot/boot";
const FDT_COMPATIBLE_PATH: &str = "/sys/firmware/devicetree/base/compatible";
const FDT_MAINLINE_COMPATIBLE_PATH: &str =
    "/sys/firmware/devicetree/base/chosen/pocketboot,mainline-compatible";
const EXTLINUX_CONFIG_PATHS: [&str; 2] = ["extlinux/extlinux.conf", "boot/extlinux/extlinux.conf"];
const GPT_SIGNATURE: &[u8; 8] = b"EFI PART";
const GPT_MIN_HEADER_SIZE: usize = 92;
const GPT_MIN_ENTRY_SIZE: usize = 128;
const GPT_TABLE_MAX_BYTES: u64 = 16 * 1024 * 1024;
const MBR_SIGNATURE: [u8; 2] = [0x55, 0xaa];
const MBR_PARTITION_TABLE_OFFSET: usize = 0x1be;
const MBR_PARTITION_ENTRY_SIZE: usize = 16;
const MBR_PRIMARY_PARTITIONS: usize = 4;
const GPT_PROTECTIVE_MBR_TYPE: u8 = 0xee;
const MBR_XBOOTLDR_TYPE: u8 = 0xea;
const DEFAULT_LOGICAL_BLOCK_SIZE: u64 = 512;
const USERDATA_PARTNAME: &str = "userdata";
const MBR_LINUX_PARTITION_TYPE: u8 = 0x83;
const LOOP_CTL_GET_FREE: libc::Ioctl = 0x4c82;
const LOOP_CONFIGURE: libc::Ioctl = 0x4c0a;
const LO_FLAGS_READ_ONLY: u32 = 1;
const LO_FLAGS_AUTOCLEAR: u32 = 4;
const LO_NAME_SIZE: usize = 64;
const LO_KEY_SIZE: usize = 32;

const DEFAULT_BLS_DIR: &str = "loader/entries";
const GRUB_CFG_PATHS: [&str; 3] = [
    "grub2/grub.cfg",
    "EFI/fedora/grub.cfg",
    "efi/EFI/fedora/grub.cfg",
];
const GRUB_ENV_PATHS: [&str; 3] = [
    "grub2/grubenv",
    "EFI/fedora/grubenv",
    "efi/EFI/fedora/grubenv",
];
const GRUB_VARIABLE_KEYS: [&str; 6] = [
    "blsdir",
    "kernelopts",
    "next_entry",
    "saved_entry",
    "tuned_initrd",
    "tuned_params",
];
const GRUB_OPTIONAL_EMPTY_VARIABLES: [&str; 3] = ["grub_users", "tuned_initrd", "tuned_params"];

const ESP_GUID: Guid = Guid([
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
]);
const XBOOTLDR_GUID: Guid = Guid([
    0xff, 0xc2, 0x13, 0xbc, 0xe6, 0x59, 0x62, 0x42, 0xa3, 0x52, 0xb2, 0x75, 0xfd, 0x6f, 0x71, 0x72,
]);

#[derive(Clone, Debug)]
pub(crate) struct BootEntry {
    pub(crate) id: String,
    pub(crate) title: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) architecture: Option<String>,
    pub(crate) source: PathBuf,
    pub(crate) role: BootPartitionRole,
    pub(crate) disk: String,
    pub(crate) partition: String,
    pub(crate) preferred: bool,
    pub(crate) mount: MountedPartition,
    linux: PathBuf,
    initrds: Vec<PathBuf>,
    dtb: Option<PathBuf>,
    options: Vec<String>,
    boot_order: u32,
}

impl BootEntry {
    pub(crate) fn is_directly_bootable(&self) -> bool {
        !self
            .cmdline()
            .split_whitespace()
            .any(|arg| arg.starts_with('$'))
    }

    pub(crate) fn cmdline(&self) -> String {
        self.options.join(" ")
    }

    pub(crate) fn load(&self) -> io::Result<()> {
        let kernel = File::open(&self.linux).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("open kernel {}: {err}", self.linux.display()),
            )
        })?;
        let kernel = kexec::prepare_kernel_payload(kernel)?;
        let initrd = open_initrd_payload(&self.initrds)?;
        let dtb = self
            .dtb
            .as_ref()
            .map(|path| {
                File::open(path).map_err(|err| {
                    io::Error::new(err.kind(), format!("open DTB {}: {err}", path.display()))
                })
            })
            .transpose()?;
        let image = KexecImage::new(kernel, initrd, dtb, &self.cmdline())?;
        image.load()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BootPartitionRole {
    Xbootldr,
    Esp,
    Nested,
}

impl BootPartitionRole {
    fn priority(self) -> u8 {
        match self {
            Self::Xbootldr => 0,
            Self::Esp => 1,
            Self::Nested => 2,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Xbootldr => "xbootldr",
            Self::Esp => "esp",
            Self::Nested => "nested",
        }
    }
}

pub(crate) async fn discover<F, Fut>(mut progress: F) -> io::Result<Vec<BootEntry>>
where
    F: FnMut(Vec<BootEntry>) -> Fut,
    Fut: Future<Output = ()>,
{
    let mut partitions = discover_boot_partitions().await?;
    partitions.sort_by(compare_partition_candidates);
    partitions.dedup_by(|left, right| {
        left.role == right.role
            && left.disk == right.disk
            && left.partno == right.partno
            && left.partition == right.partition
            && left.dev_path == right.dev_path
    });

    let partition_count = partitions.len();
    let (tx, rx) = async_channel::unbounded();
    for partition in partitions {
        let tx = tx.clone();
        runtime::detach(async move {
            let entries = runtime::unblock(move || scan_boot_partition(partition)).await;
            let _ = tx.send(entries).await;
        });
    }
    drop(tx);

    let mut entries = Vec::new();
    for _ in 0..partition_count {
        let mut partition_entries = rx
            .recv()
            .await
            .map_err(|_| io::Error::other("boot partition scanner channel closed unexpectedly"))?;
        if partition_entries.is_empty() {
            continue;
        }

        entries.append(&mut partition_entries);
        entries.sort_by(compare_boot_entries);
        progress(entries.clone()).await;
    }

    entries.sort_by(compare_boot_entries);
    Ok(entries)
}

fn scan_boot_partition(partition: BootPartitionCandidate) -> Vec<BootEntry> {
    match mount_partition(&partition) {
        Ok(mount) => {
            tracing::info!(
                disk = %partition.disk,
                partition = %partition.partition,
                role = partition.role.label(),
                path = %partition.dev_path.display(),
                mount = %mount.root.display(),
                fstype = mount.fstype,
                "mounted boot partition candidate"
            );
            let context = BlsContext::from_boot_root(&mount.root);
            let mut entries = scan_bls_entries(&partition, &mount, &context);
            entries.extend(scan_extlinux_entries(&partition, &mount));
            entries
        }
        Err(err) => {
            tracing::warn!(
                disk = %partition.disk,
                partition = %partition.partition,
                role = partition.role.label(),
                path = %partition.dev_path.display(),
                error = ?err,
                "failed to mount boot partition candidate"
            );
            Vec::new()
        }
    }
}

fn open_initrd_payload(initrds: &[PathBuf]) -> io::Result<Option<File>> {
    match initrds {
        [] => Ok(None),
        [path] => File::open(path).map(Some).map_err(|err| {
            io::Error::new(err.kind(), format!("open initrd {}: {err}", path.display()))
        }),
        paths => {
            let mut payload = kexec::create_payload_memfd("boot-initrd")?;
            for path in paths {
                let mut initrd = File::open(path).map_err(|err| {
                    io::Error::new(err.kind(), format!("open initrd {}: {err}", path.display()))
                })?;
                io::copy(&mut initrd, &mut payload).map_err(|err| {
                    io::Error::new(
                        err.kind(),
                        format!("append initrd {}: {err}", path.display()),
                    )
                })?;
            }
            payload.seek(SeekFrom::Start(0))?;
            kexec::reopen_payload_readonly(payload).map(Some)
        }
    }
}

#[derive(Debug)]
struct BootPartitionCandidate {
    disk: String,
    partition: String,
    partno: u32,
    role: BootPartitionRole,
    dev_path: PathBuf,
    removable: bool,
    loop_backing: Option<LoopBacking>,
    _loop_device: Option<File>,
}

/// A mounted boot partition. It is read-only, except inside `replace_file`.
#[derive(Clone, Debug)]
pub(crate) struct MountedPartition {
    root: PathBuf,
    fstype: &'static str,
    dev_path: PathBuf,
    loop_backing: Option<LoopBacking>,
}

/// Where a partition nested in another one is.
#[derive(Clone, Debug)]
struct LoopBacking {
    path: PathBuf,
    offset: u64,
    size: u64,
}

impl MountedPartition {
    pub(crate) fn read_file(&self, name: &str) -> io::Result<Option<String>> {
        match fs::read_to_string(self.root.join(name)) {
            Ok(text) => Ok(Some(text)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// The partition is unmounted for a moment, so its boot entries can't be
    /// loaded meanwhile.
    pub(crate) fn replace_file(&self, name: &str, contents: &str) -> io::Result<()> {
        unmount(&self.root)?;
        let written = self.write_unmounted(name, contents);
        let remounted = self.mount(false).map(drop);
        written.and(remounted)
    }

    fn write_unmounted(&self, name: &str, contents: &str) -> io::Result<()> {
        let _loop_device = self.mount(true)?;
        let written = replace_file_in(&self.root, name, contents);
        let unmounted = unmount(&self.root);
        written.and(unmounted)?;
        // kexec doesn't flush disks, and a loop device leaves data in the cache
        // of the partition behind it.
        let device = self
            .loop_backing
            .as_ref()
            .map_or(&self.dev_path, |backing| &backing.path);
        File::open(device)?.sync_all()
    }

    /// A loop device goes away once it is unmounted and its file is closed.
    fn mount(&self, writable: bool) -> io::Result<Option<File>> {
        let Some(backing) = &self.loop_backing else {
            mount_fs(&self.dev_path, &self.root, self.fstype, writable)?;
            return Ok(None);
        };
        let mapping = create_loop_mapping(backing, writable)?;
        mount_fs(&mapping.path, &self.root, self.fstype, writable)?;
        Ok(Some(mapping.file))
    }
}

/// Renames a finished copy, so losing power leaves the old or the new file.
fn replace_file_in(root: &Path, name: &str, contents: &str) -> io::Result<()> {
    let temporary = root.join(format!("{name}.new"));
    let mut file = File::create(&temporary)?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, root.join(name))?;
    File::open(root)?.sync_all()
}

#[derive(Clone, Debug, Default)]
struct BlsContext {
    variables: HashMap<String, String>,
}

impl BlsContext {
    fn from_boot_root(root: &Path) -> Self {
        let mut context = Self::default();
        for relative in GRUB_CFG_PATHS {
            context.load_assignments(root, relative, parse_grub_set_assignments);
        }
        for relative in GRUB_ENV_PATHS {
            context.load_assignments(root, relative, parse_grubenv_assignments);
        }
        context
    }

    fn load_assignments(
        &mut self,
        root: &Path,
        relative: &str,
        parse: fn(&str) -> Vec<(String, String)>,
    ) {
        let path = root.join(relative);
        let Ok(text) = fs::read_to_string(&path) else {
            return;
        };
        for (key, value) in parse(&text) {
            if !is_grub_variable_key(&key) {
                continue;
            }
            let value = self.expand(&value);
            self.variables.insert(key, value);
        }
        tracing::debug!(path = %path.display(), "loaded GRUB boot variables");
    }

    fn entries_dir(&self, root: &Path) -> io::Result<PathBuf> {
        let blsdir = self
            .variables
            .get("blsdir")
            .map(String::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_BLS_DIR);
        resolve_boot_path(root, &self.expand(blsdir))
    }

    fn preferred_entry(&self) -> Option<&str> {
        self.variables
            .get("next_entry")
            .filter(|value| !value.is_empty())
            .or_else(|| self.variables.get("saved_entry"))
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    fn expand(&self, value: &str) -> String {
        expand_grub_vars(value, &self.variables)
    }
}

async fn discover_boot_partitions() -> io::Result<Vec<BootPartitionCandidate>> {
    let mut candidates = Vec::new();
    let disks = runtime::unblock(local_disk_candidates).await?;
    let disk_count = disks.len();
    let (tx, rx) = async_channel::unbounded();

    for disk in disks {
        let tx = tx.clone();
        runtime::detach(async move {
            let partitions = runtime::unblock(move || boot_partitions_for_disk(disk)).await;
            let _ = tx.send(partitions).await;
        });
    }
    drop(tx);

    for _ in 0..disk_count {
        candidates.extend(rx.recv().await.map_err(|_| {
            io::Error::other("disk boot partition scanner channel closed unexpectedly")
        })?);
    }
    Ok(candidates)
}

fn boot_partitions_for_disk(disk: DiskCandidate) -> Vec<BootPartitionCandidate> {
    let mut candidates = Vec::new();
    match gpt_boot_partitions(&disk) {
        Ok(partitions) => candidates.extend(partitions),
        Err(err) => {
            tracing::debug!(disk = %disk.name, error = ?err, "disk is not usable GPT boot media");
        }
    }
    match mbr_boot_partitions(&disk) {
        Ok(partitions) => candidates.extend(partitions),
        Err(err) => {
            tracing::debug!(disk = %disk.name, error = ?err, "disk is not usable MBR boot media");
        }
    }
    match nested_boot_partitions(&disk) {
        Ok(partitions) => candidates.extend(partitions),
        Err(err) => {
            tracing::debug!(disk = %disk.name, error = ?err, "disk has no usable nested boot media");
        }
    }
    candidates
}

fn local_disk_candidates() -> io::Result<Vec<DiskCandidate>> {
    let mut disks = Vec::new();
    let entries = fs::read_dir(SYS_BLOCK)?;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let sysfs_path = entry.path();
        if !is_local_disk_name(&name) || is_virtual_block(&sysfs_path) {
            continue;
        }

        let dev_path = Path::new(DEV).join(&name);
        if !dev_path.exists() {
            continue;
        }

        disks.push(DiskCandidate {
            removable: read_trimmed(sysfs_path.join("removable")).as_deref() == Some("1"),
            logical_block_size: read_trimmed(sysfs_path.join("queue/logical_block_size"))
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|value| *value >= 512 && value.is_power_of_two())
                .unwrap_or(DEFAULT_LOGICAL_BLOCK_SIZE),
            sectors_512: read_trimmed(sysfs_path.join("size"))
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0),
            name,
            sysfs_path,
            dev_path,
        });
    }

    disks.sort_by(|left, right| {
        left.removable
            .cmp(&right.removable)
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(disks)
}

#[derive(Clone, Debug)]
struct DiskCandidate {
    name: String,
    sysfs_path: PathBuf,
    dev_path: PathBuf,
    logical_block_size: u64,
    sectors_512: u64,
    removable: bool,
}

fn gpt_boot_partitions(disk: &DiskCandidate) -> io::Result<Vec<BootPartitionCandidate>> {
    let total_bytes = disk
        .sectors_512
        .checked_mul(512)
        .ok_or_else(|| invalid_data(format!("disk {} byte size overflows", disk.name)))?;
    if total_bytes < disk.logical_block_size.saturating_mul(2) {
        return Err(invalid_data(format!(
            "disk {} is too small for GPT",
            disk.name
        )));
    }

    let total_blocks = total_bytes / disk.logical_block_size;
    if total_blocks < 2 {
        return Err(invalid_data(format!(
            "disk {} has too few GPT LBAs",
            disk.name
        )));
    }

    let file = File::open(&disk.dev_path).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("open {}: {err}", disk.dev_path.display()),
        )
    })?;
    validate_protective_mbr(&file)?;

    let header_block = read_lba(&file, disk.logical_block_size, 1)?;
    let header = parse_gpt_header(&header_block, total_blocks)?;
    let table_bytes = (header.entry_count as u64)
        .checked_mul(header.entry_size as u64)
        .ok_or_else(|| invalid_data("GPT partition table size overflows"))?;
    if table_bytes == 0 || table_bytes > GPT_TABLE_MAX_BYTES {
        return Err(invalid_data(format!(
            "GPT partition table size {table_bytes} is unsupported"
        )));
    }

    let table_offset = header
        .entries_lba
        .checked_mul(disk.logical_block_size)
        .ok_or_else(|| invalid_data("GPT partition table offset overflows"))?;
    if table_offset.saturating_add(table_bytes) > total_bytes {
        return Err(invalid_data("GPT partition table exceeds disk size"));
    }

    let mut table = vec![
        0;
        usize::try_from(table_bytes).map_err(|_| {
            invalid_data("GPT partition table is too large for this platform")
        })?
    ];
    read_exact_at(&file, &mut table, table_offset)?;
    let table_crc = crc32_ieee(&table);
    if table_crc != header.entry_array_crc32 {
        return Err(invalid_data("GPT partition entry array CRC mismatch"));
    }

    let mut candidates = Vec::new();
    for index in 0..header.entry_count {
        let offset = usize::try_from(index)
            .ok()
            .and_then(|index| index.checked_mul(header.entry_size as usize))
            .ok_or_else(|| invalid_data("GPT partition entry offset overflows"))?;
        let end = offset
            .checked_add(header.entry_size as usize)
            .ok_or_else(|| invalid_data("GPT partition entry end overflows"))?;
        let raw = table
            .get(offset..end)
            .ok_or_else(|| invalid_data("GPT partition entry exceeds table"))?;
        let entry = parse_gpt_entry(raw, index + 1)?;
        if entry.is_unused() {
            continue;
        }
        if entry.first_lba < header.first_usable_lba
            || entry.last_lba > header.last_usable_lba
            || entry.last_lba >= total_blocks
            || entry.last_lba < entry.first_lba
        {
            tracing::debug!(disk = %disk.name, partno = entry.partno, "skipping invalid GPT partition entry");
            continue;
        }

        let Some(role) = boot_role_for_guid(entry.type_guid) else {
            continue;
        };
        let Some(partition) = partition_name_for_partno(&disk.sysfs_path, entry.partno)? else {
            tracing::debug!(
                disk = %disk.name,
                partno = entry.partno,
                role = role.label(),
                "kernel partition device is missing for GPT boot partition"
            );
            continue;
        };

        candidates.push(BootPartitionCandidate {
            dev_path: Path::new(DEV).join(&partition),
            disk: disk.name.clone(),
            partition,
            partno: entry.partno,
            role,
            removable: disk.removable,
            loop_backing: None,
            _loop_device: None,
        });
    }

    Ok(candidates)
}

fn mbr_boot_partitions(disk: &DiskCandidate) -> io::Result<Vec<BootPartitionCandidate>> {
    let file = File::open(&disk.dev_path).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("open {}: {err}", disk.dev_path.display()),
        )
    })?;
    let mut mbr = [0; 512];
    read_exact_at(&file, &mut mbr, 0)?;
    let entries = parse_mbr_boot_entries(&mbr, disk.sectors_512)?;

    let mut candidates = Vec::new();
    for entry in entries {
        let Some(partition) = partition_name_for_partno(&disk.sysfs_path, entry.partno)? else {
            tracing::debug!(
                disk = %disk.name,
                partno = entry.partno,
                role = BootPartitionRole::Xbootldr.label(),
                "kernel partition device is missing for MBR boot partition"
            );
            continue;
        };

        candidates.push(BootPartitionCandidate {
            dev_path: Path::new(DEV).join(&partition),
            disk: disk.name.clone(),
            partition,
            partno: entry.partno,
            role: BootPartitionRole::Xbootldr,
            removable: disk.removable,
            loop_backing: None,
            _loop_device: None,
        });
    }

    Ok(candidates)
}

#[derive(Clone, Copy, Debug)]
struct MbrBootEntry {
    partno: u32,
}

fn parse_mbr_boot_entries(raw: &[u8], disk_sectors_512: u64) -> io::Result<Vec<MbrBootEntry>> {
    if raw.len() < 512 || raw[510..512] != MBR_SIGNATURE {
        return Err(invalid_data("missing MBR signature"));
    }

    let mut entries = Vec::new();
    for index in 0..MBR_PRIMARY_PARTITIONS {
        let offset = MBR_PARTITION_TABLE_OFFSET + index * MBR_PARTITION_ENTRY_SIZE;
        let entry = &raw[offset..offset + MBR_PARTITION_ENTRY_SIZE];
        if entry[4] != MBR_XBOOTLDR_TYPE {
            continue;
        }

        let start_lba = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as u64;
        let sector_count = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as u64;
        if start_lba == 0 || sector_count == 0 {
            tracing::debug!(
                partno = index + 1,
                "skipping empty MBR boot partition entry"
            );
            continue;
        }
        let end_lba = start_lba
            .checked_add(sector_count - 1)
            .ok_or_else(|| invalid_data("MBR boot partition end LBA overflows"))?;
        if disk_sectors_512 != 0 && end_lba >= disk_sectors_512 {
            tracing::debug!(
                partno = index + 1,
                start_lba,
                sector_count,
                disk_sectors_512,
                "skipping MBR boot partition entry outside disk"
            );
            continue;
        }

        entries.push(MbrBootEntry {
            partno: (index + 1) as u32,
        });
    }

    Ok(entries)
}

#[derive(Clone, Debug)]
struct OuterPartitionCandidate {
    disk: String,
    partition: String,
    partno: u32,
    dev_path: PathBuf,
    size_bytes: u64,
    removable: bool,
}

fn nested_boot_partitions(disk: &DiskCandidate) -> io::Result<Vec<BootPartitionCandidate>> {
    let mut candidates = Vec::new();
    for outer in userdata_partitions(disk)? {
        match nested_partitions_for_outer(&outer) {
            Ok(partitions) => candidates.extend(partitions),
            Err(err) => {
                tracing::debug!(
                    disk = %outer.disk,
                    partition = %outer.partition,
                    path = %outer.dev_path.display(),
                    error = ?err,
                    "userdata partition has no usable nested boot partition"
                );
            }
        }
    }
    Ok(candidates)
}

fn userdata_partitions(disk: &DiskCandidate) -> io::Result<Vec<OuterPartitionCandidate>> {
    let mut partitions = Vec::new();
    for entry in fs::read_dir(&disk.sysfs_path)? {
        let entry = entry?;
        let sysfs_path = entry.path();
        if !sysfs_path.join("partition").exists() {
            continue;
        }
        if uevent_value(sysfs_path.join("uevent"), "PARTNAME").as_deref() != Some(USERDATA_PARTNAME)
        {
            continue;
        }

        let partition = entry.file_name().to_string_lossy().into_owned();
        let dev_path = Path::new(DEV).join(&partition);
        if !dev_path.exists() {
            continue;
        }

        let sectors_512 = read_trimmed(sysfs_path.join("size"))
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        let size_bytes = sectors_512
            .checked_mul(512)
            .ok_or_else(|| invalid_data(format!("partition {partition} byte size overflows")))?;
        let partno = read_trimmed(sysfs_path.join("partition"))
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(0);

        partitions.push(OuterPartitionCandidate {
            disk: disk.name.clone(),
            partition,
            partno,
            dev_path,
            size_bytes,
            removable: disk.removable,
        });
    }
    partitions.sort_by_key(|left| left.partno);
    Ok(partitions)
}

fn nested_partitions_for_outer(
    outer: &OuterPartitionCandidate,
) -> io::Result<Vec<BootPartitionCandidate>> {
    let mut file = File::open(&outer.dev_path).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("open {}: {err}", outer.dev_path.display()),
        )
    })?;
    let mbr = mbrman::MBR::read_from(&mut file, DEFAULT_LOGICAL_BLOCK_SIZE as u32)
        .map_err(|err| invalid_data(format!("read nested MBR: {err}")))?;
    validate_mbr_extents(&mbr, outer.size_bytes / DEFAULT_LOGICAL_BLOCK_SIZE)?;

    let mut candidates = Vec::new();
    for (index, entry) in mbr
        .iter()
        .filter(|(index, _)| *index <= MBR_PRIMARY_PARTITIONS)
    {
        if !is_nested_boot_entry(entry) {
            continue;
        }

        let offset = u64::from(entry.starting_lba)
            .checked_mul(DEFAULT_LOGICAL_BLOCK_SIZE)
            .ok_or_else(|| invalid_data("nested partition byte offset overflows"))?;
        let size = u64::from(entry.sectors)
            .checked_mul(DEFAULT_LOGICAL_BLOCK_SIZE)
            .ok_or_else(|| invalid_data("nested partition byte size overflows"))?;
        let backing = LoopBacking {
            path: outer.dev_path.clone(),
            offset,
            size,
        };
        let mapping = create_loop_mapping(&backing, false).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!(
                    "map nested partition {}p{index} at offset {offset}: {err}",
                    outer.partition
                ),
            )
        })?;
        tracing::info!(
            disk = %outer.disk,
            outer_partition = %outer.partition,
            inner_partno = index,
            offset,
            size,
            loop_path = %mapping.path.display(),
            "mapped nested boot partition candidate"
        );

        candidates.push(BootPartitionCandidate {
            disk: outer.disk.clone(),
            partition: format!("{}p{index}", outer.partition),
            partno: index as u32,
            role: BootPartitionRole::Nested,
            dev_path: mapping.path,
            removable: outer.removable,
            loop_backing: Some(backing),
            _loop_device: Some(mapping.file),
        });
    }
    Ok(candidates)
}

fn is_nested_boot_entry(entry: &mbrman::MBRPartitionEntry) -> bool {
    entry.is_active()
        && entry.sys == MBR_LINUX_PARTITION_TYPE
        && entry.starting_lba > 0
        && entry.sectors > 0
}

fn validate_mbr_extents(mbr: &mbrman::MBR, total_sectors: u64) -> io::Result<()> {
    let mut extents = Vec::new();
    for (index, entry) in mbr.iter().filter(|(_, entry)| entry.is_used()) {
        let start = u64::from(entry.starting_lba);
        let end = start
            .checked_add(u64::from(entry.sectors))
            .ok_or_else(|| invalid_data(format!("nested MBR partition {index} end overflows")))?;
        if entry.sectors == 0 || end > total_sectors {
            return Err(invalid_data(format!(
                "nested MBR partition {index} exceeds containing partition"
            )));
        }
        extents.push((index, start, end));
    }

    extents.sort_by_key(|(_, start, _)| *start);
    for pair in extents.windows(2) {
        let (left_index, _, left_end) = pair[0];
        let (right_index, right_start, _) = pair[1];
        if left_end > right_start {
            return Err(invalid_data(format!(
                "nested MBR partitions {left_index} and {right_index} overlap"
            )));
        }
    }
    Ok(())
}

#[derive(Debug)]
struct LoopMapping {
    path: PathBuf,
    file: File,
}

#[repr(C)]
struct LoopInfo64 {
    lo_device: u64,
    lo_inode: u64,
    lo_rdevice: u64,
    lo_offset: u64,
    lo_sizelimit: u64,
    lo_number: u32,
    lo_encrypt_type: u32,
    lo_encrypt_key_size: u32,
    lo_flags: u32,
    lo_file_name: [u8; LO_NAME_SIZE],
    lo_crypt_name: [u8; LO_NAME_SIZE],
    lo_encrypt_key: [u8; LO_KEY_SIZE],
    lo_init: [u64; 2],
}

#[repr(C)]
struct LoopConfig {
    fd: u32,
    block_size: u32,
    info: LoopInfo64,
    __reserved: [u64; 8],
}

fn create_loop_mapping(backing: &LoopBacking, writable: bool) -> io::Result<LoopMapping> {
    let backing_path = &backing.path;
    let control = File::open(DEV_LOOP_CONTROL)
        .map_err(|err| io::Error::new(err.kind(), format!("open {DEV_LOOP_CONTROL}: {err}")))?;
    let number = ioctl_loop_ctl_get_free(&control)?;
    let loop_path = PathBuf::from(format!("{DEV}/loop{number}"));
    let loop_file = OpenOptions::new()
        .read(true)
        .write(writable)
        .open(&loop_path)
        .map_err(|err| {
            io::Error::new(err.kind(), format!("open {}: {err}", loop_path.display()))
        })?;
    let backing_file = OpenOptions::new()
        .read(true)
        .write(writable)
        .open(backing_path)
        .map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("open loop backing {}: {err}", backing_path.display()),
            )
        })?;

    let mut info = unsafe { mem::zeroed::<LoopInfo64>() };
    info.lo_offset = backing.offset;
    info.lo_sizelimit = backing.size;
    info.lo_flags = LO_FLAGS_AUTOCLEAR;
    if !writable {
        info.lo_flags |= LO_FLAGS_READ_ONLY;
    }
    set_loop_file_name(&mut info, backing_path);
    let config = LoopConfig {
        fd: u32::try_from(backing_file.as_raw_fd())
            .map_err(|_| invalid_data("loop backing fd is negative"))?,
        block_size: DEFAULT_LOGICAL_BLOCK_SIZE as u32,
        info,
        __reserved: [0; 8],
    };
    ioctl_loop_configure(&loop_file, &config)?;
    let loop_file = if writable {
        // A writable handle would prevent the filesystem from claiming the device.
        let reader = File::open(&loop_path)?;
        drop(loop_file);
        reader
    } else {
        loop_file
    };

    Ok(LoopMapping {
        path: loop_path,
        file: loop_file,
    })
}

fn set_loop_file_name(info: &mut LoopInfo64, path: &Path) {
    let bytes = path.as_os_str().as_encoded_bytes();
    let len = bytes.len().min(info.lo_file_name.len().saturating_sub(1));
    info.lo_file_name[..len].copy_from_slice(&bytes[..len]);
}

fn ioctl_loop_ctl_get_free(control: &File) -> io::Result<i32> {
    let rc = unsafe { libc::ioctl(control.as_raw_fd(), LOOP_CTL_GET_FREE) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

fn ioctl_loop_configure(loop_file: &File, config: &LoopConfig) -> io::Result<()> {
    let rc = unsafe { libc::ioctl(loop_file.as_raw_fd(), LOOP_CONFIGURE, config) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn validate_protective_mbr(file: &File) -> io::Result<()> {
    let mut mbr = [0; 512];
    read_exact_at(file, &mut mbr, 0)?;
    if mbr[510..512] != MBR_SIGNATURE {
        return Err(invalid_data("missing MBR signature before GPT"));
    }

    for index in 0..MBR_PRIMARY_PARTITIONS {
        let offset = MBR_PARTITION_TABLE_OFFSET + index * MBR_PARTITION_ENTRY_SIZE;
        let entry = &mbr[offset..offset + MBR_PARTITION_ENTRY_SIZE];
        let part_type = entry[4];
        let start_lba = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]);
        if part_type == GPT_PROTECTIVE_MBR_TYPE && start_lba == 1 {
            return Ok(());
        }
    }

    Err(invalid_data("missing GPT protective MBR partition"))
}

#[derive(Clone, Copy, Debug)]
struct GptHeader {
    first_usable_lba: u64,
    last_usable_lba: u64,
    entries_lba: u64,
    entry_count: u32,
    entry_size: u32,
    entry_array_crc32: u32,
}

fn parse_gpt_header(raw: &[u8], total_blocks: u64) -> io::Result<GptHeader> {
    if raw.len() < GPT_MIN_HEADER_SIZE || &raw[..8] != GPT_SIGNATURE {
        return Err(invalid_data("GPT header signature not found"));
    }

    let header_size = read_u32_le(raw, 12)? as usize;
    if !(GPT_MIN_HEADER_SIZE..=raw.len()).contains(&header_size) {
        return Err(invalid_data("GPT header size is invalid"));
    }

    let expected_crc = read_u32_le(raw, 16)?;
    let mut header_for_crc = raw[..header_size].to_vec();
    header_for_crc[16..20].fill(0);
    let actual_crc = crc32_ieee(&header_for_crc);
    if actual_crc != expected_crc {
        return Err(invalid_data("GPT header CRC mismatch"));
    }

    let current_lba = read_u64_le(raw, 24)?;
    let backup_lba = read_u64_le(raw, 32)?;
    let first_usable_lba = read_u64_le(raw, 40)?;
    let last_usable_lba = read_u64_le(raw, 48)?;
    let entries_lba = read_u64_le(raw, 72)?;
    let entry_count = read_u32_le(raw, 80)?;
    let entry_size = read_u32_le(raw, 84)?;
    let entry_array_crc32 = read_u32_le(raw, 88)?;

    if current_lba != 1 {
        return Err(invalid_data("primary GPT header is not at LBA1"));
    }
    if backup_lba >= total_blocks || entries_lba >= total_blocks {
        return Err(invalid_data("GPT header references LBAs outside disk"));
    }
    if first_usable_lba > last_usable_lba {
        return Err(invalid_data("GPT usable LBA range is invalid"));
    }
    if entry_count == 0 || entry_size < GPT_MIN_ENTRY_SIZE as u32 {
        return Err(invalid_data("GPT partition entry shape is invalid"));
    }

    Ok(GptHeader {
        first_usable_lba,
        last_usable_lba,
        entries_lba,
        entry_count,
        entry_size,
        entry_array_crc32,
    })
}

#[derive(Clone, Copy, Debug)]
struct GptEntry {
    partno: u32,
    type_guid: Guid,
    first_lba: u64,
    last_lba: u64,
}

impl GptEntry {
    fn is_unused(&self) -> bool {
        self.type_guid.0.iter().all(|byte| *byte == 0)
    }
}

fn parse_gpt_entry(raw: &[u8], partno: u32) -> io::Result<GptEntry> {
    if raw.len() < GPT_MIN_ENTRY_SIZE {
        return Err(invalid_data("GPT partition entry is too short"));
    }

    let mut type_guid = [0; 16];
    type_guid.copy_from_slice(&raw[..16]);
    Ok(GptEntry {
        partno,
        type_guid: Guid(type_guid),
        first_lba: read_u64_le(raw, 32)?,
        last_lba: read_u64_le(raw, 40)?,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Guid([u8; 16]);

fn boot_role_for_guid(guid: Guid) -> Option<BootPartitionRole> {
    match guid {
        XBOOTLDR_GUID => Some(BootPartitionRole::Xbootldr),
        ESP_GUID => Some(BootPartitionRole::Esp),
        _ => None,
    }
}

fn partition_name_for_partno(disk_sysfs: &Path, partno: u32) -> io::Result<Option<String>> {
    for entry in fs::read_dir(disk_sysfs)? {
        let entry = entry?;
        let path = entry.path();
        if !path.join("partition").exists() {
            continue;
        }
        if read_trimmed(path.join("partition")).and_then(|value| value.parse::<u32>().ok())
            == Some(partno)
        {
            return Ok(Some(entry.file_name().to_string_lossy().into_owned()));
        }
    }
    Ok(None)
}

fn mount_partition(candidate: &BootPartitionCandidate) -> io::Result<MountedPartition> {
    let root = Path::new(BOOT_MOUNT_ROOT).join(format!(
        "{}-{}",
        candidate.role.label(),
        candidate.partition
    ));
    fs::create_dir_all(&root)?;

    let fstypes: &[&'static str] = match candidate.role {
        BootPartitionRole::Esp => &["vfat"],
        BootPartitionRole::Xbootldr | BootPartitionRole::Nested => &["ext4", "ext2", "vfat"],
    };

    let mut last_error = None;
    for &fstype in fstypes {
        match mount_fs(&candidate.dev_path, &root, fstype, false) {
            Ok(()) => {
                return Ok(MountedPartition {
                    root,
                    fstype,
                    dev_path: candidate.dev_path.clone(),
                    loop_backing: candidate.loop_backing.clone(),
                });
            }
            Err(err) => {
                tracing::debug!(
                    disk = %candidate.disk,
                    partition = %candidate.partition,
                    role = candidate.role.label(),
                    path = %candidate.dev_path.display(),
                    mount = %root.display(),
                    fstype,
                    error = ?err,
                    "failed to mount boot partition candidate as filesystem"
                );
                last_error = Some(err);
            }
        }
    }

    Err(last_error.unwrap_or_else(|| invalid_data("no filesystem types configured")))
}

fn mount_fs(source: &Path, target: &Path, fstype: &'static str, writable: bool) -> io::Result<()> {
    let source = cstring_path(source)?;
    let target = cstring_path(target)?;
    let mount_data = mount_data_for_fstype(fstype)
        .filter(|_| !writable)
        .map(|data| CString::new(data).expect("static mount data has no NUL"));
    let fstype = CString::new(fstype).expect("static fstype has no NUL");
    let mut flags = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    if !writable {
        flags |= libc::MS_RDONLY;
    }
    let rc = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            fstype.as_ptr(),
            flags,
            mount_data
                .as_ref()
                .map_or(std::ptr::null(), |data| data.as_ptr().cast()),
        )
    };
    if rc == 0 {
        return Ok(());
    }

    Err(io::Error::last_os_error())
}

fn unmount(target: &Path) -> io::Result<()> {
    let target = cstring_path(target)?;
    if unsafe { libc::umount(target.as_ptr()) } == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

/// A read-only VFS mount is not sufficient for a dirty ext filesystem: ext4
/// may replay its journal while mounting read-only. `noload` (also known as
/// `norecovery`) keeps boot-media discovery observational and fail-closed.
fn mount_data_for_fstype(fstype: &str) -> Option<&'static str> {
    match fstype {
        "ext4" | "ext2" => Some("noload"),
        _ => None,
    }
}

fn scan_bls_entries(
    partition: &BootPartitionCandidate,
    mount: &MountedPartition,
    context: &BlsContext,
) -> Vec<BootEntry> {
    let entries_dir = match context.entries_dir(&mount.root) {
        Ok(entries_dir) => entries_dir,
        Err(err) => {
            tracing::warn!(
                mount = %mount.root.display(),
                error = ?err,
                "invalid BLS entries directory"
            );
            return Vec::new();
        }
    };
    let Ok(entries) = fs::read_dir(&entries_dir) else {
        tracing::debug!(path = %entries_dir.display(), "BLS entries directory not found");
        return Vec::new();
    };

    let mut boot_entries = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("conf") {
            continue;
        }

        match parse_bls_file(partition, mount, &path, context) {
            Ok(Some(boot_entry)) => boot_entries.push(boot_entry),
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(path = %path.display(), error = ?err, "failed to parse BLS entry")
            }
        }
    }
    boot_entries
}

fn scan_extlinux_entries(
    partition: &BootPartitionCandidate,
    mount: &MountedPartition,
) -> Vec<BootEntry> {
    let mut boot_entries = Vec::new();
    for config_path in EXTLINUX_CONFIG_PATHS {
        let path = mount.root.join(config_path);
        if !path.is_file() {
            tracing::debug!(path = %path.display(), "extlinux config not found");
            continue;
        }

        match parse_extlinux_file(partition, mount, &path) {
            Ok(entries) => boot_entries.extend(entries),
            Err(err) => {
                tracing::warn!(path = %path.display(), error = ?err, "failed to parse extlinux config")
            }
        }
    }
    boot_entries
}

fn parse_extlinux_file(
    partition: &BootPartitionCandidate,
    mount: &MountedPartition,
    source: &Path,
) -> io::Result<Vec<BootEntry>> {
    let text = fs::read_to_string(source).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("read extlinux config {}: {err}", source.display()),
        )
    })?;
    let config = ExtlinuxConfig::parse(&text);
    let mut entries = Vec::new();
    for entry in config.entries {
        match extlinux_boot_entry(partition, mount, source, &config.default, entry) {
            Ok(Some(entry)) => entries.push(entry),
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(path = %source.display(), error = ?err, "failed to build extlinux entry")
            }
        }
    }
    Ok(entries)
}

fn extlinux_boot_entry(
    partition: &BootPartitionCandidate,
    mount: &MountedPartition,
    source: &Path,
    default: &Option<String>,
    entry: ExtlinuxEntry,
) -> io::Result<Option<BootEntry>> {
    let root = mount.root.as_path();
    let Some(kernel) = entry.kernel.as_deref().filter(|value| !value.is_empty()) else {
        tracing::debug!(path = %source.display(), label = %entry.label, "skipping extlinux entry without kernel payload");
        return Ok(None);
    };
    let linux = resolve_boot_path(root, kernel)?;
    if !linux.is_file() {
        tracing::warn!(source = %source.display(), label = %entry.label, linux = %linux.display(), "extlinux kernel payload is missing");
        return Ok(None);
    }

    let mut initrds = Vec::new();
    for initrd in &entry.initrds {
        let path = resolve_boot_path(root, initrd)?;
        if !path.is_file() {
            tracing::warn!(source = %source.display(), label = %entry.label, initrd = %path.display(), "extlinux initrd payload is missing");
            return Ok(None);
        }
        initrds.push(path);
    }

    let dtb = entry
        .fdt
        .as_deref()
        .map(|fdt| resolve_boot_path(root, fdt))
        .transpose()?;
    if let Some(dtb) = &dtb
        && !dtb.is_file()
    {
        tracing::warn!(source = %source.display(), label = %entry.label, dtb = %dtb.display(), "extlinux DTB payload is missing");
        return Ok(None);
    }

    let is_default = default.as_deref() == Some(entry.label.as_str());
    Ok(Some(BootEntry {
        id: format!("extlinux:{}", entry.label),
        title: entry.menu_label.or_else(|| Some(entry.label.clone())),
        version: None,
        architecture: None,
        source: source.to_path_buf(),
        role: partition.role,
        disk: partition.disk.clone(),
        partition: partition.partition.clone(),
        preferred: is_default,
        mount: mount.clone(),
        linux,
        initrds,
        dtb,
        options: entry.append,
        boot_order: if is_default { 0 } else { 1 },
    }))
}

#[derive(Debug, Default)]
struct ExtlinuxConfig {
    default: Option<String>,
    entries: Vec<ExtlinuxEntry>,
}

#[derive(Debug, Default)]
struct ExtlinuxEntry {
    label: String,
    menu_label: Option<String>,
    kernel: Option<String>,
    fdt: Option<String>,
    initrds: Vec<String>,
    append: Vec<String>,
}

impl ExtlinuxConfig {
    fn parse(text: &str) -> Self {
        let mut config = Self::default();
        let mut current = None;

        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            let (key, value) = split_key_value(line);
            let key = key.to_ascii_lowercase();
            match key.as_str() {
                "default" => {
                    if !value.is_empty() {
                        config.default = Some(value.to_string());
                    }
                }
                "label" => {
                    if let Some(entry) = current.take() {
                        config.entries.push(entry);
                    }
                    current = (!value.is_empty()).then(|| ExtlinuxEntry {
                        label: value.to_string(),
                        ..Default::default()
                    });
                }
                "kernel" | "linux" => {
                    if let Some(entry) = &mut current {
                        entry.kernel = Some(value.to_string());
                    }
                }
                "fdt" | "devicetree" => {
                    if let Some(entry) = &mut current {
                        entry.fdt = Some(value.to_string());
                    }
                }
                "initrd" => {
                    if let Some(entry) = &mut current {
                        entry.initrds.extend(split_initrd_values(value));
                    }
                }
                "append" => {
                    if let Some(entry) = &mut current
                        && !value.is_empty()
                        && value != "-"
                    {
                        entry.append.push(value.to_string());
                    }
                }
                "menu" => {
                    if let Some(entry) = &mut current {
                        let (subkey, subvalue) = split_key_value(value);
                        if subkey.eq_ignore_ascii_case("label") && !subvalue.is_empty() {
                            entry.menu_label = Some(subvalue.to_string());
                        }
                    }
                }
                _ => {}
            }
        }

        if let Some(entry) = current {
            config.entries.push(entry);
        }
        config
    }
}

fn split_key_value(line: &str) -> (&str, &str) {
    if let Some(split) = line.find(char::is_whitespace) {
        (&line[..split], line[split..].trim())
    } else {
        (line, "")
    }
}

fn split_initrd_values(value: &str) -> impl Iterator<Item = String> + '_ {
    value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn parse_bls_file(
    partition: &BootPartitionCandidate,
    mount: &MountedPartition,
    source: &Path,
    context: &BlsContext,
) -> io::Result<Option<BootEntry>> {
    let root = mount.root.as_path();
    let text = fs::read_to_string(source).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("read BLS entry {}: {err}", source.display()),
        )
    })?;
    let bls = BlsSnippet::parse(&text);

    if !architecture_matches(bls.architecture.as_deref()) {
        tracing::debug!(
            path = %source.display(),
            architecture = bls.architecture.as_deref().unwrap_or(""),
            "skipping BLS entry for another architecture"
        );
        return Ok(None);
    }

    let Some(linux) = bls.linux.as_deref().filter(|value| !value.is_empty()) else {
        tracing::debug!(path = %source.display(), "skipping BLS entry without linux payload");
        return Ok(None);
    };
    let linux = context.expand(linux);
    let linux = resolve_boot_path(root, &linux)?;
    if !linux.is_file() {
        tracing::warn!(path = %source.display(), linux = %linux.display(), "BLS linux payload is missing");
        return Ok(None);
    }

    let mut initrds = Vec::new();
    for initrd in bls
        .initrds
        .iter()
        .flat_map(|value| split_bls_words(&context.expand(value)))
    {
        let path = resolve_boot_path(root, &initrd)?;
        if !path.is_file() {
            tracing::warn!(source = %source.display(), initrd = %path.display(), "BLS initrd payload is missing");
            return Ok(None);
        }
        initrds.push(path);
    }

    let dtb = bls_dtb_path(root, source, &bls, context)?;
    if dtb.is_none() && bls.requires_dtb() {
        return Ok(None);
    }

    let filename = source
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| source.display().to_string());
    let preferred_entry = context.preferred_entry();
    let preferred =
        preferred_entry.is_some_and(|preferred| boot_entry_id_matches(&filename, preferred));
    let options = bls
        .options
        .iter()
        .map(|value| context.expand(value).trim().to_string())
        .filter(|value| !value.is_empty())
        .collect();

    Ok(Some(BootEntry {
        id: filename,
        title: bls.title,
        version: bls.version,
        architecture: bls.architecture,
        source: source.to_path_buf(),
        role: partition.role,
        disk: partition.disk.clone(),
        partition: partition.partition.clone(),
        preferred,
        mount: mount.clone(),
        linux,
        initrds,
        dtb,
        options,
        boot_order: u32::from(preferred_entry.is_some() && !preferred),
    }))
}

fn bls_dtb_path(
    root: &Path,
    source: &Path,
    bls: &BlsSnippet,
    context: &BlsContext,
) -> io::Result<Option<PathBuf>> {
    if let Some(devicetree) = bls
        .devicetree
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let devicetree = context.expand(devicetree);
        let path = resolve_boot_path(root, &devicetree)?;
        if path.is_file() {
            return Ok(Some(path));
        }

        tracing::warn!(source = %source.display(), dtb = %path.display(), "BLS DTB payload is missing");
        return Ok(None);
    }

    if bls.fdtdirs.is_empty() {
        return Ok(None);
    }

    let compatibles = match read_fdt_compatibles() {
        Ok(compatibles) => compatibles,
        Err(err) => {
            tracing::warn!(source = %source.display(), identity_path = FDT_MAINLINE_COMPATIBLE_PATH, fallback_path = FDT_COMPATIBLE_PATH, error = ?err, "cannot resolve BLS fdtdir without packaged or live FDT compatibles");
            return Ok(None);
        }
    };

    for fdtdir in bls
        .fdtdirs
        .iter()
        .map(|value| context.expand(value))
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        let path = resolve_boot_path(root, &fdtdir)?;
        if !path.is_dir() {
            tracing::warn!(source = %source.display(), fdtdir = %path.display(), "BLS fdtdir is missing");
            continue;
        }

        if let Some(dtb) = select_fdtdir_dtb(&path, &compatibles) {
            tracing::info!(source = %source.display(), fdtdir = %path.display(), dtb = %dtb.display(), compatible = %compatibles.join("|"), "selected BLS fdtdir DTB");
            return Ok(Some(dtb));
        }
    }

    tracing::warn!(source = %source.display(), compatible = %compatibles.join("|"), "no BLS fdtdir DTB matches live device");
    Ok(None)
}

fn read_fdt_compatibles() -> io::Result<Vec<String>> {
    read_fdt_compatibles_from(
        Path::new(FDT_MAINLINE_COMPATIBLE_PATH),
        Path::new(FDT_COMPATIBLE_PATH),
    )
}

fn read_fdt_compatibles_from(identity_path: &Path, live_path: &Path) -> io::Result<Vec<String>> {
    match fs::read(identity_path) {
        Ok(bytes) => parse_mainline_compatible(&bytes, identity_path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let bytes = fs::read(live_path)?;
            read_compatible_property(&bytes, live_path, "live FDT")
        }
        Err(err) => Err(io::Error::new(
            err.kind(),
            format!("read mainline identity {}: {err}", identity_path.display()),
        )),
    }
}

fn parse_mainline_compatible(bytes: &[u8], path: &Path) -> io::Result<Vec<String>> {
    if bytes.is_empty() || bytes.last() != Some(&0) {
        return Err(invalid_data(format!(
            "packaged mainline compatible list at {} is not NUL-terminated",
            path.display()
        )));
    }
    let mut values = Vec::new();
    for value in bytes[..bytes.len() - 1].split(|byte| *byte == 0) {
        let value = std::str::from_utf8(value).map_err(|err| {
            invalid_data(format!(
                "packaged mainline compatible list at {} contains invalid UTF-8: {err}",
                path.display()
            ))
        })?;
        let value = value.trim();
        if value.is_empty() {
            return Err(invalid_data(format!(
                "packaged mainline compatible list at {} contains an empty string",
                path.display()
            )));
        }
        values.push(value.to_string());
    }
    if values.is_empty() {
        return Err(invalid_data(format!(
            "packaged mainline compatible list at {} is empty",
            path.display()
        )));
    }
    Ok(values)
}

fn read_compatible_property(
    bytes: &[u8],
    path: &Path,
    description: &str,
) -> io::Result<Vec<String>> {
    let values = parse_fdt_strings(bytes);
    if values.is_empty() {
        Err(invalid_data(format!(
            "{description} compatible list at {} is empty or invalid",
            path.display()
        )))
    } else {
        Ok(values)
    }
}

fn parse_fdt_strings(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|value| !value.is_empty())
        .filter_map(|value| std::str::from_utf8(value).ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

fn select_fdtdir_dtb(fdtdir: &Path, compatibles: &[String]) -> Option<PathBuf> {
    fdtdir_candidate_paths(compatibles)
        .into_iter()
        .map(|relative| fdtdir.join(relative))
        .find(|path| path.is_file())
}

fn fdtdir_candidate_paths(compatibles: &[String]) -> Vec<PathBuf> {
    let compatible_names = compatibles
        .iter()
        .filter_map(|compatible| parse_compatible_name(compatible))
        .collect::<Vec<_>>();
    let mut paths = Vec::new();

    for (board_index, board) in compatible_names.iter().enumerate() {
        push_dtb_candidate_paths(&mut paths, board);
        for soc in compatible_names.iter().skip(board_index + 1) {
            push_unique_path(
                &mut paths,
                PathBuf::from(&soc.vendor)
                    .join(format!("{}-{}-{}.dtb", soc.name, board.vendor, board.name)),
            );
            push_unique_path(
                &mut paths,
                PathBuf::from(&soc.vendor).join(format!("{}-{}.dtb", soc.name, board.name)),
            );
            // ARM32 DTBs can retain the SoC vendor in the filename, whether
            // installed flat or copied with the vendor directory from the build.
            let filename = format!(
                "{}-{}-{}-{}.dtb",
                soc.vendor, soc.name, board.vendor, board.name
            );
            push_unique_path(&mut paths, PathBuf::from(&filename));
            push_unique_path(&mut paths, PathBuf::from(&soc.vendor).join(filename));
        }
    }

    paths
}

fn push_dtb_candidate_paths(paths: &mut Vec<PathBuf>, compatible: &CompatibleName) {
    push_unique_path(
        paths,
        PathBuf::from(&compatible.vendor).join(format!("{}.dtb", compatible.name)),
    );
    push_unique_path(paths, PathBuf::from(format!("{}.dtb", compatible.name)));
    push_unique_path(
        paths,
        PathBuf::from(format!("{},{}.dtb", compatible.vendor, compatible.name)),
    );
}

fn push_unique_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.iter().any(|existing| existing == &path) {
        paths.push(path);
    }
}

#[derive(Clone, Debug)]
struct CompatibleName {
    vendor: String,
    name: String,
}

fn parse_compatible_name(compatible: &str) -> Option<CompatibleName> {
    let (vendor, name) = compatible.split_once(',')?;
    let vendor = safe_dtb_name_part(vendor)?;
    let name = safe_dtb_name_part(name)?;
    Some(CompatibleName { vendor, name })
}

fn safe_dtb_name_part(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')))
    .then(|| value.to_string())
}

#[derive(Debug, Default)]
struct BlsSnippet {
    title: Option<String>,
    version: Option<String>,
    architecture: Option<String>,
    linux: Option<String>,
    initrds: Vec<String>,
    devicetree: Option<String>,
    fdtdirs: Vec<String>,
    options: Vec<String>,
}

impl BlsSnippet {
    fn requires_dtb(&self) -> bool {
        self.devicetree
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
            || self.fdtdirs.iter().any(|value| !value.trim().is_empty())
    }

    fn parse(text: &str) -> Self {
        let mut snippet = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            let Some(split) = line.find(char::is_whitespace) else {
                continue;
            };
            let key = &line[..split];
            let value = line[split..].trim();
            if value.is_empty() {
                continue;
            }

            match key {
                "title" => snippet.title = Some(value.to_string()),
                "version" => snippet.version = Some(value.to_string()),
                "architecture" => snippet.architecture = Some(value.to_string()),
                "linux" => snippet.linux = Some(value.to_string()),
                "initrd" => snippet.initrds.push(value.to_string()),
                "devicetree" | "fdt" | "fdtfile" => snippet.devicetree = Some(value.to_string()),
                "fdtdir" => snippet.fdtdirs.push(value.to_string()),
                "options" => snippet.options.push(value.to_string()),
                "machine-id" | "machine_id" | "sort-key" | "sort_key" | "efi"
                | "devicetree-overlay" | "devicetree_overlay" | "grub_class" | "grub_users"
                | "grub_hotkey" | "grub_arg" => {}
                _ => tracing::debug!(key, "ignoring unsupported BLS key"),
            }
        }
        snippet
    }
}

fn parse_grubenv_assignments(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (key, value) = line.split_once('=')?;
            let key = key.trim();
            if !is_grub_identifier(key) {
                return None;
            }
            Some((key.to_string(), value.trim().to_string()))
        })
        .collect()
}

fn parse_grub_set_assignments(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            let rest = line.strip_prefix("set")?;
            if !rest.starts_with(char::is_whitespace) {
                return None;
            }
            parse_key_value_assignment(rest.trim())
        })
        .collect()
}

fn parse_key_value_assignment(line: &str) -> Option<(String, String)> {
    if line.is_empty() || line.starts_with('#') {
        return None;
    }

    let (key, value) = line.split_once('=')?;
    let key = key.trim();
    if !is_grub_identifier(key) {
        return None;
    }
    Some((key.to_string(), parse_grub_value(value.trim())))
}

fn parse_grub_value(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }

    let mut chars = value.chars();
    let Some(quote @ ('\'' | '"')) = chars.next() else {
        return value
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_string();
    };

    let mut parsed = String::new();
    let mut escaped = false;
    for ch in chars {
        if escaped {
            parsed.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == quote {
            break;
        }
        parsed.push(ch);
    }
    parsed
}

fn is_grub_variable_key(key: &str) -> bool {
    GRUB_VARIABLE_KEYS.contains(&key)
}

fn is_grub_identifier(value: &str) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn expand_grub_vars(value: &str, variables: &HashMap<String, String>) -> String {
    let mut expanded = String::with_capacity(value.len());
    let mut chars = value.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        if ch != '$' {
            expanded.push(ch);
            continue;
        }

        let Some((var_start, next)) = chars.peek().copied() else {
            expanded.push('$');
            continue;
        };
        if next == '{' {
            chars.next();
            let name_start = var_start + next.len_utf8();
            let mut name_end = None;
            while let Some((index, ch)) = chars.peek().copied() {
                if ch == '}' {
                    name_end = Some(index);
                    chars.next();
                    break;
                }
                chars.next();
            }
            let Some(name_end) = name_end else {
                expanded.push_str(&value[var_start - 1..]);
                break;
            };
            let name = &value[name_start..name_end];
            push_grub_variable(
                &mut expanded,
                value,
                var_start - 1,
                name_end + 1,
                name,
                variables,
            );
            continue;
        }

        if !(next.is_ascii_alphabetic() || next == '_') {
            expanded.push('$');
            continue;
        }
        let name_start = var_start;
        let mut name_end = var_start + next.len_utf8();
        chars.next();
        while let Some((index, ch)) = chars.peek().copied() {
            if !(ch.is_ascii_alphanumeric() || ch == '_') {
                break;
            }
            name_end = index + ch.len_utf8();
            chars.next();
        }
        let name = &value[name_start..name_end];
        push_grub_variable(
            &mut expanded,
            value,
            name_start - 1,
            name_end,
            name,
            variables,
        );
    }
    expanded
}

fn push_grub_variable(
    output: &mut String,
    original: &str,
    token_start: usize,
    token_end: usize,
    name: &str,
    variables: &HashMap<String, String>,
) {
    if let Some(value) = variables.get(name) {
        output.push_str(value);
    } else if !GRUB_OPTIONAL_EMPTY_VARIABLES.contains(&name) {
        output.push_str(&original[token_start..token_end]);
    }
}

fn split_bls_words(value: &str) -> Vec<String> {
    value
        .split_whitespace()
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

fn boot_entry_id_matches(filename: &str, preferred: &str) -> bool {
    filename == preferred
        || filename
            .strip_suffix(".conf")
            .is_some_and(|stem| stem == preferred)
}

fn architecture_matches(value: Option<&str>) -> bool {
    architecture_matches_for_target(value, std::env::consts::ARCH)
}

fn architecture_matches_for_target(value: Option<&str>, target_arch: &str) -> bool {
    let Some(value) = value else {
        return true;
    };
    matches!(
        (target_arch, value.trim().to_ascii_lowercase().as_str()),
        ("arm", "arm") | ("aarch64", "aa64" | "aarch64" | "arm64")
    )
}

fn resolve_boot_path(root: &Path, value: &str) -> io::Result<PathBuf> {
    let value = value.trim();
    if value.is_empty() {
        return Err(invalid_data("empty boot path"));
    }

    let mut relative = PathBuf::new();
    for component in Path::new(value.trim_start_matches('/')).components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::RootDir => {}
            Component::ParentDir | Component::Prefix(_) => {
                return Err(invalid_data(format!("unsafe boot path {value:?}")));
            }
        }
    }
    if relative.as_os_str().is_empty() {
        return Err(invalid_data(format!("empty boot path {value:?}")));
    }

    Ok(root.join(relative))
}

fn compare_partition_candidates(
    left: &BootPartitionCandidate,
    right: &BootPartitionCandidate,
) -> Ordering {
    left.role
        .priority()
        .cmp(&right.role.priority())
        .then_with(|| left.removable.cmp(&right.removable))
        .then_with(|| left.disk.cmp(&right.disk))
        .then_with(|| left.partno.cmp(&right.partno))
}

fn compare_boot_entries(left: &BootEntry, right: &BootEntry) -> Ordering {
    left.role
        .priority()
        .cmp(&right.role.priority())
        .then_with(|| right.preferred.cmp(&left.preferred))
        .then_with(|| left.disk.cmp(&right.disk))
        .then_with(|| left.partition.cmp(&right.partition))
        .then_with(|| left.boot_order.cmp(&right.boot_order))
        .then_with(|| right.id.cmp(&left.id))
        .then_with(|| left.source.cmp(&right.source))
}

fn read_lba(file: &File, logical_block_size: u64, lba: u64) -> io::Result<Vec<u8>> {
    let offset = lba
        .checked_mul(logical_block_size)
        .ok_or_else(|| invalid_data("LBA offset overflows"))?;
    let mut block = vec![
        0;
        usize::try_from(logical_block_size).map_err(|_| {
            invalid_data("logical block size does not fit in memory")
        })?
    ];
    read_exact_at(file, &mut block, offset)?;
    Ok(block)
}

fn read_exact_at(file: &File, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buffer.is_empty() {
        let read = file.read_at(buffer, offset)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "block device ended early",
            ));
        }
        offset += read as u64;
        buffer = &mut buffer[read..];
    }
    Ok(())
}

fn read_u32_le(raw: &[u8], start: usize) -> io::Result<u32> {
    let bytes = raw
        .get(start..start + 4)
        .ok_or_else(|| invalid_data("u32 field exceeds record"))?;
    Ok(u32::from_le_bytes(
        bytes.try_into().expect("slice has length 4"),
    ))
}

fn read_u64_le(raw: &[u8], start: usize) -> io::Result<u64> {
    let bytes = raw
        .get(start..start + 8)
        .ok_or_else(|| invalid_data("u64 field exceeds record"))?;
    Ok(u64::from_le_bytes(
        bytes.try_into().expect("slice has length 8"),
    ))
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320u32 & mask);
        }
    }
    !crc
}

fn is_local_disk_name(name: &str) -> bool {
    !is_excluded_disk_name(name)
        && (name.starts_with("mmcblk")
            || name.starts_with("nvme")
            || name.starts_with("vd")
            || name.starts_with("xvd")
            || is_scsi_disk_like_name(name))
        && !name.contains("boot")
        && !name.contains("rpmb")
}

fn is_excluded_disk_name(name: &str) -> bool {
    name.starts_with("loop")
        || name.starts_with("ram")
        || name.starts_with("zram")
        || name.starts_with("dm-")
        || name.starts_with("md")
        || name.starts_with("sr")
}

fn is_scsi_disk_like_name(name: &str) -> bool {
    let Some(suffix) = name.strip_prefix("sd") else {
        return false;
    };
    !suffix.is_empty()
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
}

fn is_virtual_block(path: &Path) -> bool {
    fs::canonicalize(path)
        .map(|path| path.starts_with(PathBuf::from("/sys/devices/virtual/block")))
        .unwrap_or(false)
}

fn read_trimmed(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn uevent_value(path: impl AsRef<Path>, key: &str) -> Option<String> {
    let contents = fs::read_to_string(path).ok()?;
    contents.lines().find_map(|line| {
        let (line_key, value) = line.split_once('=')?;
        (line_key == key).then(|| value.to_string())
    })
}

fn cstring_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path contains NUL byte: {}", path.display()),
        )
    })
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn ext_mounts_disable_journal_recovery() {
        assert_eq!(mount_data_for_fstype("ext4"), Some("noload"));
        assert_eq!(mount_data_for_fstype("ext2"), Some("noload"));
        assert_eq!(mount_data_for_fstype("vfat"), None);
    }

    #[test]
    fn parses_minimal_bls_entry() {
        let snippet = BlsSnippet::parse(
            "title Test OS\nversion 1.2.3\nlinux /vmlinuz\ninitrd /initrd.img\nfdtdir /dtb\noptions root=UUID=abc quiet\n",
        );

        assert_eq!(snippet.title.as_deref(), Some("Test OS"));
        assert_eq!(snippet.version.as_deref(), Some("1.2.3"));
        assert_eq!(snippet.linux.as_deref(), Some("/vmlinuz"));
        assert_eq!(snippet.initrds, ["/initrd.img"]);
        assert_eq!(snippet.fdtdirs, ["/dtb"]);
        assert_eq!(snippet.options, ["root=UUID=abc quiet"]);
    }

    #[test]
    fn parses_bls_devicetree_aliases() {
        for key in ["devicetree", "fdt", "fdtfile"] {
            let snippet = BlsSnippet::parse(&format!("{key} /dtbs/board.dtb\n"));

            assert_eq!(snippet.devicetree.as_deref(), Some("/dtbs/board.dtb"));
            assert!(snippet.requires_dtb());
        }
    }

    #[test]
    fn bls_parser_ignores_unknown_keys() {
        let snippet = BlsSnippet::parse("linux /vmlinuz\nuki /EFI/Linux/test.efi\nfoo bar\n");

        assert_eq!(snippet.linux.as_deref(), Some("/vmlinuz"));
    }

    #[test]
    fn parses_mbr_xbootldr_partition() {
        let mut mbr = [0u8; 512];
        mbr[510..512].copy_from_slice(&MBR_SIGNATURE);
        let entry = MBR_PARTITION_TABLE_OFFSET + MBR_PARTITION_ENTRY_SIZE;
        mbr[entry + 4] = MBR_XBOOTLDR_TYPE;
        mbr[entry + 8..entry + 12].copy_from_slice(&2048u32.to_le_bytes());
        mbr[entry + 12..entry + 16].copy_from_slice(&4096u32.to_le_bytes());

        let entries = parse_mbr_boot_entries(&mbr, 8192).unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].partno, 2);
    }

    #[test]
    fn parses_extlinux_entry() {
        let config = ExtlinuxConfig::parse(
            "timeout 1\ndefault postmarketOS\nmenu title boot prev kernel\n\nlabel postmarketOS\n\tmenu label postmarketOS edge\n\tkernel /vmlinuz\n\tfdt /board.dtb\n\tinitrd /initramfs\n\tappend quiet splash\n",
        );

        assert_eq!(config.default.as_deref(), Some("postmarketOS"));
        assert_eq!(config.entries.len(), 1);
        let entry = &config.entries[0];
        assert_eq!(entry.label, "postmarketOS");
        assert_eq!(entry.menu_label.as_deref(), Some("postmarketOS edge"));
        assert_eq!(entry.kernel.as_deref(), Some("/vmlinuz"));
        assert_eq!(entry.fdt.as_deref(), Some("/board.dtb"));
        assert_eq!(entry.initrds, ["/initramfs"]);
        assert_eq!(entry.append, ["quiet splash"]);
    }

    #[test]
    fn parses_extlinux_comma_separated_initrds() {
        let config = ExtlinuxConfig::parse("label test\ninitrd /one.img,/two.img\n");

        assert_eq!(config.entries[0].initrds, ["/one.img", "/two.img"]);
    }

    #[test]
    fn boot_entry_order_prefers_extlinux_default() {
        let default = boot_entry_for_order("extlinux:default", 0);
        let fallback = boot_entry_for_order("extlinux:fallback", 1);

        assert_eq!(compare_boot_entries(&default, &fallback), Ordering::Less);
    }

    #[test]
    fn filters_nested_mbr_boot_entries() {
        let active_linux = mbr_entry(mbrman::BOOT_ACTIVE, 0x83, 2048, 1024);
        let inactive_linux = mbr_entry(mbrman::BOOT_INACTIVE, 0x83, 2048, 1024);
        let active_fat = mbr_entry(mbrman::BOOT_ACTIVE, 0x0c, 2048, 1024);

        assert!(is_nested_boot_entry(&active_linux));
        assert!(!is_nested_boot_entry(&inactive_linux));
        assert!(!is_nested_boot_entry(&active_fat));
    }

    #[test]
    fn validates_nested_mbr_extents() {
        let mbr = test_mbr(&[(1, 1, 4), (2, 5, 4)]);

        validate_mbr_extents(&mbr, 16).unwrap();
    }

    #[test]
    fn rejects_overlapping_nested_mbr_extents() {
        let mbr = test_mbr(&[(1, 1, 4), (2, 4, 4)]);

        let err = validate_mbr_extents(&mbr, 16).unwrap_err();

        assert!(err.to_string().contains("overlap"));
    }

    #[test]
    fn grubenv_parser_reads_plain_assignments() {
        let values = parse_grubenv_assignments(
            "# GRUB Environment Block\nsaved_entry=fedora-1\nkernelopts=root=UUID=abc ro quiet\nmenu_auto_hide=1\n###\n",
        );

        assert!(
            values
                .iter()
                .any(|(key, value)| key == "saved_entry" && value == "fedora-1")
        );
        assert!(
            values
                .iter()
                .any(|(key, value)| key == "kernelopts" && value == "root=UUID=abc ro quiet")
        );
    }

    #[test]
    fn grub_set_parser_reads_quoted_values() {
        let values = parse_grub_set_assignments(
            "set tuned_initrd=\"\"\nif [ -z \"${kernelopts}\" ]; then\n  set kernelopts=\"root=UUID=abc ro quiet\"\nfi\n",
        );

        assert!(
            values
                .iter()
                .any(|(key, value)| key == "tuned_initrd" && value.is_empty())
        );
        assert!(
            values
                .iter()
                .any(|(key, value)| key == "kernelopts" && value == "root=UUID=abc ro quiet")
        );
    }

    #[test]
    fn expands_grub_vars_and_preserves_unknown_options() {
        let mut variables = HashMap::new();
        variables.insert("kernelopts".to_string(), "root=UUID=abc ro".to_string());

        assert_eq!(
            expand_grub_vars("$kernelopts $tuned_params $unknown", &variables),
            "root=UUID=abc ro  $unknown"
        );
    }

    #[test]
    fn splits_expanded_initrd_words() {
        assert_eq!(
            split_bls_words("/initramfs.img  /tuned.img"),
            ["/initramfs.img", "/tuned.img"]
        );
    }

    #[test]
    fn fdtdir_candidates_prefer_board_specific_dtb() {
        let candidates =
            fdtdir_candidate_paths(&["oneplus,fajita".to_string(), "qcom,sdm845".to_string()]);
        let board = PathBuf::from("qcom").join("sdm845-oneplus-fajita.dtb");
        let generic = PathBuf::from("qcom").join("sdm845.dtb");
        let board_index = candidates.iter().position(|path| path == &board).unwrap();
        let generic_index = candidates.iter().position(|path| path == &generic).unwrap();

        assert!(board_index < generic_index);
    }

    #[test]
    fn selects_fdtdir_dtb_from_live_compatibles() {
        let root =
            std::env::temp_dir().join(format!("pocketboot-fdtdir-test-{}", std::process::id()));
        let qcom = root.join("qcom");
        let dtb = qcom.join("sdm845-oneplus-fajita.dtb");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&qcom).unwrap();
        File::create(&dtb).unwrap();
        for fallback in [
            "qcom/sdm845-fajita.dtb",
            "qcom-sdm845-oneplus-fajita.dtb",
            "qcom/qcom-sdm845-oneplus-fajita.dtb",
            "qcom/sdm845.dtb",
        ] {
            File::create(root.join(fallback)).unwrap();
        }

        assert_eq!(
            select_fdtdir_dtb(
                &root,
                &["oneplus,fajita".to_string(), "qcom,sdm845".to_string()]
            ),
            Some(dtb)
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn selects_arm32_fdtdir_dtb_from_flat_tree() {
        assert_selects_arm32_fdtdir_dtb("flat", "qcom-msm8960-samsung-expressatt.dtb");
    }

    #[test]
    fn selects_arm32_fdtdir_dtb_from_unflattened_tree() {
        assert_selects_arm32_fdtdir_dtb("unflattened", "qcom/qcom-msm8960-samsung-expressatt.dtb");
    }

    fn assert_selects_arm32_fdtdir_dtb(layout: &str, relative_dtb: &str) {
        let root = std::env::temp_dir().join(format!(
            "pocketboot-arm32-fdtdir-{layout}-test-{}",
            std::process::id()
        ));
        let dtb = root.join(relative_dtb);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("qcom")).unwrap();
        File::create(&dtb).unwrap();
        // A generic SoC DTB or another board must not hide the board+SoC match.
        File::create(root.join("qcom/msm8960.dtb")).unwrap();
        File::create(root.join("qcom-msm8960-samsung-ks02.dtb")).unwrap();

        assert_eq!(
            select_fdtdir_dtb(
                &root,
                &["samsung,expressatt".to_string(), "qcom,msm8960".to_string()]
            ),
            Some(dtb)
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn packaged_mainline_identity_selects_crosshatch_dtb_despite_abl_root_identity() {
        let root = std::env::temp_dir().join(format!(
            "pocketboot-mainline-identity-test-{}",
            std::process::id()
        ));
        let identity = root.join("pocketboot,mainline-compatible");
        let live = root.join("compatible");
        let fdtdir = root.join("dtbs");
        let dtb = fdtdir.join("qcom/sdm845-google-crosshatch.dtb");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(dtb.parent().unwrap()).unwrap();
        fs::write(&identity, b"google,crosshatch\0qcom,sdm845\0").unwrap();
        fs::write(&live, b"google,b1c1-sdm845\0qcom,sdm845\0").unwrap();
        File::create(&dtb).unwrap();

        let compatibles = read_fdt_compatibles_from(&identity, &live).unwrap();
        assert_eq!(compatibles, ["google,crosshatch", "qcom,sdm845"]);
        assert_eq!(select_fdtdir_dtb(&fdtdir, &compatibles), Some(dtb));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn live_compatible_remains_the_fallback_when_identity_is_absent() {
        let root = std::env::temp_dir().join(format!(
            "pocketboot-mainline-fallback-test-{}",
            std::process::id()
        ));
        let identity = root.join("missing-mainline-compatible");
        let live = root.join("compatible");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(&live, b"oneplus,fajita\0qcom,sdm845\0").unwrap();

        assert_eq!(
            read_fdt_compatibles_from(&identity, &live).unwrap(),
            ["oneplus,fajita", "qcom,sdm845"]
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn malformed_present_mainline_identity_fails_closed() {
        let root = std::env::temp_dir().join(format!(
            "pocketboot-mainline-malformed-test-{}",
            std::process::id()
        ));
        let identity = root.join("pocketboot,mainline-compatible");
        let live = root.join("compatible");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(&identity, b"google,crosshatch").unwrap();
        fs::write(&live, b"google,b1c1-sdm845\0qcom,sdm845\0").unwrap();

        let error = read_fdt_compatibles_from(&identity, &live).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("not NUL-terminated"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn saved_entry_matches_bls_stem() {
        assert!(boot_entry_id_matches(
            "fb0ef46ea7c8465cb1cad9c0db16b643-7.1.0.conf",
            "fb0ef46ea7c8465cb1cad9c0db16b643-7.1.0"
        ));
        assert!(boot_entry_id_matches("entry.conf", "entry.conf"));
        assert!(!boot_entry_id_matches("entry.conf", "other"));
    }

    #[test]
    fn saved_entry_wins_when_next_entry_is_empty() {
        let mut context = BlsContext::default();
        context
            .variables
            .insert("next_entry".to_string(), String::new());
        context
            .variables
            .insert("saved_entry".to_string(), "fedora-1".to_string());

        assert_eq!(context.preferred_entry(), Some("fedora-1"));
    }

    #[test]
    fn resolves_partition_absolute_paths_under_root() {
        let path = resolve_boot_path(Path::new("/mnt/boot"), "/loader/entries/../bad");

        assert!(path.is_err());
        assert_eq!(
            resolve_boot_path(Path::new("/mnt/boot"), "/vmlinuz")
                .unwrap()
                .as_path(),
            Path::new("/mnt/boot/vmlinuz")
        );
    }

    #[test]
    fn recognizes_arm64_architecture_names() {
        assert!(architecture_matches_for_target(None, "aarch64"));
        for value in ["aa64", "AA64", "aarch64", "arm64", " ARM64 "] {
            assert!(architecture_matches_for_target(Some(value), "aarch64"));
        }
        for value in ["arm", "x64", ""] {
            assert!(!architecture_matches_for_target(Some(value), "aarch64"));
        }
    }

    #[test]
    fn recognizes_arm32_architecture_name() {
        assert!(architecture_matches_for_target(None, "arm"));
        for value in ["arm", "ARM", " arm "] {
            assert!(architecture_matches_for_target(Some(value), "arm"));
        }
        for value in ["aa64", "aarch64", "arm64", "x64", ""] {
            assert!(!architecture_matches_for_target(Some(value), "arm"));
        }
    }

    #[test]
    fn architecture_matching_uses_the_build_target() {
        assert!(architecture_matches(None));
        assert_eq!(architecture_matches(Some("arm")), cfg!(target_arch = "arm"));
        for value in ["aa64", "aarch64", "arm64"] {
            assert_eq!(
                architecture_matches(Some(value)),
                cfg!(target_arch = "aarch64")
            );
        }
        assert!(architecture_matches_for_target(None, "x86_64"));
        for value in ["arm", "aa64", "aarch64", "arm64"] {
            assert!(!architecture_matches_for_target(Some(value), "x86_64"));
        }
    }

    #[test]
    fn crc32_matches_gpt_known_value() {
        assert_eq!(crc32_ieee(b"123456789"), 0xcbf4_3926);
    }

    fn boot_entry_for_order(id: &str, boot_order: u32) -> BootEntry {
        BootEntry {
            id: id.to_string(),
            title: None,
            version: None,
            architecture: None,
            source: PathBuf::from("/boot/extlinux/extlinux.conf"),
            role: BootPartitionRole::Nested,
            disk: "sda".to_string(),
            partition: "sda28p1".to_string(),
            preferred: false,
            mount: MountedPartition {
                root: PathBuf::from("/boot"),
                fstype: "ext4",
                dev_path: PathBuf::from("/dev/loop0"),
                loop_backing: None,
            },
            linux: PathBuf::from("/boot/vmlinuz"),
            initrds: Vec::new(),
            dtb: None,
            options: Vec::new(),
            boot_order,
        }
    }

    fn mbr_entry(boot: u8, sys: u8, starting_lba: u32, sectors: u32) -> mbrman::MBRPartitionEntry {
        mbrman::MBRPartitionEntry {
            boot,
            first_chs: mbrman::CHS::empty(),
            sys,
            last_chs: mbrman::CHS::empty(),
            starting_lba,
            sectors,
        }
    }

    fn test_mbr(entries: &[(usize, u32, u32)]) -> mbrman::MBR {
        let mut image = Cursor::new(vec![0; 64 * 512]);
        let mut mbr = mbrman::MBR::new_from(&mut image, 512, [0x12, 0x34, 0x56, 0x78]).unwrap();
        for (index, starting_lba, sectors) in entries {
            mbr[*index] = mbr_entry(mbrman::BOOT_INACTIVE, 0x83, *starting_lba, *sectors);
        }
        mbr
    }
}
