//! Based on the pattern developed by the hhd project:
//! https://github.com/hhd-dev/hhd/blob/master/src/hhd/controller/lib/hide.py

#[cfg(test)]
pub mod device_test;
mod recreate;
#[cfg(test)]
mod restore_test;
#[cfg(test)]
mod rules_test;

pub mod device;

use std::{
    collections::{HashMap, HashSet},
    error::Error,
    ffi::CString,
    fs, io,
    os::{
        fd::AsRawFd,
        unix::fs::{chown, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        LazyLock, Mutex,
    },
};

use tokio::process::Command;
use udev::Enumerator;

use self::device::Device;

const RULE_HIDE_DEVICE_EARLY_PRIORITY: &str = "50";
const RULE_HIDE_DEVICE_LATE_PRIORITY: &str = "96";
const RULES_PREFIX: &str = "/run/udev/rules.d";

/// Node attributes saved before a device is hidden so they can be restored on unhide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct NodeAttributes {
    mode: u32,
    uid: u32,
    gid: u32,
    device: u64,
    inode: u64,
    rdev: u64,
}

#[cfg(test)]
type SavedPermissions = NodeAttributes;

impl NodeAttributes {
    fn from_metadata(metadata: &fs::Metadata, mode: u32) -> Self {
        Self {
            mode,
            uid: metadata.uid(),
            gid: metadata.gid(),
            device: metadata.dev(),
            inode: metadata.ino(),
            rdev: metadata.rdev(),
        }
    }
    fn matches(&self, metadata: &fs::Metadata) -> bool {
        self.device == metadata.dev()
            && self.inode == metadata.ino()
            && self.rdev == metadata.rdev()
    }
}

/// Only names derived from supported device node types may access managed paths.
fn valid_node_name(name: &str) -> bool {
    name.strip_prefix("event")
        .or_else(|| name.strip_prefix("js"))
        .or_else(|| name.strip_prefix("hidraw"))
        .is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
}

static RECREATE_OPERATION: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

static SAVED_PERMISSIONS: LazyLock<Mutex<HashMap<String, NodeAttributes>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Where InputPlumber keeps what it needs to undo a hide after the process is gone.
const HIDDEN_DIR: &str = "/dev/inputplumber/by-hidden";

/// Where a node is moved to when hiding it by permissions is not enough.
const SOURCES_DIR: &str = "/dev/inputplumber/sources";

/// Where a node lives once it is no longer hidden.
fn restored_node_path(name: &str) -> String {
    if name.starts_with("event") || name.starts_with("js") {
        format!("/dev/input/{name}")
    } else {
        format!("/dev/{name}")
    }
}

/// Path of the attrs record for a hidden node.
fn hidden_record_path(name: &str) -> String {
    format!("{HIDDEN_DIR}/{name}.attrs")
}

/// Record a hidden node and the attributes needed to restore it.
fn record_hidden_node(name: &str, path: &str, attrs: NodeAttributes) -> io::Result<()> {
    validate_record_directory(Path::new("/dev/inputplumber"))?;
    record_hidden_node_at(Path::new(HIDDEN_DIR), name, path, attrs)
}

static NEXT_RECORD_TEMP: AtomicU64 = AtomicU64::new(0);

fn trusted_directory(dir: &Path) -> io::Result<bool> {
    let metadata = fs::symlink_metadata(dir)?;
    Ok(metadata.is_dir()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.permissions().mode() & 0o022 == 0)
}

fn validate_record_directory(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    if !trusted_directory(dir)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe hidden record directory",
        ));
    }
    Ok(())
}

fn record_hidden_node_at(
    dir: &Path,
    name: &str,
    path: &str,
    attrs: NodeAttributes,
) -> io::Result<()> {
    if !valid_node_name(name) || path != restored_node_path(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid hidden node name/path",
        ));
    }
    validate_record_directory(dir)?;
    let record = format!(
        "{path} {:o} {} {} {} {} {}\n",
        attrs.mode, attrs.uid, attrs.gid, attrs.device, attrs.inode, attrs.rdev
    );
    let final_path = dir.join(format!("{name}.attrs"));
    // Unique temporary file: a crash during a previous write cannot permanently
    // block future saves. Never follow a symlink or overwrite an unexpected file.
    use std::io::Write;
    for _ in 0..128 {
        let temp = dir.join(format!(
            "{name}.attrs.new.{}.{}",
            std::process::id(),
            NEXT_RECORD_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let result = file
            .write_all(record.as_bytes())
            .and_then(|_| file.sync_all())
            .and_then(|_| fs::rename(&temp, &final_path));
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        return result;
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "too many colliding temporary records",
    ))
}

fn read_hidden_record(name: &str) -> Option<(String, NodeAttributes)> {
    if !trusted_directory(Path::new("/dev/inputplumber")).ok()? {
        return None;
    }
    read_hidden_record_at(Path::new(HIDDEN_DIR), name)
}

