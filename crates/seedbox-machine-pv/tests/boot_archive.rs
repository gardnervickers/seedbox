#![cfg(seedbox_pv)]
//! The root a boot archive unpacks into, booted through the public factory.
//! The ARM guest kernel takes page-aligned files' pages from the archive in
//! place; the same archive without alignment is copied. The guest must see
//! the same root either way, and no file page may also be free memory.
use seedbox_machine::application::GuestEnvironment;
use seedbox_machine::clock::{Clock, SimulationClock};
use seedbox_machine::definition::{
    FilesystemArchive, Launch, MachineDefinition, PreparedApplication, Resources,
};
use seedbox_machine::machine::{Machine, RunContext, Timestamp};
use seedbox_machine::pv::{Inbox, Outbox, Output, Response, Stream};
use seedbox_machine::rng::RngStream;
use seedbox_machine::test_support::boot_archive::{entries, unaligned};
use seedbox_machine::test_support::prepared_image::input;
use seedbox_machine::test_support::TEST_EPOCH_SECONDS;
use seedbox_machine_pv::machine::pv::{Factory, PVMachine};
use seedbox_test_time::{GuestProgress, HangGuard};
use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

const PAGE: usize = 4096;

struct FixtureRng(u8);
impl RngStream for FixtureRng {
    fn fill_bytes(&mut self, bytes: &mut [u8]) {
        for byte in bytes {
            *byte = self.0;
            self.0 = self.0.wrapping_add(1);
        }
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(14695981039346656037, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(1099511628211)
    })
}
/// Bytes that differ from page to page, so a page in the wrong place shows.
fn pattern(length: usize, seed: u8) -> Vec<u8> {
    (0..length)
        .map(|i| (i as u8).wrapping_mul(31) ^ (i >> 12) as u8 ^ seed)
        .collect()
}

/// One entry of the test tree and what the guest must see for it.
struct Planned {
    path: String,
    kind: tar::EntryType,
    mode: u32,
    owner: (u32, u32),
    mtime: u64,
    data: Vec<u8>,
    link: Option<String>,
    nlink: u32,
}
fn planned() -> Vec<Planned> {
    let fixture = std::fs::read(input("SEEDBOX_PV_ROOT_FIXTURE")).unwrap();
    // Path components of 250 bytes up to a path of 4088 bytes: "rootfs/" and
    // a NUL make the name field PATH_MAX, so the file cannot be padded.
    let mut long = String::from("long");
    while long.len() + 251 < 4088 - 5 {
        long.push('/');
        long.push_str(&"l".repeat(250));
    }
    long.push('/');
    long.push_str(&"f".repeat(4088 - long.len() - 1));
    use tar::EntryType as T;
    let file = |path: &str, mode, owner, data: Vec<u8>| Planned {
        path: path.into(),
        kind: T::Regular,
        mode,
        owner,
        mtime: 1_700_000_000 + path.len() as u64,
        data,
        link: None,
        nlink: 1,
    };
    let other = |path: &str, kind, mode, link: Option<&str>| Planned {
        path: path.into(),
        kind,
        mode,
        owner: (0, 0),
        mtime: 1_600_000_000,
        data: vec![],
        link: link.map(Into::into),
        nlink: if kind == T::Directory { 2 } else { 1 },
    };
    vec![
        other("bin", T::Directory, 0o755, None),
        file("bin/root-fixture", 0o755, (0, 0), fixture),
        other("data", T::Directory, 0o750, None),
        // Whole pages only, pages and a tail, one page short of the
        // threshold (not aligned), one tail byte over a large file.
        file("data/pages", 0o644, (1234, 2345), pattern(4 * PAGE, 1)),
        file("data/tail", 0o600, (1, 2), pattern(3 * 4 * PAGE + 123, 2)),
        file("data/under", 0o644, (0, 0), pattern(4 * PAGE - 1, 3)),
        file("data/large", 0o755, (0, 0), pattern((1 << 20) + 1, 4)),
        file("data/small", 0o640, (7, 8), b"small\n".to_vec()),
        file("data/empty", 0o644, (0, 0), vec![]),
        // A hard-link group with large data: the archive carries it with the
        // first name and links the second.
        Planned {
            nlink: 2,
            ..file("data/linked", 0o644, (5, 6), pattern(40_000, 5))
        },
        // Both names are one inode: the first name's metadata.
        Planned {
            kind: T::Link,
            link: Some("data/linked".into()),
            nlink: 2,
            mtime: 1_700_000_000 + "data/linked".len() as u64,
            ..file("data/linked-again", 0o644, (5, 6), vec![])
        },
        other("data/symlink", T::Symlink, 0o777, Some("large")),
        other("data/fifo", T::Fifo, 0o644, None),
        file(&long, 0o644, (0, 0), pattern(5 * PAGE, 6)),
    ]
}
fn definition(tree: &[Planned]) -> MachineDefinition {
    let mut archive = tar::Builder::new(Vec::new());
    for entry in tree {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(entry.kind);
        header.set_mode(entry.mode);
        header.set_uid(entry.owner.0.into());
        header.set_gid(entry.owner.1.into());
        header.set_mtime(entry.mtime);
        header.set_size(entry.data.len() as u64);
        match &entry.link {
            Some(link) => archive.append_link(&mut header, &entry.path, link).unwrap(),
            None => archive
                .append_data(&mut header, &entry.path, entry.data.as_slice())
                .unwrap(),
        }
    }
    MachineDefinition {
        name: "root".into(),
        resources: Resources {
            memory_bytes: 256 << 20,
        },
        application: PreparedApplication {
            filesystem: FilesystemArchive::new(archive.into_inner().unwrap()).unwrap(),
            launch: Launch {
                argv: vec!["/bin/root-fixture".into()],
                environment: BTreeMap::new(),
                working_directory: "/".into(),
                user: "0:0".into(),
            },
        },
        disk: None,
        network: None,
    }
}

