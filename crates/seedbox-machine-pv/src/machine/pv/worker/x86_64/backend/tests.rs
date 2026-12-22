use super::*;

fn pmu_cpuid(version: u8) -> kvm_cpuid_entry2 {
    kvm_cpuid_entry2 {
        function: 0xa,
        eax: 0x0730_0400 | u32::from(version),
        ebx: 0x7f,
        edx: 0x603,
        ..Default::default()
    }
}

fn vendor_cpuid(vendor: &[u8; 12]) -> kvm_cpuid_entry2 {
    kvm_cpuid_entry2 {
        function: 0,
        eax: 0xa,
        ebx: u32::from_le_bytes(vendor[..4].try_into().unwrap()),
        edx: u32::from_le_bytes(vendor[4..8].try_into().unwrap()),
        ecx: u32::from_le_bytes(vendor[8..].try_into().unwrap()),
        ..Default::default()
    }
}

#[test]
fn pmu_disable_capability_requires_explicit_disable() {
    for vendor in [b"GenuineIntel", b"AuthenticAMD", b"UnknownCPU!!"] {
        for version in [0, 2, 5] {
            assert_eq!(
                pmu_needs_disable(
                    KVM_PMU_CAP_DISABLE as i32,
                    &[vendor_cpuid(vendor), pmu_cpuid(version)],
                    false,
                ),
                Ok(true)
            );
        }
    }
    assert_eq!(
        pmu_needs_disable(KVM_PMU_CAP_DISABLE as i32, &[], false),
        Ok(true)
    );
}

#[test]
fn absent_pmu_disable_capability_accepts_only_intel_with_no_vpmu() {
    let intel = vendor_cpuid(b"GenuineIntel");
    // Non-version EAX bits do not advertise an Intel PMU when version is zero.
    assert_eq!(
        pmu_needs_disable(0, &[intel, pmu_cpuid(0)], false),
        Ok(false)
    );
    assert_eq!(
        pmu_needs_disable(2, &[intel, pmu_cpuid(0)], false),
        Ok(false)
    );
    for version in [1, 2, 5, 255] {
        assert_eq!(
            pmu_needs_disable(0, &[intel, pmu_cpuid(version)], false),
            Err("PV KVM cannot disable the guest PMU".into())
        );
    }
    assert!(pmu_needs_disable(0, &[], false).is_err());
    assert!(pmu_needs_disable(0, &[intel], false).is_err());
    assert!(pmu_needs_disable(0, &[pmu_cpuid(0)], false).is_err());
    assert!(pmu_needs_disable(0, &[intel, pmu_cpuid(0), pmu_cpuid(2)], false).is_err());
    assert!(pmu_needs_disable(
        0,
        &[intel, vendor_cpuid(b"AuthenticAMD"), pmu_cpuid(0)],
        false
    )
    .is_err());
}

#[test]
fn absent_pmu_disable_capability_rejects_amd_legacy_counters_with_leaf_a_zero() {
    // KVM's AMD PMU can expose K7 counters/MSRs/RDPMC despite a zero leaf A.
    for vendor in [b"AuthenticAMD", b"UnknownCPU!!"] {
        assert_eq!(
            pmu_needs_disable(0, &[vendor_cpuid(vendor), pmu_cpuid(0)], false),
            Err("PV KVM cannot disable the guest PMU".into())
        );
    }
}

#[test]
fn globally_disabled_pmu_is_authoritative_for_every_vendor() {
    for vendor in [b"GenuineIntel", b"AuthenticAMD", b"UnknownCPU!!"] {
        for version in [0, 2, 5] {
            let cpuid = [vendor_cpuid(vendor), pmu_cpuid(version)];
            assert_eq!(pmu_needs_disable(0, &cpuid, true), Ok(false));
            // Explicit VM disable remains preferred whenever supported.
            assert_eq!(
                pmu_needs_disable(KVM_PMU_CAP_DISABLE as i32, &cpuid, true),
                Ok(true)
            );
        }
    }
    assert_eq!(pmu_needs_disable(0, &[], true), Ok(false));
}

#[test]
fn module_pmu_parameter_requires_explicit_disabled_evidence() {
    for parameter in [Some("N\n"), Some("N")] {
        assert!(module_pmu_disabled(parameter));
    }
    for parameter in [
        None,
        Some(""),
        Some("Y\n"),
        Some("0\n"),
        Some("n\n"),
        Some(" N\n"),
        Some("N\nY\n"),
    ] {
        assert!(!module_pmu_disabled(parameter), "{parameter:?}");
        assert!(pmu_needs_disable(
            0,
            &[vendor_cpuid(b"AuthenticAMD"), pmu_cpuid(0)],
            module_pmu_disabled(parameter),
        )
        .is_err());
    }
}

