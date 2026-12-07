# TRD-13: The vehicle reader, release 0.6.15

Implements [ADR-016](../adr/016-the-vehicle-reader-is-a-module-that-never-transmits-on-a-bus-it-has-not-identified.md), on top of [TRD-12](TRD-12-sctl-obd.md)'s build of [ADR-015](../adr/015-the-agent-reads-a-vehicles-obd-through-a-usb-adapter-it-drives-itself.md), and carries the two `ramboot` upgrade fixes the bench found (ADR-016 decisions 10 and 11), owed to [TRD-2](TRD-2-ramboot-on-loader-run-units-and-cache-staging.md) and [TRD-10](TRD-10-the-agents-own-restart.md). Status: Planned. Release: sctl 0.6.15, published stable on the owner's word (2026-12-06) before S5's WE826 and car lines: those run on the stable build, and until a `ramboot` unit below 0.6.15 is upgraded by hand at its bench, the fleet tells it nothing (the fleet's own rule). ADR-016 accepted the same day. Lines are at `ef84ff4` (branch `sctl-obd`) and, for the bridge, `a55f4f0` (branch `obd-bridge`).

## 1. Objective

After 0.6.15:

- the reader, its bridge included, is compiled into the `mips_24kc` device server only, the build the WE826 and the XE300 run; every other server, the relay's included, carries none of it, and a string check proves it;
- an `[obd]` section never stops an agent, and `GET /api/info` names its state;
- `sctl obd probe|read|dtc` sends nothing to a vehicle until its link is declared and the voltage read, never sends a lone carriage return, writes the adapter's memory once per vehicle, and answers what it could not decode as a code; the `?` retry is gone;
- `sctl obd bridge` is in the same build, a bench tool that says it is not read only;
- a `ramboot` unit stages each version in a directory of its own and spends no request on its own cache;
- the shared `ramboot` init keeps one supervisor across restarts, the helper's outcome reaches the agent, and a restart that did not replace the agent ends `needs_hands`;
- the bench unit runs a reviewed release in place of its candidate.

The relay does not change. The resident monitor is release 0.6.16 (section 8).

## 2. What the branches have

- **`sctl-obd`,** `b2a86be` to `ef84ff4`, not pushed, version 0.6.14: the allow-list and the decoders (`b2a86be`), the FTDI chip and the ELM327 dialogue (`5a1c8a9`), the usbfs transport (`e1fec0c`), the CLI, the lock and the end to end tests (`7a6c13d`), TRD-12's build record (`1912984`), the retry (`a369ec6`) and TRD-12's bench (`ef84ff4`). 50 tests in the library's `obd::`, 1 in the binary.
- **`obd-bridge`,** `a55f4f0` on `ef84ff4`: `obd/bridge.rs`, `send_raw` (`obd/ftdi.rs:216-234`) and the verb (`obd/mod.rs:55`, `:64-67`, `:99-102`, `:167-175`, `:465-470`), with three bridge tests and a parse test.
- **What runs.** The bench unit, a `ramboot` WE826 in the bench car, runs a 0.6.14 candidate (TRD-12 section 6). A managed upgrade to a release without the reader would remove it, so it stays on candidates until 0.6.15.
- **The last stable release** is 0.6.14.354 (TRD-11 section 5.1). Every size in section 6 is measured against it.

## 3. Build

### 3.1 The feature (`server/Cargo.toml`, `lib.rs`, `main.rs`, `routes/info.rs`, `devices/`, `.github/workflows/ci.yml`)

- `server/Cargo.toml:15-16`: `obd = []` under `[features]`. `default` stays empty.
- `lib.rs:34`: `pub mod obd` under `cfg(feature = "obd")`.
- `main.rs`: `Command::Obd` (`:83-87`), its dispatch (`:141-142`), its help and parse arms (`:330`, `:351-354`) and its line in the command list (`:500`), under the feature. The parse test (`:1524-1538`) under the feature, and a test under `not(feature = "obd")` that `sctl obd` is an unknown command and `sctl help` lists no `obd`.
- `routes/info.rs`: `InfoGroups` gains `obd`, part of `all` (`:40-84`). In a build without the feature it answers `{"v": 1, "off": "not_built"}` for any section; in a build with it, what `obd::config` says (3.2). No section, no group.
- `devices/common/build-lib.sh:93-103`: `build_cargo_release_build_std <manifest> [features]`, adding `--features` only when given.
- `devices/we826-qwd/build.sh:38` and `devices/xe300/build.sh:38` pass `obd` for the server. The plugin's calls (`:39`) do not. `devices/rut241/build.sh:32-33` is unchanged.
- `.github/workflows/release.yml` is unchanged: its `openwrt` job builds `we826-qwd` (`:98`), which now passes the feature, and the `cross` matrix (`:37-88`) builds with default features.
- `.github/workflows/ci.yml`: the `check` job's clippy and test steps (`:27-28`) run once more for the server crate with `--features obd`. A new step builds the default `x86_64` server in release and fails when `sctl help` prints an `obd` line or the binary holds the string `no_car_answer`.

### 3.2 The section (`config.rs`, new `obd/config.rs`, `obd/usbfs.rs`, `obd/mod.rs`)

