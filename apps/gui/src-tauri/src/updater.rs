use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use client_core::logger;
use futures_util::StreamExt;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

const PROGRESS_EVENT: &str = "update://progress";
const EMIT_INTERVAL: Duration = Duration::from_millis(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateStage {
    Downloading,
    Verifying,
    Installing,
    PermissionRequired,
    Completed,
    Cancelled,
    Error,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProgressEvent {
    pub stage: UpdateStage,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub percent: Option<u8>,
    pub speed_bps: u64,
    pub message: String,
    pub file_path: Option<String>,
}

pub struct UpdateManager {
    active_cancel: Mutex<Option<CancellationToken>>,
}

impl Default for UpdateManager {
    fn default() -> Self {
        Self::new()
    }
}

impl UpdateManager {
    pub fn new() -> Self {
        Self {
            active_cancel: Mutex::new(None),
        }
    }

    async fn try_acquire(&self) -> Result<CancellationToken, String> {
        let mut guard = self.active_cancel.lock().await;
        if guard.is_some() {
            return Err("已有更新正在下载中".to_string());
        }
        let token = CancellationToken::new();
        *guard = Some(token.clone());
        Ok(token)
    }

    async fn release(&self) {
        let mut guard = self.active_cancel.lock().await;
        *guard = None;
    }

    pub async fn cancel(&self) -> bool {
        let guard = self.active_cancel.lock().await;
        if let Some(token) = guard.as_ref() {
            token.cancel();
            true
        } else {
            false
        }
    }
}

struct ActiveDownloadGuard<'a> {
    manager: &'a UpdateManager,
}

impl Drop for ActiveDownloadGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.manager.active_cancel.try_lock() {
            *guard = None;
        }
    }
}

pub fn validate_update_url(url: &str) -> Result<(), String> {
    if !url.starts_with("https://") || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("无效的更新下载地址".to_string());
    }
    let after_scheme = &url["https://".len()..];
    let authority = after_scheme.split('/').next().unwrap_or("");
    let host = authority
        .split('@')
        .next_back()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let allowed = host == "github.com"
        || host.ends_with(".github.com")
        || host.ends_with(".githubusercontent.com");
    if !allowed || host.is_empty() {
        return Err(format!("不支持从非 GitHub 域名下载更新: {host}"));
    }
    Ok(())
}

pub fn sanitize_asset_filename(name: Option<&str>, fallback: &str) -> String {
    let raw = match name {
        Some(n) => n.rsplit(['/', '\\']).next().unwrap_or("").trim(),
        None => "",
    };
    if raw.is_empty() || raw.starts_with('.') {
        return fallback.to_string();
    }
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    if cleaned.is_empty() || cleaned.starts_with('.') || cleaned == ".." {
        fallback.to_string()
    } else {
        cleaned
    }
}

pub fn compute_percent(downloaded: u64, total: Option<u64>) -> Option<u8> {
    let total = total?;
    if total == 0 {
        return None;
    }
    let pct = downloaded.saturating_mul(100) / total;
    Some(pct.min(100) as u8)
}

pub fn validate_installer_magic(path: &Path) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|err| format!("读取安装包信息失败: {err}"))?;
    if meta.len() == 0 {
        return Err("下载的安装包为空文件".to_string());
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());

    let mut file = File::open(path).map_err(|err| format!("打开安装包失败: {err}"))?;
    let mut header = [0u8; 2];
    file.read_exact(&mut header)
        .map_err(|err| format!("安装包头部过短或损坏: {err}"))?;

    match ext.as_deref() {
        Some("apk") if &header != b"PK" => {
            return Err("下载的文件不是有效的 APK 安装包（文件头校验失败）".to_string());
        }
        Some("exe") if &header != b"MZ" => {
            return Err("下载的文件不是有效的 Windows EXE 安装包（文件头校验失败）".to_string());
        }
        _ => {}
    }

    Ok(())
}

fn default_asset_fallback() -> &'static str {
    #[cfg(target_os = "android")]
    {
        "neteval-update.apk"
    }
    #[cfg(target_os = "windows")]
    {
        "neteval-update-setup.exe"
    }
    #[cfg(not(any(target_os = "android", target_os = "windows")))]
    {
        "neteval-update.bin"
    }
}

