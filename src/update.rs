//! Self-update from the project's GitHub releases.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{fs, io};

use futures::StreamExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{Sizable as _, WindowExt as _};
use gpui_kit::{App, Window};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;

use crate::api::upload::hex;
use crate::api::{self, Error, Result};
use crate::runtime;

const LATEST: &str = "https://api.github.com/repos/dream10201/pan115/releases/latest";
const STAGING: &str = ".pan115-update";

#[cfg(target_os = "linux")]
const PACKAGE: &str = "unknown-linux-gnu.tar.gz";
#[cfg(target_os = "windows")]
const PACKAGE: &str = "pc-windows-msvc.zip";
#[cfg(target_os = "macos")]
const PACKAGE: &str = "apple-darwin.dmg";

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Debug, Clone, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    digest: Option<String>,
}

#[derive(Debug, Clone)]
struct Update {
    version: String,
    asset: Asset,
}

struct Available;
struct Installing;

/// Checks for a newer release in the background and offers to install it.
pub fn offer(window: &mut Window, cx: &mut App) {
    let check = runtime::spawn(async {
        remove_leftovers();
        Ok(newer(latest().await?, env!("CARGO_PKG_VERSION")))
    });
    window
        .spawn(cx, async move |cx| {
            if let Ok(Some(update)) = check.await {
                cx.update(|window, cx| notify(update, window, cx)).ok();
            }
        })
        .detach();
}

fn notify(update: Update, window: &mut Window, cx: &mut App) {
    let title = format!("发现新版本 {}", update.version);
    window.push_notification(
        Notification::info("更新完成后应用会自动重启，进行中的传输将被中断。")
            .id::<Available>()
            .title(title)
            .action(move |_, _, cx| {
                let update = update.clone();
                Button::new("install-update").primary().small().label("更新").on_click(cx.listener(
                    move |notification, _, window, cx| {
                        notification.dismiss(window, cx);
                        install_and_restart(update.clone(), window, cx);
                    },
                ))
            }),
        cx,
    );
}

fn install_and_restart(update: Update, window: &mut Window, cx: &mut App) {
    let message = format!("正在下载并安装 {}…", update.version);
    window.push_notification(Notification::info(message).id::<Installing>().autohide(false), cx);
    let install = runtime::spawn(async move { install(update, install_target()?).await });
    window
        .spawn(cx, async move |cx| {
            let result = install.await;
            cx.update(|window, cx| match result {
                Ok(relaunch) => {
                    cx.set_restart_path(relaunch);
                    cx.restart();
                }
                Err(error) => {
                    window.remove_notification::<Installing>(cx);
                    window.push_notification(Notification::error(format!("更新失败：{error}")), cx);
                }
            })
            .ok();
        })
        .detach();
}

async fn latest() -> Result<Release> {
    let response = api::http()
        .get(LATEST)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()?;
    Ok(response.json().await?)
}

/// The update to `release`, when it is newer than `current` and ships a package for this platform.
fn newer(release: Release, current: &str) -> Option<Update> {
    if parse_version(&release.tag_name)? <= parse_version(current)? {
        return None;
    }
    let name = format!("pan115-{}-{}-{PACKAGE}", release.tag_name, std::env::consts::ARCH);
    let asset = release.assets.into_iter().find(|asset| asset.name == name)?;
    Some(Update { version: release.tag_name, asset })
}

fn parse_version(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.strip_prefix('v').unwrap_or(version).split('.').map(|part| part.parse().ok());
    let parsed = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(parsed)
}

/// Replaces `target` with the update and returns the path to relaunch.
async fn install(update: Update, target: PathBuf) -> Result<PathBuf> {
    let staging = Staging::create(&target)?;
    let package = staging.0.join("package");
    download(&update.asset, &package).await?;
    tokio::task::spawn_blocking(move || {
        let unpacked = unpack(&package, &staging.0)?;
        replace(&unpacked, &target, &staging.0.join("retired"))?;
        Ok(target)
    })
    .await
    .map_err(|error| Error::Local(error.to_string()))?
}

async fn download(asset: &Asset, path: &Path) -> Result<()> {
    let expected = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .ok_or_else(|| Error::Local("更新包缺少 SHA-256 校验值".into()))?;
    let response = api::http().get(&asset.browser_download_url).send().await?.error_for_status()?;
    let mut body = response.bytes_stream();
    let mut file = tokio::fs::File::create(path).await?;
    let mut hasher = Sha256::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    if !hex(&hasher.finalize()).eq_ignore_ascii_case(expected) {
        return Err(Error::Local("更新包校验失败".into()));
    }
    Ok(())
}

/// The executable (Linux, Windows) or app bundle (macOS) an update replaces.
fn install_target() -> io::Result<PathBuf> {
    let executable = std::env::current_exe()?;
    if !cfg!(target_os = "macos") {
        return Ok(executable);
    }
    executable
        .ancestors()
        .nth(3)
        .filter(|bundle| bundle.extension() == Some(OsStr::new("app")))
        .map(Path::to_path_buf)
        .ok_or_else(|| io::Error::other("仅支持更新以 .app 形式安装的应用"))
}

fn staging_dir(target: &Path) -> io::Result<PathBuf> {
    target
        .parent()
        .map(|dir| dir.join(STAGING))
        .ok_or_else(|| io::Error::other("无法确定安装目录"))
}

/// Windows cannot delete a running executable, so the one an update replaced is removed on the next launch.
fn remove_leftovers() {
    if cfg!(windows)
        && let Ok(dir) = install_target().and_then(|target| staging_dir(&target))
    {
        let _ = fs::remove_dir_all(dir);
    }
}

