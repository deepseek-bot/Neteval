use std::path::Path;

use tauri::{
    plugin::{Builder, TauriPlugin},
    Manager, Runtime,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AndroidInstallOutcome {
    Launched,
    PermissionRequired,
}

#[cfg(target_os = "android")]
mod imp {
    use std::path::Path;

    use serde::{Deserialize, Serialize};
    use tauri::{
        plugin::{PluginApi, PluginHandle},
        AppHandle, Runtime,
    };

    use super::AndroidInstallOutcome;

    const PLUGIN_IDENTIFIER: &str = "com.neteval.androidupdater";

    #[derive(Serialize)]
    struct InstallApkPayload<'a> {
        path: &'a str,
    }

    #[derive(Deserialize)]
    struct InstallApkResponse {
        status: String,
    }

    #[derive(Serialize)]
    struct OpenUrlPayload<'a> {
        url: &'a str,
    }

    #[derive(Deserialize)]
    struct OpenUrlResponse {
        opened: bool,
    }

    pub struct AndroidUpdater<R: Runtime>(PluginHandle<R>);

    impl<R: Runtime> AndroidUpdater<R> {
        pub fn install_apk(&self, path: &Path) -> Result<AndroidInstallOutcome, String> {
            let path_str = path
                .to_str()
                .ok_or_else(|| "APK 路径包含无效 UTF-8 字符".to_string())?;
            let resp: InstallApkResponse = self
                .0
                .run_mobile_plugin("installApk", InstallApkPayload { path: path_str })
                .map_err(|err| format!("调用安卓安装器失败: {err}"))?;
            match resp.status.as_str() {
                "permission_required" => Ok(AndroidInstallOutcome::PermissionRequired),
                "launched" => Ok(AndroidInstallOutcome::Launched),
                other => Err(format!("安卓安装器返回未知状态: {other}")),
            }
        }

        pub fn open_url(&self, url: &str) -> Result<bool, String> {
            let resp: OpenUrlResponse = self
                .0
                .run_mobile_plugin("openUrl", OpenUrlPayload { url })
                .map_err(|err| format!("调用系统浏览器失败: {err}"))?;
            Ok(resp.opened)
        }
    }

    pub fn init<R: Runtime, C: serde::de::DeserializeOwned>(
        _app: &AppHandle<R>,
        api: PluginApi<R, C>,
    ) -> Result<AndroidUpdater<R>, Box<dyn std::error::Error>> {
        let handle = api.register_android_plugin(PLUGIN_IDENTIFIER, "AndroidUpdaterPlugin")?;
        Ok(AndroidUpdater(handle))
    }
}

#[cfg(not(target_os = "android"))]
mod imp {
    use std::marker::PhantomData;
    use std::path::Path;

    use tauri::{plugin::PluginApi, AppHandle, Runtime};

    use super::AndroidInstallOutcome;

    pub struct AndroidUpdater<R: Runtime>(PhantomData<fn() -> R>);

    impl<R: Runtime> AndroidUpdater<R> {
        pub fn install_apk(&self, _path: &Path) -> Result<AndroidInstallOutcome, String> {
            Err("android_only".to_string())
        }

        pub fn open_url(&self, _url: &str) -> Result<bool, String> {
            Ok(false)
        }
    }

    pub fn init<R: Runtime, C: serde::de::DeserializeOwned>(
        _app: &AppHandle<R>,
        _api: PluginApi<R, C>,
    ) -> Result<AndroidUpdater<R>, Box<dyn std::error::Error>> {
        Ok(AndroidUpdater(PhantomData))
    }
}

pub use imp::AndroidUpdater;

pub trait AndroidUpdaterExt<R: Runtime> {
    fn android_updater(&self) -> &AndroidUpdater<R>;
}

impl<R: Runtime, T: Manager<R>> AndroidUpdaterExt<R> for T {
    fn android_updater(&self) -> &AndroidUpdater<R> {
        self.state::<AndroidUpdater<R>>().inner()
    }
}

pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("android-updater")
        .setup(|app, api| {
            let updater = imp::init(app, api)?;
            app.manage(updater);
            Ok(())
        })
        .build()
}

pub fn is_valid_install_path(path: &Path) -> bool {
    path.is_file()
}