fn read_hidden_record_at(dir: &Path, name: &str) -> Option<(String, NodeAttributes)> {
    if !valid_node_name(name) {
        return None;
    }
    if !trusted_directory(dir).ok()? {
        return None;
    }
    let record_path = dir.join(format!("{name}.attrs"));
    let expected = fs::symlink_metadata(&record_path).ok()?;
    if !expected.is_file() {
        return None;
    }
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(record_path)
        .ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file()
        || opened.uid() != unsafe { libc::geteuid() }
        || opened.permissions().mode() & 0o022 != 0
        || opened.dev() != expected.dev()
        || opened.ino() != expected.ino()
    {
        return None;
    }
    use std::io::Read;
    let mut record = String::new();
    file.read_to_string(&mut record).ok()?;
    parse_hidden_record(name, &record)
}

fn path_absent(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

/// A stale record may be replaced only if a different node exists and the
/// old moved node cannot still require recovery. Never modify either node here.
fn may_replace_record(
    record: NodeAttributes,
    current: &fs::Metadata,
    moved: &Path,
) -> io::Result<bool> {
    let Some(dir) = moved.parent() else {
        return Ok(false);
    };
    if !path_absent(dir)? && !trusted_directory(dir)? {
        return Ok(false);
    }
    Ok(!record.matches(current) && path_absent(moved)?)
}

fn is_recordable_type(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_char_device()
}

// No direct permission fallback for siblings. A move-only fallback is
// allowed only for an actual character node whose current sysfs registration
// proves it is the expected input node, and never overwrites a destination.
fn registered_device_name_matches(name: &str, metadata: &fs::Metadata) -> bool {
    if !is_recordable_type(metadata) || !valid_node_name(name) {
        return false;
    }
    let rdev = metadata.rdev();
    let major = libc::major(rdev);
    let minor = libc::minor(rdev);
    let path = format!("/sys/dev/char/{major}:{minor}/uevent");
    fs::read_to_string(path).is_ok_and(|uevent| uevent_device_name_matches(name, &uevent))
}

fn uevent_device_name_matches(name: &str, uevent: &str) -> bool {
    if !valid_node_name(name) {
        return false;
    }
    let expected = restored_node_path(name);
    uevent.lines().any(|line| {
        line.strip_prefix("DEVNAME=")
            .is_some_and(|devname| expected.strip_prefix("/dev/") == Some(devname))
    })
}

fn move_node_back(src_path: &str, dst_path: &str) -> io::Result<()> {
    let src = CString::new(src_path)?;
    let dst = CString::new(dst_path)?;
    let ret = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            src.as_ptr(),
            libc::AT_FDCWD,
            dst.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn managed_hidden_link_matches(name: &str, metadata: &fs::Metadata) -> bool {
    if !matches!(trusted_directory(Path::new("/dev/inputplumber")), Ok(true)) {
        return false;
    }
    hidden_link_matches_at(Path::new(HIDDEN_DIR), name, metadata, true)
}

fn hidden_link_matches_at(
    dir: &Path,
    name: &str,
    metadata: &fs::Metadata,
    require_char_device: bool,
) -> bool {
    if !valid_node_name(name) || !matches!(trusted_directory(dir), Ok(true)) {
        return false;
    }
    let link = dir.join(name);
    fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink())
        && fs::metadata(link).is_ok_and(|m| {
            (!require_char_device || is_recordable_type(&m))
                && m.dev() == metadata.dev()
                && m.ino() == metadata.ino()
                && m.rdev() == metadata.rdev()
        })
}

fn parse_hidden_record(name: &str, record: &str) -> Option<(String, NodeAttributes)> {
    if !valid_node_name(name) {
        return None;
    }
    let mut fields = record.split_whitespace();
    let path = fields.next()?.to_string();
    if path != restored_node_path(name) {
        return None;
    }
    let mode = u32::from_str_radix(fields.next()?, 8).ok()?;
    if mode > 0o7777 {
        return None;
    }
    let uid = fields.next()?.parse().ok()?;
    let gid = fields.next()?.parse().ok()?;
    let device = fields.next()?.parse().ok()?;
    let inode = fields.next()?.parse().ok()?;
    let rdev = fields.next()?.parse().ok()?;
    if fields.next().is_some() {
        return None;
    }
    Some((
        path,
        NodeAttributes {
            mode,
            uid,
            gid,
            device,
            inode,
            rdev,
        },
    ))
}

/// Drop the record of a hidden node.
fn forget_hidden_node(name: &str) {
    if !matches!(trusted_directory(Path::new(HIDDEN_DIR)), Ok(true)) {
        return;
    }
    let _ = fs::remove_file(hidden_record_path(name));
    let _ = fs::remove_file(format!("{HIDDEN_DIR}/{name}"));
}

/// Give a hidden node back its path and its attributes. `extra_key` is a path the caller
/// knew the device by, which may differ from the node path.
fn restore_hidden_node(name: &str, extra_key: Option<&str>) {
    if !valid_node_name(name) {
        return;
    }
    if !matches!(trusted_directory(Path::new("/dev/inputplumber")), Ok(true)) {
        return;
    }
    match recreate::recover(name) {
        Ok(recreate::Recovery::Recreated) => {
            // Recreated inode restoration additionally checks the kernel
            // registration before and after applying saved attributes.
            match recreate::restore_committed(name) {
                Ok(()) => {
                    if let Ok(mut saved) = SAVED_PERMISSIONS.lock() {
                        saved.remove(&restored_node_path(name));
                        if let Some(key) = extra_key {
                            saved.remove(key);
                        }
                    }
                    forget_hidden_node(name);
                    if let Err(error) = recreate::forget_restored(name) {
                        log::warn!(
                            "Failed removing completed recreation record for {name}: {error}"
                        );
                    }
                }
                Err(error) => log::warn!("Cannot restore recreated node {name}: {error}"),
            }
            return;
        }
        Ok(recreate::Recovery::None) => (),
        Ok(recreate::Recovery::Stale) => return,
        Err(error) => {
            log::warn!("Cannot restore {name}, recreation still needs recovery: {error}");
            return;
        }
    }
    let dst_path = restored_node_path(name);
    let src_path = format!("{SOURCES_DIR}/{name}");
    let attrs = read_hidden_record(name)
        .map(|(_, attrs)| attrs)
        .or_else(|| {
            SAVED_PERMISSIONS.lock().ok().and_then(|saved| {
                saved
                    .get(&dst_path)
                    .copied()
                    .or_else(|| extra_key.and_then(|key| saved.get(key).copied()))
            })
        });
    let moved_exists = !matches!(path_absent(Path::new(&src_path)), Ok(true));
    if moved_exists && !matches!(trusted_directory(Path::new(SOURCES_DIR)), Ok(true)) {
        return;
    }
    let Some(attrs) = attrs else {
        // Some input rules also match siblings. Without a saved record, only
        // hand back a still-registered moved char node, not guessed attributes.
        if moved_exists && matches!(path_absent(Path::new(&hidden_record_path(name))), Ok(true)) {
            let Ok(metadata) = fs::symlink_metadata(&src_path) else {
                return;
            };
            if registered_device_name_matches(name, &metadata) {
                if let Err(error) = move_node_back(&src_path, &dst_path) {
                    log::warn!("Unable to restore unrecorded moved sibling {name}: {error}");
                }
            }
        }
        return;
    };
    if moved_exists {
        let Ok(metadata) = fs::symlink_metadata(&src_path) else {
            return;
        };
        if !is_recordable_type(&metadata) || !attrs.matches(&metadata) {
            return;
        }
        if let Err(error) = move_node_back(&src_path, &dst_path) {
            log::warn!("Unable to restore moved node {name}: {error}");
            return;
        }
    }
    match restore_node_attributes(Path::new(&dst_path), attrs, true) {
        Ok(true) | Ok(false) => {
            if let Ok(mut saved) = SAVED_PERMISSIONS.lock() {
                saved.remove(&dst_path);
                if let Some(key) = extra_key {
                    saved.remove(key);
                }
            }
            forget_hidden_node(name);
            if let Err(error) = recreate::forget_restored(name) {
                log::warn!("Failed removing completed recreation record for {name}: {error}");
            }
        }
        Err(error) => log::warn!("Failed restoring {name}; preserving retry record: {error}"),
    }
}

/// False denotes a replaced node: never apply saved ownership or permissions to it.
/// Missing paths and failed operations retain the recovery record.
fn restore_node_attributes(
    path: &Path,
    attrs: NodeAttributes,
    require_char_device: bool,
) -> io::Result<bool> {
    // Bind changes to a held descriptor, not a path that can be replaced during hotplug.
    let handle = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let metadata = handle.metadata()?;
    if metadata.file_type().is_symlink()
        || (require_char_device && !is_recordable_type(&metadata))
        || !attrs.matches(&metadata)
    {
        log::warn!(
            "Not restoring attributes for replaced node {}",
            path.display()
        );
        return Ok(false);
    }
    let held_path = format!("/proc/self/fd/{}", handle.as_raw_fd());
    if metadata.uid() != attrs.uid || metadata.gid() != attrs.gid {
        chown(&held_path, Some(attrs.uid), Some(attrs.gid))?;
    }
    let mut permissions = metadata.permissions();
    permissions.set_mode(attrs.mode);
    fs::set_permissions(&held_path, permissions)?;
    Ok(true)
}

/// HideFlags can be used to change the behavior of how devices are hidden.
#[derive(Debug, PartialEq, Eq)]
pub enum HideFlag {
    ChangePermissions,
    MoveSourceDevice,
}

/// Format the two independent rule files without querying or changing devices.
fn format_hide_rules(
    name: &str,
    subsystem: &str,
    match_rule: &str,
    permission_commands: Option<(&str, &str)>,
    move_command: Option<&str>,
) -> (String, String) {
    let mut chmod_early_rule = String::new();
    let mut chmod_late_rule = String::new();
    if let Some((chmod_cmd, setfacl_cmd)) = permission_commands {
        // Build the rule content
        chmod_early_rule = format!(
            r#"KERNEL=="js[0-9]*|event[0-9]*", SUBSYSTEM=="{subsystem}", MODE:="0000", GROUP:="root", RUN+="{chmod_cmd} 000 /dev/input/%k", RUN+="{setfacl_cmd} -b /dev/input/%k", SYMLINK+="inputplumber/by-hidden/%k"
KERNEL=="hidraw[0-9]*", SUBSYSTEM=="{subsystem}", MODE:="0000", GROUP:="root", RUN+="{chmod_cmd} 000 /dev/%k", RUN+="{setfacl_cmd} -b /dev/%k", SYMLINK+="inputplumber/by-hidden/%k"
"#
        );
        chmod_late_rule = format!(
            r#"KERNEL=="js[0-9]*|event[0-9]*", SUBSYSTEM=="{subsystem}", MODE="000", GROUP="root", TAG-="uaccess", RUN+="{chmod_cmd} 000 /dev/input/%k", RUN+="{setfacl_cmd} -b /dev/input/%k"
KERNEL=="hidraw[0-9]*", SUBSYSTEM=="{subsystem}", MODE="000", GROUP="root", TAG-="uaccess", RUN+="{chmod_cmd} 000 /dev/%k", RUN+="{setfacl_cmd} -b /dev/%k"
"#
        );
    }

    let mut mv_early_rule = String::new();
    let mut mv_late_rule = String::new();
    if let Some(mv_cmd) = move_command {
        // Build the rule content
        mv_early_rule = format!(
            r#"KERNEL=="js[0-9]*|event[0-9]*", SUBSYSTEM=="{subsystem}", RUN+="{mv_cmd} /dev/input/%k /dev/inputplumber/sources/%k"
KERNEL=="hidraw[0-9]*", SUBSYSTEM=="{subsystem}", RUN+="{mv_cmd} /dev/%k /dev/inputplumber/sources/%k"
"#
        );
        mv_late_rule = mv_early_rule.clone();
    }

    // udev resolves GOTO targets only within the current file. Both stages
    // match independently and run in normal rule-file order.
    let early_rule = format!(
        r#"# Hides devices stemming from {name}
# Managed by InputPlumber, this file will be autoremoved during configuration changes.
{match_rule}, GOTO="inputplumber_valid"
GOTO="inputplumber_end"
LABEL="inputplumber_valid"
{chmod_early_rule}
{mv_early_rule}
LABEL="inputplumber_end"
"#
    );
    let late_rule = format!(
        r#"# Hides devices stemming from {name}
# Managed by InputPlumber, this file will be autoremoved during configuration changes.
{match_rule}, GOTO="inputplumber_valid"
GOTO="inputplumber_end"
LABEL="inputplumber_valid"
{chmod_late_rule}
{mv_late_rule}
LABEL="inputplumber_end"
"#
    );
    (early_rule, late_rule)
}

/// Idempotence for the optional move-source path. The canonical node may
/// already have been moved by our own rule, so udevadm info on that path can fail.
fn moved_record_matches(
    attrs: NodeAttributes,
    metadata: &fs::Metadata,
    canonical: &Path,
    require_hidden_permissions: bool,
) -> io::Result<bool> {
    Ok(attrs.matches(metadata)
        && path_absent(canonical)?
        && (!require_hidden_permissions || metadata.permissions().mode() & 0o7777 == 0))
}

fn is_known_moved_source(path: &str, flags: &[HideFlag]) -> bool {
    if !flags.contains(&HideFlag::MoveSourceDevice) {
        return false;
    }
    let Some(name) = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| valid_node_name(n))
    else {
        return false;
    };
    let canonical = restored_node_path(name);
    let moved = Path::new(SOURCES_DIR).join(name);
    if path != canonical && Path::new(path) != moved {
        return false;
    }
    if !matches!(trusted_directory(Path::new("/dev/inputplumber")), Ok(true))
        || !matches!(trusted_directory(Path::new(SOURCES_DIR)), Ok(true))
    {
        return false;
    }
    let Some((_, attrs)) = read_hidden_record(name) else {
        return false;
    };
    let Ok(metadata) = fs::symlink_metadata(&moved) else {
        return false;
    };
    registered_device_name_matches(name, &metadata)
        && matches!(
            moved_record_matches(
                attrs,
                &metadata,
                Path::new(&canonical),
                flags.contains(&HideFlag::ChangePermissions)
            ),
            Ok(true)
        )
}