- `config.rs`: `Config` gains `pub obd: Option<toml::Value>`, not gated, so every build reads the section as a raw table and none fails on its contents (`config.rs:852-857`).
- `obd/config.rs`: one function says what the section asks for: `off` with its reason and field, or usable. The CLI and `routes/info.rs` use it.
  - `link`: `"j1962"`. `"j1939"` is `link_not_built`. Absent or anything else is `config_invalid` naming `link`.
  - `adapter`: optional. `serial:` then printable ASCII, at most 64 bytes; or `port:` then a sysfs port path (`<bus>-<port>[.<port>]...`). Anything else is `config_invalid` naming `adapter`.
  - A usable section is `monitor_later` in this release. A key it does not know is ignored.
- At start, an unusable section is one warn line naming the reason and the field, never its value.
- `obd/usbfs.rs`: `Found` (`:156-170`) gains `serial`, read by the scan (`:201-235`) from the device's `serial` in sysfs.
- `obd/mod.rs`: `pick` (`:293-350`) takes `--device` first, else the configured `adapter` (by `Found.serial` or `Found.name`; `no_adapter` when none matches), else the one supported adapter, with `several_adapters` for two or more (`:341-348`).

### 3.3 The bus rules (`obd/guard.rs`, `obd/elm.rs`, new `obd/safety.rs`, new `obd/pin.rs`, `obd/mod.rs`, `util.rs`)

- `obd/guard.rs`: `At` gains, each with a doc line naming ADR-016 decision 7: `ProtocolSet(Protocol)`, `ATSP1` to `ATSP9` from a closed enum, and `Flush`, whose wire form is two DEL bytes (`0x7F`) and a carriage return. No listen-window command is built. Tests: no command's wire form is a carriage return alone; the request builder still builds only the six reading services over all 256 service bytes (`obd/guard.rs:264`); the AT list is enumerated against ADR-016 decision 7.
- `obd/elm.rs`:
  - `flush()`: sends `Flush`, reads to the prompt or 250 ms, and discards the answer.
  - `BUS ERROR` and `BUFFER FULL` become variants of their own (`BusError`, `BufferFull`), out of `Adapter` (`:148-149`), so the rules match on a type.
  - `setup()` (`:359-377`) no longer sends `ATSP0`. `safety::identify` chooses the protocol.
