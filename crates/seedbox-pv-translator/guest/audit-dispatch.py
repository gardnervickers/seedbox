#!/usr/bin/env python3
"""Build-time safety audit for the assembled ARM64 EL0 dispatcher (0..SB_COMPILE).

Verifies directly against objdump disassembly of runtime.elf that the hand-written
dispatcher obeys every invariant required by policy/recovery.rs::dispatch():
  1. Every mnemonic is on an explicit allowlist, which excludes every
     flag-setting and flag-reading instruction, so NZCV never changes here.
  2. Zero writes to SP, X0..X8, X16, X19..X30, and zero BL/BLR calls,
     including pre-index and post-index writeback on loads and stores.
  3. Every store writes strictly into the control page ([x16, ...]).
  4. Every register write is covered by recovery::dispatch(ip + 4)'s restore mask
     (or is an idempotent restore from [x16, #reg*8] covered by ip's mask, or is
     one of the two exact debit commits to w18 at SB_PAID-4 / SB_VERIFIED_PAID-4).
  5. Exact gate locations: `svc #0` only at SB_SYSCALL; `brk` only at SB_PAY_GATE,
     SB_MISS_GATE, and SB_PUBLISH_GATE with their exact immediates.
  6. Zero words only fill a run up to the next .org boundary, never code.

restore_mask below mirrors policy/recovery.rs::dispatch. A host test compares
the two over the whole audited range, so the mirror cannot drift silently.
"""
import re
import subprocess
import sys
from pathlib import Path

# The whole dispatcher uses these and nothing else. Every flag setter
# (adds, subs, cmp, ccmp, ...), every flag reader (b.cond, csel, adc, ...)
# and every call is absent, which is what keeps NZCV untouched.
ALLOWED_MNEMONICS = {
    "add", "and", "b", "br", "brk", "cbnz", "cbz", "eor", "ldar", "ldp",
    "ldr", "ldrb", "ldrh", "mov", "orr", "stp", "str", "sub", "svc",
    "tbnz", "tbz",
}
NO_DEST_MNEMONICS = {
    "b", "br", "cbz", "cbnz", "tbz", "tbnz", "nop", "svc", "brk", "str", "stp",
}
LOAD_MNEMONICS = {"ldr", "ldrb", "ldrh", "ldp", "ldar", "ldarb", "ldarh"}
# Every spelling of a store, so an unexpected one is still checked against
# the control page instead of being treated as a plain register write.
STORE_MNEMONICS = {
    "str", "strb", "strh", "stp", "stur", "sturb", "sturh", "stlr", "stlrb",
    "stlrh", "stnp", "stxr", "stlxr", "stxrb", "stlxrb", "stxrh", "stlxrh",
    "staddl", "stadd", "stset", "stclr", "steor", "stsmax", "stumax",
}


def parse_defines(header: Path) -> dict[str, int]:
    defs: dict[str, int] = {}
    for line in header.read_text().splitlines():
        m = re.match(r"^\s*#define\s+(SB_[A-Z0-9_]+)\s+(0x[0-9a-fA-F]+|\d+)\b", line)
        if m:
            defs[m.group(1)] = int(m.group(2), 0)
    return defs


def parse_reg(tok: str) -> int | None:
    tok = tok.strip().rstrip(",").lower()
    if tok in ("sp", "wsp"):
        return 31
    if tok in ("xzr", "wzr"):
        return None
    m = re.fullmatch(r"[xw]([0-9]|[12][0-9]|30)", tok)
    return int(m.group(1)) if m else None


def restore_mask(ip: int, d: dict[str, int]) -> int:
    """Exact mirror of crates/seedbox-pv-translator/src/policy/recovery.rs::dispatch."""
    base = (1 << 16) | (1 << 17) | (1 << 18)
    pair = (1 << 14) | (1 << 15)
    syscall = d["SB_PAY_GATE"] + 8
    if d["SB_RETRY"] <= ip < d["SB_SLOW"]:
        return base
    if ip >= d["SB_FAST"] or ip == syscall + 4:
        return base | (pair if ip > d["SB_FAST"] else 0)
    if ip == syscall:
        return base
    start = 0 if ip < d["SB_RESUME"] else d["SB_RESUME"]
    if ip >= start + 16:
        return base | (0x3F << 9)
    return base


