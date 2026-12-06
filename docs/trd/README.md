# Technical requirements documents

A TRD says what to build, in which files, and how it is accepted: the implementation counterpart of an ADR. `TRD-N-slug.md`, numbered without padding. Status `Planned` → `Implemented (<date>)`, flipped in the same change that ships it, with the verification it actually ran. A TRD names the ADR it implements; an ADR names the TRD that realizes it.

| TRD | Title | Implements | Status |
|---|---|---|---|
| [TRD-1](TRD-1-release-integrity-guard.md) | Release integrity guard | [ADR-001](../adr/001-an-artifact-carries-the-version-its-manifest-names.md) | Implemented (2026-10-01) |
| [TRD-2](TRD-2-ramboot-on-loader-run-units-and-cache-staging.md) | Ramboot on loader-run units and cache staging | [ADR-002](../adr/002-flash-constrained-units-boot-from-the-relays-mirror.md) | Planned |
| [TRD-3](TRD-3-managed-relay-upgrade.md) | Managed relay upgrade | [ADR-003](../adr/003-the-relay-upgrades-itself-through-the-managed-path-last.md) | Implemented (2026-10-01) |
| [TRD-4](TRD-4-relay-route-ownership-bench-and-rollout.md) | Relay route ownership bench and rollout | [ADR-004](../adr/004-relay-route-ownership-on-units-with-a-wireguard-pin.md) | Planned |
| [TRD-5](TRD-5-mwan3-verdict-in-net-state.md) | mwan3's verdict in net.state | [ADR-005](../adr/005-the-agent-reports-the-units-own-uplink-verdict.md) | Implemented (2026-10-05) |
| [TRD-6](TRD-6-sctl-net-tools.md) | sctl net tools | [ADR-006](../adr/006-the-agent-carries-its-own-network-tools.md) | Implemented (2026-10-08) |
| [TRD-8](TRD-8-we826-guarded-move-to-the-current-ramboot-layout.md) | WE826 guarded move to the current ramboot layout | [ADR-002](../adr/002-flash-constrained-units-boot-from-the-relays-mirror.md) | Implemented (2026-10-10) |
| [TRD-9](TRD-9-release-0-6-12.md) | Release 0.6.12 | [ADR-010](../adr/010-a-quiet-agent-proves-it-is-checking.md), [ADR-011](../adr/011-file-reads-read-what-is-there-and-refuse-secrets-and-devices.md), [ADR-012](../adr/012-net-tools-send-only-on-the-lan-to-the-device-expected.md), [ADR-013](../adr/013-a-session-starts-closed-to-ai-clients.md) | Implemented (2026-11-19) |
| [TRD-10](TRD-10-the-agents-own-restart.md) | The agent's own restart | [ADR-014](../adr/014-the-agent-restarts-itself-through-one-authenticated-route.md) | Planned |
| [TRD-11](TRD-11-release-0-6-14.md) | Release 0.6.14 | [ADR-014](../adr/014-the-agent-restarts-itself-through-one-authenticated-route.md) through [TRD-10](TRD-10-the-agents-own-restart.md); riders under [ADR-011](../adr/011-file-reads-read-what-is-there-and-refuse-secrets-and-devices.md) | Planned |
| [TRD-12](TRD-12-sctl-obd.md) | `sctl obd`, an OBD-II adapter read through usbfs | [ADR-015](../adr/015-the-agent-reads-a-vehicles-obd-through-a-usb-adapter-it-drives-itself.md) | Planned |
| [TRD-13](TRD-13-the-vehicle-reader-release-0-6-15.md) | The vehicle reader, release 0.6.15 | [ADR-016](../adr/016-the-vehicle-reader-is-a-module-that-never-transmits-on-a-bus-it-has-not-identified.md); the `ramboot` staging and restart fixes owed to [TRD-2](TRD-2-ramboot-on-loader-run-units-and-cache-staging.md) and [TRD-10](TRD-10-the-agents-own-restart.md) | Planned |
