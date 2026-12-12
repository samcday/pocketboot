use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Seek, Write},
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::Result;

use super::{
    FeatureSet, ensure_file, feature_set, is_bare_command_name, parallel_jobs, path_command_exists,
    prepend_compiler_cache_wrappers, run_command, target_dir, workspace_root,
};

const BUSYBOX_RECIPE_VERSION: u32 = 5;
const BUSYBOX_EDITING_MAX_LEN: u32 = 4096;
const BUSYBOX_DOWNLOADS_URL: &str = "https://busybox.net/downloads/";
const BUSYBOX_MIRROR_URL: &str = "https://sources.buildroot.net/busybox/";
// Only used when the latest release cannot be looked up.
const BUSYBOX_FALLBACK_VERSION: &str = "1.38.0";
const BUSYBOX_FALLBACK_SHA256: &str =
    "34f9ea6ff8636f2c9241153b9114eefa9e65674a45318ae1ef95bb5f31c53bb2";

#[derive(Debug)]
struct BusyBoxRelease {
    version: String,
    sha256: String,
}

impl BusyBoxRelease {
    fn archive_name(&self) -> String {
        format!("busybox-{}.tar.bz2", self.version)
    }
}

#[derive(clap::Args, Debug)]
pub(crate) struct BusyBoxArgs {
    #[arg(long, default_value_t = super::cpio::DEFAULT_TARGET.to_string())]
    target: String,
    #[arg(long, value_name = "FEATURES")]
    features: Vec<String>,
}

#[derive(Debug)]
struct BusyBoxPaths {
    source_parent: PathBuf,
    source: PathBuf,
    build: PathBuf,
    install: PathBuf,
    installed_binary: PathBuf,
    stamp: PathBuf,
}

#[derive(Debug)]
pub(super) struct BusyBoxInstall {
    pub(super) root: PathBuf,
    pub(super) binary: PathBuf,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct BusyBoxStamp {
    input: StampInput,
    output: StampOutput,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct StampInput {
    recipe_version: u32,
    busybox_version: String,
    archive_sha256: String,
    source_url: String,
    target: String,
    features: Vec<String>,
    env: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct StampOutput {
    tree_sha256: String,
    binary_sha256: String,
    binary_len: u64,
}

impl BusyBoxPaths {
    fn new(target_dir: &Path, version: &str, target: &str, features: &FeatureSet) -> Self {
        let root = target_dir.join("busybox");
        let variant = feature_variant(features);
        let cache_name = format!("{target}-{variant}");
        let install = root.join(format!("install-{version}-{cache_name}"));

        Self {
            source_parent: root.join("src"),
            source: root.join("src").join(format!("busybox-{version}")),
            build: root.join(format!("build-{version}-{cache_name}")),
            installed_binary: install.join("bin/busybox"),
            install,
            stamp: root.join("stamps").join(format!("{cache_name}.toml")),
        }
    }
}

pub(crate) fn run(args: BusyBoxArgs) -> Result<()> {
    busybox(args)
}

fn busybox(args: BusyBoxArgs) -> Result<()> {
    let workspace_root = workspace_root()?;
    let target_dir = target_dir(&workspace_root);
    let features = feature_set(&args.features)?;
    let install = build(&target_dir, &args.target, &features)?;
    println!("install {}", install.root.display());
    println!(
        "busybox {} ({} bytes)",
        install.binary.display(),
        fs::metadata(&install.binary)
            .map_err(|err| format!("stat {}: {err}", install.binary.display()))?
            .len()
    );
    Ok(())
}

pub(super) fn build(
    target_dir: &Path,
    target: &str,
    features: &FeatureSet,
) -> Result<BusyBoxInstall> {
    let release = busybox_release();
    let paths = BusyBoxPaths::new(target_dir, &release.version, target, features);
    let input = stamp_input(&release, target, features);

    if cache_hit(&paths, &input)? {
        return Ok(BusyBoxInstall {
            root: paths.install,
            binary: paths.installed_binary,
        });
    }

    let archive = open_busybox_archive(&release)?;
    ensure_busybox_source(archive, &paths.source_parent, &paths.source)?;

    fs::create_dir_all(&paths.build)
        .map_err(|err| format!("create {}: {err}", paths.build.display()))?;
    ensure_busybox_toolchain(&paths.build, target)?;
    run_busybox_make_quiet(
        &paths.source,
        &paths.build,
        target,
        &["allnoconfig"],
        "make busybox allnoconfig",
    )?;
    configure_busybox(&paths.build.join(".config"), features)?;
    run_busybox_oldconfig(&paths.source, &paths.build, target)?;
    run_busybox_make(
        &paths.source,
        &paths.build,
        target,
        &[&format!("-j{}", parallel_jobs()), "busybox"],
    )?;

    let binary = paths.build.join("busybox");
    ensure_file(&binary, "busybox binary")?;
    strip_busybox(&binary, target)?;

    if paths.install.exists() {
        fs::remove_dir_all(&paths.install)
            .map_err(|err| format!("remove {}: {err}", paths.install.display()))?;
    }
    fs::create_dir_all(&paths.install)
        .map_err(|err| format!("create {}: {err}", paths.install.display()))?;
    run_busybox_make(
        &paths.source,
        &paths.build,
        target,
        &[
            &format!("CONFIG_PREFIX={}", paths.install.display()),
            "install",
        ],
    )?;

    ensure_file(&paths.installed_binary, "installed busybox binary")?;
    write_stamp(
        &paths.stamp,
        &input,
        &paths.install,
        &paths.installed_binary,
    )?;

    Ok(BusyBoxInstall {
        root: paths.install,
        binary: paths.installed_binary,
    })
}

fn cache_hit(paths: &BusyBoxPaths, input: &StampInput) -> Result<bool> {
    let contents = match fs::read_to_string(&paths.stamp) {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(format!("read {}: {err}", paths.stamp.display())),
    };
    let Ok(stamp) = toml::from_str::<BusyBoxStamp>(&contents) else {
        return Ok(false);
    };
    if stamp.input != *input || !paths.install.is_dir() || !paths.installed_binary.is_file() {
        return Ok(false);
    }

    let Ok(output) = output_stamp(&paths.install, &paths.installed_binary) else {
        return Ok(false);
    };
    Ok(stamp.output == output)
}

fn write_stamp(path: &Path, input: &StampInput, install: &Path, binary: &Path) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|err| format!("create {}: {err}", parent.display()))?;
    }
    let stamp = BusyBoxStamp {
        input: input.clone(),
        output: output_stamp(install, binary)?,
    };
    let contents =
        toml::to_string_pretty(&stamp).map_err(|err| format!("encode busybox stamp: {err}"))?;
    fs::write(path, contents).map_err(|err| format!("write {}: {err}", path.display()))
}

