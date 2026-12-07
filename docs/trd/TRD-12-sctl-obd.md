# TRD-12: `sctl obd`, an OBD-II adapter read through usbfs

Implements [ADR-015](../adr/015-the-agent-reads-a-vehicles-obd-through-a-usb-adapter-it-drives-itself.md). Status: Planned. Rides the next release after 0.6.14; benched first as a separate binary in `/tmp` on the unit in the car, so the running agent is never replaced for it.

## 1. Objective

On a unit with an FTDI-based ELM327-compatible adapter on its USB port, and no kernel driver for the chip:

- `sctl obd probe` answers the adapter's identity, the battery voltage it reads, the protocol the car answers on, the VIN and the car's supported mode `01` PIDs;
- `sctl obd read speed rpm coolant fuel` (or PIDs as hex) answers each value decoded with its unit, or why not;
- `sctl obd dtc` answers the stored, pending and permanent trouble codes as `P0123`-style strings;
- nothing but the allow-listed commands reaches the adapter, and nothing reaches the car but requests of the reading services;
- the agent's own operation (its tunnel, its modem on the same hub, its sessions) is untouched while a run holds the adapter.

## 2. Build

### 2.1 USB in user space (`server/src/obd/usbfs.rs`)

- Find: walk `/sys/bus/usb/devices/*` for `idVendor`/`idProduct` on the supported list (`0403:6001`, `6010`, `6011`, `6014`, `6015`), read `busnum` and `devnum`, open `/dev/bus/usb/BBB/DDD`, else `/proc/bus/usb/BBB/DDD` (older kernels mount usbfs there).
- Through `libc::ioctl` on that descriptor (the crate already depends on `libc` and `nix`, no new dependency): `USBDEVFS_GETDRIVER` (a bound driver), `USBDEVFS_DISCONNECT` through `USBDEVFS_IOCTL` only when a driver is bound and no process holds its tty, `USBDEVFS_CLAIMINTERFACE` 0, `USBDEVFS_CONTROL` (vendor requests), `USBDEVFS_BULK` with a timeout, `USBDEVFS_RELEASEINTERFACE` on drop. The ioctl numbers are computed per target from the struct sizes (32-bit MIPS and ARM, 64-bit x86 for tests), not hard-coded.
- One `unsafe` block per ioctl, each with the invariant it relies on stated (`unsafe_op_in_unsafe_fn` is denied workspace-wide).

### 2.2 The FTDI chip (`server/src/obd/ftdi.rs`)

- Vendor requests (`bmRequestType` 0x40, interface index 1 on a single-port chip): reset (0, value 0), purge RX and TX (0, values 1 and 2), modem control DTR and RTS on (1), no flow control (2), baud (3), 8N1 (4, value 0x0008), latency timer 16 ms (9).
- Baud divisor from the 3 MHz base with the eighths encoding: integer part in the low 14 bits, the fraction code's two low bits in bits 14 and 15 and its high bit in the index. Unit-tested against the datasheet values for 9600, 38400, 115200 and 500000.
- Bulk IN on 0x81 in max-packet chunks: every packet starts with two modem-status bytes, stripped before the payload. Bulk OUT on 0x02.
- The adapter's speed is not known in advance: try 38400 then 115200 (then 9600), each with `ATZ` and a wait for the `>` prompt, and keep the first that answers with `ELM327`.

### 2.3 The ELM327 dialogue (`server/src/obd/elm.rs`)

- A command is sent with `\r`; the answer is read until the `>` prompt or a per-command deadline (`ATZ` 3 s, a request 5 s, the first request after `ATSP0` 15 s while the adapter searches protocols).
- Setup: `ATZ`, `ATE0`, `ATL0`, `ATS0`, `ATH0`, `ATSP0`. Reads: `ATI`, `AT@1`, `ATRV`, `ATDPN`.
- Answers: `NO DATA`, `SEARCHING...`, `UNABLE TO CONNECT`, `BUS INIT: ...ERROR`, `CAN ERROR`, `?` and `STOPPED` are typed errors, never values. Multi-frame answers (VIN, codes on CAN) are joined by their line indices.

### 2.4 The allow-list and the decoders (`server/src/obd/pids.rs`, `obd/guard.rs`)

- The one function that writes to the adapter takes a `Command` built only from the allow-list: the AT commands above, and requests whose service byte is `01`, `02`, `03`, `07`, `09` or `0A`. Any other byte sequence cannot be built. A test enumerates every service byte 0x00 to 0xFF and holds that only those six build.
- Decoders for mode `01`: supported PIDs (`00`, `20`, `40`, ...), engine load `04`, coolant `05`, intake pressure `0B`, rpm `0C`, speed `0D`, intake temperature `0F`, MAF `10`, throttle `11`, run time `1F`, distance with MIL on `21`, fuel level `2F`, distance since codes cleared `31`, barometric `33`, control module voltage `42`, ambient temperature `46`, fuel rate `5E`, odometer `A6` where the car offers it. Names for the CLI (`speed`, `rpm`, `coolant`, `fuel`, `voltage`, `odometer`, ...). Mode `09` PID `02` (VIN, 17 characters checked). Codes: two bytes to `P`, `C`, `B` or `U` and four hex digits.

