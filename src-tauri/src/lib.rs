mod agent_status;
mod agent_tooling;
mod approval_notice;
mod autostart_rename;
mod bundle_rename;
mod child_run;
mod connection_settings;
mod headless_process;
mod host_operations;
mod host_pairing;
mod link_delivery;
mod main_window;
mod migration;
mod mullion_install;
mod pairing_link;
mod server_wrapper;
mod supervisor;
mod tray_status;
mod updates;

use agent_status::{AgentReport, AgentStatusSource, AgentStatusView, ReadyEndpointProbe};
use agent_tooling::DeferredTooling;
use connection_settings::ServerChangeConfirmations;
use host_operations::{HostOperations, Operation, OperationView};
use host_pairing::{HostPairing, HostPairingView, PairingEvent};
use main_window::MainWindow;
use mullion_install::{
    Configured, ConnectionChanges, HostCli, Locator, SharedObservation, UpdateStarted,
};
use server_wrapper::{RefreshView, WrapperRefresh};
use std::sync::{Arc, Mutex, OnceLock};
use supervisor::{AgentSocketList, BridgeStatus, Settings, Supervisor};
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem, Submenu},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager, RunEvent, WindowEvent,
};
use tauri_plugin_autostart::MacosLauncher;
use tauri_plugin_log::{RotationStrategy, Target, TargetKind};
use tauri_plugin_opener::OpenerExt;
use tauri_plugin_updater::UpdaterExt;
use updates::{UpdateResult, Updates};

#[tauri::command]
fn bridge_status(supervisor: tauri::State<'_, Supervisor>) -> BridgeStatus {
    supervisor.status()
}

#[tauri::command]
fn get_settings(supervisor: tauri::State<'_, Supervisor>) -> Settings {
    supervisor.settings()
}

