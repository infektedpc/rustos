# rustos-coreutils

`ls`, `cat`, `uname`, `clear` for the RustOS shell (Batch 14) — a
`no_std` **library** crate, not standalone programs.

## Why a library, not standalone programs

`spawn` ignores `argv` in v1, so a standalone `cat /path` could
never receive its path; and the shell has no external-command
support and no `wait`, so it could never run one and reap it.
Standalone coreutils binaries come when `argv` lands — until then
these are library functions the shell calls as builtins (see
`rustos-sh`).

A library also keeps one `RustosAlloc` per program binary: the
shell owns libc's `ALLOCATOR`, and this crate allocates through
it (a second allocator was the Batch 9 exit(1) bug).

## Commands

- `ls [path]` (default `/`): opens the path with `O_DIRECTORY`
  and prints the entries sorted, one per line. `-ENOENT` prints
  `ls: <path>: No such file or directory`; `-ENOTDIR` (a file)
  prints just the file's basename, Unix style.
- `cat <path>`: streams the file to stdout verbatim (no added
  newline). `-ENOENT` / `-EISDIR` print the matching
  `cat: <path>: ...` line; no argument prints the usage line.
- `uname`: prints the static `RustOS 0.1.0 x86_64 rustos`
  (a build-time constant — no syscall).
- `clear`: writes `\x1b[2J\x1b[H`. The framebuffer console honours
  `2J`; a serial terminal honours it too. The VGA text console
  does not interpret escapes (it draws them as blocks) — a
  pre-existing VGA limitation.

Path resolution and normalisation live in the kernel's `open`
(`rustos-kernel/src/fs.rs`); this crate only formats and streams.
The files themselves come from the bootloader ramdisk: a 1 MiB
rustfs image the build seeds with `/hello.txt`, `/README.txt`,
`/etc/motd`, `/etc/hostname` (see `rustos-build`).

## Tests

```sh
cargo test
```

Host tests drive the commands through `rustos-libc`'s
`MockBackend` — no real syscall is ever executed on the host.
