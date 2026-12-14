//! Boot segments against the single archive they replace. The reference
//! below is the one-archive renderer as it stood before segments, built from
//! the same filesystem, recipe and newc primitives. Segments may order and
//! number entries differently; what Linux unpacks from them must be the same
//! tree. No guest binary is executed, hashed or translated.
use super::*;
// The pre-segment package, minus the formatter checks package still makes.
fn single_archive(
    application: &PreparedApplication,
    bootstrap: &GuestBootstrap,
    prefix: &[String],
    environment: Option<&GuestEnvironment>,
    formatter: Option<&[u8]>,
) -> Result<Vec<u8>, DefinitionError> {
    let setup = environment
        .map(|e| environment::recipe(e, prefix))
        .transpose()?;
    let protected_runtime = environment.is_some()
        && prefix
            .first()
            .is_some_and(|p| p == "/seedbox/progress/bin64/drrun");
    let formatter = formatter.filter(|_| environment.is_some_and(|e| !e.named_volumes.is_empty()));
    if bootstrap.init.is_empty() {
        return Err(invalid("guest bootstrap init is empty"));
    }
    let nodes = filesystem(&application.filesystem.bytes)?;
    let recipe = recipe(&application.launch, prefix)?;
    let mut archive = Newc::new(
        bootstrap.base_initramfs.len().next_multiple_of(4),
        ALIGNED_FILE_BYTES,
    );
    for name in [b"dev".as_slice(), b"proc", b"sys", b"seedbox"] {
        archive.owned(name, 0o40755, &[])?;
    }
    // Device identity is Linux console 5:1, not a normal empty file.
    let console_inode = archive.inode()?;
    archive.entry(
        b"dev/console",
        console_inode,
        &Node {
            mode: 0o20600,
            uid: 0,
            gid: 0,
            mtime: 0,
            kind: Kind::Character(5, 1),
        },
        1,
        &[],
    )?;
    archive.owned(b"init", 0o100755, &bootstrap.init)?;
    archive.owned(b"seedbox/application.bin", 0o100400, &recipe)?;
    if let Some(setup) = setup {
        archive.owned(b"seedbox/environment.bin", 0o100400, &setup)?;
    }
    if let Some(bytes) = formatter {
        archive.owned(b"seedbox/mke2fs", 0o100755, bytes)?;
    }
    // Realtime epoch for every boot; the shared PID 1 sets CLOCK_REALTIME
    // to epoch plus the machine counter plus the boot's offset kernel
    // argument before Ready. The offset is per boot, so not archived here.
    let mut clock = b"SBXCLK1\0".to_vec();
    clock.extend(bootstrap.epoch_seconds.to_le_bytes());
    archive.owned(b"seedbox/clock.bin", 0o100400, &clock)?;
    let mut groups: BTreeMap<Vec<u8>, (u32, u32)> = BTreeMap::new();
    for name in nodes.keys() {
        let (key, node) = resolve(&nodes, name)?;
        if matches!(node.kind, Kind::File(_)) {
            let group = groups.entry(key.to_vec()).or_insert((0, 0));
            group.1 = group
                .1
                .checked_add(1)
                .ok_or_else(|| invalid("hardlink count exceeds newc range"))?;
        }
    }
    let mut written = BTreeSet::new();
    for name in nodes.keys() {
        let (key, node) = resolve(&nodes, name)?;
        // Configured PV keeps its protected runtime outside the application
        // tree until the guest bind-mounts it read-only, after named volumes.
        // Otherwise a /seedbox volume could hide the instrumented bootstrap.
        let path = if protected_runtime
            && (name == b"seedbox/progress" || name.starts_with(b"seedbox/progress/"))
        {
            name.clone()
        } else {
            let mut path = b"rootfs".to_vec();
            if !name.is_empty() {
                path.push(b'/');
                path.extend(name);
            }
            path
        };
        let (inode, nlink, data) = match &node.kind {
            Kind::File(data) => {
                let group = groups.get_mut(key).unwrap();
                if group.0 == 0 {
                    group.0 = archive.inode()?;
                }
                (
                    group.0,
                    group.1,
                    if written.insert(key.to_vec()) {
                        data.as_slice()
                    } else {
                        &[]
                    },
                )
            }
            Kind::Symlink(data) => (archive.inode()?, 1, data.as_slice()),
            _ => (
                archive.inode()?,
                if matches!(node.kind, Kind::Directory) {
                    2
                } else {
                    1
                },
                &[][..],
            ),
        };
        archive.entry(&path, inode, node, nlink, data)?;
    }
    archive.owned(b"TRAILER!!!", 0, &[])?;
    let mut out = bootstrap.base_initramfs.clone();
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    out.extend(archive.output);
    Ok(out)
}

