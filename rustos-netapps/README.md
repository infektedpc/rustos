# rustos-netapps

Network applications for RustOS: a DHCPv4 client, a DNS resolver,
an ICMP ping, and a minimal HTTP/1.1 client. Std library + two host
CLI binaries, no external crates.

## Layout

| Module | What it does |
| --- | --- |
| `transport` | The seam to `rustos-net`: `UdpTransport`, `TcpTransport`, `IcmpTransport`, `Clock` traits + mock implementations |
| `dhcp` | DHCPv4 client state machine (Discover → Offer → Request → Ack), option parsing |
| `dns` | DNS query building, response parsing with name compression, TTL cache |
| `ping` | ICMP echo request/reply, checksum, RTT measurement |
| `http` | HTTP/1.1 client: request building, `Content-Length` + chunked response parsing |
| `bin/rustos-ping` | Host demo CLI (mock transport) |
| `bin/rustos-dns` | Host demo CLI (mock transport) |

## The seam to `rustos-net`

`rustos-net` (UDP/TCP/ICMP over `rustos-nic`) was being built in
parallel and was not present when this crate was written, so the
transport traits are defined here, in `src/transport.rs`, deliberately
minimal:

- `UdpTransport::send_to / recv_from` — datagrams (DHCP, DNS)
- `TcpTransport::connect / send / recv / close` — byte streams (HTTP)
- `IcmpTransport::send_echo / recv_reply` — echo (ping)
- `Clock::now_ms` — injected monotonic clock, so DHCP lease expiry,
  DNS TTLs, and ping RTTs are testable without real time

When `rustos-net` lands, it implements these traits (or thin adapters
over its own socket types) and the apps run unchanged on the real
stack. Addresses are `[u8; 4]` in all core logic so the DHCP/DNS/
ping/HTTP code is `no_std`-usable; only the host binaries deal with
dotted-quad strings.

Syscall numbers used by userspace networking (when these apps run as
RustOS processes) match `rustos-shell` / `rustos-process`: `read = 0`,
`write = 1`, `open = 2`, `close = 3`, `yield = 24`, `exit = 60`.
Networking itself goes through socket syscalls the kernel does not
define yet.

## Packet formats

**DHCPv4** (RFC 2131): 236-byte fixed header + magic cookie
`99,130,83,99` + TLV options. Options parsed: 53 message type,
1 subnet mask, 3 router, 6 DNS servers, 51 lease time, 54 server
identifier, 50 requested address, 55 parameter-request list.

**DNS** (RFC 1035): 12-byte header (ID, flags, QD/AN/NS/ARCOUNT),
label-encoded QNAME, QTYPE/QCLASS. Answers may use compression
pointers (top bits `11`, 14-bit offset); the decoder follows them
with a jump limit of 8 to reject pointer loops.

**ICMP echo** (RFC 792): type 8 request / type 0 reply, Internet
checksum (RFC 1071) over header + payload.

**HTTP/1.1** (RFC 9112): `GET path HTTP/1.1` with `Host`,
`Connection: close`. Responses support `Content-Length` bodies,
`Transfer-Encoding: chunked` bodies (including chunk extensions),
and header lookup is case-insensitive.

## Build / test / demo

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cargo test
cargo run --bin rustos-ping -- 8.8.8.8 4
cargo run --bin rustos-dns -- example.com
```

The CLIs run against the mock transports: they demonstrate the
logic (packet building, RTT math, DNS parsing) but do **no real
network I/O** on the host. On RustOS the same code runs over the
real `rustos-net` stack.

## Limitations

- No DHCPv6, no DNSSEC, no DNS-over-TLS, no TLS/HTTPS (plain HTTP only).
- No real host networking in the CLIs (mock transports by design).
- The ping session matches replies by ID/sequence from the
  transport's fields; the raw-packet parser (`parse_echo_reply`,
  incl. checksum verification) is unit-tested separately.
- `rustos-net` / `rustos-nic` do not exist yet in this tree, so the
  transport traits here are the contract, not yet an implementation.
- Not live-tested — QEMU is not installed on this VM, so no image
  has actually booted with this crate in it.
