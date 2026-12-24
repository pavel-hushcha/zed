//! Authenticating with a Subversion server.
//!
//! Subversion keeps the credentials of a server itself where it is allowed to.
//! Where it is not, as on most Linux hosts, where it has nowhere safe to put a
//! password, every command that needs them fails. Such a command is run again
//! with credentials asked for through Zed's prompt, and what was entered is
//! remembered until Zed quits, in memory only, so that the next command does
//! not ask again.
//!
//! Every other command, like those that create, rename or delete a branch, cannot
//! ask, and uses what was remembered. When there is nothing to use, they note that the
//! server wants credentials, and the next "Check for Updates" asks for them,
//! even where the server lets anyone read and the check itself needs none.

use super::{AUTHENTICATION_ERRORS, REMOTE_CANCELLED_BY_USER, SvnBinary};
use crate::repository::AskPassDelegate;
use anyhow::{Context as _, Result, bail};
use askpass::{EncryptedPassword, IKnowWhatIAmDoingAndIHaveReadTheDocs};
use collections::{HashMap, HashSet};
use futures::AsyncWriteExt as _;
use parking_lot::Mutex;
use std::ffi::OsString;
use std::process::Output;
use std::sync::LazyLock;
use util::command::Stdio;

#[derive(Clone)]
struct Credentials {
    username: String,
    password: EncryptedPassword,
}

/// The credentials that worked last, by the root URL of the repository.
static REMEMBERED: LazyLock<Mutex<HashMap<String, Credentials>>> =
    LazyLock::new(|| Mutex::new(HashMap::default()));

/// The servers that refused a command that could not ask for credentials.
static WANTED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::default()));

fn is_authentication_failure(output: &Output) -> bool {
    if output.status.success() {
        return false;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    AUTHENTICATION_ERRORS
        .iter()
        .any(|error| stderr.contains(error))
}

/// The result of a command that could not ask for credentials.
pub(super) fn check_output(output: &Output) -> Result<()> {
    if is_authentication_failure(output) {
        bail!(
            "The Subversion server asks for your username and password, and Zed cannot ask for them here. Choose Check for Updates in the Git panel: Zed asks for them there and remembers them until it quits. Then try again."
        );
    }
    super::check_output(output)
}

#[cfg(test)]
pub(super) fn forget(server: &str) {
    REMEMBERED.lock().remove(server);
}

impl SvnBinary {
    /// Runs a command that talks to the server, with credentials when Subversion has
    /// none of its own: those remembered from before, or else those the user is asked
    /// for. Without an askpass delegate (a background fetch) it never prompts, and
    /// returns the output of the last attempt.
    pub(super) async fn run_with_credentials(
        &self,
        args: Vec<OsString>,
        askpass: Option<&AskPassDelegate>,
        env: &HashMap<String, String>,
    ) -> Result<Output> {
        let output = self
            .command(&args)
            .envs(env.iter())
            .output()
            .await
            .with_context(|| format!("failed to run {:?}", self.path))?;
        if !is_authentication_failure(&output) {
            return Ok(output);
        }

        let server = self.server().await;
        let remembered = REMEMBERED.lock().get(&server).cloned();
        let output = match remembered {
            Some(credentials) => {
                let output = self.run_as(&args, env, &credentials).await?;
                if !is_authentication_failure(&output) {
                    return Ok(output);
                }
                // They stopped working, for example because the password was changed.
                REMEMBERED.lock().remove(&server);
                output
            }
            None => output,
        };
        let Some(askpass) = askpass else {
            WANTED.lock().insert(server);
            return Ok(output);
        };

        let credentials = ask_for_credentials(askpass, &server).await?;
        let output = self.run_as(&args, env, &credentials).await?;
        if !is_authentication_failure(&output) {
            WANTED.lock().remove(&server);
            REMEMBERED.lock().insert(server, credentials);
        }
        Ok(output)
    }

    /// Asks for the credentials of the server when a command that could not ask was
    /// refused by it. Nothing checks them here: a server that lets anyone read accepts
    /// any. The command that was refused checks them when it is tried again.
    pub(super) async fn ask_for_wanted_credentials(&self, askpass: &AskPassDelegate) -> Result<()> {
        let server = self.server().await;
        if !WANTED.lock().contains(&server) {
            return Ok(());
        }
        let credentials = ask_for_credentials(askpass, &server).await?;
        WANTED.lock().remove(&server);
        REMEMBERED.lock().insert(server, credentials);
        Ok(())
    }

    async fn server(&self) -> String {
        let output = self
            .command(["info", "--show-item", "repos-root-url"])
            .output()
            .await;
        match output {
            Ok(output) if output.status.success() => {
                String::from_utf8_lossy(&output.stdout).trim().to_string()
            }
            _ => "the Subversion server".to_string(),
        }
    }

    async fn run_as(
        &self,
        args: &[OsString],
        env: &HashMap<String, String>,
        credentials: &Credentials,
    ) -> Result<Output> {
        let password = credentials
            .password
            .clone()
            .decrypt(IKnowWhatIAmDoingAndIHaveReadTheDocs)?;
        // The options go first: after a `--` in the arguments they would be targets.
        let options = [
            OsString::from("--username"),
            OsString::from(&credentials.username),
            OsString::from("--password-from-stdin"),
        ];
        let mut command = self.command(options.iter().chain(args));
        command
            .envs(env.iter())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .with_context(|| format!("failed to run {:?}", self.path))?;
        let mut stdin = child.stdin.take().context("svn has no stdin")?;
        stdin.write_all(password.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        drop(stdin);
        Ok(child.output().await?)
    }
}

async fn ask_for_credentials(askpass: &AskPassDelegate, server: &str) -> Result<Credentials> {
    let username = askpass
        .ask_password(format!("Username for {server}:"))
        .await
        .context(REMOTE_CANCELLED_BY_USER)?
        .decrypt(IKnowWhatIAmDoingAndIHaveReadTheDocs)?;
    let password = askpass
        .ask_password(format!("Password for '{username}':"))
        .await
        .context(REMOTE_CANCELLED_BY_USER)?;
    Ok(Credentials { username, password })
}