- `obd/safety.rs`: `identify(elm, link, pin, adapter_serial) -> Identified | Refused`, ADR-016 decision 5's steps in order: the declared link; `ATRV` against `UNSUPPORTED_ABOVE_V` (18.0) and `NO_POWER_BELOW_V` (6.0); the pin when it names this adapter's serial string, with `ATDPN` first and `ATSPn` only when it does not read the pin's protocol set by hand (another protocol, or the pin's found automatically, `A<n>`, as the search leaves the adapter: so the first pinned run after a search sends it once); with no usable pin, `ATSP0` once. `Identified` says whether the run is pinned. The bus is known awake once a request in the run was answered: a `CAN ERROR`, `BUS ERROR` or `BUFFER FULL` after that is `bus_mismatch`, before it `no_car_answer`. Either ends the run. A bus error word anywhere in an answer is that answer, whatever else it holds (data before or after it, another error word, a line that does not parse): nothing in it is taken, so data that came with it neither makes the bus known awake nor writes a pin.
- `obd/pin.rs`: `obd.link` in `state_dir`, `{"v": 1, "baud", "protocol", "adapter_serial", "vin"}`, written through `write_synced` (moved from `infra/mod.rs:1285` to `util.rs` so both use it) and only when a field changes. A file that does not parse is absent. A pinned run's first vehicle request is `0902`. Only a VIN read whole compares: a different one removes the file and ends the run `vin_changed` (`pin`: `removed`, or `remove_failed`), and so does a VIN where the pin holds none; an answer holding no VIN the agent can read whole (a message or a frame lost, a refusal: `pids::VinError` `invalid` or `absent`, or `garbled`) ends it `vin_unread`, and `NO DATA` ends it `no_car_answer`, both keeping the pin. A vehicle that does not offer `0902` pins with no VIN and matches only a pin with none: an unpinned run that reads no VIN (`NO DATA`, or no `49 02` in the answer) asks `0900` once and pins with no VIN only when its bitmap does not offer `02`; otherwise, and for an answer short of a VIN, nothing is pinned. `probe` always asks `0902`; an unpinned `read` or `dtc` asks it once, to pin, and only when `ATDPN` named a protocol from 1 to 9. `--unpin` (`probe`, `read`, `dtc`; the bridge refuses it) removes `obd.link` before anything is sent, under the run's lock: the answer carries `"unpinned": true`, and a removal that fails ends the run `unpin_failed` (exit 1) with the system's error kind, nothing sent.
- `obd/mod.rs`: `--link j1962`, else the config's `link`; neither is exit 2, `link_required`. A section whose `link` key holds anything but the link `--link` names (`j1939`, or a value the reader does not read) is exit 2, `link_conflict`, before the lock: the answer names `--link`'s link in `link` and the section's in `config` (`{"link": <name>}`, or its `off` reason and field, never its value). A section that declares no `link` (or is not a table) leaves `--link` to stand alone. `unsupported_vehicle` is exit 3. `no_vehicle_power`, `voltage_unread` (`ATRV` answered an error, or text that is not digits with one point and `V`: the bus is not identified, nothing sent), `no_car_answer`, `bus_mismatch`, `vin_changed`, `vin_unread` and `unpin_failed` are exit 1. A configured `adapter` the reader cannot read refuses the run `config_invalid` (exit 1) with `field` (`adapter`, or `obd` for a section that is not a table), before the lock, unless `--device` names the adapter. The answer gains, beside TRD-12's fields: `link` (the declared link), `voltage` (`{"value", "unit": "V"}`), `pinned` (the pin named this adapter), `protocol_set` (the protocol `ATSPn` set, when one was sent), `pin` (`written`, `used`, `updated` when a pinned run's speed changed, `not_written`, `write_failed`; on `vin_changed`, `removed` or `remove_failed`), `unpinned`, and in `adapter` its `port` (the sysfs port path) and `serial` (its serial string), so a person can write `[obd] adapter`.

### 3.4 Codes, never text (`obd/elm.rs`, `obd/mod.rs`, `obd/pids.rs`)

- `ElmError::Garbled`, `Adapter` and `NoPrompt` (`obd/elm.rs:12-63`) carry codes. The adapter's known error words become a closed set (`bus_busy`, `data_error`, `fb_error`, `lv_reset`, `rx_error`, `act_alert`, `err_nn`), a garbled answer names what failed (`unparsed_line`, `missing_frame`, `bad_length`; `other_answer`, an answer that parses to something other than what was asked, such as a `0100` answer with no bitmap for it, another PID's value or a setup command not answered `OK`; `empty`, nothing before the prompt), and `no_prompt` names the speeds tried. No variant holds the adapter's text.
- `error_json` (`obd/mod.rs:476-481`) and the garbled protocol and voltage answers (`:492`, `:499`, `:666`) answer `{"error": <code>}` with no `detail` of the adapter's. As built: an error is `{"error": <code>}`, with `"detail": <code>` when the code has one under it (`adapter_error`'s word, `garbled`'s what failed); a failed run has `error` at the top and `detail` the agent's own words or such an object, `setup_failed`'s naming its command in `at`; `probe`'s `vin` is the VIN or such an object (`absent` or `invalid` from the VIN's own check). No `tracing` line formats an answer.
- The tests' VIN (`obd/pids.rs:424`, `obd/elm.rs:485`, `obd/mod.rs:792`) becomes one whose world manufacturer identifier is assigned to no maker (its first character `0`) and that still passes the 17-character check.

### 3.5 The flush replaces the retry (`obd/mod.rs`, `obd/fake.rs`)

- `connect()` (`obd/mod.rs:442-474`): at each speed, `set_baud` (which purges the chip), then `flush()`, then `ATZ`. The block at `:451-457` goes. A `?` answering `ATZ` after a flush is a `tried[]` entry with `after_flush: true`, logged at warn, and the next speed is tried.
- `obd/fake.rs` keeps a wrong-speed try's noise, answers the flush line `?` and clears its line buffer, as the build assumes an ELM327 does: no data sheet line or bench record in this repository shows how an adapter treats DEL, so section 5.2 checks it on hardware before the release. It answers a lone carriage return by repeating its last command and records it, so any path that sends one fails its test.
- The test `a369ec6` added passes without the retry, and fails when the flush is removed.

### 3.6 The bridge (`a55f4f0`)

- Merged as built, under the feature. It takes no `--link`, reads no pin and runs none of ADR-016 decision 5's steps: the far side drives the adapter (ADR-016 decision 9). `send_raw` has no other caller.
- Its idle limit stands: 30 min by default, 10 s to 24 h (`obd/bridge.rs:20`, `obd/mod.rs:168-175`).

### 3.7 The `ramboot` stage (`upgrade/stage.rs`, `upgrade/watch.rs`, `main.rs`, `docs/upgrade.md`)

- `stage_dir_of` (`upgrade/stage.rs:270-280`): on `ramboot`, `<cache_dir>/stage/<version>/`, the cache directory as now (`/tmp/sctl/cache` by default). A file's download goes to `stage.join(&file.name)` on every layout (`:613-622`).
- `sweep_other_stages` (`:301-317`) sweeps the parent of the stage it keeps, so a `ramboot` unit's other versions go too.
- The check (`:643-656`) runs over every file before the stage answers. Every failing file is dropped, and the refusal names them all.
- After the last check and before `hand_off`, each `ramboot` file is renamed from the stage onto its boot cache name (`install.files`). A rename that fails ends the request `not_applied` with `internal`; the boot fetcher discards a cache file whose SHA-256 its config does not name (`devices/common/sctl-ramboot.sh:140-151`).
- `cache_disposition` (`upgrade/stage.rs:460-472`) keeps its four answers. `Partial` is now met only in the stage's own directory.
- `main.rs:844-846` names the stage with `stage_dir_of`, as the route does (`upgrade/routes.rs:118`), so a starting `ramboot` agent finds the helper's lock where the helper takes it.
- `docs/upgrade.md:196-198` and `:378-380` say where a `ramboot` unit stages and when a file is resumed.
- No retry budget changes (`upgrade/fetch.rs:22`).
- Tests, on a `ramboot` layout in a temporary directory: a running cache entry smaller than, larger than and the same size as the new file, each staged in one request with the cache entry never resumed; a partial file of the same version resumed; two files corrupted after their download, refused once, both named and both dropped, and the next request stages both; no rename before every file matched.

Built (2026-12-06) on `ramboot-fixes` (section 7), with these additions to the lines above, each for the reason given; lines are at that branch's head:

- `boot_cache_holds` (`upgrade/stage.rs:715`): a role whose very file the boot cache already holds, by its SHA-256, is kept and never fetched or moved, and the cache's file is never resumed or dropped. ADR-002 decision 4 trusts a cached file by its hash only; a role the release did not change costs nothing.
- `helper_holds_lock` (`:342`) also looks in the boot cache itself, where the helper staged by an agent before 0.6.15 takes its lock (its stage was the cache), and only for an upgrade whose `from_version` the state records below 0.6.15, or names none that parses (`helper_locks_the_cache`, `:325`). The helper is a copy of the agent that staged, so the version recorded says where its lock is.
- `sweep_other_stages` (`:409`) also removes what a stage before 0.6.15 left in the cache itself (`LEGACY_RAMBOOT_STAGE`, `:401`: `helper`, `plan.json`, `log`, `ramboot.conf.new`, `lock`) once no helper holds that lock. It stays in every release: it is the only cleanup of such a stage before a reboot, it costs five unlinks per request, it touches only names the boot fetcher never reads, and the request's state no longer names the previous upgrade's `from_version`, which would bound it.
- A stage that is not there holds no lock, on every layout (`:360`). Before, the upgrade route's look at a missing stage directory found the lock held and answered 409 until the state was cleared; now the request clears it as `helper_lost` and goes on. A reboot empties a `ramboot` unit's stage with `/tmp` while the state on flash may still say `applying`.
- Looking at a lock never creates its file (`lock_is_free`, `upgrade/apply.rs:614`): it opens an existing file and tries it, so the agent's looks while an upgrade is in flight write nothing into the boot cache.
- The renames onto the boot cache are `hand_off`'s step after the wait for recovery runs and before `applying` is written (`upgrade/stage.rs:1194`), not a step before the wait: through a wait of up to 300 s the cache holds the set `ramboot.conf` names, so an agent respawned then starts from its cache with nothing to fetch (ADR-016 decision 10, "just before the hand-off").
- Before the first byte, a `ramboot` stage asks for the room for every byte still to fetch, the helper's copy of the agent (the running binary's size) and `min_free_kb` (`ramboot_room`, `:728`); its `no_space` names each part. Until the renames `/tmp`, which is RAM, holds both sets, and the copy is made at that peak; the check per download let the copy fail as `internal`.
- On `ramboot` a `no_space` or `internal` refusal removes the version's stage (`drops_the_stage`, `:783`), so nothing stays pinned in RAM until the next request; a cut download keeps it to resume, a check that refused some files keeps the others, and a refused manifest leaves it as it was.
- Tests added with these: through a recovery run in progress the state says `staging` and the cache holds the running set, then the new one; a stage that cannot have its peak is refused before any file is fetched, its detail naming each part, and its partial download removed; looking at a lock makes no file; the cache's lock counts only for an upgrade from below 0.6.15.
- The stage of a settled upgrade is removed (`remove_settled_stage`, `upgrade/stage.rs:496`). Seen on a bench RUT241 running this branch: after an upgrade ended `done` `ok`, and after a restart on request, `/tmp/sctl/cache/stage/<running version>/` still held the helper's copy of the agent, `plan.json`, `log` and `ramboot.conf.new`, 9.5 MB of RAM until the next upgrade's sweep or a reboot (the code before this branch left the same files in the cache itself), and the release's WE826 has 12 to 16 MB free. On `ramboot`, once the outcome is final and no helper holds the stage's lock, the running agent removes the stage whole: at start (`watch::reconcile`, `upgrade/watch.rs:58`), when the state on flash names an outcome only a hand-off gives (`ok`, `rolled_back`, `needs_hands`: `reached_the_helper`, `:472`) or the start settles a helper that never reported; and in the watcher (`remove_stage_once_released`, `upgrade/watch.rs:150`) once the helper wrote its outcome, whatever it is, and let go of its lock (inotify on the lock's file, at most 30 s), unless a request is staging or the state moved on. For an upgrade from a version below 0.6.15 the stage is what its helper left in the cache itself. A `needs_hands` stage keeps its `log` (`KEPT_FOR_HANDS`, `:484`): a few KB, the helper's whole record for the person the outcome asks for, where the state carries its last KiB and `docs/upgrade.md` names `<stage>/log` as the helper's log. A `not_applied` found at start keeps its stage, which may be a cut download's; a stage whose lock a helper holds, an upgrade `applying` included, is kept; the cache's payloads and every name the boot fetcher reads are never touched. The other layouts keep their stage, on persistent storage, until the next request's sweep, as before. Tests (`upgrade/watch.rs`), each seen failing with the removal disabled: a settled `ok` and `rolled_back` stage removed at start; a stage whose lock is held kept until it is free; an `applying` stage kept until its helper wrote its outcome and let go; a cut download's stage kept, whether the request ended `not_applied` or the agent restarted while it fetched; a `needs_hands` stage left with its log alone; the payloads untouched while an earlier agent's stage in the cache goes.

The fix protects the releases after the one that carries it: the code that stages 0.6.15 is 0.6.14's (6.3).

### 3.8 The init, the upgrade state and the proof (`devices/common/sctl-ramboot.init`, `devices/we826-qwd/`, `upgrade/stage.rs`, `upgrade/apply.rs`)

- `devices/common/sctl-ramboot.init`:
  - `stop_legacy` (`:100-118`), for the supervisor and then the daemon: read the pid, TERM, poll `kill -0` each second (5 s for the supervisor, 10 s for the daemon), KILL, check once more. A pidfile is removed only once its process is gone. A process still running is said on stderr, and `stop` returns 1.
  - A `restart()` of the init's own: `stop || return 1`, then `start`.
  - `start_legacy` (`:75-98`) and the procd path (`:32-41`) are unchanged. `start`'s refusal (`:79-93`) holds once `stop` keeps the pidfile of a process it could not end.
- `devices/we826-qwd/ramboot-refresh.sh:176-186`: the new init's SHA-256 joins `known_as`, so the suite's table check holds (`devices/we826-qwd/tests/ramboot-refresh-test.sh:381-385`).
- A shell test, new (`devices/common/tests/ramboot-init-test.sh`), run by a CI step: a copy of the init with its path variables rewritten into a temporary directory, a stub `rc.common` whose `restart` ignores TERM around its stop (the suspected cause), and a fake wrapper that sleeps. After three restarts: one supervisor and one daemon, the pidfiles naming them. A supervisor deaf to TERM is ended by KILL. The test never runs the installed init, signals only processes it started, and passes no text from outside itself to a shell.
- The state: after the helper is spawned (`upgrade/stage.rs:802-811`), the agent that staged spawns `watch::watch_until_done` on its handle. A test: a stand-in helper writes `rolled_back` while the agent that staged still runs, and the agent's state reads `rolled_back`.
- The proof: `Plan` gains `instance_before`, the staging process's `instance`. `HttpHealth::check` (`upgrade/apply.rs:46-57`) also returns `instance`. `wait_healthy` counts an answer only from another instance, after the upgrade's restart and after a rollback's (`:359-366`, `:418`). A rollback whose window saw only `instance_before` ends `needs_hands`, its detail "the restart did not replace the agent". Tests: the old process answering throughout gives that `needs_hands`; a new process gives `ok` or `rolled_back` as today.

Built (2026-12-06) on `ramboot-fixes` (section 7), with these additions to the lines above:

- The init's `restart()` replaces `rc.common`'s under procd too: `rc.common` sources the init before its procd block, which redefines only `start` and `stop`. Its procd branch runs procd's `stop` with TERM ignored, then procd's `start` with TERM back, as OpenWrt's `rc.common` does; the init test runs it under an `rc.common` shaped so, and 5.1 reads each unit's to confirm its `restart` is that one.
- The waits are `SUP_STOP_SECS` (5) and `DAEMON_STOP_SECS` (10) before KILL and `KILL_WAIT_SECS` (5) after it, each looked at every second (`gone_within`, `devices/common/sctl-ramboot.init:129`), in place of one look a second after KILL.
- A daemon `stop` could not end, its loop gone, does not leave the unit with no loop. This departs from ADR-016 decision 11's "`start` only when `stop` succeeded", for the owner's confirmation: `restart` then starts the loop all the same and returns 1, and `start` beside a live daemon with no loop starts it where it refused ("already running (unsupervised)"); the loop's first pass waits for the daemon its pidfile names to end, looked at every `RESPAWN_SECS`, then starts the agent (`supervise_legacy`, `:48`). A loop `stop` could not end still keeps `start` from starting another. Before, a daemon still alive after KILL (a thread in uninterruptible sleep on a slow flash write) left no loop, and once it ended nothing started the agent until a reboot. The decision's aim holds: one loop after any restart, never two and never none.
- `sctl upgrade`'s `instance_before` is the running agent's `instance`, read from its health before staging (`server/src/main.rs:260-271`), not the `instance` of the process that stages: the CLI is another process, and the restart is to replace the agent. It is absent when health does not answer.
- After a rollback's restart the proof refuses `instance_before` and every process that answered after the upgrade's restart, and counts only the previous version (`from_version`). The upgrade's process (the new version, failing its check) that the rollback's restart did not replace counted as back: `rolled_back` while the version that failed ran on, the quiet `rolled_back` decision 11 rules out. `wait_healthy` takes the processes that never count (`Replaced`) and returns who else answered (`Wait`, `upgrade/apply.rs:230-261`); the version check refuses that process also when it never answered in its own window.
- "When only the staging process answers in the window" reads as either window: an upgrade window that saw only `instance_before` ends `needs_hands`, its detail "the restart did not replace the agent", even when the rollback's restart replaced the agent and the previous version answers. The new version never ran, the next restart may do the same, and a `ramboot` unit pays a set's download for every retry.
- Tests added with these: in the init test, a daemon that outlives KILL (a zombie no one reaps) beside a loop that ends on TERM: `restart` returns 1 and leaves one loop, waiting, and one loop and one daemon once it is gone; the same with a plain `start`; the procd `restart`. In the apply tests, the upgrade's process answering after the rollback's restart, seen in its window or not, is `needs_hands`; an upgrade restart that replaced nothing is `needs_hands` though the rollback's replaced the agent.

The helper that runs the 0.6.15 upgrade is 0.6.14's, and the init is the unit's: section 6.4 puts the new init on the units first.

### 3.9 Docs

`docs/config.md` gains `## [obd]`: the two keys, the off reasons, and that the section never fails the agent. `server/sctl.toml.example` gains the section, commented out, with `link` and a note that it has no default. The config docs gate holds both. `docs/http-api.md` gains the group under `GET /api/info`. `docs/upgrade.md` gains the stage (3.7) and the init's `stop` and `restart` (`:551`). `CHANGELOG.md` with each change.

## 4. Tests

No test opens a real USB device. Every reader scenario runs over `obd/fake.rs`.

- **The build.** A default build: `sctl obd` unknown, no `obd` line in `sctl help`; an agent with an `[obd]` section, valid or not, starts and answers `off: not_built`. A build with the feature: `adapter = 6015` (a number where a string belongs) starts and answers `config_invalid` naming `adapter`; a usable section answers `monitor_later`.
- **The section.** Each field's refusals; `link = "j1939"` is `link_not_built`; an unknown key is ignored; `adapter` by serial and by port picks that adapter among two; two adapters and no `adapter` is `several_adapters`, nothing claimed.
- **The bus rules,** each asserting that the fake saw no vehicle request after the rule fired: no link (exit 2); `ATRV` 24.4 V (exit 3, `unsupported_vehicle`); `ATRV` 3.1 V (`no_vehicle_power`); a pinned run whose VIN differs (`vin_changed`, the pin file gone); `CAN ERROR` after an answer in the run (`bus_mismatch`); `CAN ERROR` as the first answer (`no_car_answer`); an unparsable `obd.link` (one `ATSP0`, after the voltage).
- **The adapter's memory.** The fake keeps it across runs as an adapter does (`ATSP0` and an answered request make `ATDPN` read `A<n>`, `ATSPn` makes it read `n`). Three runs in a row through one adapter: the first sends `ATSP0` only, the second exactly one `ATSPn`, the third none. A pinned run sends one `ATSPn` when `ATDPN` reads another protocol, 7 and 9 included, or the pin's found automatically. `ATSP0` is sent only without a pin.
- **The flush.** The noise scenario passes with no retry; no path sends a lone carriage return.
- **Codes.** A garbled multi-frame VIN answer through `probe` leaves no byte of itself in the JSON.
- **The bridge.** `a55f4f0`'s tests in the feature build, and a held lock refusing a bridge.
- **The stage, the init, the state and the proof:** 3.7 and 3.8.

CI runs the server's tests in both feature modes.

## 5. Bench, on candidate bundles

On the bench unit, a `ramboot` WE826 on its vendor's firmware, in the bench car. Every build it runs is a candidate bundle (channel `candidate`, so no tenant is offered it), taken by the agent's managed upgrade. A public record: no VIN (its presence only), no unit's identity, no place, no person.

### 5.1 The upgrade path

1. The new init is written to the unit as 6.4 says, and the unit rebooted.
2. Three managed upgrades in a row between candidates, with no reboot: each `done` `ok`; after each, `ps` shows one supervisor and one daemon. The first is staged by 0.6.14's code, after its pre-clear (6.3); the next two by the fixed code, with no `sha256_mismatch`.
3. The unit's `/etc/rc.common` is read for its `restart`, and ADR-016 decision 11's likely cause recorded as confirmed or not. A RUT241's is read too, the shared init under procd: the init's own `restart` replaces `rc.common`'s there (3.8), so its `restart` must be OpenWrt's, TERM ignored around `stop`, then `start`.
4. A restart on request (ADR-014) after the upgrades leaves one supervisor.

A restart that does not replace the agent (`needs_hands`) is tested in 3.8, never on the vehicle unit.

### 5.2 The reader

1. `sctl obd probe` without `--link`: exit 2, nothing on the bus.
2. **The flush line on hardware,** before the release, on the vLinker and on one clone, the adapter left powered between steps. Through the bridge (5.3) or a terminal: a vehicle request (`010D`), then the flush line; its answer must be `?`, not the request's answer. Then two `probe` runs back to back, the first ending on a vehicle request, with a CAN analyser on the port: no frame reaches the bus between the second run's start and its first request. Recorded here per adapter. Until it is, ADR-016 decision 5.5's safety is unverified on hardware.
3. `--link j1962`, ignition on: the flush, no `?`; the pin written; the second run sends one `ATSPn` (`ATDPN` read `A<n>` after the search) and the third none. With the adapter's power cycled: does `ATDPN` read the pin, and does the adapter honour the unsaved try-protocol form (ADR-016 section 7, question 3)?
4. Ignition off, then a pinned `probe`: the answer a sleeping car gives to its first request (`NO DATA`, `CAN ERROR` or `UNABLE TO CONNECT`).
5. `read` and `dtc` with the engine running, as TRD-12 section 6, with codes in place of text.
6. The agent's tunnel and the modem on the same hub stay up through every run.

### 5.3 The bridge

A maker's diagnostic tool on a remote computer reaches the adapter through `sctl obd bridge`; how its connection meets the bridge's is outside this repository. The tool is used to read only: no code cleared, nothing written to the vehicle. Recorded: whether the tool identified the vehicle and read its codes; the bridge's answer (how it ended, the bytes each way, the time); the tunnel and the modem through the run. A passive watch (`ATAMC`, `ATAMT`, a silent `ATMA` window) may be tried by hand through the bridge for section 8, and its answer recorded.

## 6. Release

### 6.1 Version

0.6.15, a patch by TRD-11 section 3's rule. It adds a section, a group and CLI verbs that a consumer reads by presence; it asks nothing of a consumer or of the relay. There is no stable release without the owner's word.

### 6.2 Sizes, and what the reader costs

What every unit's set is measured against, 0.6.14.354 (TRD-11 section 5.1), in bytes:

| File | 0.6.14 |
|---|---|
| `sctl-server-mips_24kc.gz` | 3,921,647 |
| `sctl-comms-quectel-mips_24kc.so.gz` | 226,883 |
| `libc-mips_24kc.so.gz` | 1,132,804 |
| `libgcc_s-mips_24kc.so.1.gz` | 124,501 |
| `sctl-server-mipsel_24kc.gz` | 3,894,515 |
| `sctl-comms-quectel-mipsel_24kc.so.gz` | 226,974 |

- No size is claimed before the tag (TRD-11 section 2). The release's set is measured from its `release.json` against this table and recorded here, per file, in bytes and in percent.
- **The reader's own cost.** Before the tag, the release commit's `mips_24kc` server is built with and without `obd`, each gzipped `-9 -n`, and the difference recorded. A `ramboot` unit on the ignition circuit pays it at every key-on, on top of its set (5,405,835 bytes at 0.6.14 on a WE826). The owner rules whether it is material (ADR-016 section 7). The recommendation: below 2% of that set, about 108 KB, the feature stands.

### 6.3 The `ramboot` pre-clear

The code that stages 0.6.15 is 0.6.14's, with the defect 3.7 fixes. So:

- Wherever a role's file grows from 0.6.14 to 0.6.15 (6.2's table), a `ramboot` unit's cache entry for that role is cleared just before the unit's first upgrade request, by the fleet's recorded script, which writes attempted and done lines naming the operator.
- The running agent is in RAM. A cache entry is read only when the wrapper starts the agent again, which then fetches a missing one from the running version's mirror (ADR-002). So the clear is safe while that mirror is on the relay.
- No request is spent on the known defect. A `sha256_mismatch` during the rollout is a defect, logged and chased, never retried past.

