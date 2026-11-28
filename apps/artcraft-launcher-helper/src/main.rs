//! ArtCraft Launcher privileged helper.
//!
//! Runs as a system service (Windows) / daemon (Unix) with elevated privileges and
//! performs installs/updates/uninstalls on behalf of the (unprivileged) launcher UI
//! over a TCP loopback channel. See crates/native/src/helper.rs for the protocol.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use artcraft_launcher_core::CraftApp;
use artcraft_launcher_native::helper::{self as helper_mod, HelperProgress, HelperReply, HelperRequest, Wire};
use artcraft_launcher_native::http::{Http, Stop};
use artcraft_launcher_native::install::{self, Job};
use artcraft_launcher_native::paths::Paths;

use std::sync::LazyLock;
static CANCELS: LazyLock<Mutex<HashMap<String, Arc<Stop>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn helper_token() -> Option<String> {
    helper_mod::helper_token()
}

fn log_op(op: &str, detail: &str) {
    let line = format!("{} {} {}\n", chrono_now(), op, detail);
    if let Some(pd) = std::env::var_os("PROGRAMDATA") {
        let dir = std::path::PathBuf::from(pd).join("ArtCraft Launcher");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("helper.log")).and_then(|mut f| {
            use std::io::Write;
            f.write_all(line.as_bytes())
        });
    }
    eprintln!("{}", line.trim());
}

fn chrono_now() -> String {
    // Avoid extra crate; use SystemTime.
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    secs.to_string()
}

const PORT: u16 = 47414;

#[cfg(windows)]
mod svc {
    use std::ffi::OsString;
    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::service_dispatcher;

    pub fn run() {
        let _ = service_dispatcher::start("ArtCraftLauncherService", ffi_service_main);
    }

    windows_service::define_windows_service!(ffi_service_main, service_main);

    fn service_main(_arguments: Vec<OsString>) {
        let event_handler = move |control| -> ServiceControlHandlerResult {
            match control {
                ServiceControl::Stop => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            }
        };
        let status_handle = match service_control_handler::register("ArtCraftLauncherService", event_handler) {
            Ok(h) => h,
            Err(_) => return,
        };
        let _ = status_handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Running,
            controls_accepted: ServiceControlAccept::STOP,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: std::time::Duration::default(),
            process_id: None,
        });
        super::run_server();
    }
}

fn main() {
    env_logger::init();
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--install-service") {
        install_service();
        return;
    }
    if args.iter().any(|a| a == "--uninstall-service") {
        uninstall_service();
        return;
    }
    if args.iter().any(|a| a == "--service") {
        #[cfg(windows)]
        {
            svc::run();
            return;
        }
    }
    // Default: run the server in the foreground (also for testing).
    run_server();
}

fn run_server() {
    let listener = match TcpListener::bind(("127.0.0.1", PORT)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("could not bind helper port {PORT}: {e}");
            return;
        }
    };
    log::info!("artcraft-launcher-helper listening on 127.0.0.1:{PORT}");
    for stream in listener.incoming().flatten() {
        thread::spawn(move || handle_client(stream));
    }
}

fn handle_client(stream: TcpStream) {
    let mut writer = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let server_token = helper_token();
    let mut authorized = server_token.is_none();
    let reader = BufReader::new(stream);
    for line in reader.lines().flatten() {
        let msg: Wire = match serde_json::from_str(line.trim()) {
            Ok(m) => m,
            Err(_) => continue,
        };
        match msg {
            Wire::Token(t) => {
                if let Some(s) = &server_token {
                    authorized = t.as_deref() == Some(s.as_str());
                } else {
                    authorized = true;
                }
            }
            Wire::Request(req) => {
                if server_token.is_some() && !authorized {
                    let reply = HelperReply::Failed { error: "unauthorized".into() };
                    let mut out = serde_json::to_string(&Wire::Reply(reply)).unwrap_or_default();
                    out.push('\n');
                    let _ = writer.write_all(out.as_bytes());
                    let _ = writer.flush();
                    continue;
                }
                let reply = handle_request(req, &mut writer);
                let mut out = serde_json::to_string(&Wire::Reply(reply)).unwrap_or_default();
                out.push('\n');
                let _ = writer.write_all(out.as_bytes());
                let _ = writer.flush();
            }
            _ => {}
        }
    }
}

