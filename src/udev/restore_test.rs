use super::{
    restore_saved_permissions_impl, tracked_device_name, SavedPermissions, SAVED_PERMISSIONS,
};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

fn restore_saved_permissions(path: &str) {
    restore_saved_permissions_impl(path, false);
}

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct TestNode(PathBuf);
impl TestNode {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "inputplumber-restore-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory).unwrap();
        Self(directory.join("event123"))
    }
    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
    fn create_hidden(&self) {
        fs::write(&self.0, []).unwrap();
        fs::set_permissions(&self.0, fs::Permissions::from_mode(0o0)).unwrap();
    }
    fn record(&self, mode: u32) {
        SAVED_PERMISSIONS.lock().unwrap().insert(
            self.path().into(),
            SavedPermissions::from_metadata(&fs::metadata(&self.0).unwrap(), mode),
        );
    }
    fn mode(&self) -> u32 {
        fs::metadata(&self.0).unwrap().permissions().mode() & 0o7777
    }
}
impl Drop for TestNode {
    fn drop(&mut self) {
        SAVED_PERMISSIONS.lock().unwrap().remove(self.path());
        let _ = fs::remove_dir_all(self.0.parent().unwrap());
    }
}

#[test]
fn restores_exact_recorded_mode_and_forgets_success() {
    let node = TestNode::new();
    node.create_hidden();
    node.record(0o640);
    restore_saved_permissions(node.path());
    assert_eq!(node.mode(), 0o640);
    assert!(!SAVED_PERMISSIONS.lock().unwrap().contains_key(node.path()));
}

#[test]
fn leaves_unmanaged_hidden_node_unchanged() {
    let node = TestNode::new();
    node.create_hidden();
    restore_saved_permissions(node.path());
    assert_eq!(node.mode(), 0);
    assert_eq!(tracked_device_name(node.path()), None);
}

#[test]
fn failed_restore_keeps_record_for_retry() {
    let node = TestNode::new();
    node.create_hidden();
    node.record(0o600);
    let moved = node.0.with_file_name("moved");
    fs::rename(&node.0, &moved).unwrap();
    restore_saved_permissions(node.path());
    assert_eq!(
        SAVED_PERMISSIONS
            .lock()
            .unwrap()
            .get(node.path())
            .map(|record| record.mode),
        Some(0o600)
    );
    fs::rename(moved, &node.0).unwrap();
    restore_saved_permissions(node.path());
    assert_eq!(node.mode(), 0o600);
}

#[test]
fn fallback_name_requires_ownership_and_valid_node_name() {
    let node = TestNode::new();
    node.create_hidden();
    node.record(0o660);
    assert_eq!(tracked_device_name(node.path()), Some("event123".into()));
    assert_eq!(tracked_device_name("/dev/input/event-not-a-node"), None);
    assert_eq!(tracked_device_name("/dev/hidraw"), None);
}

#[test]
fn never_restores_a_replacement_device_using_stale_record() {
    let node = TestNode::new();
    node.create_hidden();
    node.record(0o660);
    fs::rename(&node.0, node.0.with_file_name("original")).unwrap();
    node.create_hidden();
    restore_saved_permissions(node.path());
    assert_eq!(node.mode(), 0);
    assert!(!SAVED_PERMISSIONS.lock().unwrap().contains_key(node.path()));
}

#[test]
fn persisted_record_requires_identity_and_canonical_node_path() {
    use super::parse_hidden_record;
    let (path, attrs) =
        parse_hidden_record("event123", "/dev/input/event123 640 1000 100 1 2 3\n").unwrap();
    assert_eq!(path, "/dev/input/event123");
    assert_eq!(
        (
            attrs.mode,
            attrs.uid,
            attrs.gid,
            attrs.device,
            attrs.inode,
            attrs.rdev
        ),
        (0o640, 1000, 100, 1, 2, 3)
    );
    assert!(parse_hidden_record("event123", "/dev/input/event123 640 1000 100").is_none());
    assert!(parse_hidden_record("event123", "/dev/input/event124 640 1000 100 1 2 3").is_none());
    assert!(parse_hidden_record("../event123", "/dev/input/event123 640 1000 100 1 2 3").is_none());
}