/// Hide the given input device from regular users.
pub async fn hide_device(path: &str, flags: &[HideFlag]) -> Result<(), Box<dyn Error>> {
    let _operation = RECREATE_OPERATION.lock().await;
    // A crash can leave the canonical path absent between move and link.
    // Recover before udevadm info attempts to read the public path.
    let mut stale_recreation = false;
    if let Some(name) = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| valid_node_name(n))
    {
        if path == restored_node_path(name) && recreate::pending(name) {
            stale_recreation = recreate::recover(name)? == recreate::Recovery::Stale;
        }
    }
    if is_known_moved_source(path, flags) {
        return Ok(());
    }
    // Get the device to hide
    let device = get_device(path.to_string()).await?;
    let name = device.name.clone();
    let Some(parent) = device.get_parent() else {
        return Err("Unable to determine parent for device".into());
    };
    let subsystem = device.subsystem.clone();
    let Some(match_rule) = device.get_match_rule() else {
        return Err("Unable to create match rule for device".into());
    };

    let dst_path = if name.starts_with("event") || name.starts_with("js") {
        format!("/dev/input/{name}")
    } else {
        format!("/dev/{name}")
    };

    if !valid_node_name(&name) {
        return Err("Invalid device name".into());
    }
    if stale_recreation {
        recreate::refresh_stale(&name, &subsystem).await?;
    }
    // Save the current exact node before rules can change mode or ownership.
    // Never infer original attributes from a symlink, regular file or mode-000 node.
    let moved_path = Path::new(SOURCES_DIR).join(&name);
    let metadata = fs::symlink_metadata(&dst_path)?;
    if !is_recordable_type(&metadata) {
        return Err("Refusing to hide a non-character device".into());
    }
    if let Some((_, attrs)) = read_hidden_record(&name) {
        if !attrs.matches(&metadata) {
            if !may_replace_record(attrs, &metadata, &moved_path)? {
                return Err("Old moved device still requires recovery".into());
            }
            let replacement_identity =
                NodeAttributes::from_metadata(&metadata, metadata.permissions().mode() & 0o7777);
            // This name was reused. Remove only its old rule files and reload
            // before discarding the record; never apply its mode/ownership.
            remove_hide_rules_checked(&name)?;
            reload_rules().await?;
            let current = fs::symlink_metadata(&dst_path)?;
            if !replacement_identity.matches(&current)
                || !may_replace_record(attrs, &current, &moved_path)?
            {
                return Err("Node changed while removing stale rules".into());
            }
            // A stale rule may already have hidden the replacement. Ask udev to
            // re-evaluate just this node. If another manager still hides it,
            // fail closed rather than granting guessed permissions.
            if current.permissions().mode() & 0o7777 == 0 {
                let result = Command::new("udevadm")
                    .args([
                        "trigger",
                        "--action",
                        "add",
                        "--settle",
                        "--subsystem-match",
                        &subsystem,
                        "--sysname-match",
                        &name,
                    ])
                    .output()
                    .await?;
                if !result.status.success() {
                    return Err("Unable to re-evaluate reused device node".into());
                }
            }
            let current = fs::symlink_metadata(&dst_path)?;
            if !is_recordable_type(&current)
                || !replacement_identity.matches(&current)
                || !may_replace_record(attrs, &current, &moved_path)?
            {
                return Err("Replacement identity could not be established".into());
            }
            // Do not discard the record until udev produced a usable replacement.
            let mode = current.permissions().mode() & 0o7777;
            if mode == 0 {
                return Err("Replacement node remains hidden".into());
            }
            let replacement = NodeAttributes::from_metadata(&current, mode);
            // Atomic replacement of the stale record; do not touch old permissions.
            if read_hidden_record(&name).map(|(_, saved)| saved) != Some(attrs) {
                return Err("Recovery record changed during hotplug".into());
            }
            record_hidden_node(&name, &dst_path, replacement)?;
            SAVED_PERMISSIONS
                .lock()
                .map_err(|_| io::Error::other("saved permissions lock poisoned"))?
                .insert(dst_path.clone(), replacement);
        }
    } else {
        // An unreadable/malformed existing record isn't permission to overwrite it.
        if !path_absent(Path::new(&hidden_record_path(&name)))? || !path_absent(&moved_path)? {
            return Err("Unverified recovery record or moved node remains".into());
        }
        let mode = metadata.permissions().mode() & 0o7777;
        if mode == 0 {
            // A previous parent rule may already have hidden this sibling.
            // Never save a guessed original mode; let udev restore its defaults.
            if !managed_hidden_link_matches(&name, &metadata) {
                return Err("Refusing to alter an untracked mode-000 node".into());
            }
        } else {
            let attrs = NodeAttributes::from_metadata(&metadata, mode);
            record_hidden_node(&name, &dst_path, attrs)?;
            SAVED_PERMISSIONS
                .lock()
                .map_err(|_| io::Error::other("saved permissions lock poisoned"))?
                .insert(dst_path.clone(), attrs);
        }
    }

    // Find the commands used by the selected hide actions.
    let permission_commands = if flags.contains(&HideFlag::ChangePermissions) {
        let Some(chmod_cmd) = find_executable("chmod") else {
            return Err("Unable to determine chmod command location".into());
        };
        let Some(setfacl_cmd) = find_executable("setfacl") else {
            return Err("Unable to determine setfacl command location".into());
        };
        Some((
            chmod_cmd.to_string_lossy().to_string(),
            setfacl_cmd.to_string_lossy().to_string(),
        ))
    } else {
        None
    };
    let move_command = if flags.contains(&HideFlag::MoveSourceDevice) {
        validate_record_directory(Path::new("/dev/inputplumber"))?;
        validate_record_directory(Path::new(SOURCES_DIR))?;
        let Some(mv_cmd) = find_executable("mv") else {
            return Err("Unable to determine mv command location".into());
        };
        Some(mv_cmd.to_string_lossy().to_string())
    } else {
        None
    };
    let (early_rule, late_rule) = format_hide_rules(
        &name,
        &subsystem,
        &match_rule,
        permission_commands
            .as_ref()
            .map(|(chmod, setfacl)| (chmod.as_str(), setfacl.as_str())),
        move_command.as_deref(),
    );

    // Keep both hide stages in their existing positions in udev's rule order.
    fs::create_dir_all(RULES_PREFIX)?;
    let rule_path = format!(
        "{RULES_PREFIX}/{RULE_HIDE_DEVICE_EARLY_PRIORITY}-inputplumber-hide-{name}-early.rules"
    );
    fs::write(rule_path, early_rule)?;
    let rule_path = format!(
        "{RULES_PREFIX}/{RULE_HIDE_DEVICE_LATE_PRIORITY}-inputplumber-hide-{name}-late.rules"
    );
    fs::write(rule_path, late_rule)?;

    let replace = flags.contains(&HideFlag::ChangePermissions)
        && !flags.contains(&HideFlag::MoveSourceDevice);
    if replace {
        // Upstream 04df1e4 requires actual rule application before recreation.
        // Wait for udev to finish changing permissions and creating the link.
        reload_children_settled(parent).await?;
        if let Some((_, attrs)) = read_hidden_record(&name) {
            match recreate::recover(&name)? {
                recreate::Recovery::Recreated => (),
                recreate::Recovery::Stale => {
                    return Err("device registration changed during hide".into())
                }
                recreate::Recovery::None => {
                    if recreate::replace(&name, attrs)? == recreate::Recovery::Stale {
                        return Err("device registration changed during recreation".into());
                    }
                }
            }
        } else {
            log::warn!("Skipping node replacement for {name}: no trusted original attributes");
        }
    } else {
        reload_children(parent).await?;
    }

    Ok(())
}