fn handle_request(req: HelperRequest, writer: &mut TcpStream) -> HelperReply {
    match req {
        HelperRequest::Ping => HelperReply::Pong,
        HelperRequest::Install { app, version, asset_url, sha256 } => {
            if CraftApp::by_id(&app).is_none() {
                return HelperReply::Failed { error: format!("unknown app {app}") };
            }
            if !asset_url.starts_with("https://") {
                return HelperReply::Failed { error: "asset url must be https".into() };
            }
            log_op("install", &format!("{app} {version} {asset_url}"));
            do_install(&app, &version, &asset_url, sha256, writer)
        }
        HelperRequest::Uninstall { app } => do_uninstall(&app),
        HelperRequest::Cancel { app } => {
            let map = CANCELS.lock().unwrap();
            if let Some(stop) = map.get(&app) {
                stop.cancel();
            }
            HelperReply::Finished { message: format!("cancel requested for {app}") }
        }
        HelperRequest::UpdateLauncher { version, asset_url, sha256 } => {
            if !asset_url.starts_with("https://") {
                return HelperReply::Failed { error: "asset url must be https".into() };
            }
            log_op("update-launcher", &format!("{version} {asset_url}"));
            do_update_launcher(&version, &asset_url, sha256, writer)
        }
    }
}

fn do_install(app: &str, version: &str, asset_url: &str, sha256: Option<String>, writer: &mut TcpStream) -> HelperReply {
    let Some(def) = CraftApp::by_id(app) else {
        return HelperReply::Failed { error: format!("unknown app {app}") };
    };
    let paths = Paths::under_root_or_default();
    let http = match Http::new() {
        Ok(h) => h,
        Err(e) => return HelperReply::Failed { error: format!("https unavailable: {e}") },
    };
    let asset = artcraft_launcher_core::release::Asset {
        name: asset_url.rsplit('/').next().unwrap_or("installer.msi").to_string(),
        size: 0,
        url: asset_url.to_string(),
        sha256,
    };
    let release = artcraft_launcher_core::release::Release::default();
    let stop = std::sync::Arc::new(artcraft_launcher_native::http::Stop::default());
    if let Ok(mut m) = CANCELS.lock() {
        m.insert(app.to_string(), stop.clone());
    }
    let mut phase = |p: artcraft_launcher_core::protocol::JobPhase| {
        let hp = match p {
            artcraft_launcher_core::protocol::JobPhase::Downloading { done, total } => HelperProgress::Downloading { done, total },
            artcraft_launcher_core::protocol::JobPhase::Reconnecting { done, total } => HelperProgress::Reconnecting { done, total },
            artcraft_launcher_core::protocol::JobPhase::Verifying => HelperProgress::Verifying,
            artcraft_launcher_core::protocol::JobPhase::Installing => HelperProgress::Installing,
            artcraft_launcher_core::protocol::JobPhase::Removing => HelperProgress::Removing,
        };
        let mut out = serde_json::to_string(&Wire::Progress(hp)).unwrap_or_default();
        out.push('\n');
        let _ = writer.write_all(out.as_bytes());
        let _ = writer.flush();
    };
    let mut job = Job { http: &http, paths: &paths, stop: stop.as_ref(), phase: &mut phase };
    let result = match install::install(&def, &release, &asset, artcraft_launcher_core::PackageKind::Msi, None, &mut job) {
        Ok(_) => {
            log_op("install-ok", app);
            HelperReply::Finished { message: format!("{app} installed/updated") }
        }
        Err(e) => {
            log_op("install-fail", &format!("{app}: {e}"));
            HelperReply::Failed { error: e }
        }
    };
    if let Ok(mut m) = CANCELS.lock() {
        m.remove(app);
    }
    result
}