/// Scratch directory beside the install target, so the final rename stays on one file system.
struct Staging(PathBuf);

impl Staging {
    fn create(target: &Path) -> Result<Self> {
        let dir = staging_dir(target)?;
        match fs::remove_dir_all(&dir) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        fs::create_dir(&dir).map_err(|error| {
            let parent = dir.parent().unwrap_or(&dir).display();
            Error::Local(format!("无法写入安装目录 {parent}：{error}"))
        })?;
        Ok(Self(dir))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(target_os = "linux")]
fn unpack(package: &Path, dir: &Path) -> Result<PathBuf> {
    run(Command::new("tar").arg("-xzf").arg(package).arg("-C").arg(dir))?;
    unpacked(dir.join("pan115"), "pan115")
}

#[cfg(target_os = "windows")]
fn unpack(package: &Path, dir: &Path) -> Result<PathBuf> {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let tar = Path::new(&root).join("System32").join("tar.exe");
    run(Command::new(tar).arg("-xf").arg(package).arg("-C").arg(dir))?;
    unpacked(dir.join("pan115.exe"), "pan115.exe")
}

#[cfg(target_os = "macos")]
fn unpack(package: &Path, dir: &Path) -> Result<PathBuf> {
    let volume = dir.join("volume");
    let bundle = dir.join("Pan115.app");
    fs::create_dir(&volume)?;
    run(Command::new("hdiutil")
        .args(["attach", "-nobrowse", "-noautoopen", "-readonly", "-mountpoint"])
        .arg(&volume)
        .arg(package))?;
    let copied = run(Command::new("ditto").arg(volume.join("Pan115.app")).arg(&bundle));
    let detached = run(Command::new("hdiutil").args(["detach", "-force"]).arg(&volume));
    copied?;
    detached?;
    unpacked(bundle.join("Contents/MacOS/pan115"), "Pan115.app")?;
    Ok(bundle)
}

fn unpacked(path: PathBuf, name: &str) -> Result<PathBuf> {
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => Ok(path),
        _ => Err(Error::Local(format!("更新包中缺少 {name}"))),
    }
}

fn run(command: &mut Command) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command.stdin(Stdio::null()).output()?;
    if output.status.success() {
        return Ok(());
    }
    Err(Error::Local(format!(
        "{} 执行失败：{}",
        command.get_program().to_string_lossy(),
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

/// Moves `unpacked` to `target`; a running executable or bundle that cannot be overwritten in place is moved to `retired` first.
fn replace(unpacked: &Path, target: &Path, retired: &Path) -> io::Result<()> {
    if cfg!(target_os = "linux") {
        return fs::rename(unpacked, target);
    }
    fs::rename(target, retired)?;
    fs::rename(unpacked, target).inspect_err(|_| {
        let _ = fs::rename(retired, target);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str) -> Release {
        let asset = |name: String| Asset {
            name,
            browser_download_url: String::new(),
            digest: None,
        };
        Release {
            tag_name: tag.into(),
            assets: vec![
                asset(format!("pan115-{tag}-{}-{PACKAGE}", std::env::consts::ARCH)),
                asset(format!("pan115-{tag}-other-{PACKAGE}")),
            ],
        }
    }

    #[test]
    fn parses_versions() {
        assert_eq!(parse_version("v1.20.3"), Some([1, 20, 3]));
        assert_eq!(parse_version("0.0.1"), Some([0, 0, 1]));
        for invalid in ["v1.2", "v1.2.3.4", "v1.2.3-rc1", "latest"] {
            assert_eq!(parse_version(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn offers_only_newer_releases_for_this_platform() {
        let update = newer(release("v0.1.0"), "0.0.9").expect("newer release");
        assert_eq!(update.version, "v0.1.0");
        assert!(update.asset.name.contains(std::env::consts::ARCH));
        assert!(newer(release("v0.0.9"), "0.0.9").is_none());
        assert!(newer(release("v0.0.8"), "0.0.9").is_none());
        let mut foreign = release("v0.1.0");
        foreign.assets.remove(0);
        assert!(newer(foreign, "0.0.9").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unpacks_and_replaces_the_executable() {
        let root = std::env::temp_dir().join(format!("pan115-update-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("pan115"), "new").unwrap();
        let package = root.join("package.tar.gz");
        run(Command::new("tar").arg("-czf").arg(&package).arg("-C").arg(&source).arg("pan115")).unwrap();
        let target = root.join("pan115");
        fs::write(&target, "old").unwrap();

        let staging = Staging::create(&target).unwrap();
        let unpacked = unpack(&package, &staging.0).unwrap();
        replace(&unpacked, &target, &staging.0.join("retired")).unwrap();
        drop(staging);

        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert!(!root.join(STAGING).exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rejects_packages_without_the_executable() {
        let root = std::env::temp_dir().join(format!("pan115-update-empty-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        assert!(unpacked(root.join("pan115"), "pan115").is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    #[ignore = "downloads the latest release from GitHub"]
    async fn installs_the_latest_release() {
        let root = std::env::temp_dir().join(format!("pan115-update-live-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let target = root.join(if cfg!(windows) { "pan115.exe" } else { "pan115" });
        fs::write(&target, "old").unwrap();
        let update = newer(latest().await.unwrap(), "0.0.0").expect("a release for this platform");
        let relaunch = install(update, target.clone()).await.unwrap();
        assert_eq!(relaunch, target);
        assert!(fs::metadata(&target).unwrap().len() > 1 << 20);
        fs::remove_dir_all(&root).unwrap();
    }
}