### 6.4 The new init reaches the units first

- The init is on each unit's flash, and only an install or a refresh writes it (TRD-10 section 3.6). The 0.6.15 upgrade's restart runs the unit's init, and its helper is 0.6.14's.
- So before its 0.6.15 upgrade, every unit on the shared `ramboot` init (WE826 and RUT241 units) gets the new init through the fleet's recorded staff path: written whole (a temporary file and a rename), synced, and its SHA-256 checked against the release commit's.
- A unit whose `ps` shows more than one supervisor is then rebooted at a quiet moment. A unit with one needs no reboot: the next `stop` is the new one.
- From then on, installs and refreshes carry it.

### 6.5 Rollouts

- **0.6.15 to every `ramboot` unit:** the staging fix protects only the releases after it, and the state and the proof (3.8) ride it.
- **0.6.15 to every unit with an adapter fitted:** to leave candidate code for the reviewed reader. A release without the reader would remove it.
- Every other unit takes 0.6.15 with its tenant's next rollout, under its policy and holds.
- A vehicle unit's path is always LTE, and the fleet tells no unit on LTE to upgrade. Fleet TRD-48 (to be written) gives a vehicle a "May upgrade over LTE" switch. Until it ships, a vehicle unit is upgraded through the fleet's recorded staff path, with the release's mirror.