/// Run until the fixture's outcome; its standard output.
fn output(mut machine: PVMachine) -> String {
    let clock = SimulationClock::new(0);
    let mut rng = FixtureRng(7);
    let mut inbox = VecDeque::new();
    let mut events: Vec<Output> = Vec::new();
    // Boot and launch under DynamoRIO (10 simulated seconds), the walk, the
    // fill and the second walk: no sleeps, a few simulated seconds of work.
    let guard = HangGuard::new("native root walk", Duration::from_secs(300));
    let mut progress =
        GuestProgress::new("root walk", Duration::ZERO, Duration::from_secs(60), 0).unwrap();
    loop {
        guard.remaining().unwrap();
        let now = Timestamp::from_nanos(clock.now());
        let upto = progress
            .next(Duration::from_nanos(clock.now()), Duration::from_millis(5))
            .unwrap_or_else(|error| panic!("{error}: {events:?}"));
        let upto = Timestamp::from_nanos(upto.as_nanos().try_into().unwrap());
        machine
            .run(
                &mut RunContext {
                    execution: Default::default(),
                    worker: &mut (),
                    clock: &clock,
                    rng: &mut rng,
                    inbox: Inbox::new(&mut inbox, now),
                    outbox: Outbox::new(&mut events, now, upto),
                },
                upto,
            )
            .unwrap();
        clock.set(upto.as_nanos());
        let stream = |selected| {
            events
                .iter()
                .filter_map(|e| match &e.payload {
                    Response::ApplicationOutput { stream, bytes } if *stream == selected => {
                        Some(bytes.as_slice())
                    }
                    _ => None,
                })
                .flatten()
                .copied()
                .collect::<Vec<_>>()
        };
        let outcome = events.iter().find_map(|e| match e.payload {
            Response::ApplicationOutcome { code } => Some(code),
            _ => None,
        });
        if let Some(code) = outcome {
            let stderr = String::from_utf8_lossy(&stream(Stream::Stderr)).into_owned();
            assert_eq!(code, 0, "{stderr}");
            return String::from_utf8(stream(Stream::Stdout)).unwrap();
        }
    }
}

/// The initrd memory the kernel frees, in KiB. ARM: every whole page of the
/// archive (it starts on a page) but those its kernel takes for the files
/// whose data starts on a page, each of their whole pages. x86: its kernel
/// copies every file and frees every page, the partial last one too.
fn freed_kib(archive: &[u8]) -> usize {
    let pages = if cfg!(target_arch = "aarch64") {
        let adopted: usize = entries(archive)
            .iter()
            .filter(|e| e.mode() & 0o170000 == 0o100000 && e.data % PAGE == 0)
            .map(|e| e.size() / PAGE)
            .sum();
        archive.len() / PAGE - adopted
    } else {
        archive.len().div_ceil(PAGE)
    };
    pages * PAGE / 1024
}

