mod archive_bytes;
use super::*;
use seedbox_machine::test_support::factory_definition as definition;
use std::fs;
fn assets(root: &Path) {
    let kernel = super::super::test_image::program(&[super::super::test_image::Op::Spin]);
    fs::write(root.join("kernel"), kernel).unwrap();
    fs::write(
        root.join("init"),
        seedbox_machine::test_support::assets::image(guest::ELF_MACHINE),
    )
    .unwrap();
    fs::write(root.join("command-line"), " console=x\n").unwrap();
    fs::write(
        root.join("progress.tar"),
        seedbox_machine::test_support::assets::translator_runtime(guest::ELF_MACHINE),
    )
    .unwrap();
}
#[test]
fn mandatory_runtime_derivation_owns_inputs_and_preserves_original_workload() {
    let directory = tempfile::tempdir().unwrap();
    assets(directory.path());
    let mut factory = Factory::new(
        &std::env::current_exe().unwrap(),
        directory.path(),
        crate::machine::TEST_EPOCH_SECONDS,
    )
    .unwrap();
    let definition = definition::definition(0);
    let original = definition.clone();
    let first = factory.create(&definition).unwrap();
    fs::remove_dir_all(directory.path()).unwrap();
    let second = factory.create(&definition).unwrap();
    assert_eq!(definition, original);
    assert_eq!(first.initrd, second.initrd);
    assert_eq!(first.command_line, " console=x\n");
    assert!(first
        .initrd
        .bytes()
        .windows(8)
        .any(|bytes| bytes == b"SBXAPP3\0"));
    // A network interface adds the NIC and the guest's static address;
    // the networkless command line above is unchanged.
    let mut networked = definition.clone();
    networked.network = Some(
        seedbox_machine::definition::NetworkInterface::new(
            seedbox_machine::definition::MacAddress::new([2, 0, 0, 0, 0, 1]).unwrap(),
            std::net::Ipv4Addr::new(10, 0, 0, 1),
            24,
        )
        .unwrap(),
    );
    let networked = factory.create(&networked).unwrap();
    assert_eq!(
        networked.command_line,
        " console=x\n seedbox.ipv4=10.0.0.1/24"
    );
    assert_eq!(networked.network, Some([2, 0, 0, 0, 0, 1]));
    assert_eq!(networked.initrd, first.initrd);
    assert_eq!(first.network, None);
    let mut unsupported = definition;
    unsupported.resources.memory_bytes = 1;
    assert!(factory.create(&unsupported).is_err());
}
#[test]
fn missing_runtime_is_an_error_without_uninstrumented_fallback() {
    let directory = tempfile::tempdir().unwrap();
    assets(directory.path());
    fs::remove_file(directory.path().join("progress.tar")).unwrap();
    assert!(Factory::new(
        &std::env::current_exe().unwrap(),
        directory.path(),
        crate::machine::TEST_EPOCH_SECONDS
    )
    .is_err());
}
#[test]
fn a_retained_boot_archive_file_is_read_in_place_and_only_by_a_whole_capture() {
    use seedbox_machine::machine::Machine;
    let directory = tempfile::tempdir().unwrap();
    assets(directory.path());
    let mut factory = Factory::new(
        &std::env::current_exe().unwrap(),
        directory.path(),
        crate::machine::TEST_EPOCH_SECONDS,
    )
    .unwrap();
    let definition = definition::definition(0);
    let archive: Vec<u8> = (0..1 << 20).map(|i| (i % 251) as u8).collect();
    let length = archive.len() as u64;
    // Two segments, the first whole 16 KiB pages, as a boot archive's are.
    let split = 16 << 14;
    let first = directory.path().join("segment-0");
    let retained = directory.path().join("segment-1");
    fs::write(&first, &archive[..split]).unwrap();
    fs::write(&retained, &archive[split..]).unwrap();
    let rest = length - split as u64;
    let files = vec![(first.clone(), split as u64), (retained.clone(), rest)];
    let mut machine = factory
        .create_boot_archive_files(&definition, files.clone())
        .unwrap();
    assert_eq!(machine.initrd, super::super::Initrd::Files(files.into()));
    // The scratch directory holds the kernel but no copy of the archive.
    let scratch = machine.directory.path().to_owned();
    assert!(scratch.join("kernel").exists());
    assert!(!scratch.join("initrd").exists());
    // A whole capture holds the files' bytes in order, exactly as a capture
    // of a machine given those bytes does.
    let mut packaged = factory
        .create_boot_archive(&definition, archive.clone())
        .unwrap();
    assert!(packaged.directory.path().join("initrd").exists());
    let capture = |machine: &mut super::super::PVMachine| {
        let mut bytes = Vec::new();
        machine.snapshot().unwrap().write_to(&mut bytes).unwrap();
        bytes
    };
    assert!(capture(&mut machine) == capture(&mut packaged));
    // The machine still refers to the files and never wrote them.
    assert!(matches!(machine.initrd, super::super::Initrd::Files(_)));
    assert_eq!(fs::read(&first).unwrap(), &archive[..split]);
    assert_eq!(fs::read(&retained).unwrap(), &archive[split..]);
    // A file that no longer has its recorded length is not captured.
    let tail = &archive[split..];
    for changed in [&tail[1..], &[tail, &[0]].concat()[..]] {
        fs::write(&retained, changed).unwrap();
        let error = machine.snapshot().err().expect("changed file").to_string();
        assert!(
            error.contains(&format!("no longer {rest} bytes")),
            "{error}"
        );
    }
    // Guest RAM must hold the recorded length, as it must hold packaged bytes.
    let mut small = definition;
    small.resources.memory_bytes = 128 << 20;
    let error = factory
        .create_boot_archive_files(&small, vec![(retained, 512 << 20)])
        .err()
        .expect("archive larger than guest RAM")
        .to_string();
    assert!(error.contains("initrd"), "{error}");
}