/// Extended feature bits the guest never sees: SVM, the core, northbridge
/// and LLC performance counters, MONITORX, and the four Bulldozer-era
/// extensions the translator answers with #UD (XOP, LWP, FMA4, TBM).
const ABSENT_EXTENDED: u32 =
    1 << 2 | 1 << 11 | 1 << 15 | 1 << 16 | 1 << 21 | 1 << 23 | 1 << 24 | 1 << 28 | 1 << 29;

/// Hiding a feature in CPUID never disables the instruction in hardware, so
/// the mask has to match what the decoder refuses: a guest told it has XOP
/// would take an impossible #UD from code it is entitled to run.
#[test]
fn guest_cpuid_hides_every_extension_the_translator_refuses() {
    let entry = kvm_cpuid_entry2 {
        function: 0x8000_0001,
        eax: u32::MAX,
        ebx: u32::MAX,
        ecx: u32::MAX,
        edx: u32::MAX,
        ..Default::default()
    };
    let masked = guest_cpuid(CpuId::from_entries(&[entry]).unwrap());
    let out = &masked.as_slice()[0];
    assert_eq!(out.ecx & ABSENT_EXTENDED, 0);
    // Nothing else in the leaf changes, including LAHF/SAHF and long mode.
    assert_eq!(
        [out.eax, out.ebx, out.ecx | ABSENT_EXTENDED, out.edx],
        [u32::MAX; 4]
    );
}

#[test]
fn guest_pmu_cpuid_is_identical_with_disabled_or_absent_vpmu() {
    let disabled = guest_cpuid(CpuId::from_entries(&[pmu_cpuid(5)]).unwrap());
    let absent = guest_cpuid(CpuId::from_entries(&[pmu_cpuid(0)]).unwrap());
    assert_eq!(disabled, absent);
    let entry = &disabled.as_slice()[0];
    assert_eq!([entry.eax, entry.ebx, entry.ecx, entry.edx], [0; 4]);
}

/// Every feature the guest must not use to reach host time, entropy,
/// counters, waits or hypervisor interfaces is absent from guest CPUID.
#[test]
#[ignore = "requires /dev/kvm on an x86-64 PV host"]
fn pv_guest_cpuid_hides_host_sensitive_features() {
    let kvm = Kvm::new().unwrap();
    let cpuid = guest_cpuid(kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES).unwrap());
    let mut seen = 0;
    for entry in cpuid.as_slice() {
        let registers = [entry.eax, entry.ebx, entry.ecx, entry.edx];
        let hidden: [u32; 4] = match (entry.function, entry.index) {
            // MONITOR, PDCM, x2APIC, TSC-deadline, RDRAND, hypervisor; APIC.
            (1, _) => [
                0,
                0,
                1 << 3 | 1 << 15 | 1 << 21 | 1 << 24 | 1 << 30 | 1 << 31,
                1 << 9,
            ],
            (6, _) => [0, 0, 1, 0],
            // TSC_ADJUST, HLE, RTM, RDSEED; WAITPKG, RDPID.
            (7, 0) => [0, 1 << 1 | 1 << 4 | 1 << 11 | 1 << 18, 1 << 5 | 1 << 22, 0],
            (0xa | 0xb | 0x15 | 0x16 | 0x1f | 0x8000_001e | 0x8000_0022, _) => [u32::MAX; 4],
            (0x4000_0000..=0x4fff_ffff, _) => [u32::MAX; 4],
            // SVM, perf counters, MONITORX; XOP, LWP, FMA4, TBM.
            (0x8000_0001, _) => [0, 0, ABSENT_EXTENDED, 0],
            (0x8000_0007, _) => [u32::MAX, u32::MAX, u32::MAX, !(1 << 8)],
            (0x8000_0008, _) => [0, 1 << 4, 0xff, 0],
            _ => continue,
        };
        seen += 1;
        for (register, mask) in registers.iter().zip(hidden) {
            assert_eq!(
                register & mask,
                0,
                "{:#x}.{}: {registers:#x?}",
                entry.function,
                entry.index
            );
        }
    }
    assert!(seen >= 6, "expected the basic and extended feature leaves");
    let one = cpuid.as_slice().iter().find(|e| e.function == 1).unwrap();
    assert_eq!(one.ebx >> 24, 0, "initial APIC ID");
}