### 6.6 The relay and mixed versions

- **No relay upgrade.** No relay code changes; the relay serves the bundle and its mirror. Its `x86_64` artifact is published as every release's is, and taken with the next release that changes the relay (ADR-003).
- **Mixed versions.** An agent before 0.6.15 ignores `[obd]` and has no group. A 0.6.15 agent answers the group with `off` only: `not_built` outside the WE826 and XE300 build, `monitor_later` there with a usable section.
- **The candidates.** The bench unit leaves its candidate for 0.6.15 through the fleet's recorded path, after its new init and its pre-clear, and still answers `sctl obd probe --link j1962`. The candidates leave the relay only once the bench unit has settled on 0.6.15 and its rollback window has closed.

### 6.7 Status flips

TRD-12 flips to Implemented in 0.6.15's release commit, with what its bench ran. This TRD flips to Implemented in the same commit, with section 5's record. ADR-016 is Accepted by the owner's confirmation, never by a release.

## 7. Slices and status

Build order. Each is accepted as said.

1. **S0, the docs.** ADR-016 and this TRD on `main`. Accepted when the owner confirms ADR-016's rulings and CI's docs gates pass. Accepted (2026-12-06).
2. **S1, the reader behind the feature, safe by default** (3.1 to 3.5). Review `b2a86be` to `ef84ff4` and merge it with these changes. Accepted when: a default `x86_64` build has no `obd` help line and no `no_car_answer` string; a default build with a bad `[obd]` starts and answers `not_built`; on the `mips_24kc` build, `sctl obd probe --link j1962` works on the fake and exits 2 without `--link`; above 18 V nothing is sent; each bus rule's test counts no request after it fires; the noise scenario passes without the retry; CI is green in both feature modes. Planned.
3. **S2, the bridge under the feature** (3.6). Accepted when `a55f4f0`'s tests pass in the feature build and a default build has no bridge. Planned.
4. **S3, the `ramboot` stage** (3.7). Accepted when its tests pass and no retry budget changed. Planned. Built (2026-12-06) on `ramboot-fixes`: `3a10ab0`, and from its review `557c48f` and `3da55aa`; no retry budget changed. Ran at the branch's head: `cargo test -p sctl --lib upgrade::`, 152 passed; `cargo clippy -p sctl --all-targets -- -D warnings` and `cargo fmt --all --check`, clean; `devices/common/tests/ramboot-init-test.sh`, 23 passed under `sh` (dash) and BusyBox's ash (its zombie fixture made to outlive the `exec` and waited for, after the final check saw it fail 2 runs in 2 under ash, then 6 runs in a row clean); `devices/we826-qwd/tests/ramboot-refresh-test.sh`, 192 passed; `upgrade-remote-test.sh`, 42 passed; `install-test.sh`, 15 passed; the docs gates, OK. Seen failing first: against `main`, six Rust tests and the init test, as the build recorded; against the build before its review, five init cases under each shell, three apply tests, two stage tests and the lock test.
5. **S4, the init, the state and the proof** (3.8). Accepted when the init test, the state test and the proof tests pass, and the refresh suite's table check holds. Planned. Built (2026-12-06) on `ramboot-fixes`: `176a8d1`, `f90023c`, `1f5729d` and the docs `5760d0a`, and from its review `b1e5446` and `4fda7b4`. Ran as S3 says; the refresh suite's table names the init's SHA-256.
6. **S5, the bench** (section 5), on candidates. Accepted when every line of 5.1 to 5.3 is recorded here. Planned. 5.1 run on a `ramboot` RUT241 under procd (2026-12-06, candidates `0.6.15.396` to `0.6.15.399`, `mipsel_24kc` only, built from `release-0.6.15`): the new init written whole through `PUT /api/files`, synced and its SHA-256 checked, the previous one kept on flash; the cache's server and plugin payloads cleared (both grow); `0.6.11.196` to `.396` `done` `ok` in 70 s, staged by 0.6.11's code, whose helper left its files (9.1 MB) in the cache; `.396` to `.397` `done` `ok` in 135 s, no `sha256_mismatch`, those files swept, the plugin kept by its hash and not fetched; `.397` to `.398` `done` `ok` in 183 s, the stage of `.397` removed; after each, one agent process. A restart on request on `.398`, `done` `ok` in 19 s, one process. The unit's `/etc/rc.common` (OpenWrt 21.02) defines `restart` and its procd block redefines `start` and `stop` only, so the init's own `restart` replaces it there (3.8). Found: the running version's stage kept the helper's copy, 9.5 MB of RAM, until the next request or a reboot; fixed in `bf84bd4` (3.7), and `.398` to `.399` then left the stage empty (the unit's `/tmp` 24,080 KB to 14,600 KB in use). 5.1 run on the bench `ramboot` WE826, no procd, on a wired uplink (2026-12-07): the new init written whole through `PUT /api/files` and read back (7,296 B, `1f92f2d9`), the previous one kept on flash (3,984 B, `f0b8c0b8`), the unit rebooted and answering in 110 s with one supervisor and one daemon; the cache's server and plugin payloads cleared; `0.6.14.368` to `0.6.15.400` `done` `ok` in 38 s, staged by 0.6.14's code; `.400` to `.401` in 48 s and `.401` to `.402` in 32 s, staged by the fixed code in `stage/`, emptied once each settled; then `.402` to the stable `0.6.15.407` in 36 s; no `sha256_mismatch`; after each, one supervisor and one daemon, about 36 MB free. Its `/etc/rc.common` defines `restart` as `trap '' TERM`, `stop`, `start`: ADR-016 decision 11's likely cause, confirmed on the unit. A restart on request on `.407`, `done` `ok`, one supervisor. Owed: 5.2 and 5.3 on the car.
7. **S6, release 0.6.15** (section 6), on the owner's word. The tag, the `Release` workflow's proof, the sizes and the reader's own cost, the bundle on the relay with its mirror, the new init on each `ramboot` unit, the pre-clear and the rollouts of 6.5. Accepted when the proof is `ok` for every server artifact, no request was spent on a `sha256_mismatch`, no unit shows a second supervisor, and the bench unit runs 0.6.15 and still reads its car. Planned. Released (2026-12-07), on the owner's word before S5's car lines: `v0.6.15` tagged on `d61ff10` (the release branch merged, and the init test's stand-ins made Perl once the runner's coreutils refused `sleep` under another name), the `Release` workflow's proof `ok` for every server artifact, `0.6.15.407` (channel `stable`, 13 files, the `mips_24kc` set 5,511,027 B, 1.9% over 0.6.14.354's) on the relay with its mirror by address. The bench WE826 took it by hand (5.1); the fleet tells no `ramboot` unit below 0.6.15 until Netage has. Owed: the reader still read on the car (5.2), and the rollouts of 6.5.

## 8. Later: the resident monitor (ADR-017 and TRD-14, written before it is built, after the benches)

Release 0.6.16. ADR-016 section 6 lists what ADR-017 decides. Its benches run on 0.6.15 or its candidates, the CLI driven by a bench script, with meters:

- **B1, an hour with the engine on:** the cranking dip on the hub the modem shares; an LTE handover; the time of each read and the longest exchange; the running voltage under the car's charging strategy; whether the adapter supports a passive watch (5.3) and whether the car's port carries traffic unasked; any `CAN ERROR` while the car ran.
- **B2, 72 h parked:** the adapter's standby current on the unit's supply; the car's battery on a separate meter; key-off to silence; how a sleeping car answers a request, and what one costs it. The soak stops, and the battery is charged, when the car's resting voltage falls below about 12.2 V.
- **An XE300 run:** the claim with `kmod-usb-serial-ftdi` removed by its onboarding, and no tty appearing.

Their records open TRD-14 and set the monitor's cadences, its wake policy and its knock budget.

## 9. Not here

- The resident monitor, its routes, the picture and the digest: ADR-017 and TRD-14 (section 8).
- J1939, a passive J1939 check and listen windows: their own ADR and TRD (ADR-016 section 6).
- A pushed state and the relay's arm for it: an ADR of their own, the relay last.
- A remote diagnostic session as a product: a later ADR (ADR-016 decision 9).
- The fleet's part: fleet ADR-0046 and TRD-45, after the fleet's prerequisites TRD-44, TRD-46, TRD-47 and TRD-48. The tenant's setting, what people see and are told, and the onboarding scripts that alone write `[obd]` are there.
- What this repository never holds: which units run which build, the candidates' signing key, any cache cleared by hand, fault words, and any vehicle's or unit's identity.
- Chips other than FTDI, Bluetooth adapters, kernel CAN or serial modules, a vehicle target, and every target but `mips_24kc`.
- Clearing codes, or any other write to a vehicle, from `probe`, `read`, `dtc`, a route or config: never. The bridge passes what a person's tool sends (ADR-016 decision 9).
