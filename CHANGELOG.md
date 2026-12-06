# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

This root file is the only changelog; per-component history is recorded here
under per-component headings. `server/CHANGELOG.md` is frozen.

## [Unreleased]

## [0.6.15] - 2026-12-06

### Vehicle reader (ADR-016, TRD-13)
- **The reader is a build feature.** `sctl obd` and its bench bridge are compiled into the `mips_24kc` device server only, the build the WE826 and the XE300 run: the cargo feature `obd`, which `devices/we826-qwd/build.sh` and `devices/xe300/build.sh` pass to the server and never to the plugin. Every other server, the relay's included, carries none of it: `sctl obd` is an unknown command there and `sctl help` lists no `obd`. CI lints and tests the server in both modes, and `scripts/check-no-reader.sh` fails a default release build that lists `obd` or holds the reader's strings.
- **`[obd]` never stops the agent.** Every build reads the section as a raw table; nothing in it can fail the load or `validate()`. `GET /api/info` gains the `obd` group, `{"v": 1, "off": <reason>}`, present only with a section: `not_built`, `config_invalid` with `field`, `link_not_built` (`link = "j1939"`), or `monitor_later` for a usable section (no monitor runs in this release). An unusable section is one warn line at start, its reason and its field, never a value. The section is not a switch: it supplies the CLI's defaults, and a person's `--link` runs `probe`, `read` and `dtc` without it. Its keys: `link` (`"j1962"`, required, no default) and `adapter` (`"serial:<the chip's serial string>"` or `"port:<the sysfs port path>"`).
- **Nothing reaches a vehicle on a bus that is not identified.** `probe`, `read` and `dtc` need `--link j1962` or `link` in `[obd]` (exit 2, `link_required`), and refuse a `--link` the section's `link` does not declare, `j1939` included (exit 2, `link_conflict`, before the lock). Before the first request the voltage at the port is read with `ATRV`: above 18 V is `unsupported_vehicle` (exit 3), below 6 V `no_vehicle_power`, a voltage the agent cannot read `voltage_unread`, and none of them sends anything to the vehicle. The protocol the vehicle answered on is remembered in `<state_dir>/obd.link` with the speed, the adapter's serial string and the VIN, written whole and only when a field changes: a later run with that adapter asks the VIN first (only another VIN read whole drops the pin and ends `vin_changed`; an answer holding none the agent can read whole ends `vin_unread` and keeps it) and sends `ATSPn` only when the adapter does not hold the pin's protocol set by hand (another, or the one a search left automatic, so the run after a search sends it once), and the protocol search (`ATSP0`) runs only without a pin: two writes of the adapter's memory per vehicle. A vehicle is pinned with no VIN only when its `0900` bitmap does not offer `02`, and an unpinned `read` or `dtc` asks the VIN only when a pin can be written. A pinned run that gets no answer keeps its pin, as a sleeping vehicle gives none; `--unpin` removes it before a run, the way past a pin that no longer fits (an adapter moved to a vehicle on another protocol). A `CAN ERROR`, `BUS ERROR` or `BUFFER FULL` in an answer ends the run, whatever else the answer holds (data before or after it, another error word): nothing in that answer is taken, and it is `bus_mismatch` once the vehicle answered in the run, `no_car_answer` before.
- **The adapter's text is never answered.** An answer the agent cannot decode is a code: `garbled` with `unparsed_line`, `missing_frame`, `bad_length`, `other_answer` or `empty`, and `adapter_error` with `bus_busy`, `data_error`, `fb_error`, `lv_reset`, `rx_error`, `act_alert` or `err_nn`. A garbled VIN leaves no byte of itself in the answer.
- **A flush line replaces the `ATZ` retry.** At each speed, two DEL bytes and a carriage return end what the adapter's line buffer holds before `ATZ`; a `?` after it is a `tried` entry with `after_flush`, and the next speed is tried. Nothing the agent sends is a lone carriage return, which an ELM327 answers by repeating its last command. That an adapter refuses the DEL line, rather than dropping it and reading an empty line, is not yet recorded on hardware: TRD-13 5.2 checks it on the vLinker and on one clone before the release.
- **The adapter is picked by a name that holds when it is plugged in again:** `--device`, else `[obd] adapter`, else the one supported adapter; two or more are `several_adapters`, and nothing is claimed.
- **`sctl obd bridge`** is in the same build: a bench tool whose help says it is not read only.

### Managed upgrades
- **A `ramboot` unit stages each version in a directory of its own** (ADR-016 decision 10, TRD-13). The stage was the boot cache, under the names of the payloads the unit runs, so a running payload smaller than the new file was taken for a partial download and resumed: the new file's tail was appended to the old bytes, the SHA-256 refused it and the request was spent (seen on the bench WE826 from 0.6.11 to 0.6.14). A version now stages in `<cache_dir>/stage/<version>/`, beside the cache and never under a name the boot fetcher reads, so a file resumed there is this version's own. The cache's payloads are never resumed or dropped: one the release did not change is kept by its hash and not fetched, and the others are replaced by the staged files, each renamed onto its cache name once every file matched, after the wait for Infra recovery runs and just before `applying`, so an agent respawned during that wait still starts from its cache. Until then `/tmp`, which is RAM, holds both sets and the helper's copy of the agent: the room for all of it, with `min_free_kb`, is asked for once before the first byte, and `no_space` names each part. A refusal for room, or an `internal` one, removes the version's stage rather than leave it pinned in RAM; a cut download keeps it, to resume. The stages of other versions are removed, and what an earlier agent's stage left in the cache with them. No retry budget changed. The fix protects the releases after the one that carries it: 0.6.15 is staged by 0.6.14's code.
- **Every staged file is checked before the stage answers.** A refusal named the first file whose SHA-256 was not the manifest's and dropped only that one; it now drops every one, and `sha256_mismatch` names them all.
- **The agent that staged reports the helper's outcome.** It wrote `applying` and watched nothing after the hand-off, expecting the restart to end it, and a starting `ramboot` agent looked for the helper's lock where no `ramboot` helper takes it. Where the restart did not end it, the agent said `applying` while the helper's log said `rolled_back`. It now watches the state file until the helper writes its outcome, and a starting agent looks for the lock in the stage the upgrade route names: on `ramboot`, under the boot cache, and in the cache itself for an upgrade from a version below 0.6.15, whose helper takes it there (the state's `from_version` says which). Looking at a lock never creates its file. A stage a reboot emptied holds no lock, so the state on flash is settled by the running version.
- **A restart that did not replace the agent is `needs_hands`** (ADR-016 decision 11). The plan carries `instance_before`, the agent the restart is to replace, and the helper reads `instance` from health (ADR-014 decision 6): an answer from that process never counts, after the restart or after a rollback's. After a rollback's restart, neither does an answer from a process that answered after the upgrade's, which may be the version that failed, still running, and back means the previous version answering. A window that saw only a process its restart was to replace (after the upgrade's restart, the one that staged; after the rollback's, that one or one the upgrade's restart started) ends `needs_hands` with the detail "the restart did not replace the agent", where it was a quiet `rolled_back`, or a `rolled_back` whose detail named a health failure of a version that never ran; the rollback still runs, so the previous files are in place. `sctl upgrade` names the running agent's `instance` as its health gives it, and nothing when health does not answer: its upgrade's window then counts any answer, as before.
- **A settled upgrade's `ramboot` stage is removed.** Once the outcome was final, the stage of that upgrade stayed in `/tmp/sctl/cache/stage/<version>/` (before 0.6.15, in the cache itself): the helper's copy of the agent, its plan, its log and `ramboot.conf.new`, 9.5 MB of RAM on a bench RUT241, kept until the next upgrade or a reboot, on units with as little as 12 MB free. The agent now removes it whole once no helper holds its lock: at start, when the state names an outcome only a hand-off gives (`ok`, `rolled_back`, `needs_hands`), and when its watcher has seen the helper's outcome and the helper has let go of its lock. A `needs_hands` stage keeps its `log`, the helper's whole record for the person it asks for. A stage before the hand-off (a cut download) is kept to resume, a stage whose lock a helper holds is kept, and the cache's payloads are never touched.

### devices
- **The shared `ramboot` init proves each process gone on `stop`, and has its own `restart`** (ADR-016 decision 11, `devices/common/sctl-ramboot.init`, on the WE826 and the RUT241). With no procd, `stop` sent TERM to the supervisor loop and removed its pidfile whether or not it ended, and `rc.common`'s `restart`, which ignores TERM around its stop, ran: a loop that outlived its stop kept respawning its agent beside the next start's, and after three managed upgrades in a row the bench WE826 ran four loops and the new agent never got its port. `stop` now ends the loop, then the agent, each by TERM, up to 5 s and 10 s, then KILL and up to 5 s more, and removes a pidfile only once its process is gone; one still running is said on stderr, its pidfile kept, and `stop` returns 1. The init's own `restart` leaves one loop, never two and never none: it starts nothing beside a loop its `stop` could not end, and when only the agent outlived the `stop`, the loop it starts waits for that agent to end and then starts it again, and `restart` returns 1. A `start` beside an agent with no loop does the same, where it said "already running (unsupervised)" and left the unit with no loop once that agent ended. Under procd the init's `restart` replaces `rc.common`'s too, since `rc.common`'s procd block redefines only `start` and `stop`: it runs procd's `stop` with TERM ignored, then procd's `start`, as `rc.common`'s `restart` does. An init reaches a unit only by an install or a refresh, never by a managed upgrade (TRD-13 6.4); `ramboot-refresh.sh` knows the new init's SHA-256. `devices/common/tests/ramboot-init-test.sh`, run by CI under `sh` and BusyBox's ash, runs a copy of the init in a scratch directory under an `rc.common` whose `restart` is the suspected cause, and under one shaped as OpenWrt's with procd.

## [0.6.14] - 2026-11-23

