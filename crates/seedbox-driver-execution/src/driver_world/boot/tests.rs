//! Pure archive fixtures: no VM execution and no claim of native state evidence.
use super::*;
use std::io::Read;
fn entry(out: &mut Vec<u8>, name: &str, mode: u32, inode: u32, links: u32, data: &[u8]) {
    padded(out, name, name.len() + 1, mode, inode, links, data);
}
/// An entry whose name field is `field` bytes: the name, then NULs.
fn padded(
    out: &mut Vec<u8>,
    name: &str,
    field: usize,
    mode: u32,
    inode: u32,
    links: u32,
    data: &[u8],
) {
    out.extend_from_slice(b"070701");
    for value in [
        inode,
        mode,
        12,
        34,
        links,
        56,
        data.len() as u32,
        0,
        0,
        0,
        0,
        field as u32,
        0,
    ] {
        out.extend_from_slice(format!("{value:08x}").as_bytes());
    }
    out.extend_from_slice(name.as_bytes());
    out.resize(out.len() + field - name.len(), 0);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
fn trailer(out: &mut Vec<u8>) {
    entry(out, "TRAILER!!!", 0, 0, 1, &[]);
}
#[test]
fn complete_boot_overlay_is_imported_without_host_extraction_or_stale_payload() {
    let mut bytes = vec![];
    entry(&mut bytes, "app/value", 0o100751, 1, 1, b"stale");
    trailer(&mut bytes);
    entry(&mut bytes, "app/value", 0o100640, 2, 1, b"replacement");
    entry(&mut bytes, "app/link", 0o120777, 3, 1, b"value");
    trailer(&mut bytes);
    let before = bytes.clone();
    let view = filesystem(&bytes).unwrap();
    assert_eq!(bytes, before);
    let mut archive = tar::Archive::new(view.as_slice());
    let mut found = BTreeMap::new();
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().into_owned();
        let mut data = vec![];
        entry.read_to_end(&mut data).unwrap();
        found.insert(
            path,
            (
                entry.header().mode().unwrap(),
                entry.header().uid().unwrap(),
                entry.header().gid().unwrap(),
                data,
                entry.link_name().unwrap().map(|p| p.into_owned()),
            ),
        );
    }
    let value = &found[Path::new("app/value")];
    assert_eq!(value.0, 0o640);
    assert_eq!((value.1, value.2), (12, 34));
    assert_eq!(value.3, b"replacement");
    assert_eq!(
        found[Path::new("app/link")].4.as_deref(),
        Some(Path::new("value"))
    );
}
#[test]
fn forward_newc_hardlink_payload_and_concatenated_inode_namespaces_are_preserved() {
    let mut bytes = vec![];
    entry(&mut bytes, "a", 0o100644, 7, 2, b"");
    entry(&mut bytes, "b", 0o100644, 7, 2, b"linked");
    trailer(&mut bytes);
    entry(&mut bytes, "c", 0o100644, 7, 1, b"separate archive");
    trailer(&mut bytes);
    let view = filesystem(&bytes).unwrap();
    let mut archive = tar::Archive::new(view.as_slice());
    let mut entries = archive.entries().unwrap();
    let mut first = entries.next().unwrap().unwrap();
    let mut data = vec![];
    first.read_to_end(&mut data).unwrap();
    assert_eq!(data, b"linked");
    let second = entries.next().unwrap().unwrap();
    assert!(second.header().entry_type().is_hard_link());
    assert_eq!(second.link_name().unwrap().unwrap(), Path::new("a"));
    let mut third = entries.next().unwrap().unwrap();
    let mut data = vec![];
    third.read_to_end(&mut data).unwrap();
    assert_eq!(data, b"separate archive");
}
#[test]
fn a_name_padded_with_nuls_is_the_name_before_them() {
    // The boot archive pads a large file's name so that its data starts on a
    // page; Linux reads the name up to its first NUL.
    let mut bytes = vec![];
    padded(&mut bytes, "big", 4096 - 110, 0o100644, 1, 1, b"aligned");
    assert_eq!(&bytes[4096..4103], b"aligned");
    trailer(&mut bytes);
    let view = filesystem(&bytes).unwrap();
    let mut archive = tar::Archive::new(view.as_slice());
    let mut only = archive.entries().unwrap().next().unwrap().unwrap();
    assert_eq!(only.path().unwrap(), Path::new("big"));
    let mut data = vec![];
    only.read_to_end(&mut data).unwrap();
    assert_eq!(data, b"aligned");
    // As in Linux, the field must end in a NUL and the name must not be empty.
    for (name, field) in [("big", 3), ("", 4)] {
        let mut bytes = vec![];
        padded(&mut bytes, name, field, 0o100644, 1, 1, b"");
        trailer(&mut bytes);
        assert!(filesystem(&bytes).is_err(), "{name:?} in {field} bytes");
    }
}
#[test]
fn import_refuses_truncation_and_retains_a_verified_attempt_owned_view() {
    let mut bytes = vec![];
    entry(&mut bytes, "payload", 0o100644, 1, 1, b"new bytes");
    trailer(&mut bytes);
    assert!(filesystem(&bytes[..109]).is_err());
    let root = tempfile::tempdir().unwrap();
    let artifact = retain_view(&bytes, root.path()).unwrap();
    let mut file = super::super::checkpoint::verified(&artifact).unwrap();
    let mut data = vec![];
    file.read_to_end(&mut data).unwrap();
    assert_eq!(data, filesystem(&bytes).unwrap());
    let other = retain_view(&bytes, root.path()).unwrap();
    assert_ne!(artifact.artifact, other.artifact);
    assert_eq!(artifact.sha256, other.sha256);
}
#[test]
fn boot_ram_floor_uses_actual_complete_bytes_and_checked_arithmetic() {
    assert_eq!(minimum_memory(7).unwrap(), 128 * 1024 * 1024 + 21);
    assert!(minimum_memory(u64::MAX).is_err());
}