/// Host clocks the guest cannot read are never captured, restored or
/// witnessed; guest-writable architectural MSRs still are (bd-82e).
#[test]
fn host_clock_msrs_are_host_owned_and_architectural_msrs_are_not() {
    // TSC family, APIC base, TSC deadline, KVM PV range and Hyper-V synthetic
    // range, including VP_RUNTIME (0x40000010) and TIME_REF_COUNT (0x40000020).
    for index in [
        0x10,
        0x11,
        0x12,
        0x1b,
        0x3b,
        0x6e0,
        0x4b56_4d00,
        0x4b56_4dff,
        0x4000_0000,
        0x4000_0010,
        0x4000_0020,
        0x4000_00ff,
    ] {
        assert!(host_owned_msr(index), "{index:#x}");
    }
    // SYSENTER, PAT, EFER-adjacent syscall MSRs and FS/GS bases stay state.
    for index in [
        0x174,
        0x175,
        0x176,
        0x277,
        0xc000_0081,
        0xc000_0082,
        0xc000_0100,
        0xc000_0101,
        0xc000_0102,
        0x3fff_ffff,
        0x4000_0100,
    ] {
        assert!(!host_owned_msr(index), "{index:#x}");
    }
}

/// A stale exception or interrupt left by an earlier host-assisted delivery
/// is not deliverable state; an injected or pending one is witnessed whole.
#[test]
fn undeliverable_vcpu_event_leftovers_are_canonical() {
    let mut stale = kvm_vcpu_events::default();
    stale.exception.nr = 14;
    stale.exception.has_error_code = 1;
    stale.exception.error_code = 4;
    stale.exception_payload = 0xdead;
    stale.interrupt.nr = 48;
    stale.interrupt.soft = 1;
    stale.interrupt.shadow = 1;
    assert_eq!(evidence::exception_evidence(&stale), [0; 7]);
    assert_eq!(evidence::interrupt_evidence(&stale), [0, 0, 0, 1]);
    let mut live = stale;
    live.exception.pending = 1;
    live.interrupt.injected = 1;
    assert_eq!(
        evidence::exception_evidence(&live),
        [0, 14, 1, 1, 4, 0, 0xdead]
    );
    assert_eq!(evidence::interrupt_evidence(&live), [1, 48, 1, 1]);
    live.exception.pending = 0;
    live.exception.injected = 1;
    assert_eq!(evidence::exception_evidence(&live)[0], 1);
}

#[test]
fn undefined_attributes_of_null_segments_are_not_evidence() {
    let null = kvm_segment {
        selector: 3,
        unusable: 1,
        ..Default::default()
    };
    let state = |segment: kvm_segment| kvm_sregs {
        cs: segment,
        ds: segment,
        es: segment,
        fs: segment,
        gs: segment,
        ss: segment,
        tr: segment,
        ldt: segment,
        ..Default::default()
    };
    // What the processor kept from an earlier load of the same register.
    let kept = kvm_segment {
        base: 0x1000,
        limit: 0xffff_ffff,
        type_: 3,
        dpl: 3,
        db: 1,
        s: 1,
        g: 1,
        avl: 1,
        ..null
    };
    let (a, b) = (
        evidence::segment_evidence(&state(null)),
        evidence::segment_evidence(&state(kept)),
    );
    // CS, DS, ES, TR and LDT agree; FS and GS keep their bases, SS its DPL.
    for index in [0, 1, 2, 6, 7] {
        assert_eq!(a[index], b[index], "segment {index}");
    }
    for index in [3, 4] {
        assert_eq!(b[index], [0x1000, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    }
    assert_eq!(b[5], [0, 0, 3, 0, 0, 3, 0, 0, 0, 0, 0, 1]);
    // A usable segment keeps every field.
    let live = kvm_segment {
        unusable: 0,
        present: 1,
        ..kept
    };
    for segment in evidence::segment_evidence(&state(live)) {
        assert_eq!(segment, [0x1000, 0xffff_ffff, 3, 3, 1, 3, 1, 1, 0, 1, 1, 0]);
    }
}

/// Two vCPUs created at different host times report identical MSR state:
/// no captured register advances with host time (bd-82e: Hyper-V counters).
#[test]
#[ignore = "requires /dev/kvm on an x86-64 PV host"]
fn pv_msr_state_is_independent_of_host_time() {
    let make = || {
        let layout = super::super::boot::RamLayout::native(128 << 20).unwrap();
        Native::create(
            Rc::new(Memory::ram(layout).unwrap()),
            Rc::new(Memory::new(16384).unwrap()),
        )
        .unwrap()
    };
    let first = make();
    let a = first.read_msrs().unwrap();
    // The completed first sample precedes a second real KVM vCPU creation.
    // That positive kernel-work boundary separates observations without a
    // hoped-for host-time delay; only deterministic MSR contents are compared.
    let second = make();
    let b = second.read_msrs().unwrap();
    assert!(a.iter().all(|(index, _)| !host_owned_msr(*index)));
    assert_eq!(a, b);
}