### Restart
- **The agent restarts itself through one authenticated route** (ADR-014, TRD-10). `POST /api/restart` restarts the agent as a managed upgrade does, less everything an upgrade moves: a detached helper runs the install's restart command and reads health until a new process has answered twice. A caller sends no shell text and needs no knowledge of the unit's layout; the unit does not reboot, and its modem, its routes and its configuration are not touched. The answer leaves before anything stops and says what the restart ends (terminals, jobs, transfers), and the agent ends every session and job itself before its helper starts.
- **A restart that would strand the agent is refused before anything stops.** `RESTART_REFUSED` with a reason: `no_install_json`, `disabled` (the kill switch, `/etc/sctl/disabled`), `loader_unknown`, `start_unreadable`, `cache_invalid` (a `ramboot` start that would download a payload), `no_space` (less free `/tmp` than the unit's init asks for), `relay`, `recovery_running`, and on request `sessions_open`, `jobs_running`, `transfers_running`. An upgrade and a restart exclude each other (`UPGRADE_IN_FLIGHT`, `RESTART_IN_FLIGHT`). From the accept to the stop no Infra recovery run starts, so a restart never cuts one.
- **The restart's record.** `GET /api/upgrade` and the `upgrade.state` push carry `restart`: the request's id, the process before and after, the outcome (`ok`, `not_restarted`, `not_healthy`, `not_started`, `interrupted`) and how many times the restart command ran. Its presence is how a caller knows the agent has the route. On `gz-tmp`, when nothing answers within the first 180 s, the command is run once more; that is never quiet: `attempts` is 2 and the agent logs it at warn.
- **`GET /api/health` gains `instance`**, an opaque value made when the process starts and never waited for (random where the kernel gives it without a wait), by which the restart's helper tells two processes apart on the route that needs no key.
- **`install.json` gains the optional `restart_tmp_kb`**: the free `/tmp` the device's own init asks for before it starts the agent. A unit installed before the key existed keeps its record, so there the agent reads the number from that unit's own init, one line of the form `MIN_TMP_KB=<digits>`, as text and without running anything, and takes 16384 only when the init says nothing it can read. `GET /api/upgrade`'s `install.restart_tmp_kb_from` says which: `record`, `init` or `default`.

### Managed upgrades
- **The upgrade helper's health read ends within 5 s** (TRD-11). Each read of health was bounded and the exchange was not: a process that took the connection and sent a byte now and then kept the helper reading, its lock held, and every later upgrade answered in flight. The whole read, connect to last byte, now ends within 5 s and counts as one failed read. The judgment is otherwise what it was: two answers in a row, 5 s apart, within 180 s. The restart command still runs with no deadline; that waits for a bench to time it on every layout.

### File reads
- **The agent's own routes read the agent's own files through the file gate's handle** (ADR-011; the reads TRD-9's bench of 0.6.13 found outside the gate). `GET /api/playbooks`, `GET /api/playbooks/{name}` and `GET /api/lte/watchdog/history` opened their files plainly: a FIFO named `*.md` in the playbooks directory, or at the history's name, held the read for good, 32 such reads took every handler the tunnel runs, and the history's read ran on a runtime worker, where four stopped the agent. Each now takes a handle that opens nothing, reads the type from it, and opens only a regular file, without waiting: a FIFO, a socket or a device is `NOT_A_REGULAR_FILE` (400), or skipped in the list, and never opened.
- **`PUT /api/playbooks/{name}` never opens what is at the name.** It opened the name and wrote into it: a FIFO with no reader there held the write in its open, a playbook that was a symbolic link was written through, and a reader could see half a document. What is at the name is now judged first (a FIFO, a socket or a device is `NOT_A_REGULAR_FILE`, 400, and nothing is written), and the document is written to a file of the request's own beside it, created new and exclusive, never through a link, and renamed over the name. A replaced playbook keeps its mode, the file is removed when the write fails, and a playbook that was a symbolic link is replaced by a regular file: what the link named is not written.
- **A stored playbook over 1 MiB is refused, never returned in part.** `PUT` has always refused a document over 1 MiB, and the reads had no bound: a larger file placed in the playbooks directory was read whole. The reads now keep the same bound, and a longer file is not cut to fit, since a part of a script is not the script: `GET /api/playbooks/{name}` refuses it, `422` `PLAYBOOK_TOO_LARGE`, with its size, and `GET /api/playbooks` names it with `too_large: true` and `size`, neither hidden nor cut. A playbook that is not UTF-8 text is `422` `INVALID_CONTENT`, where it was a `500`.
- **The safe-mode flag is whatever is at its name, read one way and never waited on.** `/api/info` read `safe_mode.flag` plainly on every poll, on a runtime worker, and so did `GET /api/safe_mode/flag`: a FIFO at the flag's name held each read for good, and a flag that could not be read was a `500` on the flag's own route. The agent's start and both routes followed a link, so a link to nothing was no flag. Anything at the flag's name, looked at without following a link, is now the flag, by one judgment for the agent's start, `/api/info`, `GET /api/safe_mode/flag` and `POST /api/restart`'s answer, and its content is read only from a regular file, without waiting. Only an absent flag reads as not active: anything else there that cannot be read as the flag (a FIFO or a device, a directory, content that is not JSON, a link to nothing, a name that cannot be looked at) answers `active: true`, `flag: null` and a `reason` that says what is there. A unit in safe mode whose flag cannot be read never looks like a unit out of safe mode.
- **`DELETE /api/safe_mode/flag` clears whatever is there**: a link itself, never what it names, and an empty directory, which it could not remove. A directory that holds something is refused `409` `IS_DIRECTORY` with a message naming it. A removal that fails is `500` `IO_ERROR` with a message, where it was a plain status.
- **`GET /api/lte/watchdog/history` answers the watchdog's history again.** The watchdog appended each event with no newline, so the file was one line of values run together, and the route, which read one value a line, answered `[]` once two events were there. The append writes one event a line, and the route also reads values run together, so the history a unit holds from before the upgrade is answered whole.
- **The LTE watchdog's append to its history opens the file it judged.** It opened `watchdog_history.jsonl` for appending, and a FIFO at that name held one thread of the blocking pool per watchdog event. The file is now taken by a handle that opens nothing, judged by its type, and opened through that handle, and a new file is made exclusive: a FIFO, a socket or a device at the name, or one put there between the judgment and the open, is one logged error at most and no thread. A history that is a link to nothing is refused; nothing is made through a link.
- **Refused reads hold at most a quarter of the activity ring.** A refused read is one entry (ADR-011), and about 300 of them once evicted the ring's 200 entries, exec history included. Past its share a new refusal takes the oldest refusal's place, not the oldest entry's.

### sctlin
- **A host whose server fills `{{agent}}` can run a playbook that names it** (TRD-9 3.6 named the reference; 0.6.12 and 0.6.13 left it out). `renderPlaybookScript` refused `{{agent}}` as an undeclared parameter, so such a playbook could not be run from sctlin. `{{agent}}` stands for the path that runs the agent's tools on the unit, and only a server that knows the unit can fill it. A host says its server does with one option, `serverReferences={{ names: ['agent'], paths: ['job', 'exec'] }}` on `PlaybookExecutor`, `PlaybookPanel` or `PlaybookWidget`: on a named path the reference is left in the script as written and its form field is dropped. The option is off by default; with none, and on any path the host did not name, sctlin behaves as before: a declared parameter of that name is a form field, and an undeclared one is refused before anything is sent.
- **"Run in terminal" sends nothing it could not render.** It sent the unrendered script when rendering failed, placeholders and all. It now refuses, with the renderer's error, and a reference a server fills elsewhere is refused there too, since nothing fills a script typed into a session.

### devices
- **A `gz-tmp` init checks before it stops** (ADR-014, TRD-10). `/etc/init.d/sctl restart` on the XE300 and on a RUT241 installed as `gz-tmp` runs the checks of a start first (the kill switch on the XE300, the config, both payloads, free `/tmp`) and stops the running agent only when they pass; otherwise it says why and leaves the agent running. `rc.common`'s own `restart` stopped first, and with `/tmp` short of room nothing started the agent again before the next boot. The install scripts write the threshold their init demands into `install.json` as `restart_tmp_kb` (16384 on the XE300, 8192 on the RUT241). An init reaches a unit when its install script runs, never by a managed upgrade.

## [0.6.13] - 2026-11-19

### File reads
- **The file gate's handle opens nothing on the release builds, as 0.6.12 promised** (ADR-011, TRD-9). 0.6.12 took the handle through std's `OpenOptions` with `custom_flags(O_PATH)`. std keeps only the custom flags outside `O_ACCMODE`, and musl's `O_ACCMODE` holds `O_PATH`, so on every release target, all musl, the handle was a plain read-only open. A read of a FIFO with no writer waited for one, and 32 such reads held every one of the tunnel client's handler permits, so every relayed operation on the unit stopped until a writer came, the agent was killed with SIGKILL or the unit rebooted (a SIGTERM left the agent running while a read waited). A device's driver open ran before the `NOT_A_REGULAR_FILE` refusal. A refusal decided on the real path, as for a link outside the key directories to a file in one, opened the protected file read-only before refusing it, though nothing of it was read or returned. The handle now comes from `open(2)` called directly with `O_PATH | O_CLOEXEC`, so no FIFO waits, no driver's open runs and no refusal opens the file, on every target. A glibc build, the one CI tested, was not affected; 0.6.11 opened and read such files, so this is no regression against it. Found by a bench run of 0.6.12.303.

### Network tools
- **`sctl help net` says a destination the unit holds itself is refused** (`own_address`, on any of its interfaces, up or down), as the guard does and `docs/guide.md` says; 0.6.12's help said it passed. The loopback passes, except with `--expect-mac`.

### Release pipeline
- **CI runs the file gate's tests on `x86_64-unknown-linux-musl`**, the libc every release target uses, beside the workspace job on glibc: the gate's own tests with the file routes' and the transfers'. The gate's tests now check that its handle carries `O_PATH` (`fcntl`), that a FIFO behind a link into a key directory is refused at once, and that a key file there sees no open; under musl, 0.6.12's handle fails five of them.

## [0.6.12] - 2026-11-19

### devices
- **A WE826 installed before 0.6.9 moves once to the current ramboot layout, and back by itself unless the new agent proves healthy** (ADR-002, TRD-8). `rundev.sh device upgrade-remote <name> <version> <user@relay | mirror URL>` reads the version's `release.json` from the relay's mirror, checks its signature against the keys the agent embeds and the mirror's bytes against it, refuses a mirror by name for a unit that fetches by IP, and stages `devices/we826-qwd/ramboot-refresh.sh`. On the unit the script refuses a layout it does not recognise and what the move would change beyond the agent (`relay_route` the old agent does not run, a `netage-wanpref` today's `ramboot.sh` would start), proves the new payloads (the server runs through the new musl loader and reads the unit's `sctl.toml` and the new `install.json`) and fetches the old ones from their URLs into RAM before anything moves, keeping the old `MIN_TMP_KB` free in `/tmp`. It then runs the new version from a RAM copy of its `ramboot.conf` (`SCTL_RAMBOOT_CONFIG`), so flash still boots the old version, and writes `ramboot.conf` and `install.json` only once the version answers with its tunnel steady for 60 s, restarting once more from flash. Otherwise every file, the state dir and the old payloads go back byte for byte, with no network, and the unit reboots into the old layout if the old agent does not come back with its tunnel. A power cut at any step boots one version whole, by IP. `sctl.toml` is never written. A WE826 on a customer's coach (0.6.2) is the unit it is for; tested with the released init files and `ramboot.sh` running for real under BusyBox ash and dash with the WE826's tools, a cold boot of flash at every step, and end to end through `rundev.sh` against a fake unit.
- **A new WE826 install's WAN preference probes public anycast targets by default**: `1.1.1.1:80` and `1.0.0.1:80`, either answering proving that the wired path carries internet traffic. The default list named the relay's own port first, which is closing to the internet, and a probe of it would then wait out its timeout on every cycle before trying the next target. An install that should also prove the relay reachable adds the relay's address as `<ip>:443` in `WANPREF_TARGETS`. Units already installed keep the list their `wanpref.conf` holds.

### Relay tooling
- **`rundev.sh` keeps every relay key on the relay**: none appears on a command line, where `ps` shows it to every user of the host, in a URL or in a terminal. `relay upgrade`, `relay artifacts`, `relay status` and `device upgrade-remote`'s listing reads read the key they need on the relay itself into a 0600 curl config file and run `curl -K` on it. `relay setup` generates a random `[auth].api_key` (it was a fixed public string, and it opens the relay's own agent API, root on the host), prints neither key, writes `relay.toml` 0600 in a 0700 `/etc/sctl`, and in domain mode writes a Caddyfile through which only `/api/tunnel/register` and `GET /api/tunnel/artifacts/*` reach the relay from the internet; the agent API, `/d/<serial>` and sctlin are reached through an SSH forward. `relay deploy` keeps `relay.toml` 0600 on relays set up before, `relay status` uses SSH, and `relay sctlin` never deploys a seed with key fields. `server/relay.toml.example` says what the relay serves and to listen on loopback behind a TLS edge.