fn archive_of(name: &str, data: &[u8]) -> Vec<u8> {
    let mut out = vec![];
    entry(&mut out, name, 0o100644, 1, 1, data);
    trailer(&mut out);
    out
}
#[test]
fn a_segment_manifest_names_its_segments_in_order_with_their_composed_identity() {
    let root = tempfile::tempdir().unwrap();
    let store = ContentStore::new(root.path().join("store"));
    let parts = [
        archive_of("machine", b"m"),
        archive_of("init", b"runtime"),
        archive_of("rootfs/app", b"image"),
    ];
    let slices: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
    let digest = put_segments(&store, &slices).unwrap();
    assert!(segmented(&store.read_prefix(&digest, 8).unwrap()));
    let boot = stored(&store, &digest).unwrap();
    assert_eq!(boot.manifest.sha256, digest.hex());
    assert_eq!(boot.segments.len(), 3);
    for (segment, part) in boot.segments.iter().zip(&parts) {
        assert_eq!(segment.sha256, ContentDigest::of(part).hex());
        assert_eq!(segment.length, part.len() as u64);
        assert_eq!(segment.artifact, format!("asset:{}", segment.sha256));
    }
    let whole = parts.concat();
    assert_eq!(boot.composed.sha256, ContentDigest::of(&whole).hex());
    assert_eq!(boot.composed.length, whole.len() as u64);
    // One link namespace per segment; the composed tree has every file.
    let view = filesystem(&whole).unwrap();
    let mut names = Vec::new();
    for entry in tar::Archive::new(view.as_slice()).entries().unwrap() {
        names.push(entry.unwrap().path().unwrap().into_owned());
    }
    assert_eq!(names.len(), 3);
    // A second machine's manifest shares the segments it has in common.
    let other = archive_of("machine", b"n");
    put_segments(&store, &[&other, &parts[1], &parts[2]]).unwrap();
    let objects = std::fs::read_dir(root.path().join("store/sha256"))
        .unwrap()
        .filter(|entry| {
            !entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with('.')
        })
        .count();
    assert_eq!(objects, 6, "four segments and two manifests");
}
#[test]
fn a_complete_archive_is_its_own_segment_and_anything_else_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let store = ContentStore::new(root.path().join("store"));
    let complete = archive_of("app", b"whole");
    let digest = store.put(&complete).unwrap();
    let boot = stored(&store, &digest).unwrap();
    assert_eq!(boot.segments, vec![boot.manifest.clone()]);
    assert_eq!(boot.composed.sha256, digest.hex());
    let tar = store.put(b"not a boot archive").unwrap();
    assert!(stored(&store, &tar).is_err());
    // A manifest whose composed length is not its segments' sum.
    let manifest = put_segments(&store, &[&complete]).unwrap();
    let bytes = String::from_utf8(store.read(&manifest).unwrap()).unwrap();
    let wrong = bytes.replacen(
        &format!("\"length\":{}", complete.len()),
        &format!("\"length\":{}", complete.len() + 1),
        1,
    );
    let wrong = store.put(wrong.as_bytes()).unwrap();
    assert!(stored(&store, &wrong).is_err());
    let mut huge = SEGMENTS.to_vec();
    huge.resize(MANIFEST_LIMIT as usize + 1, b' ');
    let huge = store.put(&huge).unwrap();
    assert!(stored(&store, &huge).is_err());
}
#[test]
fn composing_reads_each_segment_and_checks_the_composed_length() {
    let root = tempfile::tempdir().unwrap();
    let mut segments = Vec::new();
    for (index, bytes) in [&b"first"[..], b"second"].iter().enumerate() {
        let path = root.path().join(format!("{index}"));
        fs::write(&path, bytes).unwrap();
        segments.push(Artifact {
            sha256: ContentDigest::of(bytes).hex().into(),
            length: bytes.len() as u64,
            artifact: path.to_str().unwrap().into(),
        });
    }
    let mut boot = wire::BootArchive {
        manifest: segments[0].clone(),
        segments,
        composed: wire::Composed {
            sha256: ContentDigest::of(b"firstsecond").hex().into(),
            length: 11,
        },
    };
    assert_eq!(compose(&boot).unwrap(), b"firstsecond");
    for length in [10, 12] {
        boot.composed.length = length;
        assert!(compose(&boot).is_err());
    }
    // A segment file whose length is not the one its artifact declares.
    boot.composed.length = 11;
    fs::write(&boot.segments[1].artifact, b"second!").unwrap();
    assert!(compose(&boot).is_err());
}