fn do_update_launcher(version: &str, asset_url: &str, sha256: Option<String>, writer: &mut TcpStream) -> HelperReply {
    let paths = Paths::under_root_or_default();
    let http = match Http::new() {
        Ok(h) => h,
        Err(e) => return HelperReply::Failed { error: format!("https unavailable: {e}") },
    };
    let name = asset_url.rsplit('/').next().unwrap_or("artcraft-launcher.msi").to_string();
    let asset = artcraft_launcher_core::release::Asset {
        name: name.clone(),
        size: 0,
        url: asset_url.to_string(),
        sha256,
    };
    let release = artcraft_launcher_core::release::Release::default();
    // We don't have a CraftApp for the launcher; download directly.
    let dest = paths.downloads().join(&name);
    let mut phase = |p: artcraft_launcher_core::protocol::JobPhase| {
        let hp = match p {
            artcraft_launcher_core::protocol::JobPhase::Downloading { done, total } => HelperProgress::Downloading { done, total },
            artcraft_launcher_core::protocol::JobPhase::Reconnecting { done, total } => HelperProgress::Reconnecting { done, total },
            artcraft_launcher_core::protocol::JobPhase::Verifying => HelperProgress::Verifying,
            artcraft_launcher_core::protocol::JobPhase::Installing => HelperProgress::Installing,
            artcraft_launcher_core::protocol::JobPhase::Removing => HelperProgress::Removing,
        };
        let mut out = serde_json::to_string(&Wire::Progress(hp)).unwrap_or_default();
        out.push('\n');
        let _ = writer.write_all(out.as_bytes());
        let _ = writer.flush();
    };
    let stop = artcraft_launcher_native::http::Stop::default();
    let mut job = Job { http: &http, paths: &paths, stop: &stop, phase: &mut phase };
    let (file, _verified) = match install::download(&release, &asset, &mut job) {
        Ok(x) => x,
        Err(e) => return HelperReply::Failed { error: e },
    };
    phase(artcraft_launcher_core::protocol::JobPhase::Installing);
    // Run msiexec.
    let msiexec = std::env::var_os("SystemRoot")
        .map_or_else(|| std::path::PathBuf::from(r"C:\Windows"), std::path::PathBuf::from)
        .join(r"System32\msiexec.exe");
    let status = std::process::Command::new(msiexec)
        .arg("/i")
        .arg(&file)
        .args(["/passive", "/norestart"])
        .status();
    let _ = std::fs::remove_file(&file);
    match status {
        Ok(s) if s.success() => HelperReply::Finished { message: format!("launcher updated to {version}") },
        Ok(s) => HelperReply::Failed { error: format!("msiexec exited with {s}") },
        Err(e) => HelperReply::Failed { error: format!("couldn't start msiexec: {e}") },
    }
}

fn do_uninstall(app: &str) -> HelperReply {
    let Some(def) = CraftApp::by_id(app) else {
        return HelperReply::Failed { error: format!("unknown app {app}") };
    };
    let installs = artcraft_launcher_native::detect::windows::msi_installs(def);
    if installs.is_empty() {
        return HelperReply::Failed { error: format!("{} isn't registered with the Windows Installer", def.name) };
    }
    let msiexec = std::env::var_os("SystemRoot")
        .map_or_else(|| std::path::PathBuf::from(r"C:\Windows"), std::path::PathBuf::from)
        .join(r"System32\msiexec.exe");
    for m in installs {
        let status = std::process::Command::new(&msiexec)
            .args(["/x", &m.product_code, "/passive", "/norestart"])
            .status();
        match status {
            Ok(s) if s.success() => {}
            Ok(s) => return HelperReply::Failed { error: format!("msiexec exited with {s}") },
            Err(e) => return HelperReply::Failed { error: format!("couldn't start msiexec: {e}") },
        }
    }
    log_op("uninstall", app);
    HelperReply::Finished { message: format!("{} was removed", def.name) }
}

fn install_service() {
    #[cfg(windows)]
    {
        // Use sc.exe to create the service (requires an elevated shell).
        let status = std::process::Command::new("sc")
            .args(["create", "ArtCraftLauncherService", "binPath=", &format!("\"{}\" --service", std::env::current_exe().unwrap().display()), "start=", "auto"])
            .status();
        match status {
            Ok(s) if s.success() => println!("service installed"),
            _ => eprintln!("failed to install service (run as administrator)"),
        }
    }
    #[cfg(not(windows))]
    {
        println!("service install only supported on Windows");
    }
}

fn uninstall_service() {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("sc").args(["delete", "ArtCraftLauncherService"]).status();
        println!("service uninstalled (if present)");
    }
    #[cfg(not(windows))]
    {
        println!("service uninstall only supported on Windows");
    }
}

// Extension trait for Paths to pick a system-wide root.
trait PathsExt {
    fn under_root_or_default() -> Paths;
}
impl PathsExt for Paths {
    fn under_root_or_default() -> Paths {
        // Prefer ProgramData on Windows; fall back to the normal per-user paths.
        if let Some(pd) = std::env::var_os("PROGRAMDATA") {
            let root = std::path::PathBuf::from(pd).join("ArtCraft Launcher");
            return Paths::under(&root);
        }
        Paths::new().unwrap_or_else(|_| Paths::under(&std::env::temp_dir().join("artcraft-launcher")))
    }
}