### File reads
- **A file read returns what the file holds, and refuses the agent's keys, process secrets, kernel streams and anything that is not a regular file before it opens anything** (ADR-011, TRD-9). `GET /api/files`, `GET /api/files/raw` and the STP download init (`POST /api/stp/download`, `gx.download.init`) pass one gate (`server/src/file_access.rs`): a handle that opens nothing (`O_PATH`) gives the real path, the type, the link count and the filesystem, and only a regular file is opened, through that handle. `403` `PROTECTED_PATH`: `/etc/sctl`, `state_dir`, `data_dir` where it is `state_dir` (else its `sessions/`), the rollback set, the config file the agent was started with, any file whose name begins with that file's name, `sctl.toml`, `infra-secrets.json` or `infra-monitor.json`, `/proc/<pid>/environ`, `mem`, `cwd`, `fd` and `map_files`, `/proc/kcore`, `/proc/kmsg`, `/proc/sysrq-trigger`, any procfs or sysfs file off a short list, any debugfs or tracefs file. `400` `NOT_A_REGULAR_FILE`: a FIFO, a socket or a device, never opened, and on `files/raw` and in a transfer a listed procfs or sysfs file. Each refusal is one `file_read` activity entry that names the rule.
- **`/proc/net/arp` reads whole**, with the route table and the files the agent reads about itself: a listed procfs or sysfs file is read until it ends or the cap stops it, `size` is the bytes to where the read stopped and `truncated` says the cap stopped it. A regular file is read to the size its stat gave, short reads continued, so a file over 2 MiB no longer comes back cut on the LAN port.
- **Through the relay a file read returns at most 4 MiB**, half the tunnel's body: a larger file with no range is `FILE_TOO_LARGE` before it is read, and an answer that would still not fit is `FILE_TOO_LARGE`, never the tunnel's `502`.
- **`files/raw` sends exactly the size its stat gave. A download takes its place under `max_concurrent_transfers` before it hashes**, hashes exactly that size, and reads each chunk only from the file it hashed. Any other file at its path is `FILE_CHANGED`, and the transfer then fails: it gives back its place, and every later chunk answers `FILE_CHANGED` too.
- **An STP download's `chunk_size` is at least 1024 and at most 4 MiB**: a smaller one is raised to 1024, as an upload's is, and a larger one, asked for or the server's `transfer_chunk_size`, is answered as 4 MiB, never refused, over HTTP and through the tunnel alike, however large: the most a file read returns through the relay. The answer gives the size used. A `chunk_size` of 0 used to panic the init once its place was taken, and its caller got no answer.
- Where `data_dir` is `state_dir` (the XE300, the BPIs, the relay), staff read `last_panic.log` and the tunnel history through exec. `docs/guide.md` and `server/sctl.toml.example` keep the API key in the config file, not in a systemd `Environment=` line.

### Infra monitoring
- **A quiet unit proves that its Infra monitor is checking** (ADR-010, TRD-9). `GET /api/info` gains the group `infra`, part of `all`, so the poll a collector already makes carries it: `rounds` (monitor rounds since the agent started, counted at the end of each 5 s tick while every running check is within 90 s plus a tick of taking its permit), `seq` (1 at start, +1 at every change the agent pushes), `hash` (16 hex characters of the SHA-256 of the agent's `boot`, the config version and each target's id and status in byte order of the ids; the test vector is in `docs/http-api.md`) and `off` (`safe_mode` or `no_config`, only when no monitor is expected). The group is read from a cell of its own, never under the Infra lock, so a lock held for good shows as `rounds` standing still. It is about 60 bytes on a steady unit, and it is not in `GET /api/health`.
- **`infra.state` and `GET /api/infra/results` name the picture they carry**: `boot`, `seq`, `hash` and `recoveries` (recovery runs logged since `boot`). `infra.state` goes out whenever `seq` has moved since the last one sent, still at most one a second, still `v` 1: a status change, a config applied or removed, and now a logged recovery run. A push or a removal that changes nothing moves no `seq` and sends nothing. The event stream's dedup key for `infra.state` becomes `(relay_epoch, connection_id, state.boot, state.seq)`.
- **The monitor's tick no longer waits for its checks**: it starts every due target with no check in flight and skips one still in flight, at most 3 at once, permits served in order, so one slow target no longer holds back the tick or the other targets. Due times and recovery cooldowns use the monotonic clock, so a step of the wall clock cannot stop the checks. A check that panics leaves its target `unknown`, its detail saying the agent failed to check it, and never fires a recovery. A good answer that takes a target out of `unknown` clears its recovery count, as one out of Down does, so a target that answers again starts afresh, also after a check that panicked.
- `SCTL_INFRA_TEST_STALL_SECS=<n>`, for tests and benches: the monitor loop stops ticking n seconds after it starts, with a warning at start, so a stopped monitor can be seen while the agent answers.
- **A push of the config the unit holds changes nothing** (ADR-010, TRD-9). Every field and the version equal: the monitor keeps running, nothing is checked again or pushed, and the config is written again only if its last save failed. Any other config is applied, whatever its version. The answer gains `unchanged` and `started`. A push of version 0 is refused (400, `INVALID_REQUEST`): 0 means the unit holds no config. The version is documented as the caller's name for a config, not a counter.
- **Every monitor is supervised, and safe mode keeps it off**: the monitor a push starts runs under the same supervisor as the one started at boot, and is rebuilt 5 s after a panic from the config the unit then holds. In an agent that started in safe mode a push stores and saves the config and starts nothing. `spawn_supervised` and `supervise_spawned` move from the binary to the library (`server/src/supervise.rs`).
- **A slow, steady target stays Degraded**: a good answer above `degraded_threshold_ms` never makes a target Up. Degraded becomes Up after `up_after_consecutive` answers within the threshold in a row; Down becomes Up after that many good answers when all were within it, Degraded otherwise. A target answering steadily above its threshold no longer flips between Up and Degraded at every check.
- **A recovery fires only on a failed check of the monitor that leaves the target Down**, never on a good answer, so a device coming back is no longer restarted on its first answer. The Down is signalled first and the run never holds it back: it leaves within about a second, and the run goes on in a task of its own, outside the Infra lock, so the other targets and the routes no longer wait up to 300 s for it. One run per target at a time, and no push, rebuilt monitor or removed config ends it. A managed upgrade waits for a run in progress, at most 300 s, before it hands off to its helper.
- **A recovery's count survives restarts**: each target's count and each run not yet ended are saved in `<state_dir>/infra-recovery.json`, synced, before the command starts. The run writes it outside the Infra lock and off the agent's async worker, so a slow write to flash holds back neither the Down nor the other targets and routes. After a start, a target with a saved count waits a full cooldown, so `max_retries` holds across the restarts a recovery causes, and a run the agent did not see end is logged with its outcome unknown. A run whose record did not reach the disk does not run, since that record is what bounds a recovery that power-cycles the unit's own supply: no command starts, the run is logged with `exit_code` -1 (`ERROR: the run's record did not reach the disk; the recovery did not run`), and it counts as an attempt for the count and the cooldown, so `max_retries` still holds while the agent runs. The count clears when a good answer moves the target out of Down or `unknown`; a removed config clears every count, and a target a push removes loses its own.
- **A recovery's output is cut on a character boundary, and its stderr is kept**: stdout and stderr are each masked, then cut to 512 bytes. The mask covers each password of at least 4 bytes as written and in its HTTP Basic form (the base64 of `username:password`), which a verbose HTTP client writes to stderr, the longest first, so a password that holds another is masked whole. Output of multi-byte characters used to panic before the run was logged or counted, so the recovery ran again at every Down check, with no cooldown and no limit.
- **Check now is a reading** (`POST /api/infra/check/{target_id}`): it runs under the monitor's 90 s deadline, and its result moves the record as a monitor check's does, its status included, a change pushed. It counts no round and never starts a recovery. On a target whose check is in flight it waits for that check and answers its result. During a recovery run of its target, which the monitor no longer checks until the run ends, it still reads the target, and its result moves the record while the target's count and cooldown stand; the run's end applies them, and a target that a good answer moved out of down or unknown during the run, reading up or degraded then, starts afresh; one that never answered keeps the count and the cooldown, also when a check that panicked and then a failure left it degraded. A result is applied only while the unit still holds the config the check ran under.