/// Remove the hide rules created for the device with the given name (e.g. "hidraw5").
pub fn remove_hide_rules(name: &str) {
    if let Err(error) = remove_hide_rules_checked(name) {
        log::warn!("Failed removing hide rules for {name}: {error}");
    }
}
fn remove_hide_rules_checked(name: &str) -> io::Result<()> {
    if !valid_node_name(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid device name",
        ));
    }
    for (priority, phase) in [
        (RULE_HIDE_DEVICE_EARLY_PRIORITY, "early"),
        (RULE_HIDE_DEVICE_LATE_PRIORITY, "late"),
    ] {
        let rule_path = format!("{RULES_PREFIX}/{priority}-inputplumber-hide-{name}-{phase}.rules");
        match fs::remove_file(&rule_path) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Retire a synthetic inode after a real device-removal event. Independent
/// sysfs checks inside recreate still distinguish disappearance from read errors.
pub async fn retire_removed_recreation(name: &str) {
    let _operation = RECREATE_OPERATION.lock().await;
    match recreate::retire_removed(name) {
        Ok(recreate::Recovery::Stale) => {
            // A new registration may have appeared while the old synthetic
            // inode was being retired. If the public name exists, refresh
            // defaults from udev; do not carry over the retired record.
            if matches!(path_absent(Path::new(&restored_node_path(name))), Ok(false)) {
                let subsystem = if name.starts_with("hidraw") {
                    "hidraw"
                } else {
                    "input"
                };
                if let Err(error) = recreate::refresh_stale(name, subsystem).await {
                    log::warn!("Could not refresh {name} after retirement: {error}");
                }
            }
        }
        Ok(_) => (),
        Err(error) => log::warn!("Recreated node {name} could not be retired yet: {error}"),
    }
}

/// Unhide the given device
pub async fn unhide_device(path: String) -> Result<(), Box<dyn Error>> {
    let _operation = RECREATE_OPERATION.lock().await;
    let device = get_device(path.clone()).await.ok();
    let name = device
        .as_ref()
        .map(|d| d.name.clone())
        .filter(|n| valid_node_name(n))
        .or_else(|| tracked_device_name(&path));
    let Some(name) = name else {
        return Err("Unable to identify managed node".into());
    };
    remove_hide_rules_checked(&name)?;
    restore_hidden_node(&name, Some(&path));
    let reload = match device.as_ref().and_then(Device::get_parent) {
        Some(parent) => reload_children(parent).await,
        None => reload_all().await,
    };
    if let Err(error) = reload {
        log::warn!("Failed reloading after unhide: {error}");
    }
    Ok(())
}

/// Unhide all devices hidden by InputPlumber
pub async fn unhide_all() -> Result<(), Box<dyn Error>> {
    let _operation = RECREATE_OPERATION.lock().await;
    // Remove all created udev rules
    if let Ok(entries) = fs::read_dir(RULES_PREFIX) {
        for entry in entries.flatten() {
            let filename = entry.file_name().to_string_lossy().to_string();
            if !filename.contains("-inputplumber-hide-") {
                continue;
            }
            let path = entry.path();
            log::debug!("Removing hide rule: {:?}", path);
            let _ = fs::remove_file(path);
        }
    }

    // Restore every node on record, whether it was hidden by permissions or moved aside.
    let mut names: HashSet<String> = HashSet::new();
    for dir in [HIDDEN_DIR, SOURCES_DIR, recreate::RECREATE_DIR] {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name().to_string_lossy().to_string();
            names.insert(
                file_name
                    .strip_suffix(".attrs")
                    .unwrap_or(file_name.as_str())
                    .to_string(),
            );
        }
    }

    for name in names {
        restore_hidden_node(&name, None);
    }

    for dir in [HIDDEN_DIR, SOURCES_DIR, recreate::RECREATE_DIR] {
        let _ = fs::remove_dir(dir);
    }

    let remaining: Vec<String> = SAVED_PERMISSIONS
        .lock()
        .map(|saved| saved.keys().cloned().collect())
        .unwrap_or_default();
    for path in remaining {
        // Do not bypass a pending recreation journal through the in-memory fallback.
        if Path::new(&path)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(recreate::pending)
        {
            continue;
        }
        restore_saved_permissions(&path);
    }

    let _ = fs::remove_dir("/dev/inputplumber");

    // Retrigger every managed subsystem so udev evaluates the rules again.
    reload_all().await?;

    Ok(())
}

