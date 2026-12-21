#!/usr/bin/env python3
"""Check fragment names against arm64 Kconfig and values after olddefconfig.

Kconfig itself resolves dependencies; this checks that none of our requests
were lost. Disabled symbols may be absent from .config when dependencies are
off, but must still exist in the source (so removed symbols cannot pass).
"""
import argparse
from pathlib import Path
import re


def settings(text):
    values = {}
    for line in text.splitlines():
        match = re.fullmatch(r"(CONFIG_\w+)=(.*)", line)
        disabled = re.fullmatch(r"# (CONFIG_\w+) is not set", line)
        if match:
            key, value = match.groups()
        elif disabled:
            key, value = disabled[1], "n"
        else:
            continue
        if key in values:
            raise ValueError(f"duplicate setting: {key}")
        values[key] = value
    return values


def defined_symbols(source):
    names = set()
    for path in source.rglob("Kconfig*"):
        if not path.is_file():
            continue
        parts = path.relative_to(source).parts
        if parts[0] == "arch" and len(parts) > 2 and parts[1] != "arm64":
            continue
        names.update("CONFIG_" + name for name in re.findall(
            r"^\s*(?:menu)?config\s+(\w+)\s*$", path.read_text(), re.M))
    return names


def errors(requested, actual, defined):
    failures = []
    for key, value in requested.items():
        if key not in defined:
            failures.append(f"{key}: not defined in arm64 Kconfig sources")
        elif actual.get(key, "n") != value:
            failures.append(f"{key}: requested {value}, resolved {actual.get(key, 'n')}")
    return failures


def fixture_errors(actual):
    # The spin fixture must observe an hrtimer expiry through timerfd.
    return [f"{key}: timerfd spin fixture requires y"
            for key in ("CONFIG_HIGH_RES_TIMERS", "CONFIG_TIMERFD")
            if actual.get(key) != "y"]


# The EL0 clock fast path (seedbox_vector.S, seedbox_fast.c) answers a time
# syscall without kernel_entry/kernel_exit and returns the syscall's value and
# charge. It is equivalent only while these stay off: entry/exit work it skips
# (shadow call stack, PAC keys, MTE, software PAN, pseudo-NMI priority, the
# A55 speculative-load TLBI), and clock reads or accounting the syscall path
# would add (time namespaces, user context tracking, native vtime, a random
# kernel stack offset drawn per syscall).
FAST_PATH_OFF = (
    "CONFIG_SHADOW_CALL_STACK", "CONFIG_ARM64_PTR_AUTH", "CONFIG_ARM64_MTE",
    "CONFIG_ARM64_SW_TTBR0_PAN", "CONFIG_ARM64_PSEUDO_NMI", "CONFIG_ARM64_ERRATUM_2441009",
    "CONFIG_TIME_NS", "CONFIG_CONTEXT_TRACKING_USER", "CONFIG_VIRT_CPU_ACCOUNTING_GEN",
    "CONFIG_RANDOMIZE_KSTACK_OFFSET_DEFAULT",
)


def fast_path_errors(actual, defined):
    return [f"{key}: not defined in arm64 Kconfig sources" if key not in defined
            else f"{key}: the EL0 clock fast path requires it off"
            for key in FAST_PATH_OFF if key not in defined or actual.get(key, "n") != "n"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("config", type=Path)
    # Several fragments merge in order, exactly as merge_config.sh applies
    # them, so an opt-in fragment may override a base setting on purpose and
    # every base setting it leaves alone is still checked.
    parser.add_argument("fragments", type=Path, nargs="+")
    args = parser.parse_args()
    requested = {}
    for fragment in args.fragments:
        requested.update(settings(fragment.read_text()))
    actual = settings(args.config.read_text())
    defined = defined_symbols(args.source)
    failures = errors(requested, actual, defined)
    failures.extend(fixture_errors(actual))
    failures.extend(fast_path_errors(actual, defined))
    if failures:
        raise SystemExit("configuration check failed:\n" + "\n".join(failures))
    print(f"verified {len(requested)} arm64 Kconfig symbols and resolved values")


if __name__ == "__main__":
    main()
