"""Accept a debug vmlinux only if it loads as the shipped arm64 Image.

The debug kernel compiles the shipped source and config with -g. Code and data
must come out the same; only bytes that hash or name the build itself may
differ: the GNU build IDs of the kernel and of the vDSO it embeds, which the
linker computes over the whole output, debug sections included. Any other
difference fails the build. The output vmlinux carries the shipped values of those
bytes, so its loaded image is the shipped Image byte for byte, which is
checked again by converting it the way arch/arm64/boot/Makefile does.
"""
import argparse
import hashlib
import struct
import subprocess
import sys
import tempfile

IMAGE_FLAGS = ["-O", "binary", "-R", ".note", "-R", ".note.gnu.build-id", "-R", ".comment", "-S"]
SHF_ALLOC = 2
SHT_NOBITS = 8
NT_GNU_BUILD_ID = 3


class Elf:
    """Section headers and notes of a little-endian ELF64 file."""

    def __init__(self, data):
        if data[:4] != b"\x7fELF" or data[4] != 2 or data[5] != 1:
            raise SystemExit("not a little-endian ELF64 file")
        self.data = data
        (self.phoff, self.shoff) = struct.unpack_from("<QQ", data, 32)
        (self.phentsize, self.phnum, self.shentsize, self.shnum, shstrndx) = struct.unpack_from(
            "<HHHHH", data, 54
        )
        self.sections = []
        for i in range(self.shnum):
            fields = struct.unpack_from("<IIQQQQIIQQ", data, self.shoff + i * self.shentsize)
            self.sections.append(fields)
        names = self.sections[shstrndx]
        self.named = {}
        for fields in self.sections:
            start = names[4] + fields[0]
            name = data[start : data.index(b"\0", start)].decode()
            self.named[name] = fields

    def section(self, name):
        fields = self.named[name]
        return fields[3], fields[4], fields[5]  # address, offset, size

    def build_id(self, name):
        """(offset of the descriptor in the section, length) of the GNU build ID."""
        _, offset, size = self.section(name)
        at = 0
        while at + 12 <= size:
            namesz, descsz, kind = struct.unpack_from("<III", self.data, offset + at)
            desc = at + 12 + ((namesz + 3) & ~3)
            owner = self.data[offset + at + 12 : offset + at + 12 + namesz]
            if kind == NT_GNU_BUILD_ID and owner == b"GNU\0":
                return desc, descsz
            at = desc + ((descsz + 3) & ~3)
        raise SystemExit(f"no GNU build ID note in {name}")


def symbols(path):
    table = {}
    with open(path) as lines:
        for line in lines:
            address, _, name = line.split()
            table[name] = int(address, 16)
    return table


def vdso_build_id(blob):
    """The range of an embedded vDSO's build ID."""
    elf = Elf(blob)
    desc, length = elf.build_id(".note")
    _, offset, _ = elf.section(".note")
    return offset + desc, offset + desc + length


def differences(a, b):
    ranges = []
    at = 0
    n = len(a)
    while at < n:
        if a[at] != b[at]:
            start = at
            while at < n and a[at] != b[at]:
                at += 1
            ranges.append((start, at))
        else:
            at += 1
    return ranges


def digest(data):
    return hashlib.sha256(data).hexdigest()


def main():
    parser = argparse.ArgumentParser()
    for name in ("shipped", "shipped-map", "built", "built-map", "vmlinux", "objcopy", "output"):
        parser.add_argument("--" + name, required=True)
    args = parser.parse_args()
    shipped = open(args.shipped, "rb").read()
    built = open(args.built, "rb").read()
    if open(args.shipped_map).read() != open(args.built_map).read():
        raise SystemExit("System.map differs: -g moved a symbol")
    print("System.map: identical")
    if len(shipped) != len(built):
        raise SystemExit(f"Image length differs: shipped {len(shipped)}, debug {len(built)}")
    table = symbols(args.built_map)
    text = table["_text"]
    vmlinux = Elf(open(args.vmlinux, "rb").read())

    allowed = []
    if ".notes" in vmlinux.named:
        address, _, _ = vmlinux.section(".notes")
        desc, length = vmlinux.build_id(".notes")
        if vmlinux.named[".notes"][2] & SHF_ALLOC:
            start = address - text + desc
            allowed.append((start, start + length, "kernel build ID"))
    vdso = (table["vdso_start"] - text, table["vdso_end"] - text)
    for blob in (shipped, built):
        start, end = vdso_build_id(blob[vdso[0] : vdso[1]])
        allowed.append((vdso[0] + start, vdso[0] + end, "vDSO build ID"))

    changed = differences(shipped, built)
    count = 0
    unexplained = []
    for start, end in changed:
        owners = {what for low, high, what in allowed if low <= start and end <= high}
        if not owners:
            unexplained.append((start, end))
            continue
        print(f"differs: {end - start} bytes at {start:#x} ({', '.join(sorted(owners))})")
        count += end - start
    if unexplained:
        by_address = sorted((address, name) for name, address in table.items())
        for start, end in unexplained[:40]:
            address = text + start
            symbol = max((s for s in by_address if s[0] <= address), default=(text, "?"))
            word = start & ~3
            print(
                f"unexplained: {end - start} bytes at {address:#x} ({symbol[1]}+{address - symbol[0]:#x}): "
                f"shipped {shipped[word:word + 8].hex()} debug {built[word:word + 8].hex()}"
            )
        raise SystemExit(
            f"Image differs outside build identity in {len(unexplained)} ranges "
            f"({sum(e - s for s, e in unexplained)} bytes): -g changed code or data"
        )
    _, text_offset, text_size = vmlinux.section(".text")
    text_start = vmlinux.section(".text")[0] - text
    same_text = shipped[text_start : text_start + text_size] == built[text_start : text_start + text_size]
    if not same_text:
        raise SystemExit(".text differs")
    print(f".text: identical ({text_size} bytes, sha256 {digest(shipped[text_start:text_start + text_size])})")
    print(f"Image: {len(shipped)} bytes; {count} identity bytes differ before transplant")

    # Write the shipped identity bytes into the sections that load them.
    patched = bytearray(vmlinux.data)
    for start, end in changed:
        address = text + start
        for _, kind, flags, base, offset, size, *_ in vmlinux.sections:
            if flags & SHF_ALLOC and kind != SHT_NOBITS and base <= address and address + (end - start) <= base + size:
                at = offset + address - base
                patched[at : at + end - start] = shipped[start:end]
                break
        else:
            raise SystemExit(f"no loaded section holds {address:#x}")
    with open(args.output, "wb") as out:
        out.write(patched)
    with tempfile.TemporaryDirectory() as scratch:
        image = scratch + "/Image"
        subprocess.run([args.objcopy, *IMAGE_FLAGS, args.vmlinux, image], check=True)
        if open(image, "rb").read() != built:
            raise SystemExit("objcopy flags do not reproduce the debug build's own Image")
        subprocess.run([args.objcopy, *IMAGE_FLAGS, args.output, image], check=True)
        loaded = open(image, "rb").read()
    if loaded != shipped:
        raise SystemExit("transplanted vmlinux does not load as the shipped Image")
    print(f"vmlinux loads as the shipped Image: sha256 {digest(loaded)}")


if __name__ == "__main__":
    sys.exit(main())
