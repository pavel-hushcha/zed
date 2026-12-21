//! Installing the remote server of a dev build on a host, see
//! [`crate::transport::dev_server`].

use super::*;
use crate::transport::dev_server;

impl SshRemoteConnection {
    /// A dev build uploads the remote server that was released with it, or built for it
    /// on this machine, unless the host already has that very binary. Returns whether
    /// the host now has a server to run.
    pub(super) async fn use_dev_server(
        &self,
        release_channel: ReleaseChannel,
        binary_exists_on_server: bool,
        dst_path: &RelPath,
        delegate: &Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<bool> {
        if release_channel != ReleaseChannel::Dev || self.ssh_platform.os.is_windows() {
            return Ok(false);
        }

        // Without the released server, one that was put in place by hand still works.
        dev_server::download_released_dev_server(&self.ssh_platform, delegate, cx)
            .await
            .context("downloading the remote server released with this build")
            .map_err(|error| log::error!("{error:#}"))
            .ok();

        let Some(prebuilt) = dev_server::prebuilt_dev_server(&self.ssh_platform).await else {
            if binary_exists_on_server {
                return Ok(true);
            }
            anyhow::bail!(
                "No remote server exists on the host at {:?}, and this is a dev build, which has none to download. Run script/install-dev-remote-server in the Zed checkout to build one for the host's platform, and it will be uploaded on the next connection.",
                dst_path
            );
        };

        // This can't be named after the binary: when the remote server starts, it deletes
        // the files in this directory that look like other versions of itself.
        let fingerprint_path = paths::remote_server_dir_relative()
            .join(RelPath::from_unix_str("dev-build-fingerprint").context("invalid path")?)
            .display(self.path_style())
            .into_owned();
        let shell_kind = ShellKind::Posix;
        let quoted_fingerprint = shell_kind
            .try_quote(&prebuilt.fingerprint)
            .context("shell quoting")?;
        let quoted_fingerprint_path = shell_kind
            .try_quote(&fingerprint_path)
            .context("shell quoting")?;
        // The comparison happens on the host and only its exit status is used, because
        // a host's shell startup files can print things into the output of a command.
        let check =
            format!("test \"$(cat {quoted_fingerprint_path} 2>/dev/null)\" = {quoted_fingerprint}");
        let fingerprint_matches = self
            .socket
            .run_command(
                self.ssh_shell_kind,
                "sh",
                &shell_kind.args_for_shell(false, check),
                false,
            )
            .await
            .is_ok();
        let is_current = binary_exists_on_server && fingerprint_matches;
        log::info!(
            "prebuilt dev remote server {:?}: on host: {binary_exists_on_server}, same build: {fingerprint_matches}",
            prebuilt.path
        );
        if !is_current {
            let tmp_path = paths::remote_server_dir_relative().join(
                RelPath::from_unix_str(&format!(
                    "download-{}-{}",
                    std::process::id(),
                    prebuilt
                        .path
                        .file_name()
                        .context("prebuilt remote server has no file name")?
                        .to_string_lossy()
                ))
                .context("invalid prebuilt remote server name")?,
            );
            self.upload_local_server_binary(&prebuilt.path, &tmp_path, delegate, cx)
                .await
                .context("uploading the prebuilt remote server")?;
            self.extract_server_binary(dst_path, &tmp_path, delegate, cx)
                .await
                .context("installing the prebuilt remote server")?;

            let script = format!("printf %s {quoted_fingerprint} > {quoted_fingerprint_path}");
            let args = shell_kind.args_for_shell(false, script);
            self.socket
                .run_command(self.ssh_shell_kind, "sh", &args, false)
                .await
                .context("recording the remote server's fingerprint")?;
        }
        Ok(true)
    }
}