### Network tools
- **`sctl net` sends only on the unit's LAN side, bound where it checked** (ADR-012, TRD-9). Before it sends anything, `snmp`, `http` and `tcp` ask the kernel for the route to the destination (`ip route get`) and send only when it is unicast, has no gateway and leaves by an interface that is up, takes ARP, is not point-to-point, is not the LTE bearer and holds an IPv4 address; a wired WAN port counts, and a /32 address with a host route passes. A destination the unit holds on one of its interfaces, up or down, is refused before any socket opens (`own_address`): the tools send to devices on its LAN. The loopback passes: nothing leaves the unit. Broadcast, multicast and IPv6 destinations are refused, and a host name is looked up once, its first IPv4 address judged and connected to. The socket is bound to the interface and the route's source address before the first packet, so an address that goes away makes the send fail rather than move, and mwan3's marks cannot route it elsewhere. No flag turns this off.
- **A refused request exits 3 and says why**: the request never left, at most a name lookup and an ARP request did. One JSON object with `ok: false`, `refused` (`not_on_lan`, `no_address`, `not_unicast`, `ipv6`, `own_address`, `mac_mismatch`, `no_answer`, `config_unreadable` or `guard_failed`), a one-line `reason`, `host`, the route the kernel would have used (`dev`, its `role` (`lan`, `lte`, `tunnel`) and what decided it, `gateway`, `type`) and the unit's LAN side by interface, each when the guard could read it, and, after an ARP request, the MACs that answered. Exit 0, 1 and 2 keep their meanings.
- **`--dev <iface>` and `--expect-mac <mac>`, taken by all three tools.** `--dev` sends by a LAN-side interface holding an address (a bridge port is named by its bridge) to a destination under a main-table route through it with no gateway, judged from the routes. `--expect-mac` sends one ARP request on the approved interface, from a packet socket, and sends only when every answer and the kernel's neighbour entry, if it holds one, name that MAC: another MAC or two is `mac_mismatch`, none is `no_answer`, and the loopback, which no device answers for, is `own_address`.
- **The LTE bearer is the agent's `[lte] interface`.** A tool reads the agent's config from `--config`, now documented and taken by all three, else from `SCTL_AGENT_CONFIG`, which the agent sets to the absolute path of the file it loaded for every command it runs (exec, sessions and their jobs, Infra checks and recoveries), in place of a value a request's `env` gives. It never reads `./sctl.toml` from its working directory. With no config, none naming `[lte]`, or one naming an interface the unit lacks, `wwan*`, `qmimux*` and `usb*` count as LTE by name, and a refusal says so. A config that cannot be read or parsed is `config_unreadable`, naming the path and quoting nothing, never a panic. `sctl net http` keeps its TLS pins in the agent's `state_dir`: a pin recorded under the default directory is asked for again.
- **The SNMP community comes from `SCTL_SNMP_COMMUNITY` only**, ADR-006's rule now in the code. `-c` and `--community` are a usage error showing the form `SCTL_SNMP_COMMUNITY="${SCTL_CRED_PASS_1}" sctl net snmp ...`, without the value; a variable set but empty is a usage error, never `public`; unset, get and walk still send `public` and set needs one. No usage error repeats an option's value. A stored command that passes `-c` exits 2 from this release: the environment form already runs on 0.6.11.
- **SNMP requests are the agent's own**: GET, GETNEXT and SET, v1 and v2c, encoded byte for byte as `snmp2` 0.5.2 encodes them, sent from the bound socket. `snmp2` still decodes the answer, and an answer with another request id, community or PDU type is ignored until the timeout. A session's first request id is random.
- **HTTP keeps its credentials with the device it was sent to.** Every hop of a redirect passes the guard on its own. A redirect to another scheme, host or port drops the Basic credentials, every header the caller set and the body, and is not followed when it would send the body again (a 307 or 308 after a request with one, or a 301 or 302 that keeps a PUT's), nor with `--expect-mac` to another address. The answer is then that redirect with `not_followed` and the reason, exit 1.
- **`sctl net tcp` refuses an argument it does not know**, as `snmp` and `http` do: on 0.6.11 `sctl net tcp <host> <port> --dev X` ran unguarded and could exit 0.
- **The Infra SNMP and Peplink checks pass the same guard**, with the agent's `[lte] interface`: off the LAN their target reads down with the guard's reason (`SNMP NOT SENT (not_on_lan): ...`). The SNMP check's detail no longer quotes a community it finds invalid. `POST /api/fetch` and the ping, HTTP and TCP checks do not change.

### Discovery
- **A scan sends only on the unit's LAN side** (ADR-012, TRD-9). Given no subnets it sweeps the networks the unit holds an address on, on LAN-side interfaces, never its LTE or its tunnels; a /24 guessed from a default route or heard by the sniff is swept only when a request names it. nmap and the ping fallback sweep a subnet only when it lies wholly under a no-gateway route through a LAN-side interface holding an address, and only there (`nmap -e`, `ping -I`); arp-scan runs only on LAN-side interfaces, and only on a subnet of at most 8190 hosts (a /19), which it can search within its 60 s limit: a run the limit cuts keeps none of its answers. Any other subnet is searched by arp-scan alone, from 0.0.0.0, and the answer's new `not_swept` names it with `not_on_lan`. An entry of the request that is not an IPv4 network is named there too, once and as given, with `not_ipv4` (an IPv6 address or network) or `invalid` (no prefix, a prefix over 32, a word, an entry that is not a string, named by its JSON text): it used to be left out with no word, and an entry that is not a string made the whole list unreadable, so the scan swept the default networks instead. The port probe judges each host by the guard and connects from a socket bound where it approved, at most 32 hosts at once. On 0.6.11 a scan given no subnets swept the LTE and the fleet mesh too, and nmap, the ping fallback and the port probe sent by the kernel's route to whatever was found or named.
- **A host's MAC is the one seen answering during the scan**: the sweep's ARP answer (arp-scan's, or nmap's report of one), and the kernel's entry on the interface that reaches the host, read once the port probe is done and REACHABLE or permanent then; with neither, the answer to one ARP request there. An address two MACs answered for gets none, also when the sweep heard one and that entry names another; a STALE, DELAY or PROBE entry gives way to the sweep's answer. The neighbour table, read over netlink, now only names hosts on the LAN side: on 0.6.11 it was read before the sweep, every state but FAILED, and its entry won over the sweep's answer, so a host the sweep found first came back without a MAC and a STALE entry could name the device that held the address before.
- **The unit marks itself**: a host at an address the unit holds, or with one of its MACs, carries `own`, the name of that interface. The unit's own addresses in each subnet on the LAN side, swept or `too_large`, are listed without the sweep finding them; the ping fallback no longer pings them, and the port probe, whose guard refuses them (`own_address`), does not probe them. They are never asked by ARP, so one carries a MAC only when another device answered the sweep there, as in an address conflict.
- **The ping fallback honours the prefix**: it pings the subnet's hosts but the network, broadcast and the unit's own addresses, 32 at a time, never more than 254, and only those the guard passes on the interface it sweeps: an address the kernel routes as broadcast or multicast, such as a network's broadcast address named as a /32, is never pinged. A larger subnet is swept by nmap, or by arp-scan up to a /19, else is `not_swept` as `too_large`. It used to ping .1 to .254 of the first three octets, all at once, after running the whole subnet detection again, sniff included, for each subnet.
- **`GET /api/infra/discover/subnets` gives every subnet its `role`**: `lan`, `lte` or `tunnel`, by the guard's rule and the agent's `[lte] interface`, and so does the tunnel's `tunnel.infra.discover.subnets`. Both read the unit's network over netlink; when it cannot be read they answer `503 NET_UNAVAILABLE` (the body's `reason` still `ip_command_failed`), and so does a scan, which then sends nothing.
- **The subnet list's passive sniff runs tcpdump itself, as an argument vector**, and reads its lines as they come, for 5 s: no shell, and no file. It used to run through `sh -c` and write the capture to a fixed name in /tmp, which two listings at once shared, so one could lose its `arp` subnets, and which any local process could tamper with.

### The agent's tools
- **Every unit runs the agent's tools as `/usr/bin/sctl`, whatever its layout** (TRD-9). At start the agent makes the name: where it runs from `/tmp` (`gz-tmp`, `ramboot`), a guarded shell wrapper, not a symbolic link, which while the agent is held down would point root into a directory anyone can write. The wrapper, POSIX `sh` as BusyBox runs it, checks with `ls -ldn` and `test` that the binary, and on `ramboot` with `helper_prefix` (the WE826) the loader too, is a regular file owned by root and writable by no one else, in a directory owned by root and writable by no one else, and only then runs it, through the loader's words where there are some, each word in single quotes; otherwise it says why on stderr and exits 126, running nothing. A binary root alone can change, every directory above it included, gets a symbolic link. On `usr-bin` and `systemd`, nothing, since the installed binary is the name. It writes only when the name is absent, a link, or its own wrapper (known by its second line) with other content, through a temporary entry renamed over it, never over a regular file that is not its wrapper, and leaves a name already right alone: a restart writes nothing to flash. A `ramboot` unit without `helper_prefix` whose `ramboot.conf` runs the agent under a loader (`LOADER` or `MUSL_LIBC_URL`) gets no name, which would name the loader, nor does one whose `ramboot.conf` cannot be read: the fleet reaches such a unit's tools through the agent path it resolves per unit. Any other `ramboot` unit without `helper_prefix` gets its name, whatever `ramboot.conf`'s `BIN` line says. `GET /api/health` and `sctl install-info` report `cli`, the path that runs the tools (`/usr/local/bin/sctl` on the relay), absent when the agent could not make the name, and the log says why; `install-info` writes nothing. `SCTL_CLI_PATH` moves the name for tests and benches. It is a name, not an install path: `gz-tmp` and `ramboot` units still run the agent from `/tmp`. The upgrade's helper and the name find the running binary and its loader words with the same code.
- **`rundev.sh` never writes through the name**: `device deploy`, `device upgrade`, the watchdog's rollback and the generic path of `device upgrade-remote` refuse a unit whose `/usr/bin/sctl` is the agent's wrapper or a link, which upgrades itself, and a unit that does not answer. The layout probe answers `agent-cli` for one. Each path that asks the unit goes on only once it answers that the name is neither, and asks again just before it writes: `device deploy` before it copies the binary, `device upgrade` in the command that stops the agent, the generic path before it writes `install.json` or the binary. A unit keeps the watchdog it has until `device deploy-watchdog` runs again.

### Session attach
- **An attach no longer cuts another watcher's output** (TRD-9). `session.attach` takes `dedupes: true` from a client that writes an entry only when its seq is above the highest it holds for the session, and that listens for the session's output before it attaches. Through a relay the agent then keeps the subscriber already running for the session, which feeds every client watching it, and the replay ends where that subscriber stands: no output batch holds entries on both sides of the replay's end, and none above it is queued before `session.attached`. Without `dedupes`, or with no subscriber running, an attach restarts the subscriber after its replay, so an older client is served as before. A direct `/api/ws` attach does not change. Two attaches at once no longer leave a second subscriber running, which sent the session's output twice, and a subscriber no longer waits for the next entry to send one pushed just after its read.
- **sctlin writes each line once** (TRD-9). `TerminalContainer` listens for a session's output before it attaches, holds live output until the attach answers, then writes the replay and the held output, and from then on writes an entry only when its seq is above the highest it wrote. Live output and the flush after an attach go through one function (`utils/session-seq.ts`). It sends `dedupes: true`, and `SctlWsClient.attachSession` takes `{ dedupes: true }` as a third argument for a caller that keeps output the same way.
- **mcp-sctl keeps each line once, and its markers no longer hide the next line** (TRD-9). Its exit and gap markers took the daemon's next seq and moved `last_seq`, so a seq check would drop the real entry with that seq, and a re-attach from `last_seq` skipped it. Each session's buffer now numbers its entries with a counter of its own, which the markers take too and which follows the daemon's seq where it can: `seq`, `last_seq` and `since` in `session_read` and `session_attach` are that counter, except that `session_attach` on a session mcp-sctl holds nothing for yet, as after a restart, takes `since` as the daemon's seq. An attach asks the daemon for its entries above the highest the buffer holds, and one that returns none answers where the buffer stands as `last_seq`. An entry from the daemon is kept only when its seq is above the highest the buffer holds, live output that comes while an attach waits is held until the replay is in, for no longer than the 10 s an attach waits for its reply and not past the relay's `tunnel.device_disconnected`, a re-attach starts from the daemon's last seq, and every attach sends `dedupes: true`. On a `session.gap` mcp-sctl keeps its marker and sends nothing, as before, and its log no longer says it re-attaches: a `session_attach` from the marker's `seq` recovers the dropped lines while no later output has been kept.

### Sessions and AI clients
- **Sessions start closed to AI clients: the agent's default, jobs and journaled sessions; the MCP has no `session_allow_ai` and types only into a session a person opened to AI; sctlin starts closed and labels Allow AI; the tunnel's session list carries `kind`; the file tree escapes file names** (ADR-013, TRD-9). A `session.start` without `user_allows_ai`, or with anything but `true`, starts its session closed, directly on `/api/ws` and through the tunnel; `true` is honoured and opens it at its start. A job is started and answered `false`, and a session brought back from its journal after a restart comes back closed. An upgrade restarts the agent, which ends every session, and a journaled one comes back closed. `session.allow_ai` stays in the protocol as the person's switch, and the flag still gates the AI status, never a keystroke.
- **mcp-sctl types only into a session a person opened to AI** (ADR-013). `session_start` asks for a closed session, and `session_allow_ai` is gone, with its dispatch and its handler. `session_exec`, `session_exec_wait`, `session_send` and `session_signal` first set the AI status to working, which the agent accepts only for a session a person opened, and send nothing to the session on a refusal, an answer for another session or no answer within 5 s; the refusal says that a person opens a session with the Allow AI control in its console. Each request carries a `request_id` of its own, which the agent echoes on every version and the relay restores, and only the call that sent it takes the answer, so an answer that comes after its call gave up is never the next call's. If such a late answer set the AI working, mcp-sctl sets it back, so a person's console is not left locked by a call that refused. `session_signal` leaves the AI status as it found it, so a Ctrl-C from the AI does not lock the console either. They used to log the refusal and type anyway, and `session_signal` did not ask. `session_kill`, `session_resize` and the reads are unchanged, and the device tools still run as root for whoever holds a unit's key.
- **sctlin starts sessions closed and says so** (ADR-013). `SctlWsClient.startSession` sends `user_allows_ai`, `false` unless the embedder passes `userAllowsAi: true` (`SessionStartOptions`, also through `sessionDefaults`), and an answer that leaves it out reads closed. The control bar's unlabelled star is a button labelled "Allow AI" that shows on or off (`aria-pressed`), its titles free of dashes. `ServerDashboard`'s star for every session is labelled "Allow AI in open sessions" the same way, its titles say it acts on the sessions open now, and the demo page shows it on only while every open session allows AI, since a session started later starts closed.
- **The tunnel's `session.list` carries `kind`**, `terminal` or `job`, as the direct socket's list does, so a client behind a relay tells a job from a terminal.
- **sctlin's file tree renders a file name as text while a filter is typed**: it inserted the name as HTML to mark the match, so a file named with markup ran in the page of whoever filtered that unit's tree.

## [0.6.11] - 2026-10-08

### Network tools
- **`sctl net snmp|http|tcp`: the network tools a command, runbook or recovery action needs, the same on every unit** (ADR-006, TRD-6). `snmp get|walk|set` (v1/v2c through the `snmp2` crate, v3 and its crypto left out; the community from `-c` or `SCTL_SNMP_COMMUNITY`, never defaulted for a set), `http` (one request through the agent's own TLS stack and its pin ladder, a cookie jar file kept between steps, redirects followed, form bodies, Basic auth from `SCTL_CRED_USER_n`/`SCTL_CRED_PASS_n`), `tcp` (does a port answer). One JSON object on stdout; exit 0, 1 on failure, 2 on a usage error. The XE300 firmware has no SNMP client; a customer site came back on 2026-10-05 only after an SNMP packet was built by hand.
- **The Infra SNMP check uses the same client**: the units do not ship `snmpget`, so every SNMP target read down.
- **An HTTP(S) Infra check without `expected_status` counts any HTTP answer as up**: a login redirect, a 401 or an error page prove the host answers; set the status to require one.
- **A recovery action reads the credentials it names from this unit's store**: `recovery.credential_ids` puts entry n in the command's environment as `SCTL_CRED_USER_n`/`SCTL_CRED_PASS_n` (fleet ADR-0017); a credential the unit does not hold fails the run instead of running without it; passwords are masked in the recovery log.
- **`POST /api/fetch` reports every `Set-Cookie`** in a new `set_cookies` list.

## [0.6.10] - 2026-10-05

### Network state
- **The agent reports the verdict of the unit's own failover engine (mwan3) beside the kernel's routes** (ADR-005, TRD-5): every interface in `net.state`, `GET /api/net` and `GET /api/health` (`network.verdicts`) carries `verdict: online | offline` when mwan3 tracks its logical owner (`/var/run/mwan3/iface_state`, mapped to the kernel device through `ubus call network.interface dump`). A wire with link, a lease and the lowest-metric default route can read `offline`: the engine then steers traffic elsewhere and the main table does not show it, which is how one site stayed dark for three days while the fleet called the wire active. The directory is watched with inotify (no poll) and read on every dump; a unit without mwan3 reports nothing new. `net.state` stays v1 (additive, optional field).

## [0.6.9] - 2026-10-01

### Managed upgrades
- **The relay upgrades itself through the managed path** (ADR-003, TRD-3): in relay mode a `POST /api/upgrade` without `manifest_url` reads the manifest from the relay's own artifacts route on loopback (`http://127.0.0.1:<listen port>/api/tunnel/artifacts/<version>/release.json`, bearer the tunnel key). `rundev.sh relay upgrade <user@host> <version>` is now that request followed to its outcome through `/api/health`; the scp-stop-copy-start path is gone (`relay deploy` stays for a first install).

### Ramboot units
- **A unit that runs its agent through a loader can run the upgrade helper** (ADR-002, TRD-2): `install.json` gains `helper_prefix` (the WE826: `["/tmp/sctl/lib/libc.so","--library-path","/tmp/sctl/lib"]`); with it the helper is a copy of the binary `ramboot.conf` names as `BIN`, started through those words. Without it, the WE826 ended every request `helper_lost`.
- **Staging never trusts a cached payload by its size**: a file already at the destination is kept when its SHA-256 is the manifest's (no download), dropped first when it is at least as large and different (the ramboot cache holds the live payloads, so the first request of every upgrade failed `sha256_mismatch` and the second passed), resumed when smaller.
- **`devices/we826-qwd/install.sh`** takes `MIRROR_BASE=<http://relay:8081/artifacts/<version>>` and reads the names and SHA-256s from that mirror's `release.json` (the explicit `*_URL`/`*_SHA256` still win), writes `helper_prefix` into `install.json`; the README installs from a relay's mirror, not a laptop. The relay keeps the previous bundle while a ramboot unit may roll back to it (docs/upgrade.md, "Bundle retention").

### Release pipeline
- **The `Release` workflow proves every server artifact embeds the manifest's version before signing** (ADR-001, TRD-1): `strings` over each `sctl-<target>` and gunzipped `sctl-server-<target>.gz`, the four-part version bounded by non-version characters; one miss refuses the bundle. 0.6.7.172 (OpenWrt servers stamped `0.6.7.1`) would have been refused; 0.6.8.179 passes. The plugins, `libc` and `libgcc` embed no version and are not checked.
- **`docs/releasing.md`** says that a preset `SCTL_BUILD_NUMBER` wins in every build path and that a hand build meant to match a release pins it.
- **`devices/rut241/README.md`**: the probe env files on the relay are not where a unit's API key lives; netage-server's `[[fleet.device_keys]]` entry is.

## [0.6.8] - 2026-10-01

### Release pipeline
- **The OpenWrt artifacts of 0.6.7.172 (mips_24kc, mipsel_24kc) call themselves `0.6.7.1`**: CI's OpenWrt jobs check out shallowly and `devices/common/build-lib.sh` counted that checkout's one commit over the workflow's build number, so a managed upgrade from that bundle fails its version proof on an XE300 or a RUT241 (the cross-built targets were right). A preset `SCTL_BUILD_NUMBER` now wins there too; this release exists to put a consistent bundle on the relays.

### Device tooling
- **RUT241 to the ramboot layout** (`devices/rut241/ramboot-migrate.sh`, `rundev.sh device upgrade-remote <name> <version> <user@relay>`): its 4 MB overlay cannot hold a 0.6.7 payload set beside the one it runs, so the unit moves to the shared ramboot init fed by the relay's plain-HTTP mirror, through the relay and with no SSH; the old init and payloads go back unless the agent returns healthy. `rundev.sh relay artifacts <user@host> mirror <version> <url>` sets the mirror.
- A preset `SCTL_BUILD_NUMBER` wins in `rundev.sh` and the device builds (`devices/common/build-lib.sh`), as in CI, so a hand build matches a release; `rundev.sh device upgrade-remote` tells a RUT241 from an XE300 by its payload name.

## [0.6.7] - 2026-09-30

### sctl (server)
- **Managed upgrades** (`docs/upgrade.md`): the agent replaces itself with a signed release its relay serves. `POST /api/upgrade {version, request_id, not_before, not_after, allow_downgrade, mirror_base}` refuses early (a hold, no `install.json`, a downgrade, a window read outside its edges, a clock not set), fetches and verifies `release.json` (ed25519 over the manifest bytes, keys embedded in the binary plus `[upgrade] trust_keys`), fetches its target's artifacts with `Range` resume and SHA-256 checks, proves the new binary prints the expected version, writes the rollback set, then hands off to a detached helper (`sctl upgrade-apply`, a copy of the running binary in its own session; a transient `systemd-run` unit on the relay) that swaps, restarts, waits for health twice with the tunnel up within 180 s, and restores the rollback set otherwise. `GET /api/upgrade` and `DELETE /api/upgrade`; `sctl upgrade <version>`, `sctl target`, `sctl install-info`.
- **`/etc/sctl/install.json`**: the install layout (`usr-bin`, `gz-tmp`, `ramboot`, `systemd`), written by every install script and hand-upgrade path; `/api/health` gains `target`, `layout` and `upgrade`.
- **`upgrade.state` is pushed over the tunnel**: once after the ack, then on every change; carries `running_version`, `target`, `layout` and the state (`phase`, `outcome`, `reason`, `from_version`, `to_version`, `log_tail`). `tunnel.register` carries `version`, `target` and `layout`.
- **`[upgrade]`**: `hold` (or the file `/etc/sctl/upgrade-hold`) refuses every request; `trust_keys` adds bench keys.

### sctl (relay)
- Serves release bundles to its devices: `PUT /api/tunnel/artifacts/{version}/{file}` (operator key; the manifest and its signature first, verified against the same keys the agents embed, every file checked against the manifest as it lands), `GET /api/tunnel/artifacts` and `GET /api/tunnel/artifacts/{version}/{file}` (tunnel key; `Range`, `ETag`), `PUT .../mirror` for ramboot boot fetchers, `DELETE`. Every change publishes `artifacts.changed` on `/api/tunnel/events`; every replay opens with an `artifacts` frame.
- Keeps the latest `upgrade.state` per connection and replays it after `infra.state`; `device.connected` and `/api/tunnel/devices` carry `version`, `target` and `layout`; advertises `upgrade.state`.

### Packaging
- `.github/workflows/release.yml`: a `v*` tag builds one artifact set per target (`x86_64`, `aarch64`, `armv7`, `riscv64` through cross; `mips_24kc` and `mipsel_24kc` through the OpenWrt device builds) with one build number, assembles the bundle (`scripts/release-bundle.sh`), signs it (`scripts/release-sign.sh`, secret `SCTL_RELEASE_SIGNING_KEY`) and publishes a GitHub release. `rundev.sh relay artifacts <user@host> <version> <dir>` uploads a bundle to a relay.
- The relay's `install.json` (`systemd`, unit `sctl-relay`) is written by `relay setup` and `relay deploy`.

## [0.6.6] - 2026-09-30

### sctl (server)

- **`relay_route = "prefer"`**: a third mode names the uplinks to prefer in order (`relay_route_prefer = ["eth0", "usb0"]`), whatever their route metrics. The first listed interface that holds a default route and is not suspect gets the relay route; the probe and suspect machinery are unchanged, so the wire still falls back to LTE when it cannot reach the relay, and returns. For units whose LTE holds the lower metric (the WE826 behind quectel-CM, the BPI behind mwan3), where `follow_default` would keep the relay on the SIM. `/api/health` `tunnel.relay_route.prefer` lists it; the netns test has a prefer leg.
- **Bridge membership is reported**: netwatch reads `IFLA_MASTER`, `net.state` interfaces carry `master` (the bridge a port belongs to), and `/api/info` interfaces carry `master` and `bridge`. A fleet server that reads them no longer runs `brctl show` on every device.
- **`infra.state` is pushed over the tunnel**: the device sends its Infra results (status, latency, since, counters, a short detail, name, http_status per target; no data blobs) after the register ack and whenever a target's status changes or a config is applied or removed, at most one per second, capped at 16 KiB (details go first, then names, then the tail of the id-sorted list, `truncated: true`). Negotiated with `features: ["net.state", "infra.state"]`. A fleet server that reads it no longer pulls `GET /api/infra/results` from every device.

### sctl (relay)

- Keeps the latest `infra.state` per connection, forwards it to the device's WS clients and publishes it on `/api/tunnel/events` (replayed after `device.connected` and `net.state`; dedup key `(relay_epoch, connection_id, state.ts, state.config_version)`). `RELAY_FEATURES` advertises it.

### Packaging

- **WE826**: `install.sh` no longer pins the tunnel to `usb0` by default; it writes `relay_route = "prefer"` with `relay_route_prefer = ["eth0", "usb0"]` (env `RELAY_ROUTE_PREFER`). `TUNNEL_BIND_ADDRESS` still pins a unit that must be pinned and turns `relay_route` off. `netage-wanpref` keeps the default route for passenger traffic; the pin is no longer load-bearing. `devices/we826-qwd/tests/install-test.sh` covers the block written.

### Fixed

- The `infra` module doc said an unconfigured device answers `{"status":"unconfigured"}`; it answers empty results with `config_version: 0`, and the doc says so.

## [0.6.5] - 2026-09-26

### sctl (server)

- **netwatch: the agent reacts to the kernel instead of polling**: one netlink socket listens for link, IPv4 address and IPv4 route events. After one quiet second the agent dumps its links, addresses and main-table routes and publishes a new network state only when it differs; with no events it does no work, and on lost events (`ENOBUFS`) it dumps again. Messages are read and written through byte slices in the host's byte order, never pointer casts, so big-endian MIPS reads them as x86_64 does, and nothing newer than Linux 2.6 is needed (the WE826 runs 3.3.8).
- **The tunnel re-homes in-process**: after connecting, the client records its local and remote addresses and the interface holding the local one (`tunnel.path` in `/api/health` and `/api/info`). When a network change makes the kernel reach the relay from another address, the connection ends with the new `rehome` reason and redials at once, with no agent restart: at most one re-home per 5 s, counted neither as a flap nor toward the backoff. While the tunnel waits to redial, a new route to the relay (a cable plugged in, LTE attaching) ends the wait. A tunnel pinned with `bind_address` does not re-home.
- **`[tunnel] relay_route`** (`"off"` by default, or `"follow_default"`): the agent owns one host route, `<relay>/32 via <gw> dev <uplink> metric 0 proto 83` (and `onlink` when the default route it follows is), on the lowest-metric default route whose uplink answers the relay (the tunnel's own TLS handshake over `wss://`, with its server name, CA file and pin, bound to that uplink and closed straight after, so an uplink that breaks TLS does not answer), chosen again on every network change and after every registration. Two tunnel failures in a row on the held uplink ask it and every other uplink in the same round, and the route moves only when the held uplink does not answer while another does, so a relay outage (nothing answers) moves nothing and marks nothing suspect; the failing one becomes suspect and gets the route back after two good probes, asked at once when its link, address or route changes, no longer suspect once the tunnel registers over it, and otherwise asked on its own schedule, after 2, 5 and 10 minutes, then every 15. An uplink that fails again within 10 minutes of getting the route back waits twice as long each time (never above an hour) until it keeps the route for an hour. Nothing runs on a timer in steady state. A route the agent did not install is never replaced or deleted: the agent stands aside and says so. `/api/health` and `/api/info` report `tunnel.relay_route` (`mode`, `dev`, `via`, `suspect`, and `rp_filter_strict`, the uplinks whose strict reverse-path filtering would drop a probe's answer), and each move is a `relay_route` tunnel event such as `eth1 -> wwan0 (eth1: no answer from the relay)`. Config validation refuses `relay_route` together with `bind_address`. When the relay's name does not resolve (the resolver is usually reached through the same dead uplink), the tunnel dials the relay's known address instead, and a restarted agent keeps counting failures against the route its earlier run left.
- **`net.state`: the agent pushes its network**: the device offers `"features":["net.state"]` in `tunnel.register`. When the relay's ack lists it too, the device sends a `net.state` message after the ack and after every change whose content differs, at most one a second: interfaces, default routes, the kernel's route to the relay, the tunnel's two ends and the route to each WireGuard peer, stamped with `boot` and `seq` and capped at 16 KiB. `GET /api/net` returns the same message built from a fresh dump (`seq` 0), or `503 NET_UNAVAILABLE`.
- **`GET /api/tunnel/events` on the relay**: a WebSocket for up to 8 subscribers, authenticated with `Authorization: Bearer <tunnel_key>` only (a missing or wrong key gets 403, a ninth subscriber 429). It sends `hello`, then a replay of every connected device (`device.connected`, then its latest `net.state`), `replay.done`, then live `device.connected`, `device.disconnected` and `net.state` frames; a subscriber that falls behind gets `resync` and a fresh replay. The relay keeps each connection's latest `net.state`, forwards it to the device's `/d/{serial}/api/ws` clients, and lists each device's `features` in `/api/tunnel/devices`.

### devices

- **XE300: the agent owns the relay route**: `install.sh` writes `[tunnel] relay_route = "follow_default"` (`RELAY_ROUTE`; never beside a `bind_address` pin) and removes the `96-wg-repin` and `97-sctl-rehome` hotplugs, which pinned the relay /32 and restarted sctl on wan ifup, together with the pin they left. They are kept in a backup directory. It also makes `rp_filter` loose (2) for `all`, `default` and every interface, at once and in `/etc/sysctl.conf` for every boot, so the answer to the agent's probe of an uplink the route does not use is not dropped. The shared helper is `devices/xe300/relay-route.sh`.
- **`rundev.sh device upgrade-remote` works on the XE300**: it asks the device how sctl is installed, ships the OpenWrt-SDK payloads from `devices/xe300/build.sh` over STP, refuses a tunnel pinned with `bind_address` and says where `rp_filter` is strict. `devices/xe300/upgrade.sh` then runs on the device: it keeps the previous payloads, `sctl.toml` and hotplugs in `/usr/local/lib/sctl/rollback`, sets `relay_route` in `[tunnel]` with every other line left as it is, removes the hotplugs, makes `rp_filter` loose (which a rollback leaves), restarts the agent once, and puts everything back unless the agent returns with the new version and a connected tunnel within 180 s. `RELAY_ROUTE=off` upgrades the payloads only. The chunked STP upload is now one function that the generic path shares.

## [0.6.4] - 2026-09-24

### web (sctlin)

- **Playbook components are themeable**: `PlaybookViewer` and `PlaybookExecutor` take every colour, font and size from `--sctl-*` custom properties whose defaults are the existing dark look, so a consuming app can restyle them to its own palette (light or dark) without forking. The run output has its own pair (`--sctl-output-bg`, `--sctl-output-text`) so it can stay terminal-dark while the rest follows the page.
- **Host-driven runs**: the viewer takes `header={false}`; the executor takes `actions={false}` and `description={false}`, exposes `run()` and `cancel()` on the instance and reports `PlaybookRunState` through `onstatechange`, so a host can put Run and Stop in its own toolbar. Parameter labels are now `<label for>` their fields.

### sctl (server)

- The closed-port `tcp_port` test holds a bound, non-listening socket instead of assuming a port is free.

## [0.6.3] — 2026-09-15

### sctl (server)

- **`http`/`https` infra checks no longer transfer the page** — the check sends HEAD and reads the status and headers; only a server that refuses HEAD (405, 501) gets a GET, and that GET asks for one byte (`Range: bytes=0-0`, a 206 counts as the expected 200). Latency is now time to first byte. Before, `curl -o /dev/null` still pulled the whole body: a 60 s check of a gateway's 82 KB page cost 118 MB/day on the site's WAN (a RUT241).
- **`tcp_port` checks connect natively** — no more `nc -z -w`, which the busybox nc on RUTOS does not accept (every tcp_port target on a RUT241 was DOWN). A `TcpStream::connect` with a deadline; its duration is the latency.
- **Peplink profile** — when firmware 8.6.0 ships `rat[]` entries without a `name`, the cellular WAN's `rat` list falls back to `dataTechnology`, then `mobileType`, instead of reading blank.

### devices

- **Install templates** — the WE826 template wrote `bind_address = ""` when `TUNNEL_BIND_ADDRESS` was empty, which the tunnel treats as an unavailable interface and retries forever; the line is now conditional, as on the XE300. Both templates and the WE826 README say why a pin on the cellular interface is a metering decision: it puts the whole management plane on the SIM.

## [0.6.2] — 2026-09-07

### sctl (server)

- **`state_dir`**: a directory for the few files that must survive a reboot even where `data_dir` is tmpfs: `infra-monitor.json`, `infra-secrets.json`, `tls_pins.json`. Defaults to `data_dir`; the WE826 and RUT241 profiles set `/etc/sctl/state`. A WE826 on a customer's coach lost all eight infra targets and its router credential at every ignition cycle.
- **Infra results tell the truth at boot** — a loaded config is reflected in `GET /api/infra/results` at once (its version, one `unknown` entry per target) instead of `config_version: 0` and no targets until the first check lands; `0` now means the device holds nothing. A config push drops the targets that left.
- **Peplink profile** — cellular WANs carry `network` (RAT in use), `rat`, `bands`, `signal_level`, `carrier_aggregation`, `sim_active` and `roaming`; the summary line names the network and breaks the latency down (`login`, `wan`, `reads`).

## [0.6.1] — 2026-09-07

### sctl (server)

- **`http_api` infra check kind with vendor profiles** — an Infra target can now log into a device's JSON management API over sctl's own TLS stack (pinned certificate, in-process `fetch` engine with typed errors), keep the session, and reduce the answers on the device to a structured `data` snapshot. First profile: Peplink / Pepwave (MAX BR1 family); the reduction keeps passenger identifiers on the device.
- **Infra credentials store** — `POST/GET /api/infra/credentials`, `DELETE /api/infra/credentials/{id}`; credentials live in an owner-only `infra-secrets.json`, never in the monitoring config or a reply.
- **Infra results carry `data` and `http_status`**; a failed check keeps the last good snapshot; `GET /api/infra/history/{target_id}` returns a bounded ring of readings for a collector that was cut off.
- **Concurrent infra checks** under a small semaphore with a per-check deadline, so a multi-request profile cannot stall ping targets.

## [Unreleased] — 0.6.0 cycle

### sctl (server)

#### Resilience payload

- **Supervision on procd-less units** — the RAM-boot init's legacy branch now runs a respawn loop instead of launching the daemon once and walking away; a crash no longer strands a unit until its next ignition cycle.
- **`panic = unwind`** — most panics become recoverable in-process instead of aborting the daemon (size delta flagged against the revisit clause).
- **Jittered tunnel reconnects; a rejected tunnel key is never fatal** — the client retries on a slow cadence instead of stopping (a tunnel-only device that stops retrying is unreachable until someone drives to it).
- **Panic-proof request paths** — no filename can panic a file download, no request can panic the sctlin proxy.
- **AT serial fd leak fixed** — the AT layer owns its serial fd; a failed open no longer leaks one per attempt.
- **PTY slaves leave canonical mode** — session PTYs no longer run under the cooked-mode line discipline.
- **WE826 payload hardening** — AT-port detection baked in (no hardcoded `ttyUSB*`, survives re-install); `install.sh` no longer silently un-pins the tunnel on re-install; new `netage-wanpref` wired-WAN preference agent.

#### Relay history

- **Connection history survives relay restarts** — persisted under `data_dir`; rings are per-device; sessions close by identity, not by slot.
- **Transport-path recording** — the relay records which path a device's tunnel arrived over.
- History extracted into its own `tunnel/history.rs` unit.

#### Transport contract

- **Generic `http.request` passthrough** — the relay forwards any `/d/{serial}/api/*` request as a frame the device dispatches into its own router; the hand-written per-endpoint proxy wrappers are deleted. New device endpoints (including remote safe-mode clearing on CGNAT units) are reachable the moment the device ships them, with no relay change.
- **One error dialect** — every error body carries `code` + `message` (legacy `error` duplicate kept until 0.7.0); relay transport-loss errors carry `retryable: true` (`DEVICE_DISCONNECTED` / `DEVICE_RECONNECTING` / `TIMEOUT`).
- **Tunnel key moves to the Authorization header** — logs never see it; the query-param fallback remains for pre-0.6.0 payloads and goes away in 0.7.0. A rotated key now rejects at the WS upgrade, not in-band.
- **Relay hardening** — device-health oracle closed, device-supplied headers sanitized, JSON on every miss.
- **`session.exited` joins the typed `WsServerMsg` enum**; `session.gap` documentation corrected.

#### Features

- **`POST /api/fetch`** — device-side HTTP(S) fetch, making sctl's TLS stack (extra CAs, cert pinning) usable by the whole device.
- **`/api/info` storage and GPS** — all storage volumes reported via `disks[]` (one mount point, one row); GPS course projected from data the driver already parsed.

#### Workspace & CI

- **One cargo workspace, one lockfile** — CI compiles every crate, including the comms ABI and the Quectel driver (1.6k lines of unsafe FFI that previously never met CI).
- **One lint policy** for all workspace members; toolchain pinned (1.97.1) with a floating-stable canary job that warns instead of breaking main.

#### Docs

- Hand-written HTTP API reference (`docs/http-api.md`) with a CI drift gate against the registered routes.
- Error-model reference (`docs/errors.md`): unified shape, `retryable` semantics, complete code catalog.
- Config reference (`docs/config.md`) + fully-keyed `sctl.toml.example`, with their own CI drift gate.
- Safe-mode operator runbook (`docs/safe-mode.md`) and build/deploy/release reference (`docs/releasing.md`).
- `docs/README.md` reading-path index; `guide.md` stops promising tunnel-internal `gps.fix` / `lte.signal` frames to WS clients.

## [0.5.0] - 2026-05-26

### sctl (server) v0.5.0

#### Performance

- **Async filesystem in polling loops** — replaced `std::fs` with `tokio::fs` across LTE poller, watchdog history, and modem-state log (28 sites). Introduced shared `util::append_rotating` helper for both `watchdog_history.jsonl` and `modem-state.log` append-and-rotate pattern. Runs on the blocking pool via `spawn_blocking` to avoid worker-thread stalls.
- **Smaller server artifact** — removed vendored OpenSSL and the duplicate websocket stack, moved tunnel TLS onto direct rustls/ring with optional CA/pin checks, trimmed unused dependency defaults, replaced the two-command Clap CLI with a tiny parser, simplified release logging, and tuned the release profile for size. The local x86_64 release binary dropped from ~11.34 MB to ~4.93 MB while retaining WSS support.
- **Relay broadcast fan-out** — payloads wrapped in `Arc<serde_json::Value>` so the per-client dispatch loop clones the Arc instead of the full JSON tree. Eliminates the relay's hottest allocation under sustained tunnel traffic.
- **Priority queue capacity** — relay control-channel `mpsc::channel` bumped from 8 to 32 with a >75%-full warn log so future backpressure surfaces instead of silently dropping.
- **`band_scan` extracted from `lte.rs`** — band-scan orchestration and safe-bands persistence moved to `lte/band_scan.rs`. `lte.rs` is back to a reasonable size; public API preserved.
- **Lint hygiene** — dropped unused `clippy::pedantic` allow entries, re-enabled `must_use_candidate` with annotations on public state-returning functions.

#### Added

- **External comms provider plugins** — GPS/LTE hardware support now runs through C-ABI shared libraries. The main `sctl` binary no longer carries Quectel modem code; `libsctl_comms_quectel.so` is deployed only to targets that need the current LTE/GNSS provider.
- **Rebuilt autonomous LTE watchdog (server-side).** The recovery state machine was redesigned for the plugin architecture and now runs in the server, driving the plugin's AT/recovery primitives. It acts only when the tunnel is down, the client is not mid-reconnect, and grace has elapsed; diagnoses the fault from kernel truth (interface IPv4 + interface-bound ping); and never escalates on an RF outage (storm/dead zone), where it waits instead of cycling. The USB power-cycle stays opt-in (`max_escalation_level = 4`) behind sustained-evidence, sysfs-present, exponential-backoff, and dormant-after-three-failures gates. The airplane-mode cycle always restores `CFUN=1`, and startup recovery (`CFUN=1` + USB re-authorize) heals any action a crash interrupted. Dropped accumulated cruft: `at_test_mode`, `active_poll_interval_secs`, `inter_command_delay_ms`, `apn`, `unknown_action`, `usb_cycle_evidence.require_sysfs_absent`, and the legacy L0–L3 level vocabulary. The watchdog no longer manipulates band configuration.
- **Opt-in OpenWrt persistent logs** — embedded devices keep logd RAM-only by default. Operators can enable bounded local post-crash logs with `openwrt_persistent_logs = true` and `openwrt_persistent_log_size_kb`.
- **Unified `ApiError` + `codes` catalog** — every route returns `Result<Json<T>, (StatusCode, Json<ApiError>)>` with stable SCREAMING_SNAKE error codes from `error::codes`. Replaces the prior mix of `{error, code}` and `{code, message}` shapes across exec, files, lte, auth, sessions, ws. ~115 call sites migrated.
- **Typed `WsServerMsg` enum** — serde internally-tagged enum replaces 38 hand-built `json!()` sites. Wire format unchanged; compile-time exhaustiveness on the server side.
- **Generated TS bindings** — `ts-rs` annotations on `WsServerMsg`, `ApiError`, transfer types, activity types. Generated `.ts` files replace hand-maintained type duplicates in the web client; bindings regenerate on `cargo test export_bindings`.
- **Transfer event observability** — `gawdxfer` transfers now log `transfer_start` and `transfer_complete` to the activity journal with structured detail (transfer_id, direction, filename, file_size, total_chunks). Web client subscribes to `gx.progress` and `gx.complete` via new `onTransferProgress`/`onTransferComplete` hooks on `WsClient`.

#### Fixed

- **`util::append_rotating` CI test race** — switched from `tokio::fs` to `spawn_blocking` + `std::fs` with explicit `flush()`. The tokio async-file `Drop` schedules close on the blocking pool; readers racing the close occasionally observed an empty file on fast filesystems (caught by CI).
- **LTE watchdog no longer condemns a healthy bearer on AT `NOCONN`** — on the EC25 in QMI raw-IP mode, `AT+QENG="servingcell"` reports `NOCONN` even while a live bearer carries traffic. `diagnose()` now decides the data path from kernel truth (interface IPv4 + interface-bound reachability ping) instead of the serving-cell field: no IPv4 → recoverable `RegisteredNoData`; IPv4 + relay reachable → `RelayProblem` (modem untouched); IPv4 + unreachable → `InternetUnreachable` (diagnosed, not actionable). Prevents a spurious interface-restart/USB-cycle escalation — important now that the tunnel can ride a non-LTE WAN, where a tunnel drop no longer implies an LTE fault.
- **Truthful `connection_state`** — the LTE poller reports `CONNECT` when the interface has an IPv4 (bearer up), overriding the unreliable AT idle states (`NOCONN`/`LIMSRV`/`SEARCH`).
- **`band`/`operator` no longer read null in deep idle** — `AT+QNWINFO`/`AT+COPS?` go dark when the EC25 idles, but the QENG serving cell (already polled every cycle) still reports the `freq_band` and PLMN while camped. `band` now falls back to `B{freq_band}` and `operator` to a PLMN→name lookup (raw PLMN when unknown). No extra AT polling — purely derived from data already fetched.

### mcp-sctl v0.5.0

#### Changed

- Unified package version with the sctl 0.5.0 release; consumes the unified `ApiError` shape via shared types.

### sctlin (web) v0.5.0

#### Added

- **Hacker theme** — `web/src/lib/styles/theme.css` overrides gawdux CSS variables with sctlin's terminal palette (deep neutrals, phosphor accents). Imported after `gawdux/styles/tokens.css` in `app.css`.
- **gawdux 0.2.0 adoption** — `DarkModeToggle`, `PageFeedback`, `ListPageScaffold` + `TableContainer` + `PageActionBar` from gawdux primitives. Replaces local `ToastContainer` and refactors `ServerDashboard` onto the shared scaffold.
- **Generated TS types** — replaces hand-maintained `WsServerMsg`/`ApiError`/`ActivityType` shapes with bindings emitted from the Rust server.
- **`onTransferProgress` / `onTransferComplete` hooks** on `WsClient` for `gx.*` event subscription.

#### Changed

- **gawdux pin** — `package.json` now pins gawdux to commit `56ef7fa` (v0.2.0) instead of a floating GitHub URL; installs are deterministic.
- **Utility dedupe** — `moduleToMenuItem`, `buildGroupItems`, and related helpers now imported from `gawdux/utils` instead of duplicated in `+page.svelte`.

### gawdux v0.2.0 (consumed by sctlin)

#### Added

- **CSS variable theming layer** — `tokens.css` consumes `--gawdux-*` custom properties with SIMS-palette defaults (existing consumers unchanged). New `theme.css` declares the defaults and is the override surface for downstream consumers.
- **`className` forwarding** on every primitive — consumers can override styles without specificity wars.

## [0.4.0] - 2026-05-21

### sctl (server) v0.4.0

#### Added

- **Playbook REST API** — dedicated `/api/playbooks` CRUD endpoints with server-side YAML frontmatter validation.
  - `GET /api/playbooks` — list playbooks with name, description, params.
  - `GET /api/playbooks/:name` — get full playbook detail (metadata, params, script, raw content).
  - `PUT /api/playbooks/:name` — create/update with server-side validation.
  - `DELETE /api/playbooks/:name` — delete playbook.
- **Playbook activity types** — `PlaybookList`, `PlaybookRead`, `PlaybookWrite`, `PlaybookDelete` in activity journal.
- **Tunnel proxy** — playbook endpoints proxied through relay at `/d/{serial}/api/playbooks*`.
- **Tunnel client** — handles `tunnel.playbooks.*` messages for proxied playbook operations.
- **Config** — added `playbooks_dir` setting (default: `/etc/sctl/playbooks`).
- **Reverse tunnel** — built-in relay for CGNAT devices. Any sctl instance can act as a relay; devices connect outbound via WebSocket and clients reach them through standard API URLs (`/d/{serial}/api/*`).
- **AI status tracking** — `session.allow_ai`, `session.ai_status`, and broadcast events for real-time AI/human collaboration UI.
- **Session rename** — `session.rename` message with broadcast to all connected clients.
- **TLS via rustls** — switched from native-tls to rustls for TLS support.
- **Tunnel reliability** — drain pending requests on disconnect, heartbeat sweep, backpressure, structured logging.
- **GPS location tracking** — `[gps]` config section, `GET /api/gps` endpoint, GPS summary in `/api/health`, GPS data in `/api/info`, `gps.fix` WebSocket broadcast.
- **LTE signal monitoring** — `[lte]` config section, signal quality and modem info in `/api/info`, `lte.signal` WebSocket broadcast.
- **Shared AT command infrastructure** — `modem.rs` with per-device serial port mutex for GPS and LTE to share the modem safely.
- **Activity REST endpoints** — `GET /api/activity` with filtering (since_id, limit, activity_type, source, session_id), `GET /api/activity/{id}/result` for cached exec results.
- **File delete endpoint** — `DELETE /api/files` with path validation and permission checks.
- **REST session management** — `GET /api/sessions`, `DELETE /api/sessions/{id}`, `PATCH /api/sessions/{id}` (rename, AI toggle), `POST /api/sessions/{id}/signal`, `GET /api/shells`.
- **Enhanced `/api/health`** — includes `sessions` count, conditional `tunnel` object with full metrics (messages, RTT, events), conditional `gps` summary.
- **Enhanced `/api/info`** — includes conditional `tunnel` status, `gps` fix data, `lte` signal + modem info.
- **Tunnel `bind_address`** — bind outbound WS to a specific interface or IP for LTE failover.
- **Tunnel resilience** — flap detection (3 connections <30s triggers 60s backoff), channel-based WS sink (replaces mutex), TunnelStats with atomics, pong RTT tracking with median/p95, writer exit detection via oneshot, subscriber task reaping, panic boundaries on spawned handlers.
- **Activity logging for tunnel exec** — `_source` forwarding from proxied requests.
- **New tunnel proxy endpoints** — file delete, activity, exec results, sessions, shells, playbooks, GPS at `/d/{serial}/api/*`.
- **Library crate refactoring** — `lib.rs`, `state.rs` for shared types.

### mcp-sctl v0.2.0

#### Added

- **Playbook REST methods** — `list_playbooks()`, `get_playbook()`, `put_playbook()`, `delete_playbook()` on `SctlClient`.
- **API-first playbook loading** — uses `/api/playbooks` endpoint when available, falls back to file-based approach for older servers.
- **AI status auto-management** — MCP proxy auto-sets `working=true` before session commands (activity=write for exec/send, activity=read for read). Auto-cleared by server after 60s inactivity.
- **Session auto-routing** — sessions automatically routed to the correct device.
- **Config version 2** — `config_version` bumped to 2. Extra metadata fields (`host`, `serial`, `arch`, `sctl_version`, `added_at`) are accepted and ignored by mcp-sctl, used by `rundev.sh device` commands.
- **`device_gps` tool** — GPS location data (fix, history, status) from devices with `[gps]` configured.
- **`device_file_delete` tool** — delete files on a device.
- **`device_activity` tool** — read the activity log with since_id/limit filtering.
- **Chunked file upload** — auto-switches to chunked upload for files >2 MB via gawdxfer STP.

### sctlin (web) v0.2.0

#### Added

- **HistoryViewer** — full-panel activity viewer with type/source filter chips, text search, multi-expand, load-more pagination.
- **PlaybookList** — playbook browser with name, description, param count badge, select/delete/create/refresh actions.
- **PlaybookViewer** — playbook detail view with metadata header, parameter table, script block, execute/edit buttons.
- **PlaybookExecutor** — parameter form with auto-populated defaults, live script preview, execution output display.
- **Widgets** — new `sctlin/widgets` export path with self-contained components:
  - `TerminalWidget` — wraps `TerminalContainer` with simplified config.
  - `DeviceStatusWidget` — device info with polling, loading/error states.
  - `ActivityWidget` — activity feed with REST fetch + real-time WebSocket updates.
  - `PlaybookWidget` — playbook browser + viewer + executor with REST client.
- **REST client** — added `getHealth()`, `listPlaybooks()`, `getPlaybook()`, `putPlaybook()`, `deletePlaybook()`.
- **Types** — `HistoryFilter`, `PlaybookParam`, `PlaybookSummary`, `PlaybookDetail`, `DeviceConnectionConfig`.
- **playbook-parser.ts** — client-side playbook frontmatter parsing, script rendering, name validation.
- **Vitest** — test infrastructure with `@testing-library/svelte`.
- **LTE signal panel** — bars indicator, operator, band, RSRP/SINR metrics in ServerDashboard.
- **GPS status panel** — coordinates, satellites, fix age in ServerDashboard.
- **Network interface filter** — handles wwan0/UNKNOWN operstate correctly.

#### Fixed

- Exported 13 previously missing WS message types from barrel files.
- Moved `flowbite-svelte`, `flowbite-svelte-icons`, `gawdux` to `devDependencies`.
- Removed `@sveltejs/kit` from `peerDependencies` (library is pure Svelte 5).
- Removed `gawdux` dependency from `ServerPanel.svelte` (inlined flyout as positioned div).

### rundev.sh

#### Added

- **Device management** — `device add`, `device rm`, `device ls`, `device deploy`, `device upgrade` subcommands for discovering, deploying, and managing physical devices.
- **Enhanced tunnel mode** — `rundev.sh tunnel` connects all configured physical devices via SSH tunnel, not just a local client. Cleanup on Ctrl+C restores all devices to normal operation.
- **Shared helpers** — `wait_for_health`, `start_web_dev_server`, config helpers (`cfg_get`, `cfg_device_get`, etc.), architecture mapping.
- **Architecture auto-detection** — SSH probe discovers device arch and maps to cross-compile target (`riscv64`, `armv7l`, `aarch64`, `x86_64`).

#### Fixed

- **Tunnel devices API auth** — `do_status` and `do_tunnel` now use `?token=` query param instead of incorrect `Authorization: Bearer` header for the relay's device list endpoint.

## [0.3.0] - 2026-02-06

### sctl (server)

#### Added

- **PTY support** — `session.start` accepts `pty: true` for full terminal emulation with ANSI escape codes, cursor movement, colors, and interactive TUI programs.
- **Session resize** — `session.resize` message to change PTY terminal dimensions (rows/cols).
- **Output journaling** — optional disk-backed persistence for session output, enabling crash recovery of persistent sessions. Configurable max age for automatic cleanup.
- **Session list** — `session.list` message to enumerate active sessions with status.

### mcp-sctl (MCP proxy) — initial release

#### Added

- **Device tools** (HTTP): `device_list`, `device_health`, `device_info`, `device_exec`, `device_exec_batch`, `device_file_read`, `device_file_write`.
- **Session tools** (WebSocket): `session_start`, `session_exec`, `session_send`, `session_read`, `session_signal`, `session_kill`, `session_attach`, `session_resize`, `session_exec_wait`, `session_list`.
- **Multi-device support** — JSON config with named devices and per-device API keys.
- **Local output buffering** — session output cached in-process for zero-latency reads.
- **Auto-reconnect** — WebSocket disconnects trigger exponential backoff reconnect with sequence-based re-attach. No output lost.
- **Playbook discovery** — device-stored markdown playbooks automatically exposed as dynamic MCP tools (`pb_*`).
- **`session_exec_wait`** — execute a command and wait for completion in a single call using marker-based detection.
- **Claude Code integration** — `rundev.sh` for one-command development environment setup.

## [0.2.0] - 2026-02-06

### sctl (server)

#### Added

- **Persistent sessions** — `session.start` gains `persistent: true` flag. Persistent sessions survive WebSocket disconnects; output keeps buffering for later re-attach.
- **Session re-attach** — `session.attach` message. Clients send `session_id` + `since` (last seen seq), server replays missed output from the ring buffer.
- **Process group signals** — `session.signal` message. Sessions spawned with `setpgid(0, 0)`, signals sent to `-pgid` reach the entire process tree (real Ctrl-C).
- **Buffer-backed sessions** — output goes to `OutputBuffer` ring buffer (configurable, default 1000 entries) instead of being coupled to the WebSocket.
- **Sequenced output** — `session.stdout`, `session.stderr`, `session.system` include `seq` and `timestamp_ms` for reliable ordering and catch-up.
- **Config** — `session_buffer_size` and `detach_timeout` settings.

#### Changed

- Session I/O decoupled from WebSocket — output goes to buffer, subscriber task forwards to WS.
- Non-persistent sessions killed on WS disconnect (backward compatible). Persistent sessions detached.
- Sweep task cleans up detached persistent sessions past `detach_timeout`.

## [0.1.0] - 2026-02-05

### sctl (server)

#### Added

- **HTTP API**: health, system info, command execution (single + batch), file read/write with symlink detection.
- **WebSocket API**: interactive shell sessions with start/kill, exec, stdin, streaming stdout/stderr, exit notification, ping/pong, request_id correlation.
- **Authentication**: pre-shared API key with constant-time comparison, Bearer header for HTTP, query param for WebSocket.
- **Configuration**: TOML file with environment variable overrides.
- **Resource limits**: max_sessions, session_timeout, exec_timeout_ms, max_batch_size, max_file_size.
- **Security**: path traversal prevention, kill_on_drop, TOCTOU-safe session creation, pipe deadlock prevention, atomic file writes.
- **Graceful shutdown**: SIGINT/SIGTERM handling, clean session teardown.
- **OpenWrt deployment**: procd init script, ARM cross-compilation via `cross`, Makefile deploy target.