fn tracked_device_name(path: &str) -> Option<String> {
    let name = Path::new(path).file_name()?.to_str()?;
    if !valid_node_name(name) {
        return None;
    }
    let tracked = SAVED_PERMISSIONS
        .lock()
        .map(|saved| saved.contains_key(path))
        .unwrap_or(false);
    if tracked || read_hidden_record(name).is_some() || recreate::pending(name) {
        Some(name.to_owned())
    } else {
        None
    }
}

fn restore_saved_permissions(path: &str) {
    restore_saved_permissions_impl(path, true);
}

fn restore_saved_permissions_impl(path: &str, require_char_device: bool) {
    let Ok(mut saved) = SAVED_PERMISSIONS.lock() else {
        return;
    };
    let Some(attrs) = saved.get(path).copied() else {
        return;
    };
    match restore_node_attributes(Path::new(path), attrs, require_char_device) {
        Ok(_) => {
            saved.remove(path);
        }
        Err(error) => log::warn!("Failed restoring {path}: {error}"),
    }
}

/// Apply both hide stages before replacing the node. A reload alone does not
/// change existing nodes, and a non-settled trigger can race the permissions.
async fn reload_children_settled(parent: String) -> Result<(), Box<dyn Error>> {
    reload_rules().await?;
    for action in ["remove", "add"] {
        let mut command = Command::new("udevadm");
        command.kill_on_drop(true).args([
            "trigger",
            "--action",
            action,
            "--settle",
            "-b",
            parent.as_str(),
        ]);
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(10), command.output()).await??;
        if !result.status.success() {
            return Err(format!("udevadm trigger {action} failed for {parent}").into());
        }
    }
    Ok(())
}