/// Runs a blocking `Supervisor` call on the blocking thread pool. Tauri runs
/// sync commands on the main thread, so anything that can wait on a child
/// process (pairing's network round trip, `stop_child`) must go through here
/// or the tray menu and webview freeze for the duration.
async fn run_blocking<T, F>(work: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn save_settings(
    settings: Settings,
    supervisor: tauri::State<'_, Supervisor>,
) -> Result<Settings, String> {
    let supervisor = supervisor.inner().clone();
    run_blocking(move || supervisor.save_settings(settings)).await
}

#[tauri::command]
fn list_agent_sockets() -> AgentSocketList {
    supervisor::list_agent_sockets()
}

#[tauri::command]
async fn start_bridge(supervisor: tauri::State<'_, Supervisor>) -> Result<BridgeStatus, String> {
    // start() itself is instant, but it takes the supervisor's op lock and so
    // can wait behind an in-flight pair().
    let supervisor = supervisor.inner().clone();
    run_blocking(move || Ok(supervisor.start())).await
}

#[tauri::command]
async fn pause_bridge(supervisor: tauri::State<'_, Supervisor>) -> Result<BridgeStatus, String> {
    let supervisor = supervisor.inner().clone();
    run_blocking(move || Ok(supervisor.pause())).await
}

#[tauri::command]
async fn pair_bridge(
    payload: String,
    supervisor: tauri::State<'_, Supervisor>,
) -> Result<BridgeStatus, String> {
    let supervisor = supervisor.inner().clone();
    run_blocking(move || supervisor.pair(&payload)).await
}

#[tauri::command]
async fn unpair_bridge(supervisor: tauri::State<'_, Supervisor>) -> Result<BridgeStatus, String> {
    let supervisor = supervisor.inner().clone();
    run_blocking(move || supervisor.unpair()).await
}

#[tauri::command]
fn get_host_pairing(pairing: tauri::State<'_, HostPairing>) -> HostPairingView {
    pairing.view()
}

#[tauri::command]
fn submit_host_pairing_link(
    link: String,
    pairing: tauri::State<'_, HostPairing>,
) -> Result<HostPairingView, String> {
    pairing.ingest(&link)
}

#[tauri::command]
fn submit_host_pairing_parts(
    server_url: String,
    code: String,
    pairing: tauri::State<'_, HostPairing>,
) -> Result<HostPairingView, String> {
    pairing.ingest_parts(&server_url, &code)
}

#[tauri::command]
fn cancel_host_pairing(pairing: tauri::State<'_, HostPairing>) -> Result<HostPairingView, String> {
    pairing.cancel()
}

/// `generation` is the pending request the window showed; a different one
/// (a newer link arrived meanwhile) is refused rather than confirmed blind.
/// `replace_existing` is the user's second, explicit confirmation for a
/// computer that is already added to a server; Rust refuses without it.
#[tauri::command]
async fn confirm_host_pairing(
    app: tauri::AppHandle,
    generation: u64,
    replace_existing: bool,
    pairing: tauri::State<'_, HostPairing>,
) -> Result<HostPairingView, String> {
    // Adding this computer restarts (or installs) Mullion: not while another
    // operation does.
    let guard = app
        .state::<HostOperations>()
        .begin(Operation::AddToServer)?;
    // The tooling can run an installer; keep it off the main thread.
    let pairing = pairing.inner().clone();
    let result = run_blocking(move || pairing.confirm(generation, replace_existing)).await;
    drop(guard);
    if let Some(source) = app.try_state::<AgentStatusSource>() {
        // A pairing restarts the agent: follow its channel coming up.
        source.refresh_burst();
    }
    result
}

#[tauri::command]
fn agent_status(source: tauri::State<'_, AgentStatusSource>) -> AgentStatusView {
    source.current()
}

/// Opens the dashboard `mullion-host status` named. The window never passes
/// a URL: it can only ask for the one Rust knows.
#[tauri::command]
fn open_mullion_dashboard(app: tauri::AppHandle) -> Result<(), String> {
    let url = dashboard_url(&app).ok_or("Mullion hasn't reported a dashboard yet.")?;
    open_dashboard(&app, &url);
    Ok(())
}

/// Starts Mullion's own self-update (`mullion-host update --json`). Its
/// progress follows in `agent-status` (`update_phase`).
#[tauri::command]
async fn update_mullion(app: tauri::AppHandle) -> Result<UpdateStarted, String> {
    start_mullion_update(app).await
}

async fn start_mullion_update(app: tauri::AppHandle) -> Result<UpdateStarted, String> {
    // Held while `update` starts it; after that, `update_phase` keeps
    // refresh and save waiting.
    let guard = app
        .state::<HostOperations>()
        .begin(Operation::MullionUpdate);
    let guard = match guard {
        Ok(guard) => guard,
        Err(error) => {
            log::info!("not updating Mullion: another operation is running");
            return Err(error);
        }
    };
    let locator = app
        .try_state::<Locator>()
        .ok_or("Mullion is still starting.")?
        .inner()
        .clone();
    let result = run_blocking(move || {
        let cli = locator
            .find()
            .and_then(|install| install.host_cli())
            .ok_or(
                "This Mullion can't be updated from the tray. Update it from Mullion's dashboard.",
            )?;
        cli.update()
    })
    .await;
    drop(guard);
    match &result {
        Ok(_) => log::info!("started updating Mullion"),
        Err(error) => log::warn!("updating Mullion failed: {error}"),
    }
    if let Some(source) = app.try_state::<AgentStatusSource>() {
        source.refresh();
    }
    result
}

/// `mullion-host` for the install this tray found.
fn locate_host_cli(
    app: &tauri::AppHandle,
) -> Result<impl FnOnce() -> Result<HostCli, String>, String> {
    let locator = app
        .try_state::<Locator>()
        .ok_or("Mullion is still starting.")?
        .inner()
        .clone();
    // Finding it reads files: the caller runs this off the main thread.
    Ok(move || {
        locator
            .find()
            .and_then(|install| install.host_cli())
            .ok_or_else(|| "Update Mullion to use this.".to_string())
    })
}

/// Opens System Settings → Privacy & Security → Full Disk Access (macOS).
#[tauri::command]
fn open_full_disk_access(app: tauri::AppHandle) -> Result<(), String> {
    open_full_disk_access_pane(&app)
}

/// The one way to open the Privacy pane. The URL is a constant, checked by
/// scheme like `open_dashboard` checks http(s): nothing the window or
/// Mullion says can turn this into opening something else.
fn open_full_disk_access_pane(app: &tauri::AppHandle) -> Result<(), String> {
    if !cfg!(target_os = "macos") {
        return Err("Full Disk Access is a macOS setting.".into());
    }
    let url = server_wrapper::settings_url(server_wrapper::FULL_DISK_ACCESS_PANE)
        .ok_or("refusing to open a URL that isn't System Settings")?;
    app.opener().open_url(url, None::<&str>).map_err(|error| {
        log::warn!("could not open Full Disk Access settings: {error}");
        format!("Couldn't open System Settings: {error}")
    })
}

#[tauri::command]
fn wrapper_refresh_status(refresh: tauri::State<'_, WrapperRefresh>) -> RefreshView {
    refresh.view()
}

/// Asks Mullion to rebuild "Mullion Server.app" if it needs it
/// (`mullion-host wrapper refresh`); the outcome follows in
/// `wrapper-refresh`.
#[tauri::command]
async fn refresh_server_wrapper(app: tauri::AppHandle) -> Result<RefreshView, String> {
    start_wrapper_refresh(app).await
}

/// Refresh and save restart Mullion: not while it updates itself, while a
/// pairing is redeemed, or while another operation runs.
fn begin_restarting_operation(
    app: &tauri::AppHandle,
    operation: Operation,
) -> Result<host_operations::OperationGuard, String> {
    if let Some(source) = app.try_state::<AgentStatusSource>() {
        let redeeming = matches!(
            app.state::<HostPairing>().view(),
            HostPairingView::Redeeming { .. }
        );
        host_operations::refuse_while_mullion_busy(&source.report(), redeeming)?;
    }
    app.state::<HostOperations>().begin(operation)
}

async fn start_wrapper_refresh(app: tauri::AppHandle) -> Result<RefreshView, String> {
    let guard =
        begin_restarting_operation(&app, Operation::WrapperRefresh).inspect_err(|error| {
            log::info!("not refreshing the Mullion Server wrapper: {error}");
        })?;
    let refresh = app.state::<WrapperRefresh>().inner().clone();
    // The guard makes this the only refresh.
    refresh.begin();
    let _ = app.emit(server_wrapper::REFRESH_EVENT, RefreshView::Running);
    let cli = locate_host_cli(&app);
    let result = run_blocking(move || cli?()?.wrapper_refresh()).await;
    match &result {
        Ok(outcome) => log::info!(
            "refreshed the Mullion Server wrapper (rebuilt: {}, restarted: {})",
            outcome.rebuilt,
            outcome.restarted
        ),
        Err(error) => log::warn!("refreshing the Mullion Server wrapper failed: {error}"),
    }
    let view = refresh.finish(&result);
    drop(guard);
    let _ = app.emit(server_wrapper::REFRESH_EVENT, &view);
    if let Some(source) = app.try_state::<AgentStatusSource>() {
        // The server restarted: follow it coming back.
        source.refresh_burst();
    }
    Ok(view)
}

/// The Mullion operation in flight, if any (the window disables its
/// buttons; `host-operation` follows it).
#[tauri::command]
fn host_operation(ops: tauri::State<'_, HostOperations>) -> OperationView {
    ops.view()
}

/// The agent's connection settings as `agent configure --json` reports
/// them (no option: nothing is written).
#[tauri::command]
async fn get_connection_settings(app: tauri::AppHandle) -> Result<Configured, String> {
    let cli = locate_host_cli(&app);
    run_blocking(move || cli?()?.agent_configure(&ConnectionChanges::default())).await
}

/// Changes the agent's connection settings through `agent configure`, the
/// one writer of its `.env`. The window sends only what the user changed;
/// Rust validates it, and passes `--force` only for a server change the
/// user confirmed (see `connection_settings`).
#[tauri::command]
async fn save_connection_settings(
    app: tauri::AppHandle,
    changes: ConnectionChanges,
) -> Result<Configured, String> {
    changes.validate()?;
    let guard = begin_restarting_operation(&app, Operation::ConnectionSettings)?;
    let cli = locate_host_cli(&app);
    let handle = app.clone();
    let result = run_blocking(move || {
        handle
            .state::<ServerChangeConfirmations>()
            .save(changes, |changes| cli?()?.agent_configure(changes))
    })
    .await;
    drop(guard);
    match &result {
        Ok(Configured::Ok {
            changed, restarted, ..
        }) => {
            log::info!("changed Mullion's connection settings: {changed:?}");
            if *restarted {
                if let Some(source) = app.try_state::<AgentStatusSource>() {
                    source.refresh_burst();
                }
            }
        }
        Ok(_) => {}
        Err(error) => log::warn!("changing Mullion's connection settings failed: {error}"),
    }
    result
}

/// The tray's "Full Disk Access: Mullion Server" submenu (macOS). Inserted
/// only while `mullion-host` reports a wrapper, so there is no line at all
/// elsewhere, for an opted-out wrapper, or on an older Mullion.
struct FullDiskAccessMenu {
    menu: Menu<tauri::Wry>,
    submenu: Submenu<tauri::Wry>,
    refresh: MenuItem<tauri::Wry>,
    shown: Mutex<bool>,
}

/// Where the submenu goes: under "Open dashboard".
const FULL_DISK_ACCESS_MENU_POSITION: usize = 3;

/// "Refresh server wrapper" can be clicked: Mullion would run it, and
/// neither an update nor another operation is in flight.
fn wrapper_refresh_enabled(report: &AgentReport, busy: Option<Operation>) -> bool {
    report
        .full_disk_access
        .as_ref()
        .is_some_and(|line| line.can_refresh)
        && report.update_phase.is_none()
        && busy.is_none()
}

impl FullDiskAccessMenu {
    fn update(&self, report: &AgentReport, busy: Option<Operation>) {
        let mut shown = self.shown.lock().expect("menu mutex poisoned");
        match &report.full_disk_access {
            Some(line) => {
                let _ = self.submenu.set_text(&line.label);
                let _ = self
                    .refresh
                    .set_enabled(wrapper_refresh_enabled(report, busy));
                if !*shown {
                    *shown = self
                        .menu
                        .insert(&self.submenu, FULL_DISK_ACCESS_MENU_POSITION)
                        .is_ok();
                }
            }
            None if *shown => {
                *shown = self.menu.remove(&self.submenu).is_err();
            }
            None => {}
        }
    }
}

/// The tray's "Updates" submenu items.
struct UpdateMenu {
    helper: MenuItem<tauri::Wry>,
    mullion: MenuItem<tauri::Wry>,
}

fn helper_update_menu(status: &UpdateResult) -> (String, bool) {
    match (&status.available, &status.version) {
        (true, Some(version)) => (format!("Install Mullion tray {version}…"), true),
        _ => ("Mullion tray: no update available".into(), false),
    }
}

fn mullion_update_menu(report: &AgentReport) -> (String, bool) {
    if let Some(text) = report.update_menu_text() {
        return (text, report.update_phase.is_none());
    }
    match &report.version {
        Some(version) => (format!("Mullion {version}: no update available"), false),
        None => ("Mullion: no update information".into(), false),
    }
}

/// Called whenever the Helper's own update check finishes.
pub(crate) fn on_helper_update_status(app: &tauri::AppHandle, status: &UpdateResult) {
    if let Some(menu) = app.try_state::<UpdateMenu>() {
        let (text, enabled) = helper_update_menu(status);
        let _ = menu.helper.set_text(text);
        let _ = menu.helper.set_enabled(enabled);
    }
}

/// Called whenever the agent status changes: the icon, "Open dashboard" and
/// "Update Mullion".
fn on_agent_report(app: &tauri::AppHandle, report: &AgentReport) {
    if let Some(tray_status) = app.try_state::<tray_status::TrayStatus>() {
        tray_status.update_agent(report.attention());
    }
    if let Some(item) = app.try_state::<DashboardItem>() {
        let _ = item.0.set_enabled(report.dashboard_url.is_some());
    }
    if let Some(menu) = app.try_state::<UpdateMenu>() {
        let (text, enabled) = mullion_update_menu(report);
        let _ = menu.mullion.set_text(text);
        let _ = menu.mullion.set_enabled(enabled);
    }
    if let Some(menu) = app.try_state::<FullDiskAccessMenu>() {
        let busy = app.state::<HostOperations>().current();
        menu.update(report, busy);
    }
}

struct DashboardItem(MenuItem<tauri::Wry>);

#[tauri::command]
fn diagnostics_path(app: tauri::AppHandle) -> Result<String, String> {
    app.path()
        .app_log_dir()
        // tauri_plugin_log's TargetKind::LogDir { file_name: None } (see the
        // plugin registration below) names the file after
        // `package_info().name` — which is `productName` from
        // tauri.conf.json when set (confirmed against tauri-codegen's
        // context.rs), not Cargo.toml's package name. This app sets
        // productName to "Mullion" (releases before the rename used
        // "Mullion Helper" and wrote "Mullion Helper.log"), so the real
        // file is "Mullion.log". A previous version of this command
        // hardcoded "mullion-helper.log" (the Cargo package name) on the
        // opposite, incorrect assumption — read the same value the plugin
        // actually used instead of a second literal that can drift again.
        .map(|dir| {
            // .with_extension, not format!("{}.log", ..): matches the
            // plugin's own `dir.join(&file_name).with_extension("log")`
            // exactly, including its "replace, don't append, past the last
            // dot" behavior — identical for "Mullion" today, but
            // would silently diverge from what the plugin actually wrote
            // if productName ever contained a dot.
            dir.join(&app.package_info().name)
                .with_extension("log")
                .display()
                .to_string()
        })
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn get_update_status(updates: tauri::State<'_, Updates>) -> UpdateResult {
    updates.status()
}

#[tauri::command]
async fn check_for_updates(
    app: tauri::AppHandle,
    updates: tauri::State<'_, Updates>,
) -> Result<UpdateResult, String> {
    updates.check(&app).await
}

#[tauri::command]
fn begin_ui_operation(lifecycle: tauri::State<'_, MainWindow>) -> Result<u32, String> {
    lifecycle.begin_operation()
}

#[tauri::command]
fn end_ui_operation(
    app: tauri::AppHandle,
    lifecycle: tauri::State<'_, MainWindow>,
    operation: u32,
    success: bool,
) {
    lifecycle.end_operation(&app, operation, success);
}

#[tauri::command]
async fn install_update(app: tauri::AppHandle) -> Result<(), String> {
    let update = updater_builder(&app)
        .build()
        .map_err(|error| error.to_string())?
        .check()
        .await
        .map_err(|error| error.to_string())?;
    let Some(update) = update else { return Ok(()) };
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(|error| error.to_string())?;
    app.restart();
}

fn updater_builder(app: &tauri::AppHandle) -> tauri_plugin_updater::UpdaterBuilder {
    let builder = app.updater_builder();
    #[cfg(windows)]
    {
        let app = app.clone();
        return builder.on_before_exit(move || {
            app.state::<MainWindow>().shutdown();
            app.state::<Updates>().shutdown();
            if let Some(tray_status) = app.try_state::<tray_status::TrayStatus>() {
                tray_status.shutdown_for_update();
            }
            if let Some(agent_status) = app.try_state::<AgentStatusSource>() {
                agent_status.shutdown_for_update();
            }
            if let Some(supervisor) = app.try_state::<Supervisor>() {
                supervisor.shutdown_for_update();
            }
            app.cleanup_before_exit();
        });
    }
    #[cfg(not(windows))]
    builder
}

fn show_main(app: &tauri::AppHandle) {
    if let Some(lifecycle) = app.try_state::<MainWindow>() {
        lifecycle.open(app);
    }
}

/// Links that arrived before setup finished. macOS can deliver
/// `RunEvent::Opened` on a cold launch before setup, and a second instance
/// can launch early too; those wait here until setup releases them.
type EarlyLinks = Mutex<link_delivery::StartupGate>;

/// Feeds `mullion:` links from a delivery path into the pending-pairing
/// state, or queues them until setup has run. Returns whether any were
/// ingested now (so the caller should show the window). Never logs the
/// links: they carry a one-time code. Nothing is redeemed here — the window
/// asks first.
fn deliver_pairing_links(app: &tauri::AppHandle, links: Vec<String>) -> bool {
    if links.is_empty() {
        return false;
    }
    let now = match app.try_state::<EarlyLinks>() {
        Some(gate) => gate
            .lock()
            .expect("early links mutex poisoned")
            .offer(links),
        None => links,
    };
    ingest_pairing_links(app, now)
}

fn ingest_pairing_links(app: &tauri::AppHandle, links: Vec<String>) -> bool {
    let Some(pairing) = app.try_state::<HostPairing>() else {
        return false;
    };
    for link in &links {
        // Errors are already logged (without the input) by ingest; the
        // window shows whatever state resulted.
        let _ = pairing.ingest(link);
    }
    !links.is_empty()
}

/// The argv Tauri keeps for `app.restart()` and, on Windows, forwards to the
/// NSIS updater as `/ARGS` for the post-update relaunch — minus any
/// `mullion:` link. Managed on the builder, it takes precedence over the
/// `Env` Tauri would otherwise manage (state is first-set-wins), so a
/// relaunch can never carry a one-time code in its argv or replay the link.
fn relaunch_env() -> tauri::Env {
    let mut env = tauri::Env::default();
    env.args_os = link_delivery::without_pairing_links(env.args_os);
    env
}

/// Global log level. tauri-plugin-log defaults to Trace, and at Trace tao
/// logs every URL macOS opens the app with (`application:openURLs:` in
/// tao's app delegate) — including a `mullion://pair` link's one-time code
/// — straight into the log file. Nothing below Info may reach it.
fn log_level() -> log::LevelFilter {
    log::LevelFilter::Info
}

/// The Mullion dashboard this computer belongs to, from
/// `mullion-host status` (http(s) only).
fn dashboard_url(app: &tauri::AppHandle) -> Option<String> {
    app.try_state::<AgentStatusSource>()?.report().dashboard_url
}

/// The one way to open the Mullion dashboard: in the default browser, never
/// in an app webview (which would get IPC). Every "Open dashboard" path
/// goes through here.
fn open_dashboard(app: &tauri::AppHandle, url: &str) {
    match url::Url::parse(url) {
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https") => {
            if let Err(error) = app.opener().open_url(parsed.as_str(), None::<&str>) {
                log::warn!("could not open the Mullion dashboard: {error}");
            }
        }
        _ => log::warn!("refusing to open a dashboard URL that isn't http(s)"),
    }
}

fn host_pairing(
    app_handle: Arc<OnceLock<tauri::AppHandle>>,
    tooling: Arc<DeferredTooling>,
) -> HostPairing {
    HostPairing::new(
        tooling,
        Arc::new(move |event| {
            // Before setup there is no webview to tell; the snapshot command
            // covers anything emitted that early.
            let Some(app) = app_handle.get() else { return };
            let _ = match event {
                PairingEvent::View(view) => app.emit(host_pairing::VIEW_EVENT, view),
                PairingEvent::Progress(step) => app.emit(host_pairing::PROGRESS_EVENT, step),
            };
        }),
    )
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app_handle = Arc::new(OnceLock::new());
    // Wired in setup, once the data directory (and so the install locator)
    // is known; a link that arrives earlier is shown, not redeemed.
    let tooling = Arc::new(DeferredTooling::default());
    let setup_tooling = Arc::clone(&tooling);
    let builder = tauri::Builder::default()
        .manage(relaunch_env())
        .manage(EarlyLinks::default())
        .manage(MainWindow::default())
        // On the builder, not in setup: the single-instance callback can
        // deliver a link before setup has run.
        .manage(host_pairing(Arc::clone(&app_handle), tooling))
        .manage(Updates::default())
        .manage(WrapperRefresh::default())
        .manage(HostOperations::default())
        .manage(ServerChangeConfirmations::default())
        // First in the chain: this is the app's only logging facility, and
        // registering it early means every plugin/setup step after this one
        // can log through it too.
        .plugin(
            tauri_plugin_log::Builder::new()
                .targets([
                    Target::new(TargetKind::LogDir { file_name: None }),
                    #[cfg(debug_assertions)]
                    Target::new(TargetKind::Stdout),
                ])
                // The plugin's own defaults (40KB, KeepOne) are tuned for a
                // server-style app with steady, moderate log volume. This
                // app's dominant failure mode is the opposite: a bridge
                // worker stuck in a reconnect/crash loop can write dozens of
                // multi-line stack traces in quick succession (see
                // Supervisor::handle_stderr), which at the default cap can
                // rotate away the very first crash — the one a user actually
                // wants to attach to a report — within a couple of loop
                // iterations. 1MB x 6 files is a trivial disk budget for a
                // desktop app's data dir and gives a crash loop room to
                // breathe before anything gets evicted. Tracked: issue #36.
                .level(log_level())
                .max_file_size(1_000_000)
                .rotation_strategy(RotationStrategy::KeepSome(5))
                .build(),
        )
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_single_instance::init(|app, argv, _| {
            // A second launch: from a `mullion://` link on Windows/Linux, or
            // just the user opening the app again. Either way, show the
            // window (a link launch never has --background).
            deliver_pairing_links(app, host_pairing::pairing_urls_from_args(argv));
            show_main(app)
        }))
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--background"]),
        ))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .invoke_handler(tauri::generate_handler![
            bridge_status,
            get_settings,
            save_settings,
            list_agent_sockets,
            start_bridge,
            pause_bridge,
            pair_bridge,
            unpair_bridge,
            diagnostics_path,
            check_for_updates,
            get_update_status,
            begin_ui_operation,
            end_ui_operation,
            install_update,
            get_host_pairing,
            submit_host_pairing_link,
            submit_host_pairing_parts,
            cancel_host_pairing,
            confirm_host_pairing,
            agent_status,
            open_mullion_dashboard,
            update_mullion,
            open_full_disk_access,
            wrapper_refresh_status,
            refresh_server_wrapper,
            get_connection_settings,
            save_connection_settings,
            host_operation
        ])
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }
            if let WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle();
                let lifecycle = app.state::<MainWindow>();
                api.prevent_close();
                lifecycle.close(app);
            }
        })
        .setup(move |app| {
            let _ = app_handle.set(app.handle().clone());
            // Belt-and-braces alongside `Info.plist`'s `LSUIElement` key:
            // that key is advisory metadata LaunchServices applies from its
            // own cached registration for the bundle, which is populated at
            // install/launch and does not necessarily refresh across an
            // in-place update (or if a stale registration for an older
            // install — e.g. an unejected release DMG — shadows the real
            // one). A runtime `NSApplication` activation-policy change has
            // no such caching layer: it always takes effect for the
            // process that's actually running. Keep both; don't delete
            // either as "redundant" — they cover different failure modes of
            // the same "no dock icon" requirement.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            // First, before anything holds a path into the bundle: on an
            // upgraded install this renames it and relaunches (never returns).
            bundle_rename::rename_and_relaunch();

            // Before the settings window can read "Launch at login": it
            // only sees the entry under the current product name.
            autostart_rename::migrate_legacy_entry(app.handle());
            if let Ok(exe) = std::env::current_exe() {
                autostart_rename::sync_launch_agent_path(app.handle(), &exe);
            }

            let data_dir = app.path().app_data_dir()?;
            let observation = SharedObservation::default();
            let locator = Locator::for_data_dir(&data_dir);
            setup_tooling.set(agent_tooling::local(&data_dir, observation.clone()));
            app.manage(locator.clone());
            let probe_data_dir = data_dir.clone();
            app.state::<HostPairing>().log_tooling_availability();
            let consumed_links = link_delivery::ConsumedLinks::new(&data_dir);
            let pending_migration = migration::import_legacy_credential(&data_dir);
            let supervisor =
                Supervisor::new(app.handle().clone(), data_dir).map_err(std::io::Error::other)?;
            let should_start = supervisor.inspect().unwrap_or(false);
            let pending_migration = pending_migration.and_then(|migration| {
                if should_start {
                    Some(migration)
                } else {
                    migration.rollback();
                    None
                }
            });
            app.manage(migration::MigrationState(std::sync::Mutex::new(
                pending_migration,
            )));
            app.manage(supervisor.clone());
            let launched_in_background =
                std::env::args().any(|argument| argument == "--background");

            let initial_status = supervisor.status();
            let agent_status_item = MenuItem::with_id(
                app,
                "agent_status",
                AgentReport::bare(agent_status::AgentStatus::NotDetected).label(),
                false,
                None::<&str>,
            )?;
            let add_host_item = MenuItem::with_id(
                app,
                "add_host",
                "Add this computer to Mullion…",
                true,
                None::<&str>,
            )?;
            let open_dashboard_item =
                MenuItem::with_id(app, "open_dashboard", "Open dashboard", false, None::<&str>)?;
            let (helper_text, helper_enabled) =
                helper_update_menu(&app.state::<Updates>().status());
            let helper_update_item = MenuItem::with_id(
                app,
                "update_helper",
                helper_text,
                helper_enabled,
                None::<&str>,
            )?;
            let (mullion_text, mullion_enabled) =
                mullion_update_menu(&AgentReport::bare(agent_status::AgentStatus::NotDetected));
            let mullion_update_item = MenuItem::with_id(
                app,
                "update_mullion",
                mullion_text,
                mullion_enabled,
                None::<&str>,
            )?;
            let updates_menu = Submenu::with_items(
                app,
                "Updates",
                true,
                &[&helper_update_item, &mullion_update_item],
            )?;
            let status_item = MenuItem::with_id(
                app,
                "status",
                tray_status::menu_text("Ready to pair"),
                false,
                None::<&str>,
            )?;
            let separator = PredefinedMenuItem::separator(app)?;
            let second_separator = PredefinedMenuItem::separator(app)?;
            let open_item =
                MenuItem::with_id(app, "open", "Open Mullion tray", true, None::<&str>)?;
            let toggle_item =
                MenuItem::with_id(app, "toggle", "Pause / Resume Bridge", true, None::<&str>)?;
            let open_logs_item =
                MenuItem::with_id(app, "open_logs", "Open Logs", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(
                app,
                &[
                    &agent_status_item,
                    &add_host_item,
                    &open_dashboard_item,
                    &separator,
                    &status_item,
                    &toggle_item,
                    &second_separator,
                    &updates_menu,
                    &open_item,
                    &open_logs_item,
                    &quit_item,
                ],
            )?;
            let full_disk_access_item = MenuItem::with_id(
                app,
                "open_full_disk_access",
                "Open Full Disk Access settings…",
                true,
                None::<&str>,
            )?;
            let refresh_wrapper_item = MenuItem::with_id(
                app,
                "refresh_server_wrapper",
                "Refresh server wrapper",
                true,
                None::<&str>,
            )?;
            let full_disk_access_menu = Submenu::with_items(
                app,
                "Full Disk Access: Mullion Server",
                true,
                &[&full_disk_access_item, &refresh_wrapper_item],
            )?;
            app.manage(FullDiskAccessMenu {
                menu: menu.clone(),
                submenu: full_disk_access_menu,
                refresh: refresh_wrapper_item,
                shown: Mutex::new(false),
            });
            let operations_app = app.handle().clone();
            app.state::<HostOperations>()
                .on_change(Box::new(move |view: OperationView| {
                    // The tray's refresh item and the window follow every
                    // start and end.
                    if let (Some(menu), Some(source)) = (
                        operations_app.try_state::<FullDiskAccessMenu>(),
                        operations_app.try_state::<AgentStatusSource>(),
                    ) {
                        menu.update(&source.report(), view.running);
                    }
                    let _ = operations_app.emit(host_operations::EVENT, view);
                }));
            let tray_status =
                tray_status::TrayStatus::new(app.handle().clone(), status_item, &initial_status);
            app.manage(DashboardItem(open_dashboard_item.clone()));
            app.manage(UpdateMenu {
                helper: helper_update_item,
                mullion: mullion_update_item,
            });
            let agent_status = AgentStatusSource::new(
                app.handle().clone(),
                agent_status_item,
                Box::new(
                    agent_status::HostStatusProbe::new(
                        locator,
                        ReadyEndpointProbe::default(),
                        observation,
                    )
                    .with_data_dir(probe_data_dir),
                ),
                Box::new(on_agent_report),
            );

            let tray = TrayIconBuilder::with_id(tray_status::TRAY_ID);
            let tray = if tray_status.initial_is_template() {
                tray.icon_templated(tray_status.initial_icon())
            } else {
                tray.icon(tray_status.initial_icon())
            };
            tray.menu(&menu)
                .show_menu_on_left_click(false)
                .tooltip("Mullion — Ready to pair")
                .on_tray_icon_event(|tray, event| {
                    if matches!(
                        event,
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        }
                    ) {
                        show_main(tray.app_handle());
                    }
                })
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" | "add_host" | "update_helper" => show_main(app),
                    "update_mullion" => {
                        show_main(app);
                        let app = app.clone();
                        tauri::async_runtime::spawn(async move {
                            // Errors are logged; the window shows the status.
                            let _ = start_mullion_update(app).await;
                        });
                    }
                    "open_dashboard" => {
                        if let Some(url) = dashboard_url(app) {
                            open_dashboard(app, &url);
                        }
                    }
                    "open_full_disk_access" => {
                        // Errors are logged; the window repeats the hint.
                        let _ = open_full_disk_access_pane(app);
                        show_main(app);
                    }
                    "refresh_server_wrapper" => {
                        // The window shows the progress and the outcome.
                        show_main(app);
                        let app = app.clone();
                        tauri::async_runtime::spawn(async move {
                            // A refusal is logged; the item is disabled
                            // while anything else runs.
                            let _ = start_wrapper_refresh(app).await;
                        });
                    }
                    "toggle" => {
                        let supervisor = app.state::<Supervisor>();
                        // start()/pause() may wait on the op lock behind an
                        // in-flight pair(); keep that off the main thread.
                        match supervisor.status().state {
                            supervisor::BridgeState::Paused => {
                                let supervisor = supervisor.inner().clone();
                                tauri::async_runtime::spawn_blocking(move || supervisor.start());
                            }
                            // Nothing to pause/resume before pairing exists
                            // — falling through to pause() here would flip
                            // to Paused, which hides the onboarding panel
                            // (needsPairing in App.tsx only covers Unpaired
                            // and NeedsPairing) behind a Start button that
                            // just leads straight back to Unpaired anyway.
                            // Open the window so the user lands on the
                            // pairing form instead of that detour.
                            supervisor::BridgeState::Unpaired
                            | supervisor::BridgeState::NeedsPairing => {
                                show_main(app);
                            }
                            _ => {
                                let supervisor = supervisor.inner().clone();
                                tauri::async_runtime::spawn_blocking(move || supervisor.pause());
                            }
                        }
                    }
                    "open_logs" => {
                        if let Ok(log_dir) = app.path().app_log_dir() {
                            let _ = app
                                .opener()
                                .open_path(log_dir.display().to_string(), None::<&str>);
                        }
                    }
                    "quit" => {
                        app.state::<Supervisor>().shutdown();
                        app.exit(0);
                    }
                    _ => {}
                })
                .build(app)?;

            app.manage(tray_status.clone());
            tray_status.update(&initial_status);
            tray_status.launch();
            app.manage(agent_status.clone());
            agent_status.launch();
            supervisor.launch();
            app.state::<Updates>().launch(app.handle());
            if should_start {
                supervisor.start();
            }

            // Windows/Linux deliver a cold-start link as an argument; macOS
            // delivers it as RunEvent::Opened below (possibly before this
            // point, in which case it was queued). An argument link already
            // consumed recently is a relaunch replaying it, not a new click.
            let startup_links = consumed_links.filter_fresh(
                host_pairing::pairing_urls_from_args(std::env::args()),
                chrono::Utc::now(),
            );
            let mut links = app
                .state::<EarlyLinks>()
                .lock()
                .expect("early links mutex poisoned")
                .open();
            links.extend(startup_links);
            let opened_by_link = ingest_pairing_links(app.handle(), links);
            if !launched_in_background || opened_by_link {
                show_main(app.handle());
            }

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Mullion");

    builder.run(|app, event| {
        match event {
            // Tauri removes the destroyed window from its manager before
            // delivering RunEvent, so a queued reopen can safely reuse main.
            RunEvent::WindowEvent {
                label,
                event: WindowEvent::Destroyed,
                ..
            } if label == "main" => {
                app.state::<MainWindow>().on_destroyed(app);
            }
            // macOS delivers `mullion://` links here, on cold start and while
            // running alike.
            #[cfg(target_os = "macos")]
            RunEvent::Opened { urls } => {
                let links = urls
                    .into_iter()
                    .map(String::from)
                    .filter(|url| url.starts_with("mullion:"))
                    .collect::<Vec<_>>();
                // Before setup this only queues; setup shows the window.
                if deliver_pairing_links(app, links) {
                    show_main(app);
                }
            }
            RunEvent::ExitRequested { code, api, .. } if main_window::keep_running(code) => {
                api.prevent_exit();
            }
            RunEvent::Exit | RunEvent::ExitRequested { .. } => {
                app.state::<MainWindow>().shutdown();
                app.state::<Updates>().shutdown();
                if let Some(tray_status) = app.try_state::<tray_status::TrayStatus>() {
                    tray_status.shutdown();
                }
                if let Some(agent_status) = app.try_state::<AgentStatusSource>() {
                    agent_status.shutdown();
                }
                if let Some(supervisor) = app.try_state::<Supervisor>() {
                    supervisor.shutdown();
                }
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod installer_tests {
    use serde_json::Value;

    #[test]
    fn nsis_preinstall_hook_targets_the_bundled_worker() {
        let config: Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        assert_eq!(
            config.pointer("/bundle/windows/nsis/installerHooks"),
            Some(&Value::String("nsis/installer-hooks.nsh".into()))
        );
        assert_eq!(
            config.pointer("/bundle/externalBin/0"),
            Some(&Value::String("binaries/mullion-bridge-worker".into()))
        );

        let hook = include_str!("../nsis/installer-hooks.nsh");
        let process_checks: Vec<_> = hook
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("!insertmacro CheckIfAppIsRunning"))
            .collect();
        assert_eq!(
            process_checks,
            [
                r#"!insertmacro CheckIfAppIsRunning "mullion-bridge-worker.exe" "Mullion Bridge Worker""#
            ]
        );
    }

    fn hook_lines() -> Vec<&'static str> {
        include_str!("../nsis/installer-hooks.nsh")
            .lines()
            .map(str::trim)
            .filter(|line| !line.starts_with(';'))
            .collect()
    }

    /// productName "Mullion" would default the per-user install dir to
    /// %LOCALAPPDATA%\Mullion — the Mullion server's Windows install root and
    /// the retired legacy helper's directory. The hook keeps the tray in the
    /// "Mullion Helper" directory, which is also an in-place upgrade.
    #[test]
    fn nsis_keeps_the_install_dir_out_of_the_servers_directory() {
        let lines = hook_lines();
        let hook = lines.join("\n");
        assert!(hook.contains(r#"!define MULLION_LEGACY_PRODUCTNAME "Mullion Helper""#));
        assert!(hook.contains(r#"${If} $INSTDIR == "$LOCALAPPDATA\${PRODUCTNAME}""#));
        assert!(hook.contains(
            r#"ReadRegStr $MullionLegacyDir HKCU "Software\${MANUFACTURER}\${MULLION_LEGACY_PRODUCTNAME}" """#
        ));
        assert!(hook
            .contains(r#"StrCpy $MullionLegacyDir "$LOCALAPPDATA\${MULLION_LEGACY_PRODUCTNAME}""#));
        assert!(hook.contains("StrCpy $INSTDIR $MullionLegacyDir\nSetOutPath $INSTDIR"));
        // Never a recursive delete: the directory may belong to the server.
        assert!(lines
            .iter()
            .filter(|line| line.to_ascii_lowercase().starts_with("rmdir"))
            .all(|line| !line.to_ascii_lowercase().contains("/r")));
    }

    #[test]
    fn nsis_retires_the_legacy_product_registrations() {
        let hook = hook_lines().join("\n");
        for expected in [
            r#"DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${MULLION_LEGACY_PRODUCTNAME}""#,
            r#"DeleteRegKey HKCU "Software\${MANUFACTURER}\${MULLION_LEGACY_PRODUCTNAME}""#,
            r#"!insertmacro MULLION_RENAME_LEGACY_SHORTCUT "$SMPROGRAMS""#,
            r#"!insertmacro MULLION_RENAME_LEGACY_SHORTCUT "$DESKTOP""#,
            r#"ExecWait '"$MullionLegacyDir\uninstall.exe" /S /UPDATE _?=$MullionLegacyDir'"#,
            r#"DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "${MULLION_LEGACY_PRODUCTNAME}""#,
        ] {
            assert!(hook.contains(expected), "missing: {expected}");
        }
        // The legacy uninstaller runs only for a separate old install.
        assert!(hook.contains("${AndIf} $MullionLegacyDir != $INSTDIR"));
        // Only defined by some bundler versions; NSIS isn't built on PRs.
        assert!(!hook.contains("${WINDOWSUNINSTKEY}"));
    }

    /// Other repos and the release notes link these names (the old
    /// `mullion-helper-*` ones stay as aliases); tauri-action's versioned
    /// names follow productName, the stable copies must not.
    #[test]
    fn stable_release_asset_names_are_unchanged() {
        let workflow = include_str!("../../.github/workflows/release-please.yml");
        assert!(workflow.contains("stable_name: mullion-arm64.dmg"));
        assert!(workflow.contains("stable_name: mullion-setup-x64.exe"));
        assert!(workflow.contains("alias_name: mullion-helper-arm64.dmg"));
        assert!(workflow.contains("alias_name: mullion-helper-setup-x64.exe"));
        assert!(workflow.contains("installer_suffix: .dmg"));
        assert!(workflow.contains("installer_suffix: _x64-setup.exe"));
    }
}

#[cfg(test)]
mod config_tests {
    use serde_json::Value;

    #[test]
    fn the_mullion_scheme_is_registered_for_bundling() {
        let config: Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        assert_eq!(
            config.pointer("/plugins/deep-link/desktop/schemes/0"),
            Some(&Value::String("mullion".into()))
        );
        let plist = include_str!("../Info.plist");
        assert!(plist.contains("<key>CFBundleURLSchemes</key>"));
        assert!(plist.contains("<string>mullion</string>"));
    }

    /// Only the product name changed in the rename. The identifier decides
    /// app_data_dir (settings, bridge credential), the updater's continuity
    /// and the mullion:// registration, so it must never follow the name.
    #[test]
    fn the_product_is_named_mullion_under_the_original_identifier() {
        let config: Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        assert_eq!(config["productName"], "Mullion");
        assert_eq!(config["identifier"], "com.s3ntin3l8.mullion-helper");
        assert_eq!(
            config.pointer("/app/windows/0/title"),
            Some(&"Mullion".into())
        );
        // The main binary stays mullion-helper(.exe): the NSIS install path,
        // the mullion:// command and migration.rs all depend on it.
        assert!(config.get("mainBinaryName").is_none());
        assert!(include_str!("../Cargo.toml").contains("name = \"mullion-helper\""));
        assert!(
            include_str!("../Info.plist").contains("<string>com.s3ntin3l8.mullion-helper</string>")
        );
        assert_eq!(
            super::autostart_rename::LEGACY_PRODUCT_NAME,
            "Mullion Helper"
        );
    }

    /// No capability may reach beyond the local `main` window, and none may
    /// grant IPC to remote content — so a future window showing the Mullion
    /// dashboard (or any web page) can never call these commands.
    #[test]
    fn every_capability_targets_only_the_main_window_and_no_remote_urls() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("capabilities");
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            let capability: Value = serde_json::from_str(&text)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            let name = path.display();
            assert_eq!(
                capability.get("windows"),
                Some(&serde_json::json!(["main"])),
                "{name}"
            );
            assert!(capability.get("webviews").is_none(), "{name}");
            assert!(capability.get("remote").is_none(), "{name}");
            checked += 1;
        }
        assert!(checked > 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_updates_menu_names_both_pipelines() {
        assert_eq!(
            helper_update_menu(&UpdateResult::default()),
            ("Mullion tray: no update available".into(), false)
        );
        assert_eq!(
            helper_update_menu(&UpdateResult {
                available: true,
                version: Some("0.2.0".into()),
                notes: None
            }),
            ("Install Mullion tray 0.2.0…".into(), true)
        );
        let mut report = AgentReport::bare(agent_status::AgentStatus::NotInstalled);
        assert_eq!(
            mullion_update_menu(&report),
            ("Mullion: no update information".into(), false)
        );
        report.version = Some("1.2.3".into());
        assert_eq!(
            mullion_update_menu(&report),
            ("Mullion 1.2.3: no update available".into(), false)
        );
        report.update_target = Some("1.3.0".into());
        // Without a mullion-host to run it, there's nothing to click.
        assert_eq!(
            mullion_update_menu(&report),
            ("Mullion 1.2.3: no update available".into(), false)
        );
        report.can_update = true;
        assert_eq!(
            mullion_update_menu(&report),
            ("Update Mullion to 1.3.0".into(), true)
        );
        report.update_phase = Some("downloading".into());
        assert_eq!(
            mullion_update_menu(&report),
            ("Updating Mullion (downloading)…".into(), false)
        );
    }

    #[test]
    fn the_refresh_item_waits_for_updates_and_other_operations() {
        let mut report = AgentReport::bare(agent_status::AgentStatus::NotDetected);
        assert!(!wrapper_refresh_enabled(&report, None));
        report.full_disk_access = Some(server_wrapper::FullDiskAccess {
            label: "Full Disk Access: Mullion Server".into(),
            path: None,
            needs_attention: false,
            can_refresh: true,
            granted: None,
        });
        assert!(wrapper_refresh_enabled(&report, None));
        for busy in [
            Operation::WrapperRefresh,
            Operation::ConnectionSettings,
            Operation::AddToServer,
            Operation::MullionUpdate,
        ] {
            assert!(!wrapper_refresh_enabled(&report, Some(busy)), "{busy:?}");
        }
        report.update_phase = Some("installing".into());
        assert!(!wrapper_refresh_enabled(&report, None));
        report.update_phase = None;
        report.full_disk_access.as_mut().unwrap().can_refresh = false;
        assert!(!wrapper_refresh_enabled(&report, None));
    }

    #[test]
    fn nothing_below_info_reaches_the_log_file() {
        // tao logs opened URLs (with their pairing code) at Trace.
        assert!(log_level() <= log::LevelFilter::Info);
        assert!(log::Level::Trace > log_level());
        assert!(log::Level::Debug > log_level());
    }

    #[test]
    fn a_builder_managed_env_is_what_restart_and_the_updater_read() {
        use tauri::Manager;
        let mut env = tauri::Env::default();
        env.args_os = vec!["helper".into(), "--background".into()];
        let app = tauri::test::mock_builder()
            .manage(env)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        assert_eq!(
            app.env().args_os,
            vec![
                std::ffi::OsString::from("helper"),
                std::ffi::OsString::from("--background")
            ]
        );
        assert!(!relaunch_env().args_os.iter().any(|argument| argument
            .to_str()
            .is_some_and(link_delivery::is_pairing_link)));
    }

    #[test]
    fn run_blocking_returns_the_closure_result_off_the_calling_thread() {
        let caller = std::thread::current().id();
        let ok = tauri::async_runtime::block_on(run_blocking(move || {
            assert_ne!(std::thread::current().id(), caller);
            Ok(7)
        }));
        assert_eq!(ok, Ok(7));

        let err: Result<(), String> =
            tauri::async_runtime::block_on(run_blocking(|| Err("boom".to_string())));
        assert_eq!(err, Err("boom".to_string()));
    }

    #[test]
    fn run_blocking_maps_a_panic_to_an_error_string() {
        let result: Result<(), String> =
            tauri::async_runtime::block_on(run_blocking(|| panic!("worker panicked")));
        assert!(result.is_err());
    }

    #[test]
    fn unpair_runs_through_run_blocking() {
        let app = tauri::test::mock_app();
        let dir = std::env::temp_dir().join(format!("helper-run-blocking-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let supervisor = Supervisor::new(app.handle().clone(), dir.clone()).unwrap();
        let status = tauri::async_runtime::block_on(run_blocking(move || supervisor.unpair()))
            .expect("unpair should succeed");
        assert_eq!(status.state, supervisor::BridgeState::Unpaired);
        let _ = std::fs::remove_dir_all(dir);
    }
}
