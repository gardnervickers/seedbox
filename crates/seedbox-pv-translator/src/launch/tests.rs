use super::*;

#[test]
fn the_entry_instruction_must_fit_before_the_index() {
    for size in [0, 388, 512, 515, 40961, u64::MAX] {
        assert_eq!(Launch::new(1, size), None);
    }
    for period in [0, 1 << 32, u64::MAX] {
        assert_eq!(Launch::new(period, 516), None);
    }
    for size in [516, 40960] {
        for period in [1, u64::from(u32::MAX)] {
            let launch = Launch::new(period, size).unwrap();
            assert_eq!(Launch::decode(&launch.encode()), Some(launch));
        }
    }
}

#[test]
fn the_guest_decodes_little_endian_fields_and_revalidates_them() {
    let golden = *b"SBXARM1\0\x04\x03\x02\x01\x04\x02\0\0";
    let launch = Launch::new(0x0102_0304, 516).unwrap();
    assert_eq!(launch.encode(), golden);
    assert_eq!(Launch::decode(&golden), Some(launch));

    for i in 0..8 {
        let mut bytes = golden;
        bytes[i] ^= 1;
        assert_eq!(Launch::decode(&bytes), None);
    }
    for (period, size) in [(0u32, 516u32), (1, 515), (1, 40961)] {
        let mut bytes = golden;
        bytes[8..12].copy_from_slice(&period.to_le_bytes());
        bytes[12..].copy_from_slice(&size.to_le_bytes());
        assert_eq!(Launch::decode(&bytes), None);
    }
}
