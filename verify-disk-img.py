#!/usr/bin/env python3
"""Verify the fresh disk.img: extract the kernel ELF + ramdisk from the
ESP (FAT) and the RUSTFS partition (raw) and compare each byte-for-byte
with the file the build produced. Prints PASS/FAIL per item + SHAs.
Usage: verify-disk-img.py [disk.img]"""
import hashlib
import struct
import sys

ROOT = "/home/hatch/workspace/rust-os"
DISK = sys.argv[1] if len(sys.argv) > 1 else f"{ROOT}/disk.img"
SECTOR = 512


def sha(b: bytes) -> str:
    return hashlib.sha256(b).hexdigest()


def main() -> int:
    with open(DISK, "rb") as f:
        img = f.read()
    # GPT header at LBA 1; entries at LBA 2, 128 entries x 128 bytes.
    assert img[512:520] == b"EFI PART", "no GPT header"
    parts = []
    for i in range(128):
        e = img[1024 + i * 128: 1024 + (i + 1) * 128]
        if e[:16] == b"\x00" * 16:
            break
        first, last = struct.unpack("<QQ", e[32:48])
        name = e[56:128].decode("utf-16-le").rstrip("\x00")
        parts.append((name, first, last))
    print(f"partitions: {parts}")
    esp = [p for p in parts if "ESP" in p[0] or "efi" in p[0].lower() or p == parts[0]][0]
    rustfs = [p for p in parts if p[0] != esp[0]][0] if len(parts) > 1 else None
    print(f"ESP: {esp[0]} LBA {esp[1]}-{esp[2]}; rustfs: {rustfs}")

    # --- FAT (ESP) — FAT16 here (root_entries 512, fatsz16 44);
    # support FAT32 too via fatsz32/root_cluster when present.
    base = esp[1] * SECTOR
    bs = img[base: base + 512]
    bps = struct.unpack("<H", bs[11:13])[0]
    spc = bs[13]
    rsvd = struct.unpack("<H", bs[14:16])[0]
    nfats = bs[16]
    root_entries = struct.unpack("<H", bs[17:19])[0]
    fatsz16 = struct.unpack("<H", bs[22:24])[0]
    fatsz32 = struct.unpack("<I", bs[36:40])[0]
    root_cluster = struct.unpack("<I", bs[44:48])[0]
    is_fat32 = fatsz16 == 0 and fatsz32 != 0
    fatsz = fatsz32 if is_fat32 else fatsz16
    fat_off = base + rsvd * bps
    if is_fat32:
        data_off = base + (rsvd + nfats * fatsz) * bps
    else:
        root_secs = (root_entries * 32 + bps - 1) // bps
        root_off = base + (rsvd + nfats * fatsz) * bps
        data_off = root_off + root_secs * bps
    clus_bytes = bps * spc
    print(f"FAT{'32' if is_fat32 else '16'}: bps={bps} spc={spc} rsvd={rsvd} nfats={nfats} fatsz={fatsz}")

    def fat_next(c: int) -> int:
        if is_fat32:
            return struct.unpack("<I", img[fat_off + c * 4: fat_off + c * 4 + 4])[0] & 0x0FFFFFFF
        return struct.unpack("<H", img[fat_off + c * 2: fat_off + c * 2 + 2])[0]

    def cluster_off(c: int) -> int:
        return data_off + (c - 2) * clus_bytes

    def read_chain(start: int) -> bytes:
        out = bytearray()
        c = start
        eoc = 0x0FFFFFF8 if is_fat32 else 0xFFF8
        while 2 <= c < eoc:
            out += img[cluster_off(c): cluster_off(c) + clus_bytes]
            c = fat_next(c)
        return bytes(out)

    def parse_dir(data: bytes):
        entries = []
        i = 0
        lfn = ""
        while i < len(data):
            e = data[i: i + 32]
            if e[0] == 0x00:
                break
            if e[0] == 0xE5:
                i += 32
                continue
            attr = e[11]
            if attr == 0x0F:  # LFN
                part = e[1:11] + e[14:26] + e[28:32]
                chunk = part.decode("utf-16-le", "ignore")
                # Chunks arrive last-first; each chunk's padding
                # (0xFFFF / 0x0000) is stripped only once the full
                # name is assembled at the short entry below.
                lfn = chunk + lfn
                i += 32
                continue
            name = e[0:8].decode("ascii", "ignore").strip()
            ext = e[8:11].decode("ascii", "ignore").strip()
            full = f"{name}.{ext}" if ext else name
            if lfn:
                full = lfn.rstrip("\x00\uffff")
                lfn = ""
            first = struct.unpack("<H", e[26:28])[0] | (struct.unpack("<H", e[20:22])[0] << 16)
            size = struct.unpack("<I", e[28:32])[0]
            entries.append((full, attr, first, size))
            i += 32
        return entries

    def list_dir(cluster: int):
        if not is_fat32 and cluster == 0:
            # FAT16 root: fixed region, root_entries entries.
            return parse_dir(img[root_off: root_off + root_entries * 32])
        return parse_dir(read_chain(cluster))

    ok = True

    def check(label: str, got: bytes, want_path: str) -> None:
        nonlocal ok
        with open(want_path, "rb") as f:
            want = f.read()
        same = got[: len(want)] == want and len(got) >= len(want) and len(want) == len(got[: len(want)])
        # Exact: extracted file size must equal the built file size.
        exact = len(got) == len(want) and got == want
        print(f"{label}: extracted {len(got)} bytes sha={sha(got)[:16]}… "
              f"built {len(want)} bytes sha={sha(want)[:16]}… "
              f"{'IDENTICAL' if exact else 'MISMATCH'}")
        if not exact:
            ok = False

    root_entries = list_dir(0)
    print(f"ESP root: {[e[0] for e in root_entries]}")
    # Kernel lives in the ESP root as `kernel-x86_64` (the
    # bootloader's own EFI binary is efi/boot/bootx64.efi).
    boot_entries = root_entries
    boot_dir = next((e for e in root_entries if e[0].lower() == "efi"), None)
    if boot_dir:
        efi_entries = list_dir(boot_dir[2])
        boot = next((e for e in efi_entries if e[0].lower() == "boot"), None)
        if boot:
            print(f"ESP efi/boot: {[e[0] for e in list_dir(boot[2])]}")
    k = next((e for e in boot_entries if e[0] == "kernel-x86_64"), None)
    assert k, "no kernel-x86_64 on ESP"
    kdata = read_chain(k[2])[: k[3]]
    check("kernel-x86_64", kdata,
          f"{ROOT}/rustos-kernel/target/x86_64-unknown-none/debug/rustos-kernel")
    r = next((e for e in root_entries if e[0] == "ramdisk"), None)
    if r:
        rdata = read_chain(r[2])[: r[3]]
        check("ramdisk", rdata, f"{ROOT}/ramdisk.img")
    else:
        print("ramdisk: NOT FOUND on ESP")
        ok = False
    if rustfs:
        part_bytes = img[rustfs[1] * SECTOR: (rustfs[2] + 1) * SECTOR]
        check("rustfs partition", part_bytes, f"{ROOT}/rustfs.img")
    print("VERIFY:", "PASS" if ok else "FAIL")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
