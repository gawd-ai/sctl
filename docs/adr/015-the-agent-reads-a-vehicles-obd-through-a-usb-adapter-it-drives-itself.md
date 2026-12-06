# ADR-015: The agent reads a vehicle's OBD-II through a USB adapter it drives itself

Status: Accepted (2026-12-06), on the owner's choice of this path for a unit in a vehicle. Decision 3's list is the author's ruling, open to the owner. Realized by [TRD-12](../trd/TRD-12-sctl-obd.md).

## 1. Trigger

A unit in a car carries an OBD-II adapter on its USB port: an ELM327-compatible adapter whose USB side is an FTDI chip (`0403:6015`, FT230X family). On 2026-12-05 the unit was a flash-constrained `ramboot` unit on its vendor's firmware (kernel 3.3.8). That firmware ships no driver for the chip, and a module built for the same kernel version by another build rebooted the unit when it was loaded (the kernel runs with `oops=panic`). The kernel does expose USB devices to user programs (`usbfs`, `/dev/bus/usb/BBB/DDD` and `/proc/bus/usb`).

Every unit model has a different story for kernel serial drivers: some firmware ships them, some can install them from a feed, some cannot load one at all. The agent already carries its own tools so a command works the same on every unit (ADR-006).

## 2. Decision

1. **The agent drives the adapter's USB chip itself, in user space.** It finds the adapter in sysfs by vendor and product id, opens its `usbfs` node, claims its interface (detaching a kernel driver only if one is bound and no process holds its tty), and speaks the chip's vendor requests (reset, line settings, baud, latency) and bulk transfers itself. No kernel module and no package is installed. FTDI first. Other common chips (CH340, CP210x, PL2303) can be added the same way later; a unit whose kernel already binds a tty to the adapter may use that tty instead.
2. **`sctl obd` subcommands, the same on every unit**, one-shot like `sctl net` (ADR-006): `probe` (find the adapter, identify the interface, the protocol the car speaks, the VIN and which values the car offers), `read <names or PIDs>` (current values, decoded with units), `dtc` (stored, pending and permanent trouble codes). One JSON object on stdout, exit codes as `sctl net`'s. Nothing new listens.
3. **Read only, by an allow-list.** The adapter is sent only the interface's own setup and query commands from a fixed list (reset, identify, echo, linefeeds, spaces and headers off, automatic protocol, protocol and voltage reads), and the car only requests of the reading services: current data (`01`), freeze frame (`02`), stored, pending and permanent codes (`03`, `07`, `0A`) and vehicle information (`09`). Clearing codes (`04`), control of on-board systems (`08`), any manufacturer service and any raw bus frame or header change are refused before anything is sent. A person cannot pass another command through these subcommands.
4. **One user at a time.** A run holds the adapter for its own duration only, under a lock file, and releases the interface when it ends. A second run while one holds it is refused, never queued.

## 3. Consequences

- The unit in the car reads the car on its vendor's firmware with no driver, and so does every other model.
- The binary grows by a small USB layer (ioctls on a file descriptor, no new library) and the interface's dialogue. No dependency is added.
- What the fleet does with these values (a sampler for Voyage: speed, distance, fuel, battery, trouble codes) is a later decision of the fleet's.
- An adapter whose chip is not on the list is reported as found and unsupported, naming its ids.
