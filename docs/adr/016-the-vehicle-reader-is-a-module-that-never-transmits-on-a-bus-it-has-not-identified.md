# ADR-016: The vehicle reader is a module that never transmits on a bus it has not identified

Status: Accepted (2026-12-06). Proposed the same day; its rulings, made by the author on the owner's delegation of 2026-12-05, confirmed by the owner on 2026-12-06. Builds on [ADR-015](015-the-agent-reads-a-vehicles-obd-through-a-usb-adapter-it-drives-itself.md): its decisions 1 and 4 stand. It narrows ADR-015 decision 2: the `sctl obd` subcommands exist only in the builds that carry the reader (decision 1), and `probe`, `read` and `dtc` need a declared link (decision 4). It narrows ADR-015 decision 3: its adapter command list becomes decision 7's, its reading services and refusals stand for `probe`, `read` and `dtc`, and `sctl obd bridge` (decision 9) is the one subcommand outside that allow-list. It also changes the `ramboot` staging TRD-2 built (decision 10) and the shared `ramboot` init (decision 11). Realized by [TRD-13](../trd/TRD-13-the-vehicle-reader-release-0-6-15.md) (release 0.6.15). The resident monitor is ADR-017's (section 6). Cites `docs/config.md` (Validation), `docs/http-api.md` (`GET /api/info`), `docs/upgrade.md`, ADR-002, ADR-003, ADR-006 and ADR-014. Lines are at sctl `ef84ff4` (branch `sctl-obd`) and, for the bridge, `a55f4f0` (branch `obd-bridge`); neither is on `main`.

## 1. Trigger

ADR-015 gave the agent a one-shot read of a car through a USB adapter, and TRD-12 section 6 read a car with it on a `ramboot` WE826. The fleet now wants a vehicle's own data kept (fleet ADR-0046). Before the reader ships in a release, it must be safe on a bus nobody has identified, and absent from builds that never meet a vehicle. Reading the branch (section 2) found that nothing identifies the bus before the first request, that every build carries the module, that an answer the agent could not decode is returned as the adapter's text, and that the fix for the bench's `no_prompt` is a retry over a defect.

The bench also met two defects of the managed upgrade on a `ramboot` WE826 (decisions 10 and 11), and needed a maker's diagnostic tool on a remote computer to reach the adapter (the bridge, decision 9).

A unit in a vehicle is unlike any the agent has served. On the ignition circuit it boots at every key-on and loses power with no stop at every key-off. Its tunnel is always LTE. A `ramboot` unit fetches its whole payload set at every boot (ADR-002), so every byte the build adds is paid at every key-on, and every release reaches it through the staging and the restart the bench found faulty.

## 2. What existed

Code paths are under `server/src/`; `devices/`, `docs/` and `.github/` are at the repository root.

**The module and the build.**
- `pub mod obd` is in every build (`lib.rs:34`), and `sctl obd` in every binary's commands and help (`main.rs:83-87`, `:141-142`, `:330`, `:351-354`, `:500`; the parse test `:1524-1538`). `server/Cargo.toml:15-16` declares no feature.
- The released `mips_24kc` server comes from the `openwrt` job's `we826-qwd` build, and the XE300 runs it too (`.github/workflows/release.yml:98`, the bundle's specs `:154-157`). The RUT241's `mipsel_24kc` server comes from its `rut241` build (`:99`). The relay's and the other servers come from the `cross` matrix (`:37-88`).
- `build_cargo_release_build_std` builds one manifest and takes no feature (`devices/common/build-lib.sh:93-103`). Each device script calls it for the server and for the Quectel plugin (`devices/we826-qwd/build.sh:38-39`, `devices/xe300/build.sh:38-39`, `devices/rut241/build.sh:32-33`).

**The config.**
- `Config` ignores sections it does not know, so an agent before this ADR ignores `[obd]` (`config.rs:65-89`).
- `Config::load` panics when the file does not parse into its types (`config.rs:852-857`), and a `validate()` error stops the agent (`main.rs:644-651`). A typed section holding a wrong value would stop the agent and its tunnel.