def writeback_reg(ops: str) -> int | None:
    """Pre-index `[xN, #off]!` or post-index `[xN], #off` writes xN."""
    m = re.search(r"\[([xw][0-9]+|sp)(?:,[^]]*)?\]\s*(!|,)", ops)
    return parse_reg(m.group(1)) if m else None


def written_regs(mnem: str, ops: str) -> tuple[list[int], bool]:
    """Return (written GPR indices, is_self_restore_from_control_page)."""
    parts = [p.strip() for p in ops.split(",")] if ops.strip() else []
    if mnem in ("bl", "blr"):
        return ([30], False)
    if mnem in NO_DEST_MNEMONICS or mnem in STORE_MNEMONICS:
        # A store writes no register unless it indexes with writeback.
        wb = writeback_reg(ops)
        return ([wb] if wb is not None else [], False)
    if mnem == "ldp":
        regs = [r for r in (parse_reg(parts[0]), parse_reg(parts[1])) if r is not None]
        # Pre-index or post-index writeback: ldp x13, x14, [x17], #16
        wb = writeback_reg(ops)
        if wb is not None and wb not in regs:
            regs.append(wb)
        m_ctl = re.search(r"\[x16,\s*#(0x[0-9a-f]+|\d+)\]$", ops)
        if m_ctl and len(regs) == 2 and regs[1] == regs[0] + 1:
            off = int(m_ctl.group(1), 0)
            if off == regs[0] * 8:
                return (regs, True)
        return (regs, False)
    if mnem in LOAD_MNEMONICS:
        regs = []
        r0 = parse_reg(parts[0])
        if r0 is not None:
            regs.append(r0)
        wb = writeback_reg(ops)
        if wb is not None and wb not in regs:
            regs.append(wb)
        m_ctl = re.search(r"\[x16,\s*#(0x[0-9a-f]+|\d+)\]$", ops)
        if m_ctl and len(regs) == 1 and mnem == "ldr":
            off = int(m_ctl.group(1), 0)
            if off == regs[0] * 8:
                return (regs, True)
        return (regs, False)
    # Standard ALU / mov / adr: first operand is destination.
    if parts:
        r0 = parse_reg(parts[0])
        return ([r0] if r0 is not None else [], False)
    return ([], False)