fn stamp_input(release: &BusyBoxRelease, target: &str, features: &FeatureSet) -> StampInput {
    StampInput {
        recipe_version: BUSYBOX_RECIPE_VERSION,
        busybox_version: release.version.clone(),
        archive_sha256: release.sha256.clone(),
        source_url: format!("{BUSYBOX_DOWNLOADS_URL}{}", release.archive_name()),
        target: target.to_string(),
        features: feature_values(features),
        env: stamp_env(),
    }
}

fn stamp_env() -> BTreeMap<String, String> {
    [
        "MAKE",
        "BUSYBOX_CC",
        "BUSYBOX_CFLAGS",
        "BUSYBOX_CROSS_COMPILE",
        "BUSYBOX_STRIP",
        "CROSS_COMPILE",
    ]
    .into_iter()
    .filter_map(|name| {
        env::var_os(name).map(|value| (name.to_string(), value.to_string_lossy().into_owned()))
    })
    .collect()
}

fn output_stamp(install: &Path, binary: &Path) -> Result<StampOutput> {
    let binary_len = fs::metadata(binary)
        .map_err(|err| format!("stat {}: {err}", binary.display()))?
        .len();
    Ok(StampOutput {
        tree_sha256: hash_install_tree(install)?,
        binary_sha256: hash_file(binary)?,
        binary_len,
    })
}

fn feature_variant(features: &FeatureSet) -> String {
    let values = feature_values(features);
    let label = if values.is_empty() {
        "default".to_string()
    } else {
        values.join("+")
    };
    let label = label
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();

    let mut hasher = Sha256::new();
    if values.is_empty() {
        update_hash_field(&mut hasher, b"default");
    } else {
        for value in values {
            update_hash_field(&mut hasher, value.as_bytes());
        }
    }
    let digest = format!("{:x}", hasher.finalize());
    format!("{label}-{}", &digest[..12])
}

fn feature_values(features: &FeatureSet) -> Vec<String> {
    let mut values = features.values().to_vec();
    values.sort();
    values
}