**The one-shot path** (TRD-12).
- A run takes `obd.lock` under `state_dir` (`obd/mod.rs:40`, `:378-390`), picks the one supported adapter or the one `--device` names (`:293-350`; two or more are `several_adapters`, `:341-348`), claims the interface, and on drop releases it (`obd/usbfs.rs:547-566`).
- sysfs gives each device its port path (`Found.name`, `1-1.2`, `obd/usbfs.rs:157-158`) and its usbfs bus and device numbers, which change when it is plugged again. The scan reads no serial string (`:201-235`).
- The speed is found by trying 38400, 115200 and 9600 (`obd/mod.rs:37`, `:442-474`). When an answer carries `?`, `ATZ` is sent once more (`:451-457`). `set_baud` purges the chip's buffers (`obd/ftdi.rs:179-195`), so the `?` the bench met came from the adapter's own line buffer.
- Setup sends `ATE0`, `ATL0`, `ATS0`, `ATH0` and `ATSP0` at every run (`obd/elm.rs:359-377`). `ATSP0` makes the adapter search protocols at the first request, transmitting on each it tries (the search's 15 s, `:82-94`), and the ELM327 documents `ATSP` as saving the protocol in the adapter's own memory.
- The allow-list builds only ADR-015 decision 3's commands (`obd/guard.rs:19-69`), and service `01` takes any PID (`:117-125`). `BUS ERROR` and `BUFFER FULL` arrive as `Adapter`, holding the adapter's text (`obd/elm.rs:148-149`).
- An answer the agent could not decode is returned as the adapter's text (`obd/mod.rs:476-481`, `:492`, `:499`, `:666`). A garbled answer to service `09` can hold VIN bytes.
- The tests' VIN begins with a real maker's identifier (`obd/pids.rs:424`, `obd/elm.rs:485`, `obd/mod.rs:792`).

**The bridge** (`a55f4f0`, branch `obd-bridge`).
- `sctl obd bridge --connect <host:port> [--idle-secs N]` (`obd/mod.rs:55`, `:64-67`) takes the lock and the claim as every run does (`:406`), then hands the adapter to `bridge::run` in place of a session (`:465-470`).
- It dials one TCP connection (`obd/bridge.rs:133-140`) and passes bytes both ways until the peer closes or nothing passes for the idle limit, 30 min by default, 10 s to 24 h (`obd/bridge.rs:20`, `:78-109`; `obd/mod.rs:168-175`). It writes through `send_raw`, which takes any bytes (`obd/ftdi.rs:216-234`). Its answer carries counts, never bytes (`obd/bridge.rs:145-150`).

**The upgrade on a `ramboot` unit** (ADR-002, TRD-2).
- The stage is `<state_dir>/upgrade/stage/<version>/`, one directory per version, except on `ramboot`, where it is the boot cache itself (`upgrade/stage.rs:260-280`). Each file is downloaded to the boot cache's name for its role (`:613-622`), the name the boot fetcher reads (`devices/common/sctl-ramboot.sh:177-180`).
- `cache_disposition` keeps a file whose SHA-256 is the manifest's, drops one at least as large, and takes a smaller one for a partial download (`upgrade/stage.rs:460-472`), which the fetcher resumes by appending (`upgrade/fetch.rs:256-271`). ADR-002 decision 4 said a cached file that does not match is truncated; TRD-2 built "resume a smaller one" (its section 4, item 2), and `docs/upgrade.md:196-198` says so.
- The check after the downloads refuses at the first failing file and drops that one only (`upgrade/stage.rs:643-656`).
- The agent that hands off to the helper writes `applying` and watches nothing after (`upgrade/stage.rs:802-811`): it expects the helper's restart to end it. Only a starting agent reads the helper's outcome (`main.rs:841-850`; `upgrade/watch.rs:75-91`), and it looks for the helper's lock under `<state_dir>/upgrade/stage/<version>/` whatever the layout (`main.rs:844-846`), while on `ramboot` the helper takes it in the boot cache (`upgrade/apply.rs:469`). The upgrade route names the stage right (`upgrade/routes.rs:118`).
- The helper's health check reads the version and the tunnel (`upgrade/apply.rs:46-57`), not the `instance` that `/api/health` gives (`routes/health.rs:209-211`; ADR-014 decision 6). After a rollback it takes any answer (`upgrade/apply.rs:418`).

**The shared `ramboot` init**, on the WE826 and the RUT241 (`devices/rut241/README.md:71-73`).
- With no procd, `start` runs a supervisor loop in the background and records its pid (`devices/common/sctl-ramboot.init:75-98`). The loop writes each daemon's pid to one pidfile (`:59-61`) and respawns it 10 s after it exits (`:43-73`).
- `stop` sends TERM to the supervisor and removes its pidfile whether or not it ended (`:103-109`), then kills the daemon its pidfile names (`:110-117`). `start` refuses only while a pidfile names a live process (`:79-93`). The init has no `restart` of its own, so `rc.common`'s runs.
- `docs/upgrade.md:551` documents that restart. ADR-014's restart on request runs the same command.

## 3. Decision

### Part A: the build and the section

1. **The reader is a module the build opts into.** `server/Cargo.toml` gains the feature `obd`. It gates `pub mod obd`, the `obd` command with its parse, help and dispatch arms and their tests, and the bridge.
   - It is compiled into the `mips_24kc` device server only: the build the WE826 and the XE300 run. The relay, the datacenter servers and every other target (`x86_64`, `aarch64`, `armv7`, `riscv64`, the RUT241's `mipsel_24kc`) never contain it.
   - The feature is passed to the server's build alone, never to the plugin's.
   - A string check proves that a default build carries no reader: no `obd` line in `sctl help`, none of the module's own strings in the binary.
   - There is no vehicle target of its own now. A fixed-site XE300 carries the code and never runs it. TRD-13 measures what the feature adds to a key-on; a vehicle target is the escalation only if the owner finds that number material.

2. **The section can never stop the agent.** Every build reads `[obd]` as a raw table after the config has loaded. Nothing in it can make `Config::load` panic or add a `validate()` error.
   - Absent: nothing changes, and `GET /api/info` has no `obd` group.
   - Present: the group `{"v": 1, "off": <reason>}`, with `field` for `config_invalid`. The reasons in this release: `not_built` (a build without the feature), `config_invalid`, `link_not_built` (`link = "j1939"`) and `monitor_later` (a build with the reader and a usable section: it reads only when a person runs `sctl obd`, since no monitor runs in this release). An unusable section is one warn line naming the reason and the field, never its value. The agent and its tunnel run whatever `[obd]` says.
   - `link`: required (decision 4).
   - `adapter`: optional. `"serial:<the chip's serial string>"` or `"port:<the sysfs port path>"` (`1-1.2`), never a usbfs device number, which changes when the adapter is plugged again. Absent: the one supported adapter sysfs lists is used, as the CLI picks it today. Two or more without `adapter` are refused `several_adapters` wherever the adapter is used (the CLI's exit 1 now, the monitor's off reason later), and nothing is claimed.
   - A key the reader does not know is ignored. Cadences and thresholds are compiled constants, documented in `docs/config.md`. The section is written by the unit's installer; no route of the agent writes it.

3. **No boot guard.** On the ignition circuit a key-off cuts power at any moment, so a start that finds its last claim unfinished cannot tell a key-off from a crash. A guard built on that would rest on a guess, so none is built. What stands in its place:
   - The reader loads no kernel module and drives the chip through usbfs only (ADR-015 decision 1). The module that rebooted the bench unit was a kernel module (ADR-015 section 1).
   - In this release nothing reads the vehicle unless a person runs `sctl obd`.
   - The monitor, when it comes, is skipped in safe mode (section 6).
   - The section does not gate a person's run: `--link` runs `probe`, `read` and `dtc` without it (decision 4). Whether a run should refuse without the section is open for the owner (section 7, item 8).

### Part B: the bus

4. **A declared link, with no default and no guess.** `link = "j1962"` names a car's OBD-II port. `"j1939"` is reserved (section 6). There is no default and no `auto`. `probe`, `read` and `dtc` refuse without `--link j1962` or a configured link (exit 2, `link_required`). A unit is told what it is plugged into by a person who looked.

5. **Before any request, the bus is identified.** In this order, before the first request of a run:
   1. The declared link (decision 4).
   2. The voltage at the port, read with `ATRV` (adapter-local: nothing reaches the vehicle). Above 18 V is `unsupported_vehicle` (exit 3): no search and no request. A 24 V vehicle is not served on `j1962`. Below 6 V is `no_vehicle_power` (exit 1), with no request either. A voltage `ATRV` does not give (an error, or text that is not a number of volts) is `voltage_unread` (exit 1): the bus is not identified, and nothing is sent.
   3. A passive check for a J1939 bus is not in this release. It needs a bench that shows the adapter silent in a listen window, error frames and acknowledgements included, with a CAN analyser on the port. It comes with J1939 or the monitor (section 6). Until then steps 1 and 2 and the person who declared the link stand alone.
   4. The remembered protocol. `state_dir/obd.link` holds the speed, the protocol, the adapter's serial string and the VIN. It is written whole (a temporary file, a sync, a rename) and only when a field changes. It is used only when the adapter's serial string matches; an adapter with none pins as none. A pinned run asks the VIN (`0902`) first: a different VIN drops the pin and ends the run `vin_changed` before any other request. Only a VIN read whole is evidence of which vehicle answered: an answer short of one (a message or a frame lost, a refusal) drops no pin and writes none. A vehicle that does not offer `0902`, as its `0900` bitmap says, pins with no VIN and matches only a pin with none. `ATDPN` (adapter-local) reads the adapter's protocol, and `ATSPn` is sent only when it is not the pin's protocol set by hand: another protocol, or the pin's found automatically (`A6`), since an automatic protocol searches again on a failure, transmitting on every protocol it tries. The search leaves the adapter automatic, so the first pinned run after it sends `ATSPn` once and the runs after it none. With no usable pin, `ATSP0` once, only after steps 1 and 2. A file that does not parse counts as absent. A pinned run that gets no answer keeps the pin, since a sleeping vehicle gives none; a person's `--unpin` removes it under the run's lock before anything is sent, the one way past a pin that no longer fits.
   5. Nothing the agent sends is a lone carriage return: an ELM327 answers one by repeating its last command, a request of the vehicle included. A line the adapter holds is flushed with a line it refuses (two DEL bytes and a carriage return), and the answer drained, before `ATZ`. This replaces the `ATZ` retry, which goes. A `?` after a flush is a defect, logged, and the next speed is tried; it is never retried. That an adapter refuses DEL is not recorded on hardware: one that drops it as a control character, or erases with it, would take the flush line for an empty line and repeat its last command, a vehicle request after a previous run. TRD-13 section 5.2 checks it on the vLinker and on one clone before the release; until then this step's safety is unverified.

6. **Bus errors end the run.** A request answered `CAN ERROR`, `BUS ERROR` or `BUFFER FULL` ends the run, pinned or not: nothing more is sent in it. The word ends it wherever it stands in the answer, with data or not, and nothing in that answer is taken.
   - After the vehicle answered in the same run, the answer is `bus_mismatch` (exit 1). It is terminal: the next request to the vehicle is a person's next run.
   - Before any answer it is `no_car_answer` (exit 1), as today: a sleeping car's bus may answer a request this way.
   - The pin is never dropped for these answers, since a fresh search transmits on more protocols than the pin does. It is dropped only for another adapter or another VIN.

7. **The adapter's command list grows by named commands, each ruled on its own.** ADR-015 decision 3's principle stands for `probe`, `read` and `dtc`: one function writes to the adapter, it takes only commands the allow-list built, and the vehicle is sent only requests of the reading services.
   - Kept: `ATZ`, `ATE0`, `ATL0`, `ATS0`, `ATH0`, `ATSP0`, `ATI`, `AT@1`, `ATRV`, `ATDPN`.
   - Added: `ATSPn`, n from 1 to 9, for the pin (decision 5.4). Protocols 7 and 9 (29-bit CAN at 500 and 250 kbit/s) are legal OBD-II car protocols and are pinned like the others. The flush line (decision 5.5), which the adapter refuses and which sends nothing to the vehicle.
   - Accepted for a listen window only, and not built in this release: `ATCSM1` (silent monitoring, sent before any window; no `OK`, no window), `ATMA` (bounded by time and bytes, only after `ATCSM1` was accepted), and `ATH1` (inside a window only; headers off again before any request).
   - Pending a bench ruling: `ATAMC` and `ATAMT`, the adapter's activity monitor. They are used only if a bench shows the vLinker supports them as documented; the ruling comes with the monitor (section 6).
   - Writes to the adapter's own memory: `ATSP0` and `ATSPn` are documented to save the protocol. So `ATSP0` is sent only with no pin, and `ATSPn` only when the adapter does not hold the pin's protocol set by hand (decision 5.4): the search run and the first pinned run after it, two writes per vehicle, not one per run. Nothing else on the list writes it.
   - Never, from `probe`, `read`, `dtc`, a route or config: service `04` (clearing codes), `08`, any manufacturer service, a raw frame, a header change (`ATSH` and its kin), a stored-parameter write (`ATPP`, `AT@3`).

8. **The agent reports what it read; meaning is the fleet's.** The agent says what it read and how (which PID or source), and a reading it could not take as a code. It never names a fault's meaning or a severity (fleet ADR-0009: a sensor, never a resolver).
   - An answer the agent could not decode is an `{"error": <code>}`, never the adapter's text. No log line carries an answer or a VIN.
   - The tests' VIN uses a world manufacturer identifier assigned to no maker and still passes the 17-character check.
   - No fault text, no vehicle's name, no VIN and no unit's identity is ever in this repository.

### Part C: the bench bridge

9. **`sctl obd bridge` is a bench tool, and it is not read only.** It joins the feature in this release as `a55f4f0` built it.
   - It runs only when a person runs it on the unit. Nothing in the agent starts it, no route reaches it, and no config names it.
   - It dials out to the `host:port` it is given; nothing listens on the unit. One connection: when it ends, the run ends.
   - It holds `obd.lock` and the claim for its whole length, so no other run uses the adapter meanwhile.
   - It ends when the peer closes or nothing has passed for the idle limit. A connection that keeps passing bytes has no limit.
   - Every byte the far side sends reaches the adapter: AT commands of any kind and requests of any service, clearing codes included. Decisions 4 to 7 do not apply to it, and the person who runs it answers for what the far side sends. Its help says so.
   - Its answer carries counts and how it ended, never the bytes.

   It exists for one bench: a maker's diagnostic tool on a remote computer reaching the adapter. A remote diagnostic session as a product (opened from the fleet, recorded, limited in time) is a later ADR of its own, after that bench (section 6).

### Part D: the upgrade path a vehicle unit lives on

10. **A `ramboot` unit stages each version in a directory of its own.**
    - The defect: the stage downloads into the boot cache under the running files' names, so a running payload smaller than the new one is taken for a partial download and resumed. The new file's tail is appended to the old bytes, the SHA-256 refuses the result and drops that file, and the next request succeeds. It fails safe, and it costs a request per grown file. Seen on the bench WE826 from 0.6.11 to 0.6.14.360 (TRD-12 section 6) and again from 0.6.14.366 to 0.6.14.368, so the current code has it.
    - The fix: on `ramboot` the stage is `<cache_dir>/stage/<version>/`, on the same filesystem as the boot cache and never under a name the boot fetcher reads. A partial file there can only be this version's, so resuming it is safe.
    - Every file is checked before the stage answers. Every failing file is dropped, and the refusal names them all.
    - Once every file matches, each is renamed onto its boot cache name, just before the hand-off. The cache then holds the new set, as it does at the hand-off today (ADR-002 section 2), so a rollback still fetches the previous set from its mirror. Until the renames, `/tmp` holds both sets.
    - The stages of other versions under that root are removed, as they are elsewhere.
    - This returns the code to ADR-002 decision 4: a file is resumed only when this stage began it.

11. **A restart leaves one supervisor, and the helper's outcome reaches the agent.**
    - The defect, on the bench WE826, which has no procd: after three managed upgrades in a row with no reboot, four processes shown by `ps` as `/etc/init.d/sctl restart` were alive, the init's supervisor loops, each a subshell of a `restart`. The new version's daemon never got its port: it exited 1 and was respawned every 10 s. Health never showed the new version, and the helper rolled back at 180 s as it should (`upgrade/apply.rs:19`, `:369-383`). The agent's upgrade state stayed `applying`. From a clean boot, one upgrade works.
    - How the init allows it: a supervisor that outlives `stop`'s TERM loses its pidfile, keeps respawning its daemon, and the next `start` adds another. All of them write one daemon pidfile, so a later `stop` kills only the daemon named last, and the one that holds the port may be another. The likely reason a supervisor outlives its TERM: it was forked by a `restart`, and an `rc.common` whose `restart` ignores TERM around its stop passes that on to what its start forks. The bench confirms it by reading the unit's `/etc/rc.common`. The fix does not depend on it.
    - Why the state stayed `applying`: the agent that answered was the one that staged, never stopped. It watches nothing after the hand-off, and a restarted `ramboot` agent would have looked for the helper's lock in the wrong place.
    - The fix, in the init: `stop` proves each process gone before it removes its pidfile. TERM, a wait (5 s for the supervisor, 10 s for the daemon), then KILL, which no shell can ignore, then a last check. A process that still runs is said on stderr, its pidfile kept, and `stop` exits 1. The init gains its own `restart`: `stop`, then `start` only when `stop` succeeded. `start`'s refusal while a pidfile names a live process then holds. No process group: the WE826's PATH has no `setsid`, as the refresh's tests model it (`devices/we826-qwd/tests/ramboot-refresh-test.sh:67-68`). The procd path (`devices/common/sctl-ramboot.init:32-41`) is unchanged.
    - The fix, in the agent: the agent that hands off watches the state file until the helper's outcome is in, so an agent the restart did not end still reports what the helper wrote. A starting agent names the stage as the upgrade route does.
    - The proof: the plan carries the staging process's `instance`, and the helper reads `instance` from health, as ADR-014 decision 6's helper does. After the restart, and after a rollback's, only an answer from a new process counts. When only the staging process answers in the window, the outcome is `needs_hands` with a detail saying the restart did not replace the agent, never a quiet `rolled_back`.
    - This is the change to the shared init that ADR-014 (section 7, item 4) left for the lead. An init reaches a unit only when its install or refresh writes it, never by a managed upgrade (TRD-10 section 3.6); TRD-13 says how this one reaches units.

## 4. Consequences

- A WE826 or XE300 build carries the reader, dormant without `[obd]`. A `ramboot` unit on the ignition circuit pays its bytes at every key-on; TRD-13 measures them.
- An agent before 0.6.15 ignores `[obd]`.
- The bus rules' cost: a car is read only once a person has declared its link, and a 24 V vehicle is never read on `j1962`.
- Every build that carries the reader also carries the bridge, the one path that is not read only.
- From the release after 0.6.15, a `ramboot` unit spends no request on its own cache. The code that stages 0.6.15 is still the old code (TRD-13 section 6).
- A unit on the fixed init keeps one supervisor however many restarts it takes, and a restart that does not replace the agent is `needs_hands`.
- The agent's exec, sessions and file routes run as root, and a caller with the unit's key can reach the adapter's device node by other means than this module. Who holds that key on a vehicle unit is the fleet's decision (fleet ADR-0046).
- `docs/config.md` and `server/sctl.toml.example` gain `[obd]`; `docs/http-api.md` gains the group; `docs/upgrade.md` gains the stage and the init as decided here. Both docs gates hold them.

## 5. Rejected alternatives

- **The reader as a comms plugin:** it shares one mutex with the modem and the GPS, needs the plugin ABI in lockstep, builds as a shared library only on dynamic musl, and every unit downloads every plugin.
- **A vehicle target now:** a second `mips_24kc` server doubles the release's device builds for a cost not yet measured.
- **A typed `[obd]` section:** a wrong value would panic `Config::load` and take the unit's tunnel with it.
- **A default link, or `auto`:** each speaks to something nobody declared.
- **Searching protocols (`ATSP0`) at every run:** it transmits on every protocol it tries, and writes the adapter's memory.
- **A boot guard:** a key-off cannot be told from a crash (decision 3).
- **The listen window built now behind a flag:** code that ships and never runs until a bench not yet done.
- **Kernel CAN or FTDI modules:** a module built for a vendor's kernel rebooted the bench unit (ADR-015 section 1).
- **Never resuming on `ramboot`:** simpler, but a download cut on LTE would start from zero at the next request. A directory per version keeps the resume and removes the doubt.
- **For the init, a process group or a kill by process name:** the WE826 has no `setsid`, and a match on a name can kill a shell that is not the supervisor.
- **A bridge that listens on the unit:** a dial-out needs no open port.

## 6. Later

- **The resident monitor: ADR-017 and TRD-14, release 0.6.16.** Written after the benches B1 (an hour with the engine on) and B2 (72 h parked, TRD-13 section 8), and before its code. ADR-017 decides: one owner of the adapter for the agent's life (superseding ADR-015 decision 4 then), supervised and skipped in safe mode; the cadences; the wake policy, with no wake on a voltage rise; a knock budget kept on flash; a person's read refused in two words, `budget_wait` (with when the vehicle may next be asked) and `budget_spent` (no next time until a person resumes it); each person's read journaled with its caller's kind (the route or the loopback CLI); the picture and a digest on the poll the fleet already makes; `ATAMC` and `ATAMT` if benched; headers on cars after a bench with several answering computers.
- **J1939, listen-only first, after bus access,** under its own ADR, after a 24 V bench through a harness with a pass-through port. Its bounds: the rate is found by listening in silent monitoring; `ATSP0` is never sent on `j1939`; a quiet bus is not asked; a person's read is a listen window that sends nothing; requests (PGN 59904) wait for a ruling of their own; `DM11` and any calibration write never. A telematics device already on a vehicle is the fleet's to read, not the agent's.
- **A pushed state** needs a relay arm under an ADR of its own, the relay last (ADR-003).
- **A remote diagnostic session as a product:** a later ADR, after the bridge's bench.

## 7. Open for the owner

1. **Confirm the rulings** made on the owner's delegation (the status line): confirmed, 2026-12-06.
2. **The reader's bytes per key-on.** TRD-13 measures them. The recommendation: the feature stands below 2% of a WE826's set.
3. **The unsaved try-protocol form.** If the bench shows the adapter honours it, it may replace `ATSPn`, by a ruling of its own.
4. **The second write per vehicle** (decisions 5.4 and 7, amended in TRD-13's review): the first pinned run after a search sends `ATSPn`, because the search leaves the adapter automatic (`A6`) and an automatic protocol searches again on a failure. The search run could send it instead, once the protocol is found, which would also keep the rest of that run from searching again. As built, the next run sends it.
5. **`NO DATA` against a pinned VIN** ends the run `no_car_answer` and keeps the pin (decision 5.4 as built): a sleeping vehicle answers so, and so does a vehicle on the pinned protocol that does not offer `0902`, which this decision says does not match. The agent cannot tell the two apart from one answer.
6. **A vehicle that answers no VIN and no `0900` bitmap** (no service `09`) is never pinned, so every run with it searches (`ATSP0`) and writes the adapter's memory, against decision 7's once per vehicle. Counting that second silence as the sign would rest on a guess, so the build does not.
7. **`--unpin`** (decision 5.4, added in TRD-13's review): an adapter moved to a vehicle on another protocol ends every pinned run `no_car_answer`, which the agent cannot tell from a sleeping vehicle, so it never drops that pin itself. A person's `--unpin` does, before a run. Whether the fleet offers it, and to whom, is the fleet's.
8. **Whether a run needs `[obd]`.** As built, a person's `--link` runs `probe`, `read` and `dtc` on any unit carrying the reader, a fixed-site XE300 included, with or without the section (decision 4). Refusing a run without the section (`reader_off`) would make the section the unit's opt-in, written by its installer, and `--link` a declaration only where one exists.
