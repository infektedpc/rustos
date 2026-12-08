# rustos-runner

Runs a RustOS disk image under QEMU (`qemu-system-x86_64`), captures
the guest serial output to a log file, enforces a timeout, and checks
the log for a success marker (default `KERNEL OK`).

QEMU is **not** bundled and is not required to build or test this
crate: unit tests use `/bin/true` / `/bin/sleep` as a stand-in QEMU
binary. If QEMU is missing at run time, `rustos-run` exits with a
clear, actionable error — it never panics.

## Build / test

```sh
cargo test
cargo build --release
```

## Usage

```sh
# Is QEMU usable?
./target/debug/rustos-run check

# Run an image for up to 10 s, serial output to out.log
./target/debug/rustos-run run --image disk.img --timeout 10 --serial-log out.log

# UEFI boot (OVMF): q35 + pflash drives — this is how a RustOS
# bootloader-built image boots. Without --ovmf QEMU uses SeaBIOS,
# which cannot boot a UEFI/GPT image.
./target/debug/rustos-run run --image disk.img --timeout 10 --serial-log out.log --ovmf

# Custom marker / QEMU binary / firmware paths
./target/debug/rustos-run run --image disk.img --timeout 30 --serial-log out.log \
  --marker "KERNEL OK" --qemu qemu-system-x86_64
./target/debug/rustos-run run --image disk.img --ovmf \
  --ovmf-code /usr/share/OVMF/OVMF_CODE_4M.fd \
  --ovmf-vars /tmp/OVMF_VARS.fd
```

`--ovmf` defaults to the Debian firmware paths
(`/usr/share/OVMF/OVMF_CODE_4M.fd`, `/usr/share/OVMF/OVMF_VARS_4M.fd`).
The VARS file is copied to a fresh temp file per boot — QEMU writes
to it, so the system file is never booted from directly. Install
OVMF with `sudo apt install ovmf` (Debian/Ubuntu).

`run` exit codes: `0` = QEMU exited and the marker was found in the
serial log; `1` = QEMU exited but the marker was missing, or QEMU
failed to start; `2` = usage error / QEMU not installed; `3` =
timeout (QEMU was killed after `--timeout` seconds).

QEMU is invoked as (SeaBIOS default):

```
qemu-system-x86_64 -drive format=raw,file=<image> -display none \
  -serial file:<serial-log> -monitor none -machine accel=tcg
```

With `--ovmf` (UEFI boot):

```
qemu-system-x86_64 -machine q35,accel=tcg \
  -drive if=pflash,format=raw,readonly=on,file=<ovmf-code> \
  -drive if=pflash,format=raw,file=<ovmf-vars-copy> \
  -drive format=raw,file=<image> -display none \
  -serial file:<serial-log> -monitor none
```

Install QEMU (if `check` says it is missing):

- Debian/Ubuntu: `sudo apt install qemu-system-x86`
- Fedora: `sudo dnf install qemu-system-x86`
- macOS: `brew install qemu`
- Arch: `sudo pacman -S qemu-system-x86`

## Limitations

- x86_64 only; no aarch64 / RISC-V machine support yet.
- The success marker is a plain substring search of the serial log.
- No interactive serial console — output goes to the log file only.
- Without `--ovmf` QEMU boots SeaBIOS, which cannot boot a UEFI/GPT
  image (OVMF drops to the shell / SeaBIOS finds no boot sector).
  Always pass `--ovmf` for bootloader-built RustOS images.
