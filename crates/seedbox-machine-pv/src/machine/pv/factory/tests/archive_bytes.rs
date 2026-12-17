use super::*;

#[test]
fn pure_configured_assembly_is_exact_creation_input_including_the_pv_budget() {
    let mut encodings = vec![];
    for budget in [1, 127] {
        let directory = tempfile::tempdir().unwrap();
        assets(directory.path());
        let mut factory = Factory::new(
            &std::env::current_exe().unwrap(),
            directory.path(),
            crate::machine::TEST_EPOCH_SECONDS,
        )
        .unwrap()
        .with_progress_budget(std::num::NonZeroU32::new(budget).unwrap());
        let mut definition = definition::definition(0);
        let original = definition.clone();
        let mut environment = seedbox_machine::application::GuestEnvironment::new(
            "node",
            "127.0.0.1 localhost\n",
            true,
        );
        environment
            .configs
            .insert("/etc/large.bin".into(), vec![0xa5; 65_537]);
        fs::remove_dir_all(directory.path()).unwrap();
        definition.resources.memory_bytes = 1;
        let expected = factory
            .boot_archive_configured(&definition, &environment)
            .unwrap()
            .concat();
        assert!(expected.len() > 65_537);
        assert!(factory
            .create_configured(&definition, &environment)
            .is_err());
        definition.resources.memory_bytes = original.resources.memory_bytes;
        assert_eq!(
            factory
                .boot_archive_configured(&definition, &environment)
                .unwrap()
                .concat(),
            expected
        );
        let machine = factory
            .create_configured(&definition, &environment)
            .unwrap();
        assert_eq!(machine.initrd.bytes(), expected);
        let direct = factory
            .create_boot_archive(&definition, expected.clone())
            .unwrap();
        assert_eq!(
            direct.initrd.bytes(),
            expected,
            "complete boot bytes must be used verbatim"
        );
        assert_eq!(definition, original);
        assert!(expected
            .windows(65_537)
            .any(|part| part.iter().all(|byte| *byte == 0xa5)));
        encodings.push(expected);
    }
    assert_ne!(
        encodings[0], encodings[1],
        "selected instrumentation budget must change actual boot bytes"
    );
}

#[cfg(all(feature = "arm64-translator", target_arch = "aarch64"))]
#[test]
fn translated_launch_retains_image_and_period_without_a_filesystem_overlay() {
    fn compiler(bytes: &[u8], extra: bool) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for name in ["arm64-compiler", "extra"] {
            let mut h = tar::Header::new_ustar();
            h.set_mode(0o444);
            h.set_size(bytes.len() as u64);
            h.set_cksum();
            tar.append_data(&mut h, name, bytes).unwrap();
            if !extra {
                break;
            }
        }
        tar.into_inner().unwrap()
    }
    let image = [0x53; 1024];
    for input in [
        compiler(&[0; 388], false),
        compiler(&[0; 515], false),
        compiler(&[0; 40961], false),
        compiler(&image, true),
    ] {
        assert!(Runtime::load(input).is_err());
    }
    for size in [516, 40960] {
        assert!(Runtime::load(compiler(&vec![0; size], false)).is_ok());
    }
    let directory = tempfile::tempdir().unwrap();
    assets(directory.path());
    fs::write(
        directory.path().join("progress.tar"),
        compiler(&image, false),
    )
    .unwrap();
    let factory = Factory::new(
        &std::env::current_exe().unwrap(),
        directory.path(),
        crate::machine::TEST_EPOCH_SECONDS,
    )
    .unwrap()
    .with_progress_budget(std::num::NonZeroU32::MAX);
    let app = definition::definition(0);
    let env = GuestEnvironment::new("node", "127.0.0.1 localhost\n", false);
    let segments = factory.boot_archive_configured(&app, &env).unwrap();
    let prefix = [
        b"SBXARM1\0".as_slice(),
        &u32::MAX.to_le_bytes(),
        &1024u32.to_le_bytes(),
        &image,
        b"SBXAPP2\0",
    ]
    .concat();
    assert!(segments.machine.windows(prefix.len()).any(|v| v == prefix));
    let native = seedbox_machine::application::boot_archive_configured(
        &app.application,
        &factory.bootstrap,
        &env,
        None,
    )
    .unwrap();
    assert_eq!(segments.image, native.image);
    assert_eq!(segments.runtime, native.runtime);
    assert!(seedbox_machine::application::boot_translated(
        &app.application,
        &factory.bootstrap,
        Some(&env),
        None,
        0,
        &image,
    )
    .is_err());
}
