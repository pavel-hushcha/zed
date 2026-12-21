//! How dev builds of Zed get their remote server.
//!
//! Official builds download a published server that matches their version. A
//! dev build has none, so it takes one from `<data dir>/remote_servers` and
//! uploads it to the host: the server released together with the build, which
//! it downloads by itself, or one that was built on this machine.

use crate::{RemoteOs, RemotePlatform};
use anyhow::{Context as _, Result};
use gpui::AsyncApp;

/// A remote server binary that was built on this machine for a dev build of Zed.
pub(super) struct PrebuiltDevServer {
    pub(super) path: std::path::PathBuf,
    /// Changes whenever the binary is rebuilt, so that hosts with an older copy get the
    /// new one.
    pub(super) fingerprint: String,
}

/// Where the remote server that was built together with this dev build can be downloaded
/// from, with `{os}` and `{arch}` standing for the host's platform. The workflow that
/// builds releases of this fork sets it to the URL of the release's own remote server, so
/// that a released build gets the matching server by itself.
const DEV_REMOTE_SERVER_URL: Option<&str> = option_env!("ZED_DEV_REMOTE_SERVER_URL");

const DEV_REMOTE_SERVER_PREFIX: &str = "zed-remote-server-dev-";

/// The release that `url_template` downloads from, as it appears in file names. Release
/// assets are at `.../releases/download/<release>/<file>`.
fn dev_server_release(url_template: &str) -> Option<String> {
    let release = url_template
        .rsplit('/')
        .nth(1)?
        .chars()
        .map(|character| {
            // Dashes separate the parts of a file name, so a release can't contain any.
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    (!release.is_empty()).then_some(release)
}

/// The URL of the remote server released with this build, and the name it is kept under
/// in `<data dir>/remote_servers`. The name includes the release, so that the server of
/// another release is never mistaken for it.
fn released_dev_server(platform: &RemotePlatform) -> Option<(String, String)> {
    let template = DEV_REMOTE_SERVER_URL.filter(|url| !url.is_empty())?;
    let os = platform.os.as_str();
    let arch = platform.arch.as_str();
    let url = template.replace("{os}", os).replace("{arch}", arch);
    let release = dev_server_release(template)?;
    Some((
        url,
        format!("{DEV_REMOTE_SERVER_PREFIX}{release}-{os}-{arch}.gz"),
    ))
}

/// Whether a file in `remote_servers` is a remote server that was downloaded for a release
/// other than `release`. Servers that were put there by hand have no release in their
/// name (`zed-remote-server-dev-<os>-<arch>`), and are never stale.
fn is_stale_released_dev_server(file_name: &str, release: &str) -> bool {
    let Some(rest) = file_name.strip_prefix(DEV_REMOTE_SERVER_PREFIX) else {
        return false;
    };
    let Some((first_part, _)) = rest.split_once('-') else {
        return false;
    };
    let is_os = [RemoteOs::Linux, RemoteOs::MacOs, RemoteOs::Windows]
        .iter()
        .any(|os| os.as_str() == first_part);
    !is_os && first_part != release
}

/// Deletes the remote servers that were downloaded for other releases than this build's.
async fn delete_stale_released_dev_servers(directory: &std::path::Path, release: &str) {
    use futures::StreamExt as _;

    let Ok(mut entries) = smol::fs::read_dir(directory).await else {
        return;
    };
    while let Some(entry) = entries.next().await {
        let Ok(entry) = entry else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        if is_stale_released_dev_server(file_name, release) {
            log::info!("deleting the remote server of another release: {file_name}");
            if let Err(error) = smol::fs::remove_file(entry.path()).await {
                log::warn!("failed to delete {file_name}: {error}");
            }
        }
    }
}

/// Downloads the remote server released with this build, unless it's already there.
pub(super) async fn download_released_dev_server(
    platform: &RemotePlatform,
    delegate: &std::sync::Arc<dyn crate::RemoteClientDelegate>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let Some((url, file_name)) = released_dev_server(platform) else {
        return Ok(());
    };
    let directory = paths::remote_servers_dir();
    let path = directory.join(&file_name);
    if smol::fs::metadata(&path).await.is_ok() {
        return Ok(());
    }

    delegate.set_status(Some("Downloading remote development server"), cx);
    log::info!("downloading the remote server of this build from {url}");
    let http_client = cx.update(|cx| cx.http_client());
    let mut response = http_client
        .get(&url, Default::default(), true)
        .await
        .with_context(|| format!("failed to download {url}"))?;
    anyhow::ensure!(
        response.status().is_success(),
        "failed to download {url}: {}",
        response.status()
    );
    smol::fs::create_dir_all(&directory).await?;
    // An interrupted download must not be left where a complete one is expected.
    let temporary_path = directory.join(format!("{file_name}.download"));
    let mut file = smol::fs::File::create(&temporary_path).await?;
    futures::io::copy(response.body_mut(), &mut file).await?;
    futures::AsyncWriteExt::flush(&mut file).await?;
    drop(file);
    smol::fs::rename(&temporary_path, &path).await?;

    // The servers of earlier releases are of no use to this build.
    if let Some(release) = DEV_REMOTE_SERVER_URL.and_then(dev_server_release) {
        delete_stale_released_dev_servers(&directory, &release).await;
    }
    Ok(())
}

/// Dev builds have no published remote server to download. Instead of requiring one to be
/// copied to every host by hand, they upload one from `<data dir>/remote_servers`: the
/// server released with this build if there is one (see `DEV_REMOTE_SERVER_URL`), or else
/// `zed-remote-server-dev-<os>-<arch>` (optionally gzipped, with a `.gz` extension), which
/// `script/install-dev-remote-server` builds.
pub(super) async fn prebuilt_dev_server(platform: &RemotePlatform) -> Option<PrebuiltDevServer> {
    let name = format!(
        "zed-remote-server-dev-{}-{}",
        platform.os.as_str(),
        platform.arch.as_str()
    );
    let released = released_dev_server(platform).map(|(_, file_name)| file_name);
    for file_name in released
        .into_iter()
        .chain([name.clone(), format!("{name}.gz")])
    {
        let path = paths::remote_servers_dir().join(file_name);
        let Ok(metadata) = smol::fs::metadata(&path).await else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let modified = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|modified| modified.as_secs())
            .unwrap_or_default();
        return Some(PrebuiltDevServer {
            path,
            fingerprint: format!("{}-{modified}", metadata.len()),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_released_dev_servers() {
        let template = "https://github.com/someone/zed/releases/download/svn-2026.12.06/zed-remote-server-dev-{os}-{arch}.gz";
        let release = dev_server_release(template).unwrap();
        assert_eq!(release, "svn_2026.12.06");
        assert_eq!(dev_server_release("not-a-url"), None);

        // Only the servers that were downloaded for other releases are stale.
        for (file_name, is_stale) in [
            ("zed-remote-server-dev-svn_2026.12.05-linux-x86_64.gz", true),
            (
                "zed-remote-server-dev-svn_2026.12.05-macos-aarch64.gz",
                true,
            ),
            (
                "zed-remote-server-dev-svn_2026.12.05-linux-x86_64.gz.download",
                true,
            ),
            (
                "zed-remote-server-dev-svn_2026.12.06-linux-x86_64.gz",
                false,
            ),
            (
                "zed-remote-server-dev-svn_2026.12.06-linux-aarch64.gz",
                false,
            ),
            // Put there by hand, or by `script/install-dev-remote-server`.
            ("zed-remote-server-dev-linux-x86_64.gz", false),
            ("zed-remote-server-dev-linux-x86_64", false),
            ("zed-remote-server-dev-macos-aarch64.gz", false),
            // What official builds download.
            ("zed-remote-server-stable-1.31.0-linux-x86_64.gz", false),
            ("something-else", false),
        ] {
            assert_eq!(
                is_stale_released_dev_server(file_name, &release),
                is_stale,
                "{file_name}"
            );
        }
    }
}
