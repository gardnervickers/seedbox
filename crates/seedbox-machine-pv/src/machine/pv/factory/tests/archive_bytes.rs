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

#[cfg(feature = "pv-translator")]
fn compiler(name: &str, bytes: &[u8], extra: bool) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for path in [name, "extra"] {
        let mut h = tar::Header::new_ustar();
        h.set_mode(0o444);
        h.set_size(bytes.len() as u64);
        h.set_cksum();
        tar.append_data(&mut h, path, bytes).unwrap();
        if !extra {
            break;
        }
    }
    tar.into_inner().unwrap()
}

#[cfg(feature = "pv-translator")]
#[test]
fn translator_input_is_specific_to_one_architecture_and_one_entry() {
    let arm = |data: &[u8], extra| compiler("arm64-compiler", data, extra);
    let amd = |data: &[u8], extra| compiler("amd64-kernel", data, extra);
    for input in [
        arm(&[0; 388], false),
        arm(&[0; 515], false),
        arm(&[0; 40961], false),
        arm(&[0; 1024], true),
        amd(&[], false),
    ] {
        assert!(Runtime::translator(&input, 183).is_err());
    }
    for size in [516, 40960] {
        let input = arm(&vec![0; size], false);
        assert!(
            matches!(Runtime::translator(&input, 183), Ok(Some(Translator::Arm64(data))) if data.len() == size)
        );
        assert!(Runtime::translator(&input, 62).is_err());
    }
    for input in [amd(&[1], false), amd(&[], true)] {
        assert!(Runtime::translator(&input, 62).is_err());
    }
    assert!(matches!(
        Runtime::translator(&amd(&[], false), 62),
        Ok(Some(Translator::Amd64))
    ));
    let empty_tar = tar::Builder::new(Vec::new()).into_inner().unwrap();
    assert!(matches!(Runtime::translator(&empty_tar, 62), Ok(None)));
    assert!(matches!(Runtime::translator(&empty_tar, 183), Ok(None)));
    for (name, machine) in [("amd64-kernel", 62), ("arm64-compiler", 183)] {
        let mut tar = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_ustar();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_mode(0o755);
        h.set_size(0);
        h.set_cksum();
        tar.append_data(&mut h, name, std::io::empty()).unwrap();
        let bytes = tar.into_inner().unwrap();
        assert!(Runtime::translator(&bytes, machine).is_err());
    }
}

#[cfg(feature = "pv-translator")]
#[test]
fn translated_launch_retains_image_and_period_without_a_filesystem_overlay() {
    let (name, magic, image) = if guest::ELF_MACHINE == 62 {
        ("amd64-kernel", b"SBXAMD1\0", Vec::new())
    } else {
        ("arm64-compiler", b"SBXARM1\0", vec![0x53; 1024])
    };
    let directory = tempfile::tempdir().unwrap();
    assets(directory.path());
    fs::write(
        directory.path().join("progress.tar"),
        compiler(name, &image, false),
    )
    .unwrap();
    let mut factory = Factory::new(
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
        magic.as_slice(),
        &u32::MAX.to_le_bytes(),
        &(image.len() as u32).to_le_bytes(),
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
    let retained = segments.concat();
    fs::remove_dir_all(directory.path()).unwrap();
    let plain = factory.create(&app).unwrap();
    assert!(plain
        .initrd
        .bytes()
        .windows(prefix.len())
        .any(|v| v == prefix));
    assert_eq!(
        factory
            .create_configured(&app, &env)
            .unwrap()
            .initrd
            .bytes(),
        retained
    );
    assert_eq!(
        factory
            .create_boot_archive(&app, retained.clone())
            .unwrap()
            .initrd
            .bytes(),
        retained
    );
    for translator in [Translator::Arm64(vec![0x53; 1024]), Translator::Amd64] {
        assert!(seedbox_machine::application::boot_translated(
            &app.application,
            &factory.bootstrap,
            Some(&env),
            None,
            0,
            &translator,
        )
        .is_err());
    }
}
