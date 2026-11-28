//! Says when there's a newer version, and installs it when the user says so. The installer is
//! checked against the key the releases are signed with before it runs.

use std::time::Duration;

use tauri::{AppHandle, Manager};
use tauri_plugin_updater::UpdaterExt;

use crate::notifications::{self, Arrival};

/// Long enough after starting for the agent to have said whether to ask.
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(60);
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// How long the agent has to stop before the installer stops whatever is left of it.
const AGENT_STOPS_WITHIN: Duration = Duration::from_secs(2);

/// Asks whether there's a newer version once the app has started, and then once a day.
pub async fn keep_checking(app: AppHandle) {
    if cfg!(debug_assertions) || !installed() {
        return;
    }
    tokio::time::sleep(FIRST_CHECK_AFTER).await;
    loop {
        if allowed(&app) {
            match newer_version(&app).await {
                Ok(Some(version)) => notifications::offer_update(&app, version),
                Ok(None) => {}
                Err(error) => tracing::info!(%error, "can't tell whether there's a newer version"),
            }
        }
        tokio::time::sleep(CHECK_EVERY).await;
    }
}

/// Installed, rather than unpacked from the zip file, which has no installer to update it with.
/// The installer puts its uninstaller beside the program.
fn installed() -> bool {
    std::env::current_exe().is_ok_and(|exe| exe.with_file_name("uninstall.exe").is_file())
}

/// The user hasn't turned it off. Until the agent has said, that isn't known.
fn allowed(app: &AppHandle) -> bool {
    crate::lock(&app.state::<crate::Bridge>().latest)
        .as_ref()
        .is_some_and(|state| state.rules.check_for_updates)
}

async fn newer_version(app: &AppHandle) -> tauri_plugin_updater::Result<Option<String>> {
    Ok(app.updater()?.check().await?.map(|update| update.version))
}

/// Downloads the newer version and installs it, which closes this program and starts it again.
pub fn install(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        if let Err(error) = download_and_install(&app).await {
            tracing::warn!(%error, "can't update");
            notifications::show(
                &app,
                Arrival {
                    title: "Hackerman couldn't update".into(),
                    text: error.to_string(),
                    folder: None,
                },
            );
        }
    });
}

async fn download_and_install(app: &AppHandle) -> tauri_plugin_updater::Result<()> {
    let stopping = app.clone();
    let updater = app
        .updater_builder()
        // The installer replaces the program the agent runs too. Asked first, the agent can
        // finish what it's doing.
        .on_before_exit(move || {
            crate::stop_agent(&stopping);
            std::thread::sleep(AGENT_STOPS_WITHIN);
        })
        .build()?;
    let Some(update) = updater.check().await? else {
        return Ok(());
    };
    tracing::info!(version = update.version, "installing a newer version");
    update.download_and_install(|_, _| {}, || {}).await?;
    // On Windows, installing has closed the program already, and the installer starts it again.
    app.restart();
}
