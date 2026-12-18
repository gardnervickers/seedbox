use super::*;

#[test]
fn configuration_rejects_unrepresentable_or_overlapping_inputs() {
    assert_eq!(configure(1, 516, 0).unwrap().capacity, 65536);
    assert_eq!(
        configure(u32::MAX.into(), 40960, 1).unwrap().length,
        ARENA + 4096
    );
    assert_eq!(configure(1, 516, 65536).unwrap().length, ARENA + (16 << 20));
    for (period, image, slots) in [
        (0, 516, 1),
        (1 << 32, 516, 1),
        (1, 515, 1),
        (1, 40961, 1),
        (1, 516, 65537),
        (1, 516, u64::MAX),
    ] {
        assert!(configure(period, image, slots).is_none());
    }
}

#[test]
fn only_the_control_page_and_guarded_stack_are_writable() {
    for size in (516..=40960).filter(|size| matches!(size % 4096, 0 | 1 | 4095) || *size == 516) {
        for (capacity, pages) in [
            (1, 1),
            (4, 1),
            (5, 2),
            (8191, 2048),
            (8192, 2048),
            (8193, 2049),
            (16383, 4096),
            (16384, 4096),
            (16385, 4096),
            (32767, 4096),
            (32768, 4096),
            (32769, 4096),
            (65532, 4096),
            (65533, 4096),
            (65535, 4096),
            (65536, 4096),
            (0, 4096),
        ] {
            let config = configure(97, size, capacity).unwrap();
            assert_eq!(config.period, 97);
            assert_eq!(config.pages, (config.length - INDEX) / PAGE_BYTES);
            assert_eq!(config.length, ARENA + pages * PAGE_BYTES);
            assert_eq!(
                config.image_span,
                (size as u32).div_ceil(PAGE_BYTES) * PAGE_BYTES
            );
            let expected = [
                (0, 0x1000, READ | WRITE, 0),
                (0x2000, 0x6000, READ | WRITE, 0),
                (0x6000, 0x6000 + config.image_span, READ | EXEC, 1),
                (0x10000, 0x60000, READ, 0),
                (0x60000, config.length, READ | EXEC, 0),
            ];
            let mut end = 0;
            for (i, (start, limit, protection, image)) in expected.into_iter().enumerate() {
                let r = config.region(i as u32).unwrap();
                assert!(end <= r.offset);
                end = r.offset + r.length;
                assert!(end <= config.length);
                assert_eq!(
                    (r.offset, end, r.protection, r.image),
                    (start, limit, protection, image)
                );
            }
            assert_eq!(config.region(5), None);
            assert_eq!(config.region(u32::MAX), None);
        }
    }
}