/// "E path key=value..." lines by path.
fn listing(output: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    output
        .lines()
        .filter_map(|line| line.strip_prefix("E "))
        .map(|line| {
            let mut words = line.split(' ');
            let path = words.next().unwrap().to_string();
            let fields = words
                .map(|w| {
                    let (k, v) = w.split_once('=').unwrap();
                    (k.to_string(), v.to_string())
                })
                .collect();
            (path, fields)
        })
        .collect()
}
fn line<'a>(output: &'a str, prefix: &str) -> &'a str {
    output
        .lines()
        .find_map(|l| l.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("no {prefix:?} line in:\n{output}"))
}

#[test]
#[ignore = "requires native PV worker, factory assets and SEEDBOX_PV_ROOT_FIXTURE"]
fn the_root_is_the_same_whether_its_pages_are_taken_or_copied() {
    let mut factory = Factory::new(
        &input("SEEDBOX_PV_WORKER"),
        &input("SEEDBOX_PV_ASSETS"),
        TEST_EPOCH_SECONDS,
    )
    .unwrap();
    let tree = planned();
    let definition = definition(&tree);
    let environment = GuestEnvironment::new("root", "127.0.0.1 localhost\n", false);
    let aligned = factory
        .boot_archive_configured(&definition, &environment)
        .unwrap()
        .concat();
    let copied = unaligned(&aligned);
    assert_ne!(aligned, copied);
    let mut outputs = vec![];
    for archive in [&aligned, &copied] {
        let output = output(
            factory
                .create_boot_archive(&definition, archive.clone())
                .unwrap(),
        );
        // The kernel took exactly the aligned files' whole pages.
        assert_eq!(
            line(&output, "FREED ").parse::<usize>().unwrap(),
            freed_kib(archive),
            "{output}"
        );
        // Filling free memory overwrote no file's page.
        let digests = line(&output, "D before=");
        let (before, after) = digests.split_once(" after=").unwrap();
        assert_eq!(before, after, "{output}");
        let filled: usize = line(&output, "FILLED ")
            .trim_end_matches(" MiB")
            .parse()
            .unwrap();
        assert!(filled >= 64, "{output}");
        eprintln!(
            "archive {} bytes: freed {} KiB, filled {filled} MiB",
            archive.len(),
            freed_kib(archive)
        );
        outputs.push(output);
    }
    assert!(freed_kib(&aligned) < freed_kib(&copied) || cfg!(target_arch = "x86_64"));
    // Every entry, with its inode number, metadata, contents and place in
    // directory order, and statfs: identical. Only the fill differs, as the
    // free memory the kernel reports differs.
    let walk = |output: &str| {
        output
            .lines()
            .filter(|l| l.starts_with("E ") || l.starts_with("S "))
            .map(String::from)
            .collect::<Vec<_>>()
    };
    assert_eq!(walk(&outputs[0]), walk(&outputs[1]));
    assert_eq!(
        line(&outputs[0], "D before="),
        line(&outputs[1], "D before=")
    );
    // And as the archive says, for the planned tree.
    let seen = listing(&outputs[0]);
    for entry in &tree {
        let fields = seen
            .get(&format!("/{}", entry.path))
            .unwrap_or_else(|| panic!("{} not in the root", entry.path));
        let kind = match entry.kind {
            tar::EntryType::Directory => 0o040000,
            tar::EntryType::Symlink => 0o120000,
            tar::EntryType::Fifo => 0o010000,
            _ => 0o100000,
        };
        assert_eq!(
            fields["mode"],
            format!("{:o}", kind | entry.mode),
            "{}",
            entry.path
        );
        assert_eq!(
            (fields["uid"].as_str(), fields["gid"].as_str()),
            (
                entry.owner.0.to_string().as_str(),
                entry.owner.1.to_string().as_str()
            ),
            "{}",
            entry.path
        );
        if kind == 0o040000 {
            continue;
        }
        assert_eq!(
            fields["mtime"],
            format!("{}.000000000", entry.mtime),
            "{}",
            entry.path
        );
        assert_eq!(fields["nlink"], entry.nlink.to_string(), "{}", entry.path);
        match entry.kind {
            tar::EntryType::Symlink => {
                assert_eq!(fields["target"], *entry.link.as_ref().unwrap())
            }
            tar::EntryType::Fifo => {}
            _ => {
                let data = match entry.kind {
                    tar::EntryType::Link => {
                        &tree.iter().find(|e| e.path == "data/linked").unwrap().data
                    }
                    _ => &entry.data,
                };
                assert_eq!(fields["size"], data.len().to_string(), "{}", entry.path);
                assert_eq!(
                    fields["fnv"],
                    format!("{:016x}", fnv(data)),
                    "{}",
                    entry.path
                );
            }
        }
    }
}