#[test]
fn restoration_does_not_follow_replacement_symlink() {
    let node = TestNode::new();
    node.create_hidden();
    node.record(0o660);
    let original = node.0.with_file_name("original");
    fs::rename(&node.0, &original).unwrap();
    std::os::unix::fs::symlink(&original, &node.0).unwrap();
    restore_saved_permissions(node.path());
    assert_eq!(
        fs::metadata(original).unwrap().permissions().mode() & 0o7777,
        0
    );
    assert!(!SAVED_PERMISSIONS.lock().unwrap().contains_key(node.path()));
}

#[test]
fn crash_temporary_record_does_not_block_new_atomic_record() {
    use super::{read_hidden_record_at, record_hidden_node_at};
    let node = TestNode::new();
    node.create_hidden();
    let dir = node.0.parent().unwrap();
    fs::write(dir.join("event123.attrs.new"), "partial stale write").unwrap();
    let attrs = SavedPermissions::from_metadata(&fs::symlink_metadata(&node.0).unwrap(), 0o640);
    record_hidden_node_at(dir, "event123", "/dev/input/event123", attrs).unwrap();
    assert!(read_hidden_record_at(dir, "event123")
        .unwrap()
        .1
        .matches(&fs::metadata(&node.0).unwrap()));
}

#[test]
fn missing_node_then_reused_name_can_replace_stale_record_without_old_mode() {
    use super::{may_replace_record, read_hidden_record_at, record_hidden_node_at};
    let node = TestNode::new();
    node.create_hidden();
    let dir = node.0.parent().unwrap();
    let attrs = SavedPermissions::from_metadata(&fs::metadata(&node.0).unwrap(), 0o660);
    record_hidden_node_at(dir, "event123", "/dev/input/event123", attrs).unwrap();
    // Keep original inode alive at a fixture-only path so reuse is deterministic.
    fs::rename(&node.0, dir.join("gone")).unwrap();
    assert!(fs::symlink_metadata(&node.0).is_err());
    fs::write(&node.0, []).unwrap();
    fs::set_permissions(&node.0, fs::Permissions::from_mode(0o600)).unwrap();
    let replacement = fs::symlink_metadata(&node.0).unwrap();
    assert!(may_replace_record(attrs, &replacement, &dir.join("moved")).unwrap());
    let new_attrs = SavedPermissions::from_metadata(&replacement, 0o600);
    record_hidden_node_at(dir, "event123", "/dev/input/event123", new_attrs).unwrap();
    let saved = read_hidden_record_at(dir, "event123").unwrap().1;
    assert!(saved.matches(&replacement));
    assert_eq!(saved.mode, 0o600);
    assert_eq!(node.mode(), 0o600);
}

#[test]
fn old_moved_node_prevents_stale_record_replacement() {
    use super::may_replace_record;
    let node = TestNode::new();
    node.create_hidden();
    let attrs = SavedPermissions::from_metadata(&fs::metadata(&node.0).unwrap(), 0o660);
    let moved = node.0.with_file_name("moved");
    fs::rename(&node.0, &moved).unwrap();
    node.create_hidden();
    let replacement = fs::metadata(&node.0).unwrap();
    assert!(!may_replace_record(attrs, &replacement, &moved).unwrap());
    assert!(attrs.matches(&fs::metadata(moved).unwrap()));
}