def main() -> int:
    if len(sys.argv) != 3:
        print(f"usage: {sys.argv[0]} runtime.elf dynamic.h", file=sys.stderr)
        return 2
    elf = Path(sys.argv[1])
    defs = parse_defines(Path(sys.argv[2]))
    required = [
        "SB_PAID", "SB_RESUME", "SB_LOOKUP", "SB_PAY_GATE",
        "SB_FAST", "SB_RETRY", "SB_SLOW",
        "SB_VERIFY", "SB_VERIFIED_PAID", "SB_COMPILE",
        "SB_PAY", "SB_MISS", "SB_PUBLISH",
    ]
    for name in required:
        if name not in defs:
            print(f"missing {name} in {sys.argv[2]}", file=sys.stderr)
            return 1
    miss_gate = defs["SB_PAY_GATE"] + 4
    syscall_gate = defs["SB_PAY_GATE"] + 8
    publish_gate = defs["SB_PAY_GATE"] + 16

    stop = defs["SB_COMPILE"]
    out = subprocess.check_output(
        ["objdump", "-d", f"--start-address=0", f"--stop-address={stop}", str(elf)],
        text=True,
    )
    errors: list[str] = []
    seen_gates: dict[int, tuple[str, str]] = {}
    checked = 0
    # The dispatcher is laid out with .org, so the assembler fills the space
    # before each boundary with zero words. Nothing else may be zero.
    boundaries = sorted(
        defs[name] for name in
        ("SB_RESUME", "SB_LOOKUP", "SB_PAY_GATE", "SB_FAST", "SB_RETRY",
         "SB_SLOW", "SB_VERIFY", "SB_COMPILE")
    )
    listing = []
    for line in out.splitlines():
        m = re.match(r"^\s*([0-9a-f]+):\s+([0-9a-f]{8})\s+(\S+)(?:\s+(.*))?$", line)
        if not m:
            continue
        ip = int(m.group(1), 16)
        if ip >= stop:
            continue
        listing.append((ip, int(m.group(2), 16), m.group(3).lower(),
                        (m.group(4) or "").split("//")[0].strip()))
    words = {ip: word for ip, word, _, _ in listing}
    for ip, word, mnem, ops in listing:
        if word == 0:
            # A zero word is filler only when the run reaches a boundary.
            following = [b for b in boundaries if b > ip]
            gap = following[0] if following else stop
            if all(words.get(at, 0) == 0 for at in range(ip, gap, 4)):
                continue
            errors.append(f"{ip:#x}: zero word inside code")
            continue
        checked += 1

        # 1. Only the allowlist, which has no flag setter and no flag reader.
        if mnem not in ALLOWED_MNEMONICS:
            errors.append(f"{ip:#x}: mnemonic outside the dispatcher set: {mnem} {ops}")
        if mnem.startswith("b."):
            errors.append(f"{ip:#x}: conditional branch reads NZCV: {mnem} {ops}")

        # 2. Exact gate placement.
        if mnem == "svc":
            seen_gates[ip] = (mnem, ops)
            if ip != syscall_gate or ops != "#0x0":
                errors.append(f"{ip:#x}: unexpected svc: {mnem} {ops}")
        elif mnem == "brk":
            seen_gates[ip] = (mnem, ops)
            expected = {
                defs["SB_PAY_GATE"]: f"#{defs['SB_PAY']:#x}",
                miss_gate: f"#{defs['SB_MISS']:#x}",
                publish_gate: f"#{defs['SB_PUBLISH']:#x}",
            }
            if expected.get(ip) != ops.lower():
                errors.append(f"{ip:#x}: unexpected brk: {mnem} {ops}")

        # 3. Every store must target the control page [x16, ...].
        if mnem in STORE_MNEMONICS:
            if "[x16" not in ops.lower():
                errors.append(f"{ip:#x}: store outside control page: {mnem} {ops}")

        # 4. Register-write safety & recovery coverage.
        regs, self_restore = written_regs(mnem, ops)
        allowed = {9, 10, 11, 12, 13, 14, 15, 17, 18}
        mask_cur = restore_mask(ip, defs)
        mask_next = restore_mask(ip + 4, defs)
        for r in regs:
            if r not in allowed:
                errors.append(f"{ip:#x}: forbidden write to x{r}: {mnem} {ops}")
                continue
            if r == 18:
                if ip + 4 not in (defs["SB_PAID"], defs["SB_VERIFIED_PAID"]):
                    errors.append(f"{ip:#x}: w18 modified outside debit point: {mnem} {ops}")
                continue
            if self_restore:
                if (mask_cur & (1 << r)) == 0:
                    errors.append(
                        f"{ip:#x}: self-restore of x{r} not in restore({ip:#x})={mask_cur:#x}"
                    )
            elif (mask_next & (1 << r)) == 0:
                errors.append(
                    f"{ip:#x}: write to x{r} not covered by restore({ip + 4:#x})={mask_next:#x}: {mnem} {ops}"
                )

    for gate_name, gate_ip in (
        ("SB_PAY_GATE", defs["SB_PAY_GATE"]),
        ("SB_MISS_GATE", miss_gate),
        ("SB_SYSCALL", syscall_gate),
        ("SB_PUBLISH_GATE", publish_gate),
    ):
        if gate_ip not in seen_gates:
            errors.append(f"missing expected gate {gate_name} at {gate_ip:#x}")

    if errors:
        for e in errors:
            print(f"dispatch audit failed: {e}", file=sys.stderr)
        return 1
    print(f"dispatch audit ok: {checked} instructions in 0..{stop:#x} verified")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