/// What Linux unpacks: each path's metadata and bytes, and the smallest name of
/// its hard-link group. Concatenated archives are read in order, skipping zero
/// padding between them; each trailer ends a link namespace. A later entry
/// for an existing path must be the same directory again.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Unpacked {
    mode: u32,
    uid: u32,
    gid: u32,
    mtime: u32,
    rdev: (u32, u32),
    data: Vec<u8>,
    group: Option<Vec<u8>>,
}
/// Names and data of each open hard-link group, by inode in this archive.
type Groups = BTreeMap<(u32, u32), (Vec<Vec<u8>>, Vec<u8>)>;
fn unpack(bytes: &[u8]) -> BTreeMap<Vec<u8>, Unpacked> {
    let mut out: BTreeMap<Vec<u8>, Unpacked> = BTreeMap::new();
    let mut groups = Groups::new();
    let mut archive = 0;
    let mut at = 0;
    let finish = |groups: &mut Groups, out: &mut BTreeMap<Vec<u8>, Unpacked>| {
        for (_, (names, data)) in std::mem::take(groups) {
            let first = names.iter().min().unwrap().clone();
            for name in names {
                let entry = out.get_mut(&name).unwrap();
                entry.data = data.clone();
                entry.group = Some(first.clone());
            }
        }
    };
    while at < bytes.len() {
        if bytes[at] == 0 {
            at += 1;
            continue;
        }
        assert_eq!(&bytes[at..at + 6], b"070701", "header at {at}");
        let field = |index: usize| {
            u32::from_str_radix(
                std::str::from_utf8(&bytes[at + 6 + index * 8..at + 14 + index * 8]).unwrap(),
                16,
            )
            .unwrap()
        };
        let (ino, mode, nlink, size) = (field(0), field(1), field(4), field(6) as usize);
        let name_end = at + 110 + field(11) as usize;
        // Up to the first NUL: a page-aligned file's name is padded with NULs.
        let padded = &bytes[at + 110..name_end];
        let name = padded[..padded.iter().position(|b| *b == 0).unwrap()].to_vec();
        let data_at = (name_end + 3) & !3;
        let data = bytes[data_at..data_at + size].to_vec();
        let entry = Unpacked {
            mode,
            uid: field(2),
            gid: field(3),
            mtime: field(5),
            rdev: (field(9), field(10)),
            data: data.clone(),
            group: None,
        };
        at = (data_at + size + 3) & !3;
        if name == b"TRAILER!!!" {
            finish(&mut groups, &mut out);
            archive += 1;
            continue;
        }
        if mode & 0o170000 == 0o100000 && nlink > 1 {
            let group = groups.entry((archive, ino)).or_default();
            group.0.push(name.clone());
            if !data.is_empty() {
                group.1 = data;
            }
        }
        if let Some(previous) = out.get(&name) {
            assert_eq!(previous, &entry, "{} repeated", name.escape_ascii());
            assert_eq!(
                mode & 0o170000,
                0o040000,
                "{} repeated",
                name.escape_ascii()
            );
        }
        out.insert(name, entry);
    }
    assert!(groups.is_empty(), "archive ends without a trailer");
    out
}
fn elf(machine: u16) -> Vec<u8> {
    // Structural ELF metadata only, never executed or translated.
    let mut b = vec![0; 128];
    b[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    b[16..18].copy_from_slice(&2u16.to_le_bytes());
    b[18..20].copy_from_slice(&machine.to_le_bytes());
    b[20..24].copy_from_slice(&1u32.to_le_bytes());
    b[32..40].copy_from_slice(&64u64.to_le_bytes());
    b[52..54].copy_from_slice(&64u16.to_le_bytes());
    b[54..56].copy_from_slice(&56u16.to_le_bytes());
    b[56..58].copy_from_slice(&1u16.to_le_bytes());
    b[64..68].copy_from_slice(&1u32.to_le_bytes());
    b[104..112].copy_from_slice(&1u64.to_le_bytes());
    b
}
type Member<'a> = (&'a str, tar::EntryType, u32, &'a [u8], Option<&'a str>);
fn tar_of(members: &[Member<'_>]) -> FilesystemArchive {
    let mut tar = tar::Builder::new(vec![]);
    for (name, kind, mode, data, link) in members {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(*kind);
        h.set_mode(*mode);
        h.set_uid(42);
        h.set_gid(43);
        h.set_mtime(1729);
        h.set_size(data.len() as u64);
        if matches!(kind, tar::EntryType::Char) {
            h.set_device_major(1).unwrap();
            h.set_device_minor(3).unwrap();
        }
        match link {
            Some(link) => tar.append_link(&mut h, name, link).unwrap(),
            None => tar.append_data(&mut h, name, *data).unwrap(),
        }
    }
    FilesystemArchive::new(tar.into_inner().unwrap()).unwrap()
}
fn application() -> PreparedApplication {
    use tar::EntryType::*;
    let long = format!("deep/{}/file", "x".repeat(120));
    PreparedApplication {
        filesystem: tar_of(&[
            ("application", Regular, 0o755, &[0, 255, 3], None),
            ("etc", Directory, 0o750, b"", None),
            ("etc/conf", Regular, 0o640, b"conf", None),
            // Large enough to be page-aligned.
            ("etc/large", Regular, 0o644, &[9; ALIGNED_FILE_BYTES], None),
            (&long, Regular, 0o600, b"long", None),
            ("hard", Link, 0o755, b"", Some("application")),
            ("sym", Symlink, 0o777, b"", Some("application")),
            ("dev/null", Char, 0o666, b"", None),
            ("fifo", Fifo, 0o644, b"", None),
            // Shadowed by the protected runtime, as is the first name of
            // this link group; the surviving names keep one group.
            ("seedbox/progress/old", Regular, 0o644, b"shadowed", None),
            ("survivor-a", Link, 0o644, b"", Some("seedbox/progress/old")),
            ("survivor-b", Link, 0o644, b"", Some("seedbox/progress/old")),
        ]),
        launch: Launch {
            argv: vec!["/application".into(), "space argument".into()],
            environment: BTreeMap::from([("A".into(), "x=y".into())]),
            working_directory: "/".into(),
            user: "42:43".into(),
        },
    }
}
/// A view without `/seedbox`, as a production image usually is.
fn plain_view() -> PreparedApplication {
    use tar::EntryType::*;
    PreparedApplication {
        filesystem: tar_of(&[
            ("application", Regular, 0o755, &[0, 255, 3], None),
            ("hard", Link, 0o755, b"", Some("application")),
        ]),
        ..application()
    }
}
fn runtime() -> FilesystemArchive {
    runtime_with(&[])
}
/// The runtime with explicit leading entries, such as its own `seedbox`.
fn runtime_with(leading: &[Member<'_>]) -> FilesystemArchive {
    use tar::EntryType::*;
    let mut members = leading.to_vec();
    members.extend_from_slice(&[
        (
            "seedbox/progress/bin64/drrun",
            Regular,
            0o755,
            b"drrun",
            None,
        ),
        ("seedbox/progress/lib/one", Regular, 0o644, b"one", None),
        (
            "seedbox/progress/lib/two",
            Link,
            0o644,
            b"",
            Some("seedbox/progress/lib/one"),
        ),
    ]);
    tar_of(&members)
}
/// The runtime, the runtime with its own `seedbox`, and an empty runtime.
fn runtimes() -> [FilesystemArchive; 3] {
    [
        runtime(),
        runtime_with(&[("seedbox", tar::EntryType::Directory, 0o700, b"", None)]),
        tar_of(&[]),
    ]
}
fn bootstrap(base: Vec<u8>) -> GuestBootstrap {
    GuestBootstrap {
        kernel: Kernel {
            image: vec![1],
            command_line: "explicit".into(),
        },
        init: elf(62),
        base_initramfs: base,
        epoch_seconds: 1729,
    }
}
fn environment(hostname: &str) -> GuestEnvironment {
    let mut e = GuestEnvironment::new(hostname, "127.0.0.1 localhost\n", false);
    e.named_volumes.push(NamedVolume {
        name: "data".into(),
        target: "/data".into(),
    });
    e
}
fn drrun(budget: &str) -> Vec<String> {
    vec![
        "/seedbox/progress/bin64/drrun".into(),
        "-blocks".into(),
        budget.into(),
    ]
}
fn same_tree(segmented: &[u8], single: &[u8], base: &[u8]) {
    assert!(segmented.starts_with(base) && single.starts_with(base));
    let start = (base.len() + 3) & !3;
    assert_eq!(unpack(&segmented[start..]), unpack(&single[start..]));
}

#[test]
fn segments_unpack_to_the_single_archive_tree() {
    let formatter = elf(62);
    let env = environment("db");
    for base in [vec![], vec![91, 0, 92], vec![1, 2, 3, 4]] {
        let boot = bootstrap(base.clone());
        let single =
            |app: &PreparedApplication, prefix: &[String], env: Option<&GuestEnvironment>| {
                single_archive(app, &boot, prefix, env, Some(&formatter)).unwrap()
            };
        for app in [application(), plain_view()] {
            same_tree(
                &boot_archive(&app, &boot).unwrap(),
                &single(&app, &[], None),
                &base,
            );
            for runtime in runtimes() {
                for prefix in [vec!["/wrapper".into()], drrun("32")] {
                    let derived = with_runtime(&app, &runtime, &prefix).unwrap();
                    same_tree(
                        &boot_derived(&derived, &boot).unwrap(),
                        &single(&derived.application, &prefix, None),
                        &base,
                    );
                    let configured =
                        boot_derived_configured(&derived, &boot, &env, Some(&formatter)).unwrap();
                    same_tree(
                        &configured.concat(),
                        &single(&derived.application, &prefix, Some(&env)),
                        &base,
                    );
                    // Rendering the runtime beside the view, never merged,
                    // gives the merged path's segments byte for byte.
                    let separate = boot_runtime_configured(
                        &app,
                        &runtime,
                        &prefix,
                        &boot,
                        &env,
                        Some(&formatter),
                    )
                    .unwrap();
                    assert_eq!(separate, configured);
                }
            }
            same_tree(
                &boot_archive_configured(&app, &boot, &env, Some(&formatter))
                    .unwrap()
                    .concat(),
                &single(&app, &[], Some(&env)),
                &base,
            );
        }
    }
}

/// So one view's image segment differs between runtimes: nothing may reuse
/// it by view alone.
#[test]
fn a_view_without_seedbox_takes_the_runtimes_own() {
    let boot = bootstrap(vec![]);
    let env = environment("db");
    let image = |runtime: &FilesystemArchive| {
        let segments = boot_runtime_configured(
            &plain_view(),
            runtime,
            &drrun("32"),
            &boot,
            &env,
            Some(&elf(62)),
        );
        unpack(&segments.unwrap().image)
    };
    let explicit = runtimes()[1].clone();
    let seedbox = &image(&explicit)[b"rootfs/seedbox".as_slice()];
    assert_eq!(
        (seedbox.mode, seedbox.uid, seedbox.gid, seedbox.mtime),
        (0o40700, 42, 43, 1729)
    );
    let implied = &image(&runtime())[b"rootfs/seedbox".as_slice()];
    assert_eq!((implied.mode, implied.uid, implied.mtime), (0o40755, 0, 0));
    // A runtime with nothing under /seedbox adds no directory to the view.
    assert!(!image(&runtimes()[2]).contains_key(b"rootfs/seedbox".as_slice()));
}

#[test]
fn segments_are_aligned_whole_archives_whose_links_stay_inside() {
    let boot = bootstrap(vec![]);
    let segments = boot_runtime_configured(
        &application(),
        &runtime(),
        &drrun("32"),
        &boot,
        &environment("db"),
        Some(&elf(62)),
    )
    .unwrap();
    let mut names = BTreeSet::new();
    for part in segments.parts() {
        // Whole pages, so the next segment starts on a page of the archive.
        assert!(part.len().is_multiple_of(SEGMENT_ALIGN));
        assert!(part.starts_with(b"070701"));
        let trailer = b"TRAILER!!!";
        let end = part.len() - part.iter().rev().take_while(|b| **b == 0).count();
        assert!(
            part[..end].ends_with(trailer),
            "segment ends in its trailer"
        );
        // Each segment unpacks alone, so every link group is complete in it.
        let alone = unpack(part);
        for (name, entry) in &alone {
            if entry.group.is_some() {
                assert!(!entry.data.is_empty(), "{}", name.escape_ascii());
            }
            if name != b"seedbox" {
                assert!(
                    names.insert(name.clone()),
                    "{} in two segments",
                    name.escape_ascii()
                );
            }
        }
    }
    let machine = unpack(&segments.machine);
    let runtime = unpack(&segments.runtime);
    let image = unpack(&segments.image);
    assert!(machine.contains_key(b"seedbox/application.bin".as_slice()));
    assert!(machine.contains_key(b"seedbox/environment.bin".as_slice()));
    assert!(runtime.contains_key(b"init".as_slice()));
    assert!(runtime.contains_key(b"seedbox/mke2fs".as_slice()));
    assert_eq!(
        runtime[b"seedbox/progress/lib/two".as_slice()].group,
        Some(b"seedbox/progress/lib/one".to_vec())
    );
    assert!(image.keys().all(|name| name.starts_with(b"rootfs")));
    assert!(!image.contains_key(b"rootfs/seedbox/progress/old".as_slice()));
    assert_eq!(image[b"rootfs/survivor-b".as_slice()].data, b"shadowed");
    assert_eq!(
        image[b"rootfs/survivor-b".as_slice()].group,
        Some(b"rootfs/survivor-a".to_vec())
    );
}

#[test]
fn machines_of_one_view_and_runtime_share_the_image_segment() {
    let app = application();
    let mut other = application();
    other.launch.argv = vec!["/other".into()];
    other.launch.user = "0:0".into();
    let mut later = bootstrap(vec![]);
    later.epoch_seconds = 86400;
    let first = boot_runtime_configured(
        &app,
        &runtime(),
        &drrun("32"),
        &bootstrap(vec![]),
        &environment("db-1"),
        Some(&elf(62)),
    )
    .unwrap();
    let second = boot_runtime_configured(
        &other,
        &runtime(),
        &drrun("64"),
        &later,
        &environment("db-2"),
        Some(&elf(62)),
    )
    .unwrap();
    assert_eq!(first.image, second.image);
    assert_eq!(first.runtime, second.runtime);
    assert_ne!(first.machine, second.machine);
    let mut without_volumes = environment("db-1");
    without_volumes.named_volumes.clear();
    let unformatted = boot_runtime_configured(
        &app,
        &runtime(),
        &drrun("32"),
        &bootstrap(vec![]),
        &without_volumes,
        None,
    )
    .unwrap();
    assert_eq!(unformatted.image, first.image);
    assert_ne!(unformatted.runtime, first.runtime);
}

#[test]
fn every_segment_is_whole_pages_and_large_files_start_on_a_page_of_the_archive() {
    // An opaque base of 22 bytes starts the machine segment's own entries at
    // offset 24; the segment still ends on a segment boundary.
    let large = vec![7u8; ALIGNED_FILE_BYTES];
    let view = tar_of(&[("big", tar::EntryType::Regular, 0o644, &large, None)]);
    // A launch environment this large makes the machine segment's
    // application record a large file too.
    let mut launch = application().launch;
    launch
        .environment
        .insert("LARGE".into(), "x".repeat(ALIGNED_FILE_BYTES));
    for base in [vec![], b"opaque backend archive".to_vec()] {
        let start = base.len().next_multiple_of(4);
        let segments = boot_runtime_configured(
            &PreparedApplication {
                filesystem: view.clone(),
                launch: launch.clone(),
            },
            &runtime_with(&[(
                "seedbox/progress/lib/big",
                tar::EntryType::Regular,
                0o644,
                &large,
                None,
            )]),
            &drrun("32"),
            &bootstrap(base),
            &environment("db"),
            Some(&elf(62)),
        )
        .unwrap();
        let mut at = 0;
        let mut aligned = vec![];
        for part in segments.parts() {
            assert!(part.len().is_multiple_of(SEGMENT_ALIGN));
            assert!(at % SEGMENT_ALIGN == 0);
            at += part.len();
        }
        let bytes = segments.concat();
        for entry in crate::test_support::boot_archive::entries(&bytes[start..]) {
            if entry.mode() & 0o170000 == 0o100000 && entry.size() >= ALIGNED_FILE_BYTES {
                assert_eq!((start + entry.data) % ARCHIVE_PAGE, 0, "{entry:?}");
                aligned.push(String::from_utf8(entry.name).unwrap());
            }
        }
        assert_eq!(
            aligned,
            [
                "seedbox/application.bin",
                "seedbox/progress/lib/big",
                "rootfs/big"
            ]
        );
    }
}

/// The protected runtime and the image are separate segments, and a hard
/// link cannot cross a trailer: a derived tree that links across is refused.
#[test]
fn a_hard_link_across_the_runtime_and_image_segments_is_refused() {
    use tar::EntryType::*;
    let linked = |from: &str, to: &str| DerivedApplication {
        application: PreparedApplication {
            filesystem: tar_of(&[
                (
                    "seedbox/progress/bin64/drrun",
                    Regular,
                    0o755,
                    b"drrun",
                    None,
                ),
                (to, Regular, 0o644, b"shared", None),
                (from, Link, 0o644, b"", Some(to)),
            ]),
            ..application()
        },
        execution_prefix: drrun("32"),
    };
    let boot = bootstrap(vec![]);
    let env = environment("db");
    for (from, to) in [
        ("seedbox/progress/lib/shared", "lib/shared"),
        ("lib/shared", "seedbox/progress/lib/shared"),
    ] {
        let error = boot_derived_configured(&linked(from, to), &boot, &env, Some(&elf(62)))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("hard link joins the protected runtime"),
            "{error}"
        );
    }
    // Links within one side stay one group.
    let within = boot_derived_configured(
        &linked("seedbox/progress/lib/two", "seedbox/progress/lib/one"),
        &boot,
        &env,
        Some(&elf(62)),
    )
    .unwrap();
    let runtime = unpack(&within.runtime);
    assert_eq!(
        runtime[b"seedbox/progress/lib/two".as_slice()].group,
        Some(b"seedbox/progress/lib/one".to_vec())
    );
}