#[test]
fn production_type_gate_rejects_regular_and_symlink_fixtures() {
    use super::{is_recordable_type, restore_node_attributes};
    let node = TestNode::new();
    node.create_hidden();
    let metadata = fs::symlink_metadata(&node.0).unwrap();
    assert!(!is_recordable_type(&metadata));
    let attrs = SavedPermissions::from_metadata(&metadata, 0o660);
    assert!(!restore_node_attributes(&node.0, attrs, true).unwrap());
    assert_eq!(node.mode(), 0);
    let original = node.0.with_file_name("original");
    fs::rename(&node.0, &original).unwrap();
    std::os::unix::fs::symlink(&original, &node.0).unwrap();
    let metadata = fs::symlink_metadata(&node.0).unwrap();
    assert!(!is_recordable_type(&metadata));
    let symlink_attrs = SavedPermissions::from_metadata(&metadata, 0o660);
    assert!(!restore_node_attributes(&node.0, symlink_attrs, false).unwrap());
    assert_eq!(
        fs::metadata(original).unwrap().permissions().mode() & 0o7777,
        0
    );
}

#[test]
fn sibling_link_matches_only_its_own_node_and_does_not_create_a_record() {
    use super::{hidden_link_matches_at, read_hidden_record_at};
    let node = TestNode::new();
    node.create_hidden();
    let dir = node.0.parent().unwrap();
    let hidden = dir.join("hidden");
    fs::create_dir(&hidden).unwrap();
    std::os::unix::fs::symlink(&node.0, hidden.join("event123")).unwrap();
    let metadata = fs::metadata(&node.0).unwrap();
    assert!(hidden_link_matches_at(
        &hidden, "event123", &metadata, false
    ));
    assert!(!hidden_link_matches_at(
        &hidden, "event123", &metadata, true
    ));
    assert!(read_hidden_record_at(&hidden, "event123").is_none());
    let replacement = dir.join("replacement");
    fs::write(&replacement, []).unwrap();
    assert!(!hidden_link_matches_at(
        &hidden,
        "event123",
        &fs::metadata(replacement).unwrap(),
        false
    ));
    assert_eq!(node.mode(), 0);
}

#[test]
fn unrecorded_move_fallback_requires_exact_registered_devname() {
    use super::uevent_device_name_matches;
    assert!(uevent_device_name_matches(
        "event123",
        "MAJOR=13\nMINOR=187\nDEVNAME=input/event123\n"
    ));
    assert!(!uevent_device_name_matches(
        "event123",
        "DEVNAME=input/event124\n"
    ));
    assert!(!uevent_device_name_matches(
        "event123",
        "DEVNAME=event123\n"
    ));
    assert!(!uevent_device_name_matches(
        "hidraw6",
        "DEVNAME=input/hidraw6\n"
    ));
    assert!(uevent_device_name_matches("hidraw6", "DEVNAME=hidraw6\n"));
}

#[test]
fn refuses_symlink_record_directory() {
    use super::record_hidden_node_at;
    let node = TestNode::new();
    node.create_hidden();
    let dir = node.0.parent().unwrap();
    let real = dir.join("real");
    let link = dir.join("link");
    fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let attrs = SavedPermissions::from_metadata(&fs::metadata(&node.0).unwrap(), 0o640);
    assert!(record_hidden_node_at(&link, "event123", "/dev/input/event123", attrs).is_err());
    assert!(!real.join("event123.attrs").exists());
}

#[test]
fn moved_source_retry_requires_same_identity_and_absent_canonical_path() {
    use super::moved_record_matches;
    let node = TestNode::new();
    node.create_hidden();
    let attrs = SavedPermissions::from_metadata(&fs::metadata(&node.0).unwrap(), 0o660);
    let moved = node.0.with_file_name("moved");
    fs::rename(&node.0, &moved).unwrap();
    let metadata = fs::metadata(&moved).unwrap();
    assert!(moved_record_matches(attrs, &metadata, &node.0, true).unwrap());
    fs::set_permissions(&moved, fs::Permissions::from_mode(0o600)).unwrap();
    let metadata = fs::metadata(&moved).unwrap();
    assert!(!moved_record_matches(attrs, &metadata, &node.0, true).unwrap());
    assert!(moved_record_matches(attrs, &metadata, &node.0, false).unwrap());
    node.create_hidden();
    assert!(!moved_record_matches(attrs, &metadata, &node.0, false).unwrap());
    assert!(!moved_record_matches(attrs, &fs::metadata(&node.0).unwrap(), &moved, false).unwrap());
}