/// Trigger udev to evaluate rules on the children of the given parent device path.
async fn reload_children(parent: String) -> Result<(), Box<dyn Error>> {
    reload_rules().await?;

    for action in ["remove", "add"] {
        log::debug!("Retriggering udev rules: udevadm trigger --action {action} -b {parent}");
        let _ = Command::new("udevadm")
            .args(["trigger", "--action", action, "-b", parent.as_str()])
            .output()
            .await?;
    }

    Ok(())
}

/// Trigger udev to evaluate rules on the children of the given parent device path
async fn reload_all() -> Result<(), Box<dyn Error>> {
    reload_rules().await?;

    for action in ["remove", "add"] {
        for subsystem in ["input", "hidraw"] {
            log::debug!(
                "Retriggering udev rules: udevadm trigger --action {action} -s {subsystem}"
            );
            let _ = Command::new("udevadm")
                .args(["trigger", "--action", action, "-s", subsystem])
                .output()
                .await?;
        }
    }

    Ok(())
}

/// Reload the udev ruleset so new and removed rules take effect.
async fn reload_rules() -> Result<(), Box<dyn Error>> {
    log::debug!("Reloading udev rules: udevadm control --reload-rules");
    let result = Command::new("udevadm")
        .args(["control", "--reload-rules"])
        .output()
        .await?;
    if !result.status.success() {
        return Err("udevadm control --reload-rules failed".into());
    }

    Ok(())
}