### 2.5 The CLI (`server/src/main.rs`, `server/src/obd/mod.rs`)

- `sctl obd probe|read|dtc [--device BBB/DDD] [--baud N] [--timeout-ms N]`, `sctl obd` alone prints help. One JSON object on stdout; exit 0 done, 1 failed (the object says why: no adapter, unsupported chip, no prompt, no car answer), 2 usage, 3 refused (a command outside the list, or the adapter held by another run).
- A lock file under the agent's state directory (`obd.lock`, `flock`), held for the run; a held lock is exit 3 with `held`.

Built (2026-12-05, branch `sctl-obd`, not yet benched): `b2a86be` the allow-list and the decoders (2.4), `5a1c8a9` the FTDI chip and the ELM327 dialogue (2.2, 2.3), `e1fec0c` the usbfs transport (2.1), `7a6c13d` the CLI, the lock and the end to end tests (2.5, 3). 50 tests in the library (`obd::`), 1 in the binary; clippy clean on the pinned toolchain; the `mips_24kc` payload builds through `devices/build.sh we826-qwd`. Decided in the build: a kernel driver this run detached is given its interface back when the run ends (`USBDEVFS_CONNECT`), not only released; a tty held by another process is exit 3 with `tty_held`, and an interface another program holds through usbfs exit 3 with `held`; the request numbers are computed from each target's `_IOC` encoding (MIPS, PowerPC and SPARC use three direction bits) and the structs' sizes. No CLI argument can name a service, so exit 3 for a command outside the list is held by construction (the guard's type) rather than reached from the command line. `--config` (else `$SCTL_AGENT_CONFIG`, else the defaults) names the config whose state directory holds the lock.

## 3. Tests

- Unit: the divisor encoding, the status-byte stripping across packet boundaries, the prompt reader across chunks, each decoder from captured answers, the multi-frame VIN and codes, every error answer typed, the allow-list over all 256 service bytes and the AT list.
- A fake adapter: the FTDI and ELM layers run against a byte-level fake behind the same trait the usbfs transport implements (a car that answers a fixed script), so `probe`, `read` and `dtc` are tested end to end with no device.
- No test opens a real USB device or runs shell text.

## 4. Bench

On the unit in the car (a `ramboot` WE826 on vendor firmware, agent 0.6.11): the `mips_24kc` binary built by `rundev.sh` is copied to `/tmp` and run as `/tmp/sctl obd probe` with the engine running, then `read speed rpm coolant fuel voltage` while parked and while driving, then `dtc`. Record the adapter's identity and speed, the protocol, the VIN's presence (never the VIN itself in a public document), the supported PIDs, the times of each run, and that the agent's tunnel and the modem stayed up through each run. The binary is removed after. Nothing is installed and the running agent is not restarted.

## 5. Not here

A periodic sampler and what the fleet shows (Voyage), any write to the car, chips other than FTDI, Bluetooth adapters.

## 6. Bench (2026-12-06)

A `ramboot` WE826 on its vendor's firmware (kernel 3.3.8, no FTDI driver), in a car, its adapter a vLinker FS (`0403:6015`, FT-X) on the unit's USB hub beside its LTE modem. On the owner's word the bench went to the unit's boot target: two candidate bundles for `mips_24kc` only (channel `candidate`, so no tenant was offered them), each taken by the agent's managed upgrade.

- **0.6.11.196 to 0.6.14.360.** The first request was refused `no_mirror` (a `ramboot` unit needs `mirror_base`, the version's own directory). The second ended `not_applied` `sha256_mismatch`: 0.6.11 stages a `ramboot` unit's files in its boot cache, under the running files' names, and took the running server file, smaller than the new one, for a partial download to resume, so the new file's tail was appended to the old bytes. The SHA-256 caught it and nothing was applied. With the stale cache entries gone (the server's dropped by that refusal, the plugin's removed by hand) the third ended `done` `ok` in 43 s. 0.6.14.360 to 0.6.14.366 ended `done` `ok` in 35 s with no help.
- **0.6.14.360's probe** found and claimed the adapter through usbfs and answered `no_prompt`: at 115200 the adapter answered `?`, because the try at 38400 had left noise in its line buffer. `a369ec6`: a prompt with `?` at a speed is that speed, `ATZ` once more; the fake adapter keeps a wrong-speed try's noise, and the test fails without the retry with the bench's own answer.
- **0.6.14.366, ignition off:** the interface answered (`ELM327 v2.3`, 115200 baud, 12.8 V), the car `UNABLE TO CONNECT`: `no_car_answer`.
- **Ignition on, engine off:** `probe` ok: ISO 15765-4 CAN (11 bit, 500 kbaud), found automatically; a VIN of 17 characters; 44 mode `01` PIDs offered; 13.1 V. `read speed rpm coolant fuel voltage odometer`: 0 km/h, 0 rpm, 20 C, 45.49 %, 12.748 V; the odometer (`A6`) not offered by this car, so not asked (`not_supported`). `dtc`: one code, stored, pending and permanent.
- The agent's tunnel and the modem on the same hub stayed up through every run.
