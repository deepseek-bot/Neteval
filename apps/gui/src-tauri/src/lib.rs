use std::path::PathBuf;

use client_core::logger;
use client_core::orchestrator::Orchestrator;
use protocol::{
    AssessmentReport, AssessmentState, LinkTaskInput, NatTaskInput, P2pTaskInput, ProbeError,
    ReportSummary,
};
use tauri::{Emitter, Manager};

pub mod updater;

pub struct GuiState {
    orchestrator: Orchestrator,
}

impl GuiState {
    pub fn new(orchestrator: Orchestrator) -> Self {
        Self { orchestrator }
    }

    pub async fn start_nat(&self, input: NatTaskInput) -> Result<String, ProbeError> {
        self.orchestrator.start_nat_assessment(input).await
    }

    pub async fn start_p2p(&self, input: P2pTaskInput) -> Result<String, ProbeError> {
        self.orchestrator.start_p2p_assessment(input).await
    }

    pub async fn start_link(&self, input: LinkTaskInput) -> Result<String, ProbeError> {
        self.orchestrator.start_link_assessment(input).await
    }

    pub async fn cancel(&self, reason: Option<String>) -> Result<(), ProbeError> {
        self.orchestrator.cancel_current(reason).await
    }

    pub fn history(&self) -> Result<Vec<ReportSummary>, ProbeError> {
        self.orchestrator.list_history()
    }

    pub fn report(&self, id: &str) -> Result<AssessmentReport, ProbeError> {
        self.orchestrator.get_report(id)
    }

    pub fn remove_report(&self, id: &str) -> Result<(), ProbeError> {
        self.orchestrator.delete_report(id)
    }

    pub fn current_state(&self) -> AssessmentState {
        self.orchestrator.state()
    }
}

#[tauri::command]
async fn start_nat_assessment(
    state: tauri::State<'_, GuiState>,
    input: NatTaskInput,
) -> Result<String, ProbeError> {
    state.start_nat(input).await
}

#[tauri::command]
async fn start_p2p_assessment(
    state: tauri::State<'_, GuiState>,
    input: P2pTaskInput,
) -> Result<String, ProbeError> {
    state.start_p2p(input).await
}

#[tauri::command]
async fn start_link_assessment(
    state: tauri::State<'_, GuiState>,
    input: LinkTaskInput,
) -> Result<String, ProbeError> {
    state.start_link(input).await
}

#[tauri::command]
async fn cancel_current(
    state: tauri::State<'_, GuiState>,
    reason: Option<String>,
) -> Result<(), ProbeError> {
    state.cancel(reason).await
}

#[tauri::command]
fn list_history(state: tauri::State<'_, GuiState>) -> Result<Vec<ReportSummary>, ProbeError> {
    state.history()
}

#[tauri::command]
fn get_report(
    state: tauri::State<'_, GuiState>,
    id: String,
) -> Result<AssessmentReport, ProbeError> {
    state.report(&id)
}

#[tauri::command]
fn delete_report(state: tauri::State<'_, GuiState>, id: String) -> Result<(), ProbeError> {
    state.remove_report(&id)
}

#[tauri::command]
fn get_current_state(state: tauri::State<'_, GuiState>) -> AssessmentState {
    state.current_state()
}

#[tauri::command]
fn open_external_url(app: tauri::AppHandle, url: String) -> Result<bool, String> {
    if !url.starts_with("https://") || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("invalid url".to_string());
    }

    #[cfg(target_os = "windows")]
    {
        let _ = &app;
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", &url])
            .spawn()
            .map_err(|err| format!("failed to launch browser: {err}"))?;
        Ok(true)
    }

    #[cfg(target_os = "macos")]
    {
        let _ = &app;
        std::process::Command::new("open")
            .arg(&url)
            .spawn()
            .map_err(|err| format!("failed to launch browser: {err}"))?;
        Ok(true)
    }

    #[cfg(all(unix, not(any(target_os = "macos", target_os = "android"))))]
    {
        let _ = &app;
        std::process::Command::new("xdg-open")
            .arg(&url)
            .spawn()
            .map_err(|err| format!("failed to launch browser: {err}"))?;
        Ok(true)
    }

    #[cfg(target_os = "android")]
    {
        use tauri_plugin_android_updater::AndroidUpdaterExt;
        app.android_updater().open_url(&url)
    }
}

#[tauri::command]
async fn download_and_install_update(
    app: tauri::AppHandle,
    manager: tauri::State<'_, updater::UpdateManager>,
    url: String,
    asset_name: Option<String>,
) -> Result<updater::UpdateProgressEvent, String> {
    updater::download_and_install(app, manager.inner(), url, asset_name).await
}

#[tauri::command]
fn install_downloaded_update(
    app: tauri::AppHandle,
    file_path: String,
) -> Result<updater::UpdateProgressEvent, String> {
    let resolved = updater::resolve_cached_installer_path(&app, &file_path)?;
    updater::install_file(&app, &resolved, None)
}

#[tauri::command]
async fn cancel_update_download(
    manager: tauri::State<'_, updater::UpdateManager>,
) -> Result<bool, String> {
    Ok(manager.cancel().await)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_android_updater::init())
        .setup(|app| {
            let base_dir = app.path().app_local_data_dir().unwrap_or_else(|err| {
                logger::warn("gui", format!("failed to resolve app_local_data_dir, using '.': {err}"));
                PathBuf::from(".")
            });
            let log_path = base_dir.join("logs").join("latest.log");
            if let Err(err) = logger::init_logger(&log_path, false, false) {
                eprintln!("WARN [gui] failed to initialize file logger at {log_path:?}: {err}");
            }

            let reports_dir = base_dir.join("reports");
            let orchestrator = Orchestrator::new(&reports_dir);
            let mut rx = orchestrator.subscribe();

            app.manage(GuiState::new(orchestrator));
            app.manage(updater::UpdateManager::new());

            let app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let initial = rx.borrow_and_update().clone();
                if let Err(err) = app_handle.emit("assessment://state", initial) {
                    logger::warn("gui", format!("failed to emit initial assessment://state: {err}"));
                }
                while rx.changed().await.is_ok() {
                    let next_state = rx.borrow_and_update().clone();
                    if let Err(err) = app_handle.emit("assessment://state", next_state) {
                        logger::warn("gui", format!("failed to emit assessment://state: {err}"));
                    }
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            start_nat_assessment,
            start_p2p_assessment,
            start_link_assessment,
            cancel_current,
            list_history,
            get_report,
            delete_report,
            get_current_state,
            open_external_url,
            download_and_install_update,
            install_downloaded_update,
            cancel_update_download
        ])
        .build(tauri::generate_context!())
        .expect("error while building NetEval GUI application");

    app.run(|app_handle, event| {
        if let tauri::RunEvent::ExitRequested { .. } = event {
            if let Some(state) = app_handle.try_state::<GuiState>() {
                let orch = state.orchestrator.clone();
                tauri::async_runtime::block_on(async move {
                    let _ = orch.cancel_current(Some("app_exit".to_string())).await;
                });
            }
        }
    });
}