/// Returns device information for the given device path using udevadm.
pub async fn get_device(path: String) -> Result<Device, Box<dyn Error>> {
    let mut device = Device::default();
    let output = Command::new("udevadm")
        .args(["info", path.as_str()])
        .output()
        .await?;
    let output = String::from_utf8(output.stdout)?;

    for line in output.split('\n') {
        if line.starts_with("P: ") {
            let line = line.replace("P: ", "");
            device.path = line;
            continue;
        }
        if line.starts_with("M: ") {
            let line = line.replace("M: ", "");
            device.name = line;
            continue;
        }
        if line.starts_with("R: ") {
            let line = line.replace("R: ", "");
            let number = line.parse().unwrap_or_default();
            device.number = number;
            continue;
        }
        if line.starts_with("U: ") {
            let line = line.replace("U: ", "");
            device.subsystem = line;
            continue;
        }
        if line.starts_with("T: ") {
            let line = line.replace("T: ", "");
            device.device_type = line;
            continue;
        }
        if line.starts_with("D: ") {
            let line = line.replace("D: ", "");
            device.node = line;
            continue;
        }
        if line.starts_with("I: ") {
            let line = line.replace("I: ", "");
            device.network_index = line;
            continue;
        }
        if line.starts_with("N: ") {
            let line = line.replace("N: ", "");
            device.node_name = line;
            continue;
        }
        if line.starts_with("L: ") {
            let line = line.replace("L: ", "");
            let priority = line.parse().unwrap_or_default();
            device.symlink_priority = priority;
            continue;
        }
        if line.starts_with("S: ") {
            let line = line.replace("S: ", "");
            device.symlink.push(line);
            continue;
        }
        if line.starts_with("Q: ") {
            let line = line.replace("Q: ", "");
            let seq = line.parse().unwrap_or_default();
            device.sequence_num = seq;
            continue;
        }
        if line.starts_with("V: ") {
            let line = line.replace("V: ", "");
            device.driver = line;
            continue;
        }
        if line.starts_with("E: ") {
            let line = line.replace("E: ", "");
            let mut parts = line.splitn(2, '=');
            if parts.clone().count() != 2 {
                continue;
            }
            let key = parts.next().unwrap();
            let value = parts.last().unwrap();
            device.properties.insert(key.to_string(), value.to_string());
            continue;
        }
    }

    Ok(device)
}

/// Returns a list of devices in the given subsystem that have a devnode property.
pub fn discover_devices(subsystem: &str) -> Result<Vec<udev::Device>, Box<dyn Error>> {
    let mut enumerator = Enumerator::new()?;
    enumerator.match_subsystem(subsystem)?;

    log::debug!("Started udev {subsystem} enumerator.");

    let mut node_devices = Vec::new();
    let devices = enumerator.scan_devices()?;
    for device in devices {
        log::trace!(
            "Udev {subsystem} enumerator found device: {:?}",
            device.sysname()
        );

        if device.devnode().is_none() {
            log::debug!("No devnode found for device: {:?}", device);
        };

        node_devices.push(device);
    }

    Ok(node_devices)
}

/// Look in the PATH directories for the given executable
pub fn find_executable(executable: &str) -> Option<PathBuf> {
    let path = std::env::var("PATH").ok()?;
    let search_paths: Vec<PathBuf> = path.split(":").map(PathBuf::from).collect();

    for search_path in search_paths {
        let exec_path = search_path.join(executable);
        if exec_path.exists() {
            return Some(exec_path);
        }
    }

    None
}