fn emit_progress(app: &AppHandle, event: &UpdateProgressEvent) {
    if let Err(err) = app.emit(PROGRESS_EVENT, event) {
        logger::warn("updater", format!("failed to emit {PROGRESS_EVENT}: {err}"));
    }
}

fn emit_error(app: &AppHandle, downloaded: u64, total: Option<u64>, message: &str) -> UpdateProgressEvent {
    let ev = UpdateProgressEvent {
        stage: UpdateStage::Error,
        downloaded_bytes: downloaded,
        total_bytes: total,
        percent: compute_percent(downloaded, total),
        speed_bps: 0,
        message: message.to_string(),
        file_path: None,
    };
    emit_progress(app, &ev);
    ev
}

pub async fn download_and_install(
    app: AppHandle,
    manager: &UpdateManager,
    url: String,
    asset_name: Option<String>,
) -> Result<UpdateProgressEvent, String> {
    validate_update_url(&url)?;

    let token = manager.try_acquire().await?;
    let _active_guard = ActiveDownloadGuard { manager };

    let base_cache = app.path().app_cache_dir().unwrap_or_else(|err| {
        logger::warn("updater", format!("failed to resolve app_cache_dir, using temp_dir: {err}"));
        std::env::temp_dir()
    });
    let updates_dir = base_cache.join("updates");
    if let Err(err) = tokio::fs::create_dir_all(&updates_dir).await {
        let msg = format!("创建更新缓存目录失败: {err}");
        emit_error(&app, 0, None, &msg);
        manager.release().await;
        return Err(msg);
    }

    let final_name = sanitize_asset_filename(asset_name.as_deref(), default_asset_fallback());
    let final_path = updates_dir.join(&final_name);
    let part_path = updates_dir.join(format!("{final_name}.part"));

    let _ = tokio::fs::remove_file(&part_path).await;

    logger::info("updater", format!("starting update download url={url} target={final_path:?}"));

    emit_progress(
        &app,
        &UpdateProgressEvent {
            stage: UpdateStage::Downloading,
            downloaded_bytes: 0,
            total_bytes: None,
            percent: Some(0),
            speed_bps: 0,
            message: "正在连接下载服务器...".to_string(),
            file_path: None,
        },
    );

    let client = reqwest::Client::builder()
        .user_agent(format!("NetEval/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(|err| {
            let msg = format!("初始化 HTTP 下载客户端失败: {err}");
            emit_error(&app, 0, None, &msg);
            msg
        })?;

    let resp = tokio::select! {
        _ = token.cancelled() => {
            let ev = UpdateProgressEvent {
                stage: UpdateStage::Cancelled,
                downloaded_bytes: 0,
                total_bytes: None,
                percent: Some(0),
                speed_bps: 0,
                message: "已取消下载".to_string(),
                file_path: None,
            };
            emit_progress(&app, &ev);
            manager.release().await;
            return Ok(ev);
        }
        res = client.get(&url).send() => {
            match res {
                Ok(r) => r,
                Err(err) => {
                    let msg = format!("连接下载服务器失败: {err}");
                    logger::error("updater", &msg);
                    emit_error(&app, 0, None, &msg);
                    manager.release().await;
                    return Err(msg);
                }
            }
        }
    };

    if !resp.status().is_success() {
        let msg = format!("下载失败（HTTP {}）", resp.status().as_u16());
        logger::error("updater", format!("{msg} for {url}"));
        emit_error(&app, 0, None, &msg);
        manager.release().await;
        return Err(msg);
    }

    let total_bytes = resp.content_length().filter(|&len| len > 0);
    let mut file = match tokio::fs::File::create(&part_path).await {
        Ok(f) => f,
        Err(err) => {
            let msg = format!("创建临时安装包文件失败: {err}");
            logger::error("updater", &msg);
            emit_error(&app, 0, total_bytes, &msg);
            manager.release().await;
            return Err(msg);
        }
    };

    let mut downloaded_bytes: u64 = 0;
    let started_at = Instant::now();
    let mut last_emit = Instant::now();
    let mut window_start = Instant::now();
    let mut window_bytes: u64 = 0;
    let mut last_speed_bps: u64 = 0;
    let mut stream = resp.bytes_stream();

    loop {
        tokio::select! {
            _ = token.cancelled() => {
                drop(file);
                let _ = tokio::fs::remove_file(&part_path).await;
                let ev = UpdateProgressEvent {
                    stage: UpdateStage::Cancelled,
                    downloaded_bytes,
                    total_bytes,
                    percent: compute_percent(downloaded_bytes, total_bytes),
                    speed_bps: 0,
                    message: "已取消下载".to_string(),
                    file_path: None,
                };
                emit_progress(&app, &ev);
                logger::info("updater", "update download cancelled");
                manager.release().await;
                return Ok(ev);
            }
            next = stream.next() => {
                match next {
                    Some(Ok(chunk)) => {
                        if let Err(err) = file.write_all(&chunk).await {
                            drop(file);
                            let _ = tokio::fs::remove_file(&part_path).await;
                            let msg = format!("写入安装包失败: {err}");
                            logger::error("updater", &msg);
                            emit_error(&app, downloaded_bytes, total_bytes, &msg);
                            manager.release().await;
                            return Err(msg);
                        }
                        let len = chunk.len() as u64;
                        downloaded_bytes = downloaded_bytes.saturating_add(len);
                        window_bytes = window_bytes.saturating_add(len);

                        let win_elapsed = window_start.elapsed();
                        if win_elapsed >= Duration::from_millis(400) {
                            let secs = win_elapsed.as_secs_f64();
                            if secs > 0.0 {
                                last_speed_bps = (window_bytes as f64 / secs) as u64;
                            }
                            window_start = Instant::now();
                            window_bytes = 0;
                        } else if last_speed_bps == 0 {
                            let total_secs = started_at.elapsed().as_secs_f64();
                            if total_secs > 0.05 {
                                last_speed_bps = (downloaded_bytes as f64 / total_secs) as u64;
                            }
                        }

                        if last_emit.elapsed() >= EMIT_INTERVAL {
                            last_emit = Instant::now();
                            emit_progress(
                                &app,
                                &UpdateProgressEvent {
                                    stage: UpdateStage::Downloading,
                                    downloaded_bytes,
                                    total_bytes,
                                    percent: compute_percent(downloaded_bytes, total_bytes),
                                    speed_bps: last_speed_bps,
                                    message: "正在下载更新包...".to_string(),
                                    file_path: None,
                                },
                            );
                        }
                    }
                    Some(Err(err)) => {
                        drop(file);
                        let _ = tokio::fs::remove_file(&part_path).await;
                        let msg = format!("下载更新流中断: {err}");
                        logger::error("updater", &msg);
                        emit_error(&app, downloaded_bytes, total_bytes, &msg);
                        manager.release().await;
                        return Err(msg);
                    }
                    None => break,
                }
            }
        }
    }

    if let Err(err) = file.flush().await {
        drop(file);
        let _ = tokio::fs::remove_file(&part_path).await;
        let msg = format!("刷新安装包文件缓冲失败: {err}");
        logger::error("updater", &msg);
        emit_error(&app, downloaded_bytes, total_bytes, &msg);
        manager.release().await;
        return Err(msg);
    }
    drop(file);

    if tokio::fs::try_exists(&final_path).await.unwrap_or(false) {
        let _ = tokio::fs::remove_file(&final_path).await;
    }
    if let Err(err) = tokio::fs::rename(&part_path, &final_path).await {
        let _ = tokio::fs::remove_file(&part_path).await;
        let msg = format!("保存安装包失败: {err}");
        logger::error("updater", &msg);
        emit_error(&app, downloaded_bytes, total_bytes, &msg);
        manager.release().await;
        return Err(msg);
    }

    emit_progress(
        &app,
        &UpdateProgressEvent {
            stage: UpdateStage::Verifying,
            downloaded_bytes,
            total_bytes: total_bytes.or(Some(downloaded_bytes)),
            percent: Some(100),
            speed_bps: 0,
            message: "下载完成，正在校验安装包...".to_string(),
            file_path: Some(final_path.to_string_lossy().into_owned()),
        },
    );

    if let Err(err) = validate_installer_magic(&final_path) {
        let _ = tokio::fs::remove_file(&final_path).await;
        logger::error("updater", &err);
        emit_error(&app, downloaded_bytes, total_bytes, &err);
        manager.release().await;
        return Err(err);
    }

    manager.release().await;
    install_file(&app, &final_path, Some(downloaded_bytes))
}