fn hash_install_tree(root: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    hash_tree_dir(root, root, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn hash_tree_dir(root: &Path, dir: &Path, hasher: &mut Sha256) -> Result<()> {
    let mut entries = fs::read_dir(dir)
        .map_err(|err| format!("read directory {}: {err}", dir.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|err| format!("read directory entry under {}: {err}", dir.display()))?;
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let path = entry.path();
        let relative = path.strip_prefix(root).map_err(|err| {
            format!(
                "strip {} prefix from {}: {err}",
                root.display(),
                path.display()
            )
        })?;
        let metadata =
            fs::symlink_metadata(&path).map_err(|err| format!("stat {}: {err}", path.display()))?;
        let mode = metadata.permissions().mode() & 0o7777;
        let file_type = metadata.file_type();

        update_hash_field(hasher, relative.as_os_str().as_bytes());
        hasher.update(mode.to_le_bytes());
        if file_type.is_dir() {
            hasher.update(b"dir");
            hash_tree_dir(root, &path, hasher)?;
        } else if file_type.is_symlink() {
            hasher.update(b"symlink");
            let target = fs::read_link(&path)
                .map_err(|err| format!("readlink {}: {err}", path.display()))?;
            update_hash_field(hasher, target.as_os_str().as_bytes());
        } else if file_type.is_file() {
            hasher.update(b"file");
            hash_file_into(&path, hasher)?;
        } else {
            return Err(format!(
                "unsupported file type in busybox install tree: {}",
                path.display()
            ));
        }
    }
    Ok(())
}

fn hash_file(path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    hash_file_into(path, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn hash_file_into(path: &Path, hasher: &mut Sha256) -> Result<()> {
    let mut file = File::open(path).map_err(|err| format!("open {}: {err}", path.display()))?;
    io::copy(&mut file, hasher)
        .map(|_| ())
        .map_err(|err| format!("read {}: {err}", path.display()))
}

fn update_hash_field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn download_cache() -> Result<cached_path::CacheBuilder> {
    let root = dirs::cache_dir().ok_or("cannot locate download cache")?;
    Ok(cached_path::Cache::builder()
        .dir(root.join("pocketboot/downloads"))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60)))
}

fn build_download_cache(builder: cached_path::CacheBuilder) -> Result<cached_path::Cache> {
    builder
        .build()
        .map_err(|err| format!("create BusyBox download cache: {err}"))
}

/// Cache for files that never change once published.
fn release_cache() -> Result<cached_path::Cache> {
    build_download_cache(download_cache()?.freshness_lifetime(u64::MAX))
}

fn fetch_release_listing() -> Result<PathBuf> {
    let url = BUSYBOX_DOWNLOADS_URL;
    build_download_cache(download_cache()?)?
        .cached_path_with_options(url, &cached_path::Options::default().force())
        .or_else(|err| {
            eprintln!("fetch {url}: {err}, using the last fetched release list");
            build_download_cache(download_cache()?.offline(true))?
                .cached_path(url)
                .map_err(|err| format!("fetch {url}: {err}"))
        })
}

fn latest_listed_version(listing: &str) -> Option<&str> {
    listing
        .split("href=\"busybox-")
        .filter_map(|link| link.split_once(".tar.bz2\""))
        .filter_map(|(version, _)| {
            let numbers: Option<Vec<u32>> =
                version.split('.').map(|part| part.parse().ok()).collect();
            Some((numbers?, version))
        })
        .max()
        .map(|(_, version)| version)
}

fn latest_busybox_release() -> Result<BusyBoxRelease> {
    let path = fetch_release_listing()?;
    let listing =
        fs::read_to_string(&path).map_err(|err| format!("read {}: {err}", path.display()))?;
    let version = latest_listed_version(&listing)
        .ok_or_else(|| format!("no BusyBox release listed at {BUSYBOX_DOWNLOADS_URL}"))?
        .to_string();

    let url = format!("{BUSYBOX_DOWNLOADS_URL}busybox-{version}.tar.bz2.sha256");
    let path = release_cache()?
        .cached_path(&url)
        .map_err(|err| format!("fetch {url}: {err}"))?;
    let checksums =
        fs::read_to_string(&path).map_err(|err| format!("read {}: {err}", path.display()))?;
    let sha256 = checksums
        .split_whitespace()
        .next()
        .filter(|sum| sum.len() == 64 && sum.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| format!("no SHA-256 in {url}"))?
        .to_string();

    Ok(BusyBoxRelease { version, sha256 })
}

fn busybox_release() -> BusyBoxRelease {
    latest_busybox_release().unwrap_or_else(|err| {
        eprintln!("{err}, using BusyBox {BUSYBOX_FALLBACK_VERSION}");
        BusyBoxRelease {
            version: BUSYBOX_FALLBACK_VERSION.to_string(),
            sha256: BUSYBOX_FALLBACK_SHA256.to_string(),
        }
    })
}

fn open_busybox_archive(release: &BusyBoxRelease) -> Result<File> {
    let cache = release_cache()?;
    let name = release.archive_name();
    let url = format!("{BUSYBOX_DOWNLOADS_URL}{name}");
    open_verified_archive(&cache, &url, &release.sha256).or_else(|err| {
        eprintln!("{err}, trying the mirror");
        let url = format!("{BUSYBOX_MIRROR_URL}{name}");
        open_verified_archive(&cache, &url, &release.sha256)
    })
}

fn open_verified_archive(cache: &cached_path::Cache, url: &str, sha256: &str) -> Result<File> {
    let mut options = cached_path::Options::default().subdir(sha256);
    loop {
        let path = cache
            .cached_path_with_options(url, &options)
            .map_err(|err| format!("fetch {url}: {err}"))?;
        let mut archive =
            File::open(&path).map_err(|err| format!("open {}: {err}", path.display()))?;
        let mut hasher = Sha256::new();
        io::copy(&mut archive, &mut hasher)
            .map_err(|err| format!("hash {}: {err}", path.display()))?;
        let actual = format!("{:x}", hasher.finalize());
        if actual == sha256 {
            archive
                .rewind()
                .map_err(|err| format!("rewind {}: {err}", path.display()))?;
            return Ok(archive);
        }
        if options.force {
            return Err(format!(
                "archive checksum mismatch for {url}: expected {sha256}, got {actual}"
            ));
        }
        // Repair a corrupt cache entry once; never use bytes that fail verification.
        options = options.force();
    }
}

fn ensure_busybox_source(archive: File, source_parent: &Path, source: &Path) -> Result<()> {
    if source.is_dir() {
        return Ok(());
    }

    fs::create_dir_all(source_parent)
        .map_err(|err| format!("create {}: {err}", source_parent.display()))?;
    let mut command = Command::new("tar");
    command
        .arg("-xjf")
        .arg("-")
        .arg("-C")
        .arg(source_parent)
        .stdin(Stdio::from(archive));
    run_command(command, "extract busybox")?;
    if source.is_dir() {
        Ok(())
    } else {
        Err(format!(
            "busybox source was not extracted: {}",
            source.display()
        ))
    }
}

fn configure_busybox(config: &Path, features: &FeatureSet) -> Result<()> {
    const ENABLED: &[&str] = &[
        "STATIC",
        "LFS",
        "FEATURE_INSTALLER",
        "INSTALL_APPLET_SYMLINKS",
        "ASH",
        "SH_IS_ASH",
        "ASH_OPTIMIZE_FOR_SIZE",
        "ASH_BASH_COMPAT",
        "ASH_JOB_CONTROL",
        "ASH_ALIAS",
        "ASH_EXPAND_PRMT",
        "ASH_ECHO",
        "ASH_PRINTF",
        "ASH_TEST",
        "ASH_GETOPTS",
        "ASH_CMDCMD",
        "CTTYHACK",
        "FEATURE_SH_MATH",
        "FEATURE_SH_STANDALONE",
        "FEATURE_SH_NOFORK",
        "FEATURE_EDITING",
        "FEATURE_EDITING_WINCH",
        "FEATURE_EDITING_FANCY_PROMPT",
        "FEATURE_PREFER_APPLETS",
        "BUSYBOX",
        "CAT",
        "CLEAR",
        "CHMOD",
        "CHOWN",
        "CP",
        "CUT",
        "DATE",
        "DD",
        "DF",
        "DIRNAME",
        "DMESG",
        "DU",
        "ECHO",
        "ENV",
        "FALSE",
        "FIND",
        "FREE",
        "GREP",
        "EGREP",
        "FGREP",
        "GETTY",
        "HEAD",
        "HEXDUMP",
        "ID",
        "KILL",
        "LN",
        "LOSETUP",
        "LS",
        "LSUSB",
        "MKDIR",
        "MKNOD",
        "MKTEMP",
        "MORE",
        "MOUNT",
        "MOUNTPOINT",
        "MV",
        "PIDOF",
        "PRINTENV",
        "PRINTF",
        "PS",
        "PWD",
        "READLINK",
        "REALPATH",
        "REBOOT",
        "RESET",
        "RM",
        "RMDIR",
        "SED",
        "SETSID",
        "SLEEP",
        "SORT",
        "STAT",
        "STTY",
        "STRINGS",
        "SYNC",
        "TAIL",
        "TAR",
        "TEE",
        "TEST",
        "TEST1",
        "TEST2",
        "TIMEOUT",
        "TOUCH",
        "TR",
        "TRUE",
        "UMOUNT",
        "UNAME",
        "UNIQ",
        "WATCH",
        "WC",
        "WHOAMI",
        "XARGS",
        "BLKDISCARD",
        "BLKID",
        "BLOCKDEV",
        "FDISK",
        "FEATURE_FDISK_WRITABLE",
        "FEATURE_GPT_LABEL",
        "FSTRIM",
        "LSBLK",
        "MKDOSFS",
        "MKFS_VFAT",
        "MKSWAP",
        "SWAPON",
        "SWAPOFF",
        "FEATURE_MOUNT_FLAGS",
        "FEATURE_MOUNT_FSTAB",
        "FEATURE_MOUNT_LABEL",
        "FEATURE_MOUNT_LOOP",
        "FEATURE_MOUNT_LOOP_CREATE",
        "FEATURE_VOLUMEID_EXT",
        "FEATURE_VOLUMEID_FAT",
        "FEATURE_VOLUMEID_F2FS",
        "FEATURE_VOLUMEID_LINUXSWAP",
        "FEATURE_VOLUMEID_SQUASHFS",
    ];
    const DISABLED: &[&str] = &["HUSH", "SH_IS_HUSH", "SH_IS_NONE", "BASH_IS_ASH"];

    let mut contents = fs::read_to_string(config)
        .map_err(|err| format!("read busybox config {}: {err}", config.display()))?;
    for name in ENABLED {
        set_kconfig_bool(&mut contents, name, true);
    }
    if features.contains("qemu") {
        for name in ["IFCONFIG", "FEATURE_IFCONFIG_STATUS"] {
            set_kconfig_bool(&mut contents, name, true);
        }
    }
    for name in DISABLED {
        set_kconfig_bool(&mut contents, name, false);
    }
    set_kconfig_string(&mut contents, "BUSYBOX_EXEC_PATH", "/bin/busybox");
    set_kconfig_string(&mut contents, "PREFIX", "./_install");
    set_kconfig_string(&mut contents, "CROSS_COMPILER_PREFIX", "");
    set_kconfig_int(
        &mut contents,
        "FEATURE_EDITING_MAX_LEN",
        BUSYBOX_EDITING_MAX_LEN,
    );
    set_kconfig_int(&mut contents, "FEATURE_EDITING_HISTORY", 64);
    fs::write(config, contents)
        .map_err(|err| format!("write busybox config {}: {err}", config.display()))
}

fn set_kconfig_bool(contents: &mut String, name: &str, enabled: bool) {
    let enabled_line = format!("CONFIG_{name}=y");
    let disabled_line = format!("# CONFIG_{name} is not set");
    let mut found = false;
    let mut lines = Vec::new();
    for line in contents.lines() {
        if line == enabled_line || line == disabled_line {
            found = true;
            lines.push(if enabled {
                enabled_line.clone()
            } else {
                disabled_line.clone()
            });
        } else {
            lines.push(line.to_string());
        }
    }
    if !found {
        lines.push(if enabled { enabled_line } else { disabled_line });
    }
    *contents = lines.join("\n");
    contents.push('\n');
}

fn set_kconfig_string(contents: &mut String, name: &str, value: &str) {
    let prefix = format!("CONFIG_{name}=");
    let line = format!("CONFIG_{name}=\"{value}\"");
    let mut found = false;
    let mut lines = Vec::new();
    for existing in contents.lines() {
        if existing.starts_with(&prefix) || existing == format!("# CONFIG_{name} is not set") {
            found = true;
            lines.push(line.clone());
        } else {
            lines.push(existing.to_string());
        }
    }
    if !found {
        lines.push(line);
    }
    *contents = lines.join("\n");
    contents.push('\n');
}

fn set_kconfig_int(contents: &mut String, name: &str, value: u32) {
    let prefix = format!("CONFIG_{name}=");
    let line = format!("CONFIG_{name}={value}");
    let mut found = false;
    let mut lines = Vec::new();
    for existing in contents.lines() {
        if existing.starts_with(&prefix) || existing == format!("# CONFIG_{name} is not set") {
            found = true;
            lines.push(line.clone());
        } else {
            lines.push(existing.to_string());
        }
    }
    if !found {
        lines.push(line);
    }
    *contents = lines.join("\n");
    contents.push('\n');
}

fn run_busybox_make(source: &Path, build: &Path, target: &str, args: &[&str]) -> Result<()> {
    let mut command = busybox_make_command(source, build, target)?;
    command.stdin(Stdio::null());
    command.args(args);
    run_command(command, "make busybox")
}

fn run_busybox_make_quiet(
    source: &Path,
    build: &Path,
    target: &str,
    args: &[&str],
    action: &str,
) -> Result<()> {
    let mut command = busybox_make_command(source, build, target)?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args(args);
    let output = command
        .output()
        .map_err(|err| format!("spawn {action}: {err}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(command_output_error(action, &output))
    }
}

fn run_busybox_oldconfig(source: &Path, build: &Path, target: &str) -> Result<()> {
    let mut command = busybox_make_command(source, build, target)?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .arg("oldconfig");

    let mut child = command
        .spawn()
        .map_err(|err| format!("spawn make busybox oldconfig: {err}"))?;
    if let Some(mut stdin) = child.stdin.take()
        && let Err(err) = stdin.write_all(&[b'\n'; 4096])
        && err.kind() != std::io::ErrorKind::BrokenPipe
    {
        return Err(format!("write busybox oldconfig defaults: {err}"));
    }
    let output = child
        .wait_with_output()
        .map_err(|err| format!("wait for busybox oldconfig: {err}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(command_output_error("make busybox oldconfig", &output))
    }
}

fn command_output_error(action: &str, output: &std::process::Output) -> String {
    format!(
        "{action} failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn busybox_make_command(source: &Path, build: &Path, target: &str) -> Result<Command> {
    let mut command = Command::new(env::var_os("MAKE").unwrap_or_else(|| "make".into()));
    command
        .current_dir(source)
        .env("CROSS_COMPILE", busybox_cross_compile(target))
        .arg(format!("O={}", build.display()))
        .arg({
            let mut value = OsString::from("CC=");
            value.push(busybox_cc(target));
            value
        });
    if let Some(cflags) = busybox_cflags(target) {
        command.arg({
            let mut value = OsString::from("EXTRA_CFLAGS=");
            value.push(cflags);
            value
        });
    }
    // Cache BusyBox C compilations through the same wrapper machinery the
    // kernel build uses. Without CCACHE_DIR or SCCACHE_DIR this leaves the
    // command untouched.
    prepend_compiler_cache_wrappers(&mut command, build, &busybox_extra_cache_compilers(target))?;
    Ok(command)
}

/// BusyBox-specific compiler names to wrap beyond the shared defaults: the
/// compiler commands this target's build will invoke, when they are bare
/// names. Explicit absolute selections stay unwrapped bypasses, exactly as
/// supplied.
fn busybox_extra_cache_compilers(target: &str) -> Vec<String> {
    busybox_extra_compiler_names(&busybox_cc(target), &busybox_cross_compile(target))
}

fn busybox_extra_compiler_names(cc: &OsStr, cross_compile: &OsStr) -> Vec<String> {
    let mut prefixed_gcc = cross_compile.to_os_string();
    prefixed_gcc.push("gcc");
    let mut names = Vec::new();
    for compiler in [cc.to_os_string(), prefixed_gcc] {
        if !is_bare_command_name(&compiler) {
            continue;
        }
        let Some(name) = compiler.to_str() else {
            continue;
        };
        if !names.iter().any(|existing| existing == name) {
            names.push(name.to_string());
        }
    }
    names
}

fn ensure_busybox_toolchain(build: &Path, target: &str) -> Result<()> {
    let source = build.join("toolchain-check.c");
    let output = build.join("toolchain-check");
    fs::write(
        &source,
        "#include <byteswap.h>\n#include <linux/fs.h>\n#include <linux/version.h>\n#include <sys/types.h>\nint main(void) { return bswap_32(0x12345678) == 0 ? 1 : 0; }\n",
    )
    .map_err(|err| format!("write {}: {err}", source.display()))?;

    let compiler = busybox_cc(target);
    let cflags = busybox_cflag_args(target)
        .map_err(|err| busybox_toolchain_error(target, &compiler, err))?;
    let mut command = Command::new(&compiler);
    command
        .arg("-Os")
        .arg("-static")
        .args(cflags)
        .arg(&source)
        .arg("-o")
        .arg(&output);
    // Probe through the same wrapper PATH that make receives, so the check
    // exercises the compiler invocation the build actually runs.
    prepend_compiler_cache_wrappers(&mut command, build, &busybox_extra_cache_compilers(target))?;

    let status = command.status().map_err(|err| {
        busybox_toolchain_error(target, &compiler, format!("run compiler: {err}"))
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(busybox_toolchain_error(
            target,
            &compiler,
            format!("compiler check failed with {status}"),
        ))
    }
}

fn busybox_toolchain_error(target: &str, compiler: &OsString, reason: impl AsRef<str>) -> String {
    format!(
        "BusyBox requires a static libc-capable target C compiler for {target}; \
         tried {}; set BUSYBOX_CC, BUSYBOX_CFLAGS, or BUSYBOX_CROSS_COMPILE, install a \
         matching musl toolchain, or pass --no-busybox ({})",
        compiler.to_string_lossy(),
        reason.as_ref()
    )
}

fn busybox_cflags(target: &str) -> Option<OsString> {
    env::var_os("BUSYBOX_CFLAGS")
        .filter(|value| !value.as_os_str().is_empty())
        .or_else(|| default_busybox_cflags(target).map(OsString::from))
}

fn default_busybox_cflags(target: &str) -> Option<&'static str> {
    match target {
        "aarch64-unknown-linux-musl" => Some("-idirafter /usr/aarch64-linux-gnu/include"),
        "armv7-unknown-linux-musleabihf" => Some("-idirafter /usr/arm-linux-gnueabihf/include"),
        _ => None,
    }
}

fn busybox_cflag_args(target: &str) -> Result<Vec<OsString>> {
    let Some(cflags) = busybox_cflags(target) else {
        return Ok(Vec::new());
    };
    let cflags = cflags
        .into_string()
        .map_err(|_| "BUSYBOX_CFLAGS must be valid UTF-8".to_string())?;
    Ok(cflags.split_whitespace().map(OsString::from).collect())
}

fn busybox_cc(target: &str) -> OsString {
    if let Some(value) = env::var_os("BUSYBOX_CC") {
        return value;
    }
    match target {
        "aarch64-unknown-linux-musl" => return "aarch64-linux-musl-gcc".into(),
        "armv7-unknown-linux-musleabihf" => return "arm-linux-musleabihf-gcc".into(),
        _ => {}
    }
    let mut value = busybox_cross_compile(target);
    value.push("gcc");
    value
}

fn busybox_cross_compile(target: &str) -> OsString {
    if let Some(value) = env::var_os("BUSYBOX_CROSS_COMPILE") {
        return value;
    }
    match target {
        "aarch64-unknown-linux-musl" => {
            default_busybox_cross_compile("aarch64-linux-musl-", "aarch64-linux-gnu-")
        }
        "armv7-unknown-linux-musleabihf" => {
            default_busybox_cross_compile("arm-linux-musleabihf-", "arm-linux-gnueabihf-")
        }
        _ => env::var_os("CROSS_COMPILE").unwrap_or_default(),
    }
}

fn default_busybox_cross_compile(musl_prefix: &str, gnu_prefix: &str) -> OsString {
    if prefixed_command_exists(musl_prefix, "strip") {
        musl_prefix.into()
    } else {
        gnu_prefix.into()
    }
}

fn prefixed_command_exists(prefix: &str, name: &str) -> bool {
    path_command_exists(&format!("{prefix}{name}"))
}

fn strip_busybox(binary: &Path, target: &str) -> Result<()> {
    let strip = if let Some(strip) = env::var_os("BUSYBOX_STRIP") {
        strip
    } else {
        let mut value = busybox_cross_compile(target);
        value.push("strip");
        value
    };
    let mut command = Command::new(strip);
    command.arg("--strip-all").arg(binary);
    run_command(command, "strip busybox")
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    #[test]
    fn busybox_wrapper_names_cover_target_defaults_and_bare_custom_compilers() {
        // Default aarch64 musl target: the musl compiler and the GNU compiler
        // behind the default cross prefix.
        assert_eq!(
            busybox_extra_compiler_names(
                OsStr::new("aarch64-linux-musl-gcc"),
                OsStr::new("aarch64-linux-gnu-")
            ),
            ["aarch64-linux-musl-gcc", "aarch64-linux-gnu-gcc"]
        );
        // The same name from both selections is deduplicated.
        assert_eq!(
            busybox_extra_compiler_names(
                OsStr::new("aarch64-linux-musl-gcc"),
                OsStr::new("aarch64-linux-musl-")
            ),
            ["aarch64-linux-musl-gcc"]
        );
        // A bare custom BUSYBOX_CC name is wrapped; an explicit absolute path
        // is a bypass and never wrapped.
        assert_eq!(
            busybox_extra_compiler_names(OsStr::new("custom-clang"), OsStr::new("")),
            ["custom-clang", "gcc"]
        );
        assert_eq!(
            busybox_extra_compiler_names(
                OsStr::new("/opt/tools/gcc"),
                OsStr::new("arm-linux-gnueabihf-")
            ),
            ["arm-linux-gnueabihf-gcc"]
        );
        assert_eq!(
            busybox_extra_compiler_names(OsStr::from_bytes(b"custom-\xff"), OsStr::new("")),
            ["gcc"]
        );
    }

    #[test]
    fn busybox_probe_and_make_receive_the_same_wrapper_path() {
        const CHILD_ROOT: &str = "POCKETBOOT_TEST_BUSYBOX_CACHE_PATH";
        if let Some(root) = env::var_os(CHILD_ROOT) {
            let root = PathBuf::from(root);
            let build = root.join("build");
            fs::create_dir(&build).unwrap();
            ensure_busybox_toolchain(&build, super::super::cpio::DEFAULT_TARGET).unwrap();
            let make =
                busybox_make_command(&root, &build, super::super::cpio::DEFAULT_TARGET).unwrap();
            let make_path = make
                .get_envs()
                .find(|(key, _)| *key == OsStr::new("PATH"))
                .and_then(|(_, value)| value)
                .unwrap();
            let probe_path = fs::read(root.join("probe-path")).unwrap();
            assert_eq!(probe_path, make_path.as_bytes());
            assert_eq!(
                env::split_paths(make_path).next().unwrap(),
                build.join("pocketboot-toolchain")
            );
            return;
        }

        // Set cache options in a child process, not the parallel test runner.
        let dir = tempfile::tempdir().unwrap();
        let compiler = dir.path().join("compiler");
        std::os::unix::fs::symlink(env::current_exe().unwrap(), &compiler).unwrap();
        let cache = dir.path().join("sccache");
        fs::write(
            &cache,
            b"#!/bin/sh\nprintf %s \"$PATH\" > \"$POCKETBOOT_TEST_BUSYBOX_CACHE_PATH/probe-path\"\n",
        )
        .unwrap();
        super::super::make_executable(&cache).unwrap();
        let mut paths = vec![dir.path().to_path_buf()];
        paths.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
        let output = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "commands::busybox::tests::busybox_probe_and_make_receive_the_same_wrapper_path",
            ])
            .env(CHILD_ROOT, dir.path())
            .env_remove("CCACHE_DIR")
            .env("SCCACHE_DIR", dir.path().join("cache"))
            .env("BUSYBOX_CC", "compiler")
            .env("PATH", env::join_paths(paths).unwrap())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn latest_listed_version_compares_numbers_and_ignores_other_files() {
        let listing = r#"<a href="busybox-1.9.2.tar.bz2">
            <a href="busybox-1.38.0.tar.bz2">
            <a href="busybox-1.39.0.tar.bz2.sig">
            <a href="busybox-fixes/">"#;
        assert_eq!(latest_listed_version(listing), Some("1.38.0"));
        assert_eq!(latest_listed_version("<html></html>"), None);
    }

    #[test]
    fn archive_verification_returns_rewound_file_and_rejects_wrong_hash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive");
        fs::write(&path, b"verified archive").unwrap();
        let cache = cached_path::Cache::builder()
            .dir(dir.path().join("cache"))
            .build()
            .unwrap();
        let expected = format!("{:x}", Sha256::digest(b"verified archive"));
        let mut archive = open_verified_archive(&cache, path.to_str().unwrap(), &expected).unwrap();
        let mut contents = String::new();
        archive.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "verified archive");
        assert!(
            open_verified_archive(&cache, path.to_str().unwrap(), &"0".repeat(64))
                .unwrap_err()
                .contains("checksum mismatch")
        );
    }

    #[test]
    fn recipe_configures_a_4096_byte_interactive_editing_buffer() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let config = std::env::temp_dir().join(format!(
            "pocketboot-busybox-config-{}-{nonce}",
            std::process::id()
        ));
        fs::write(&config, "CONFIG_FEATURE_EDITING_MAX_LEN=1024\n").unwrap();

        configure_busybox(&config, &FeatureSet::default()).unwrap();
        let contents = fs::read_to_string(&config).unwrap();
        fs::remove_file(&config).unwrap();

        let matching: Vec<_> = contents
            .lines()
            .filter(|line| line.starts_with("CONFIG_FEATURE_EDITING_MAX_LEN="))
            .collect();
        assert_eq!(
            matching,
            [format!(
                "CONFIG_FEATURE_EDITING_MAX_LEN={BUSYBOX_EDITING_MAX_LEN}"
            )]
        );
    }
}
