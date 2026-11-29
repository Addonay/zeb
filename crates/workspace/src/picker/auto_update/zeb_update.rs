use super::{AutoUpdateEvent, AutoUpdateStatus, AutoUpdater};
use crate::notifications::{
    NotificationId, show_app_notification, simple_message_notification::MessageNotification,
};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _, AsyncApp, Entity, TaskExt as _};
use http_client::{HttpClient, HttpRequestExt as _, Request};
use project::github_releases::{AssetKind, GithubRelease, download_server_binary};
use semver::Version;
use smol::io::AsyncReadExt as _;
use std::{path::PathBuf, sync::Arc, time::Duration};

const REPOSITORY: &str = "Addonay/zeb";

struct ZebUpdateAvailable;

#[derive(Clone)]
struct Update {
    version: Version,
    url: String,
    digest: String,
}

pub(super) fn installed_executable() -> Option<PathBuf> {
    if !cfg!(target_arch = "x86_64") {
        return None;
    }
    let bundle = paths::home_dir().join(".local/zeb.app");
    let executable = bundle.join("libexec/zeb-editor");
    (std::env::current_exe().ok().as_ref() == Some(&executable)
        && bundle.join("share/zeb-version").is_file())
    .then_some(executable)
}

fn release_version(mut version: Version) -> Version {
    version.build = semver::BuildMetadata::EMPTY;
    version
}

async fn latest_update(http: &dyn HttpClient, installed: &Version) -> Result<Option<Update>> {
    let request = Request::get(format!(
        "https://api.github.com/repos/{REPOSITORY}/releases/latest"
    ))
    .header("Accept", "application/vnd.github+json")
    .timeout(Duration::from_secs(30))
    .body(Default::default())?;
    let mut response = http.send(request).await.context("checking Zeb releases")?;
    if response.status() == http_client::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    ensure!(
        response.status().is_success(),
        "GitHub release check returned {}",
        response.status()
    );

    let mut body = Vec::new();
    response
        .body_mut()
        .take(1024 * 1024)
        .read_to_end(&mut body)
        .await?;
    let release: GithubRelease =
        serde_json::from_slice(&body).context("reading Zeb release metadata")?;
    let version: Version = release
        .tag_name
        .strip_prefix('v')
        .context("invalid Zeb release tag")?
        .parse()?;
    if release.pre_release || !version.pre.is_empty() || version <= *installed {
        return Ok(None);
    }

    let name = format!("zeb-linux-{}.tar.gz", std::env::consts::ARCH);
    let asset = release
        .assets
        .into_iter()
        .find(|asset| asset.name == name)
        .context("the latest Zeb release has no Linux build for this architecture")?;
    let url = format!("https://github.com/{REPOSITORY}/releases/download/v{version}/{name}");
    ensure!(
        asset.browser_download_url == url,
        "unexpected Zeb release download URL"
    );
    let digest = asset
        .digest
        .filter(|digest| digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .context("the Zeb release is missing a valid SHA-256 checksum")?;
    Ok(Some(Update {
        version,
        url,
        digest,
    }))
}

pub(super) async fn check(
    updater: &Entity<AutoUpdater>,
    executable: PathBuf,
    cx: &mut AsyncApp,
) -> Result<()> {
    let (previous_status, installed_version, http) = updater.update(cx, |updater, cx| {
        let previous_status = std::mem::replace(&mut updater.status, AutoUpdateStatus::Checking);
        cx.notify();
        (
            previous_status,
            release_version(updater.current_version()),
            updater.client.http_client(),
        )
    });

    let active_version = match &previous_status {
        AutoUpdateStatus::Updated { version } => version,
        _ => &installed_version,
    };
    let update = latest_update(&*http, active_version).await?;
    updater.update(cx, |updater, cx| {
        updater.status = if matches!(previous_status, AutoUpdateStatus::Updated { .. }) {
            previous_status
        } else {
            AutoUpdateStatus::Idle
        };
        if update.is_none() && updater.update_check_type.is_manual() {
            cx.emit(AutoUpdateEvent::UpToDate);
        }
        cx.notify();
    });
    if let Some(update) = update {
        let weak_updater = updater.downgrade();
        cx.update(|cx| {
            show_app_notification(
                NotificationId::unique::<ZebUpdateAvailable>(),
                cx,
                move |cx| {
                    let weak_updater = weak_updater.clone();
                    let update = update.clone();
                    let executable = executable.clone();
                    let installed_version = installed_version.clone();
                    cx.new(|cx| {
                        MessageNotification::new(format!("Zeb {} is available", update.version), cx)
                            .primary_message("Install Update")
                            .primary_on_click(move |_, cx| {
                                if let Some(updater) = weak_updater.upgrade() {
                                    install(
                                        &updater,
                                        update.clone(),
                                        executable.clone(),
                                        installed_version.clone(),
                                        cx,
                                    );
                                }
                            })
                    })
                },
            );
        });
    }
    Ok(())
}

fn install(
    updater: &Entity<AutoUpdater>,
    update: Update,
    executable: PathBuf,
    installed_version: Version,
    cx: &mut App,
) {
    updater.update(cx, |updater, cx| {
        if updater.pending_poll.is_some() {
            return;
        }
        let http = updater.client.http_client();
        let version = update.version.clone();
        updater.status = AutoUpdateStatus::Downloading {
            version,
            progress: None,
        };
        updater.pending_poll = Some(cx.spawn(async move |updater, cx| {
            let result = async {
                let installer = super::InstallerDir::new().await?;
                let unpacked = installer.path().join("zeb-release");
                let executor = cx.background_executor().clone();
                download_server_binary(
                    &executor,
                    http,
                    &update.url,
                    Some(&update.digest),
                    &unpacked,
                    AssetKind::TarGz,
                )
                .await?;
                let packaged_version = smol::fs::read_to_string(unpacked.join("VERSION")).await?;
                ensure!(
                    packaged_version.trim() == update.version.to_string(),
                    "Zeb archive version does not match its release"
                );
                updater.update(cx, |updater, cx| {
                    updater.status = AutoUpdateStatus::Installing {
                        version: update.version.clone(),
                    };
                    cx.notify();
                })?;
                let output = util::command::new_command("sh")
                    .arg(unpacked.join("script/install.sh"))
                    .arg(unpacked.join("build"))
                    .env_remove("ZEB_CHANNEL")
                    .env("ZEB_UPDATE_FROM", installed_version.to_string())
                    .output()
                    .await
                    .context("running the Zeb installer")?;
                ensure!(
                    output.status.success(),
                    "Zeb installer failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if result.is_ok() {
                cx.update(|cx| cx.set_restart_path(executable));
            }
            updater
                .update(cx, |updater, cx| {
                    updater.pending_poll = None;
                    updater.status = match result {
                        Ok(()) => {
                            updater
                                .set_should_show_update_notification(true, cx)
                                .detach_and_log_err(cx);
                            AutoUpdateStatus::Updated {
                                version: update.version,
                            }
                        }
                        Err(error) => {
                            log::error!("Zeb update failed: {error:#}");
                            AutoUpdateStatus::Errored {
                                error: Arc::new(error),
                            }
                        }
                    };
                    cx.notify();
                })
                .ok()
        }));
        cx.notify();
    });
}
