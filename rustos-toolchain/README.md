# rustos-toolchain

Checks — and installs — the Rust toolchain pieces needed to build a Rust
operating system. Standard library only, no external crates, so it builds
on a bare `cargo` install before anything else exists.

## What it checks

| Item | Why it matters |
| --- | --- |
| `rustc` / `cargo` (>= 1.85) | The compiler itself. |
| `rustup` | Needed to install targets/components. |
| Target `x86_64-unknown-none` | The kernel is a bare-metal binary for this target. |
| Target `x86_64-unknown-uefi` | The UEFI bootloader stage is built for this target. |
| Component `llvm-tools-preview` | Provides `llvm-objcopy`, used when turning ELFs into flat binaries. |
| Component `rust-src` | Required by the `bootloader` crate's build script (`-Zbuild-std`). |
| `qemu-system-x86_64` (optional) | Boots the finished disk image. Building works without it. |
| `nasm` (optional) | Hand-written assembly stubs, if you add any. |
| `objcopy`, `ld` | Image / binary manipulation. |

Only the required items affect the exit code: `qemu-system-x86_64` and
`nasm` are reported but never fail the check.

## Build

```sh
cargo build --release
```

## Usage

```sh
# Report on the environment (exit 0 when everything required is present)
./target/release/rustos-toolchain check

# Same, plus fix-it advice
./target/release/rustos-toolchain doctor

# Machine-readable report
./target/release/rustos-toolchain check --json

# Install whatever is missing (rustup target/component add)
./target/release/rustos-toolchain install

# Show the install commands without running them
./target/release/rustos-toolchain install --dry-run
```

## Tests

```sh
cargo test
```

Tests cover version parsing (stable and nightly `rustc --version`
strings), rustup target-list parsing, missing-target detection,
install-command generation, JSON escaping, and plain/JSON report output.
They need no network and no installed OS targets.

## Notes

- The kernel in `../rustos-kernel` needs a **nightly** toolchain for the
  `extern "x86-interrupt"` ABI; `doctor` says so when it sees a stable
  `rustc`. Install nightly with `rustup toolchain install nightly` —
  the kernel repo pins it in its own `rust-toolchain.toml`.
- This tool never writes outside its own process: `check`/`doctor` only
  read (`rustc --version`, `rustup target list --installed`, …);
  `install` only runs the `rustup` commands it prints.