pub fn install_file(
    app: &AppHandle,
    path: &Path,
    known_size: Option<u64>,
) -> Result<UpdateProgressEvent, String> {
    if !path.is_file() {
        let msg = "安装包文件不存在，请重新下载".to_string();
        emit_error(app, 0, None, &msg);
        return Err(msg);
    }
    if let Err(err) = validate_installer_magic(path) {
        emit_error(app, 0, None, &err);
        return Err(err);
    }

    let size = known_size.unwrap_or_else(|| {
        std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    });
    let file_path_str = path.to_string_lossy().into_owned();

    #[cfg(target_os = "android")]
    {
        use tauri_plugin_android_updater::{AndroidInstallOutcome, AndroidUpdaterExt};

        match app.android_updater().install_apk(path) {
            Ok(AndroidInstallOutcome::PermissionRequired) => {
                let ev = UpdateProgressEvent {
                    stage: UpdateStage::PermissionRequired,
                    downloaded_bytes: size,
                    total_bytes: Some(size),
                    percent: Some(100),
                    speed_bps: 0,
                    message: "请在系统设置中允许「安装未知应用」，授权后返回点击「继续安装」"
                        .to_string(),
                    file_path: Some(file_path_str),
                };
                emit_progress(app, &ev);
                Ok(ev)
            }
            Ok(AndroidInstallOutcome::Launched) => {
                let ev = UpdateProgressEvent {
                    stage: UpdateStage::Installing,
                    downloaded_bytes: size,
                    total_bytes: Some(size),
                    percent: Some(100),
                    speed_bps: 0,
                    message: "已调起系统安装程序，请在系统界面确认安装".to_string(),
                    file_path: Some(file_path_str),
                };
                emit_progress(app, &ev);
                Ok(ev)
            }
            Err(err) => {
                logger::error("updater", format!("android install_apk failed: {err}"));
                emit_error(app, size, Some(size), &err);
                Err(err)
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let spawn_res = std::process::Command::new("cmd")
            .args(["/C", "start", "", &file_path_str])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
        if let Err(err) = spawn_res {
            let msg = format!("启动安装程序失败: {err}");
            logger::error("updater", &msg);
            emit_error(app, size, Some(size), &msg);
            return Err(msg);
        }

        let ev = UpdateProgressEvent {
            stage: UpdateStage::Installing,
            downloaded_bytes: size,
            total_bytes: Some(size),
            percent: Some(100),
            speed_bps: 0,
            message: "已启动安装程序，应用即将自动关闭以完成更新...".to_string(),
            file_path: Some(file_path_str),
        };
        emit_progress(app, &ev);
        logger::info("updater", format!("launched windows installer: {path:?}"));

        let app_clone = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            app_clone.exit(0);
        });

        Ok(ev)
    }

    #[cfg(not(any(target_os = "android", target_os = "windows")))]
    {
        let ev = UpdateProgressEvent {
            stage: UpdateStage::Completed,
            downloaded_bytes: size,
            total_bytes: Some(size),
            percent: Some(100),
            speed_bps: 0,
            message: format!("安装包已下载完成: {file_path_str}"),
            file_path: Some(file_path_str),
        };
        emit_progress(app, &ev);
        Ok(ev)
    }
}

pub fn resolve_cached_installer_path(app: &AppHandle, file_path: &str) -> Result<PathBuf, String> {
    let base_cache = app
        .path()
        .app_cache_dir()
        .unwrap_or_else(|_| std::env::temp_dir());
    let updates_dir = base_cache.join("updates");
    let candidate = PathBuf::from(file_path);
    let canon_dir = std::fs::canonicalize(&updates_dir)
        .map_err(|_| "更新缓存目录不存在，请重新下载".to_string())?;
    let canon_file = std::fs::canonicalize(&candidate)
        .map_err(|_| "安装包文件不存在，请重新下载".to_string())?;
    if !canon_file.starts_with(&canon_dir) {
        return Err("非法安装包路径".to_string());
    }
    Ok(canon_file)
}
