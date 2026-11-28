# Running ArtCraft Launcher as a privileged helper (no per-update UAC)

Status: design note (not yet implemented). Tracks the request to make installs/updates
into protected locations (Windows `C:\Program Files`, macOS `/Applications`, Linux
system prefixes) happen without a UAC/polkit prompt for every operation, like Adobe
Creative Cloud: one privileged install of the launcher, then silent updates afterwards.

## Problem

Today the launcher is an ordinary user-mode process. On Windows it drives MSI installs
with `msiexec /i ... /passive` (`crates/native/src/install.rs`, `windows::run_msi`),
which triggers a UAC consent prompt for every per-machine install because the calling
process is not elevated. Linux uses `pkexec` per operation; macOS writes into
`/Applications` and falls back to `~/Applications` when it cannot. The result is a
prompt for every single app update, which is the friction this design removes.

## Goal

- Administrator privileges are required **once**, at install time of the launcher
  itself.
- Afterwards, installing/updating/uninstalling Craft Apps into protected locations
  happens **silently** for a normal user.
- The launcher's own self-update (`crates/native/src/self_update.rs`) is silent too.
- If the privileged helper is absent (portable zip, dev build, unsupported OS), the
  launcher keeps today's behaviour: prompt per operation. No regression.

## Approach: split into user UI + privileged helper

Do **not** run the whole UI elevated (bad UX, breaks drag-and-drop, file associations,
and the tray). Instead, keep the existing user-mode launcher as the UI and add a small
privileged helper that performs only the privileged steps, reached over authenticated
IPC.

```
+----------------------+        IPC (named pipe / socket)        +---------------------------+
| User-mode launcher   |  <---------------------------------->  | Privileged helper service  |
| (egui UI, tray,      |   install / update / uninstall /       | (Windows service,          |
|  standard user)      |   self-update requests + progress      |  systemd unit, or          |
+----------------------+                                        |  macOS privileged helper)  |
                                                               | runs as SYSTEM / root      |
                                                               +---------------------------+
```

The helper is the only component with write access to protected prefixes. It validates
every request against the published catalog before acting, so a compromised UI cannot
make it install arbitrary software.

## Platform specifics

### Windows (primary target of the request)

- Add a Windows service `ArtCraftLauncherService`, registered by the installer (WiX
  `ServiceInstall`/`ServiceControl`), running as `LocalSystem`, auto-start.
- IPC over a named pipe `\\.\pipe\ArtCraftLauncher` with an SDDL DACL that allows only
  `SYSTEM` and the interactive user (or the `Users` group narrowed to the installing
  account). The service impersonates the client to identify the caller, then performs
  file/MSI work as `SYSTEM`.
- The service hosts the download + verify + install logic currently in
  `crates/native/src/install.rs` and `self_update.rs`, writing into
  `C:\ProgramData\ArtCraft Launcher\` (cache) and `C:\Program Files\<App>` (target).
- MSI runs become `msiexec /i <msi> /qn /norestart` invoked by the service: because
  the caller is already `SYSTEM`, no UAC prompt appears (`windows::run_msi` path).
- Self-update: the service replaces the launcher's own MSI/portable files and restarts
  the user app.
- Launching apps does not need elevation (binaries in `Program Files` are runnable by
  users), so the user-mode launcher keeps starting them via `process::launch_binary`.

### macOS

Use Apple's canonical mechanism: a **privileged helper tool** installed in
`/Library/PrivilegedHelperTools/` via `SMJobBless` (or the modern
`SMAppService`/`SMJobBless` successor). This requires the helper and the app to be
code-signed with the same Team ID and is the same pattern Adobe uses on macOS. The
helper runs as root and exposes an XPC service.

### Linux

A **systemd system unit** (`artcraft-launcher.service`) plus a D-Bus policy that
lets the `users` group call the helper's methods. The helper runs as root and performs
`apt`/`dnf`/`rpm` installs. `pkexec` remains the fallback when the unit is not
installed.

## Rust implementation sketch

1. New crate `artcraft-launcher-helper` (Windows service / Unix daemon) reusing
   `artcraft-launcher-native`'s `install`, `http`, `detect` modules. The desktop
   crate depends on it only behind `cfg`.
2. Shared IPC protocol crate `artcraft-launcher-ipc` with request/response enums and
   a progress channel (download bytes, phase).
3. `NativeBackend` gains a `helper: Option<HelperClient>`:
   - On startup, probe the pipe/socket. If present, set `helper = Some(...)`.
   - `start_job` delegates `install::install` / `uninstall` to the helper when
     present, streaming progress events back into the existing `Event::Progress` flow.
   - `update_launcher` delegates to the helper too.
   - When absent, keep the current code paths (UAC/pkexec prompts).
4. Capability flag: `Capabilities` gets `silent_installs: bool` so the UI can show
   "managed by service" vs "will ask for permission".
5. Installer (MSI) changes: register the service, set ACLs, install the helper
   binary beside the launcher.

Minimal Windows service skeleton (illustrative):

```rust
// crates/artcraft-launcher-helper/src/windows_service.rs
use windows_service::{define_windows_service, service_dispatcher};

define_windows_service!(ffi_service_main, service_main);

fn service_main(_arguments: Vec<OsString>) {
    // 1. register control handler (stop)
    // 2. report SERVICE_RUNNING
    // 3. bind named pipe \\.\pipe\ArtCraftLauncher
    // 4. loop: accept client, impersonate, validate request, run install, stream progress
}
```

## Security requirements (must hold before shipping)

- **Allow-list, not pass-through:** the helper accepts only known app ids, verified
  release assets, and checksums from the catalog; it never runs arbitrary commands or
  installs arbitrary URLs.
- **No shell interpolation:** reuse the existing typed `msiexec`/`apt` argument
  vectors; never build a command string from client input.
- **Authentication:** Windows pipe impersonation / macOS XPC entitlements / Linux
  D-Bus UID checks. Reject anonymous clients.
- **Least privilege for the UI:** the UI never gains elevation; only the helper does.
- **Signing:** helper binary must be signed (and on macOS notarized) so the OS trusts
  the privileged registration.
- **Audit logging:** log every privileged operation with caller, app, version, result.

## Fallback and detection

- `NativeBackend::new` probes for the helper; if it is not reachable within a short
  timeout, `helper = None` and the launcher behaves exactly as today.
- Portable mode (`portable.txt`) and dev builds never use the helper, so developers
  and portable users are unaffected.
- A health check endpoint in the helper lets the UI distinguish "not installed" from
  "installed but crashed".

## Risks / open questions

- Windows service installation and ACL setup in the MSI is non-trivial and must be
  tested on clean VMs.
- macOS `SMJobBless` requires Apple Developer ID signing + notarization, which the
  project may not have yet (early alpha).
- A privileged helper is a high-value attack target; it needs a security review
  before release and ideally a separate, smaller codebase with minimal dependencies.
- Cross-platform parity: Linux/macOS equivalents are larger efforts; Windows is the
  immediate ask (UAC).

## Acceptance criteria

1. With the launcher installed by its MSI, a non-admin user can install and update a
   Craft App into `C:\Program Files` with **no UAC prompt**.
2. The same operations still work (with prompts) when the helper is not installed.
3. The helper is registered and unregistered cleanly by the installer.
4. All existing tests in `crates/native` and `crates/core` still pass.
