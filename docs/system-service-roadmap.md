# Roadmap: privileged helper for silent installs (next release)

Goal for the next release: a user who installs ArtCraft Launcher via its MSI never sees a
UAC prompt again for installing or updating any Craft App. Portable/dev builds keep the
current prompted behaviour.

## Phase 0 — Build & CI (prerequisite)

1. Add `apps/artcraft-launcher-helper` to the release build matrix (Windows x64/ARM64).
2. Produce a signed helper binary alongside the launcher MSI.
3. Add a smoke test that starts the helper in foreground mode and runs a Ping round-trip.

Acceptance: `cargo build -p artcraft-launcher-helper` succeeds in CI; artifact published.

## Phase 1 — Installer integration (Windows)

1. WiX: add `ServiceInstall`/`ServiceControl` for `ArtCraftLauncherService`, auto-start, LocalSystem.
2. Install helper binary to `C:\Program Files\ArtCraft Launcher\artcraft-launcher-helper.exe`.
3. Create the pipe/TCP endpoint ACL (localhost only; document that the helper binds 127.0.0.1:47414).
4. On uninstall, stop and remove the service before removing files.
5. Add a first-run check in the launcher: if `silent_installs` is false, show a one-time hint
   offering to install the helper (launches the installer elevated once).

Acceptance: fresh MSI install → service running → `Capabilities.silent_installs == true` with no manual steps.

## Phase 2 — Functional completeness

1. Implement `HelperClient::uninstall` end-to-end (detect product codes in helper, run msiexec /x).
2. Wire `update_launcher` to delegate to the helper and restart the UI afterwards.
3. Add cancel support to helper operations (Stop flag plumbed over IPC).
4. Persist a small auth token in `%PROGRAMDATA%\ArtCraft Launcher\helper.token` (readable by the
   installing user and SYSTEM) and require it on every request; reject anonymous clients.

Acceptance: uninstall and self-update are silent when the helper is present; cancellation works.

## Phase 3 — Security review

1. Allow-list validation in helper: only known app ids, verified release assets, checksums.
2. No shell interpolation; typed argument vectors only (already the case).
3. Audit logging of every privileged operation (caller, app, version, result) to
   `%PROGRAMDATA%\ArtCraft Launcher\helper.log`.
4. Threat-model review of the localhost endpoint and token storage.

Acceptance: security review signed off; no critical findings open.

## Phase 4 — Signing & notarization

1. Sign the helper binary with the project's code-signing certificate (Windows).
2. (macOS) Implement the privileged helper via `SMJobBless` with matching Team ID.
3. (Linux) Provide a systemd unit + D-Bus policy package.

Acceptance: Windows SmartScreen no longer warns; macOS Gatekeeper accepts the helper.

## Phase 5 — Testing

1. Clean-VM install test: install MSI as admin, reboot, install an app as standard user,
   assert no UAC dialog (UI automation / manual checklist).
2. Fallback test: uninstall helper, assert prompted path still works.
3. Regression: existing `crates/native` and `crates/core` tests still pass.

Acceptance: documented test checklist green on Windows x64.

## Out of scope for this release

- macOS/Linux silent installs (Windows only this release; others keep pkexec/polkit prompts).
- Running the UI itself elevated.
- Installing arbitrary software outside the catalog.

## Tracking

- Issue #2 (this work).
- Design: `docs/system-service.md`.
- Implementation scaffold: `apps/artcraft-launcher-helper/`, `crates/native/src/helper.rs`.
