//! Uploading a file to a host that has no working SFTP or SCP service.

use super::*;

impl SshRemoteConnection {
    /// Some hosts, like NAS devices and minimal containers, run an SSH server without a
    /// working SFTP or SCP service. A host that can run commands can still be sent a
    /// file on the standard input of one. Returns whether the file was uploaded.
    pub(super) async fn upload_file_via_stdin(
        &self,
        src_path: &Path,
        dest_path: &str,
        src_path_display: &str,
    ) -> bool {
        if self.ssh_platform.os.is_windows() {
            return false;
        }
        match self.write_file_from_stdin(src_path, dest_path).await {
            Ok(()) => true,
            Err(error) => {
                log::debug!(
                    "failed to upload file via SSH {src_path_display} -> {dest_path}: {error:#}"
                );
                false
            }
        }
    }

    async fn write_file_from_stdin(&self, src_path: &Path, dest_path: &str) -> Result<()> {
        log::debug!("using SSH standard input for file upload");
        let contents = fs::read(src_path)
            .await
            .with_context(|| format!("failed to read {src_path:?}"))?;
        let shell_kind = ShellKind::Posix;
        let script = format!(
            "cat > {}",
            shell_kind.try_quote(dest_path).context("shell quoting")?
        );
        let command = self.socket.ssh_command(
            self.ssh_shell_kind,
            "sh",
            &shell_kind.args_for_shell(false, script),
            false,
        );
        command_output(command, Some(&contents)).await?;
        Ok(())
    }
}
