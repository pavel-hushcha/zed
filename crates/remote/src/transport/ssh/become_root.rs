//! Working as root on a host where only an unprivileged user may log in.
//!
//! With `become_root` set on a connection, Zed logs in as the configured user,
//! starts a second `sshd` as root through `sudo`, and connects to that one with
//! a key of its own. To the rest of Zed this is an ordinary SSH connection as
//! root, so the terminal, tasks, port forwarding and uploads all work unchanged.
//!
//! The pieces:
//!   * a key pair kept in Zed's data directory, created on first use;
//!   * the `ProxyCommand` of the connection: Zed itself, started by `ssh` in
//!     the role described in [`askpass::become_root_proxy`]. It asks for the
//!     user's password once, through Zed's own prompt, and uses it both to log
//!     in and for `sudo`. The password is never written to a file, on either
//!     machine: it travels to the host on the standard input of the login;
//!   * on the host, the public key is added to `~/.zed_root_keys` of the login
//!     user, the only file the root `sshd` accepts keys from.

use super::SshConnectionOptions;
use anyhow::{Context as _, Result};
use askpass::become_root_proxy::{PROXY_FLAG, ProxyConfig};
use std::{
    hash::{Hash as _, Hasher as _},
    path::{Path, PathBuf},
};
use util::command::Stdio;

/// The file on the host, in the home directory of the login user, that lists
/// the keys allowed to connect as root.
const AUTHORIZED_KEYS_FILE: &str = ".zed_root_keys";

fn directory() -> PathBuf {
    paths::data_dir().join("become_root")
}

fn identity_path() -> PathBuf {
    directory().join("id_ed25519")
}

fn proxy_config_path(options: &SshConnectionOptions) -> PathBuf {
    let mut hasher = std::hash::DefaultHasher::new();
    options.host.to_string().hash(&mut hasher);
    options.username.hash(&mut hasher);
    options.port.hash(&mut hasher);
    options.args.hash(&mut hasher);
    options.connection_timeout.hash(&mut hasher);
    directory().join(format!("proxy-{:016x}.conf", hasher.finish()))
}

impl SshConnectionOptions {
    /// The user the connection is made as, which is not the user that logs in
    /// when the connection becomes root.
    pub(super) fn remote_username(&self) -> Option<&str> {
        if self.become_root {
            Some("root")
        } else {
            self.username.as_deref()
        }
    }
}

/// Arguments that make `ssh`, `scp` and `sftp` reach the host through the proxy
/// and authenticate with Zed's key. They replace the arguments the user gave
/// for the connection, which are meant for the login and are passed to it by
/// the proxy.
pub(super) fn ssh_args(options: &SshConnectionOptions) -> Vec<String> {
    // Without a program to run there is no connection; `prepare` reports why.
    let program = askpass::askpass_program().unwrap_or_else(|_| PathBuf::from("zed"));
    vec![
        "-o".to_string(),
        format!(
            "ProxyCommand={}",
            proxy_command(&program, &proxy_config_path(options))
        ),
        "-i".to_string(),
        identity_path().to_string_lossy().into_owned(),
        "-o".to_string(),
        "IdentitiesOnly=yes".to_string(),
        "-o".to_string(),
        "PreferredAuthentications=publickey".to_string(),
    ]
}

/// `ssh` expands `%` tokens in a proxy command. On macOS and Linux it then
/// hands the command to the user's shell, whichever that is, so the paths are
/// quoted in a way every shell reads alike. On Windows it starts the program
/// itself, and a path is quoted only where a space makes that necessary.
fn proxy_command(program: &Path, config: &Path) -> String {
    let quote = |path: &Path| {
        let path = path.to_string_lossy().replace('%', "%%");
        if cfg!(windows) && !path.contains(' ') {
            path
        } else {
            format!("\"{path}\"")
        }
    };
    format!("{} {PROXY_FLAG} {}", quote(program), quote(config))
}

/// Characters that would end the quoting of a path in a proxy command.
fn is_unquotable(path: &Path) -> bool {
    let special: &[char] = if cfg!(windows) {
        &['"', '\n']
    } else {
        &['"', '$', '`', '\\', '\n']
    };
    path.to_string_lossy().contains(special)
}

/// Creates the key pair if there is none yet and writes down what the proxy
/// has to know about this connection. Has to run before the connection is
/// opened.
pub(super) async fn prepare(options: &SshConnectionOptions) -> Result<()> {
    let program = askpass::askpass_program()?;
    let config_path = proxy_config_path(options);
    for path in [&program, &config_path] {
        anyhow::ensure!(
            !is_unquotable(path),
            "`become_root` cannot be used: the path {path:?} has characters that cannot be quoted"
        );
    }

    let directory = directory();
    smol::fs::create_dir_all(&directory)
        .await
        .with_context(|| format!("creating {directory:?}"))?;
    set_mode(&directory, 0o700).await?;

    let identity = identity_path();
    let public_key_path = identity.with_extension("pub");
    if !smol::fs::metadata(&identity).await.is_ok()
        || !smol::fs::metadata(&public_key_path).await.is_ok()
    {
        smol::fs::remove_file(&identity).await.ok();
        smol::fs::remove_file(&public_key_path).await.ok();
        log::info!("creating the key Zed connects as root with: {identity:?}");
        let output = util::command::new_command("ssh-keygen")
            .args([
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-C",
                "zed-become-root",
                "-f",
            ])
            .arg(&identity)
            .stdin(Stdio::null())
            .output()
            .await
            .context("running ssh-keygen")?;
        anyhow::ensure!(
            output.status.success(),
            "ssh-keygen failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let public_key = smol::fs::read_to_string(&public_key_path)
        .await
        .with_context(|| format!("reading {public_key_path:?}"))?;
    let public_key = public_key.trim();
    anyhow::ensure!(
        !public_key.is_empty() && !public_key.contains('\n'),
        "{public_key_path:?} does not hold a public key"
    );

    let config = proxy_config(options, public_key)
        .serialize()
        .context("describing the connection to the proxy")?;
    smol::fs::write(&config_path, config)
        .await
        .with_context(|| format!("writing {config_path:?}"))?;
    set_mode(&config_path, 0o600).await?;
    Ok(())
}

#[cfg(unix)]
async fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    smol::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .await
        .with_context(|| format!("setting the permissions of {path:?}"))
}

#[cfg(not(unix))]
async fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

/// Quotes a string for a POSIX shell.
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// What the proxy asks the user, and the login it then runs.
fn proxy_config(options: &SshConnectionOptions, public_key: &str) -> ProxyConfig {
    let host = options.host.to_string();
    let prompt = match &options.username {
        Some(username) => format!("Password of {username} on {host} (for login and sudo):"),
        None => format!("Your password on {host} (for login and sudo):"),
    };
    // How ssh names the login in its password prompt: `ops@host's password:`.
    let login = match &options.username {
        Some(username) => format!("{username}@{host}"),
        None => format!("@{host}"),
    };

    let mut command = vec![
        "ssh".to_string(),
        "-T".to_string(),
        "-o".to_string(),
        "RemoteCommand=none".to_string(),
        "-o".to_string(),
        "RequestTTY=no".to_string(),
        "-o".to_string(),
        "ControlMaster=no".to_string(),
        "-o".to_string(),
        "ControlPath=none".to_string(),
        // The proxy gives the same password to every prompt of the login, so a
        // mistyped one would be refused three times, and three refusals are
        // enough for some hosts to lock the account.
        "-o".to_string(),
        "NumberOfPasswordPrompts=1".to_string(),
    ];
    command.extend(options.args.iter().flatten().cloned());
    if let Some(timeout) = options.connection_timeout {
        command.extend(["-o".to_string(), format!("ConnectTimeout={timeout}")]);
    }
    if let Some(port) = options.port {
        command.extend(["-p".to_string(), port.to_string()]);
    }
    if let Some(username) = &options.username {
        command.extend(["-l".to_string(), username.clone()]);
    }
    command.extend(["--".to_string(), host, remote_command(public_key)]);

    ProxyConfig {
        prompt,
        login,
        command,
    }
}

/// What the login runs on the host: reads the password, lets Zed's key in, and
/// becomes the root sshd.
fn remote_command(public_key: &str) -> String {
    // sudo gets the password from a helper that prints a variable of its
    // environment, so that the password is not written to the disk. The root
    // shell removes the helper and the variable before starting sshd.
    let as_root = concat!(
        r#"rm -f "$1"; unset ZED_BECOME_ROOT_PASSWORD; "#,
        r#"exec "$0" -i "#,
        "-o PermitRootLogin=prohibit-password ",
        "-o PubkeyAuthentication=yes ",
        "-o PasswordAuthentication=no ",
        r#"-o AuthorizedKeysFile="$2" "#,
        "-o StrictModes=no",
    );
    [
        "IFS= read -r ZED_BECOME_ROOT_PASSWORD || exit 1".to_string(),
        "export ZED_BECOME_ROOT_PASSWORD".to_string(),
        format!(r#"keys="$HOME/{AUTHORIZED_KEYS_FILE}""#),
        format!("key={}", quote(public_key)),
        r#"{ [ -f "$keys" ] && grep -qxF -- "$key" "$keys"; } || ( umask 077; printf '%s\n' "$key" >> "$keys" ) || exit 1"#.to_string(),
        "sshd=$(command -v sshd 2>/dev/null)".to_string(),
        r#"[ -x "$sshd" ] || sshd=/usr/sbin/sshd"#.to_string(),
        "askpass=$(mktemp) || exit 1".to_string(),
        r#"printf '#!/bin/sh\nprintf "%%s\\n" "$ZED_BECOME_ROOT_PASSWORD"\n' > "$askpass""#.to_string(),
        r#"chmod 700 "$askpass""#.to_string(),
        format!(
            r#"SUDO_ASKPASS="$askpass" sudo -A /bin/sh -c {} "$sshd" "$askpass" "$keys""#,
            quote(as_root)
        ),
        "status=$?".to_string(),
        r#"rm -f "$askpass""#.to_string(),
        "exit $status".to_string(),
    ]
    .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const PUBLIC_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExample zed-become-root";

    fn options() -> SshConnectionOptions {
        SshConnectionOptions {
            host: "10.0.0.5".into(),
            username: Some("ops".to_string()),
            port: Some(2222),
            args: Some(vec!["-o".to_string(), "Compression=yes".to_string()]),
            become_root: true,
            ..Default::default()
        }
    }

    #[test]
    fn test_connection_is_made_as_root_through_the_proxy() {
        let options = options();
        assert_eq!(
            options.ssh_destination_args(),
            ["-l", "root", "--", "10.0.0.5"]
        );
        assert_eq!(options.scp_destination(), "root@10.0.0.5");
        // What the user sees is still the account they log in with.
        assert_eq!(options.connection_string(), "ops@10.0.0.5:2222");

        let args = options.additional_args();
        let proxy = args
            .iter()
            .find(|argument| argument.starts_with("ProxyCommand="))
            .expect("the connection should go through the proxy");
        assert!(proxy.contains(&format!(" {PROXY_FLAG} ")), "{proxy}");
        assert!(args.contains(&"IdentitiesOnly=yes".to_string()));
        // The user's own arguments are for the login, not for this connection.
        assert!(!args.contains(&"Compression=yes".to_string()));
        // The port also names the host in known_hosts, so both connections use it.
        assert!(args.windows(2).any(|pair| pair == ["-p", "2222"]));

        let plain = SshConnectionOptions {
            become_root: false,
            ..options
        };
        assert_eq!(
            plain.ssh_destination_args(),
            ["-l", "ops", "--", "10.0.0.5"]
        );
        assert!(
            plain
                .additional_args()
                .contains(&"Compression=yes".to_string())
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn test_proxy_command_survives_ssh_and_the_shell() {
        assert_eq!(
            proxy_command(
                Path::new("/Applications/Zed Dev.app/Contents/MacOS/zed"),
                Path::new("/Users/me/Library/Application Support/Zed/100%/proxy.conf")
            ),
            "\"/Applications/Zed Dev.app/Contents/MacOS/zed\" --become-root-proxy \"/Users/me/Library/Application Support/Zed/100%%/proxy.conf\""
        );
        assert!(is_unquotable(Path::new("/tmp/a$b/zed")));
        assert!(!is_unquotable(Path::new("/Applications/Zed Dev.app/zed")));
    }

    #[cfg(windows)]
    #[test]
    fn test_proxy_command_survives_ssh() {
        assert_eq!(
            proxy_command(
                Path::new(r"C:\Users\me\AppData\Local\Programs\Zed Dev\bin\zed.exe"),
                Path::new(r"C:\Users\me\AppData\Local\Zed\become_root\proxy.conf")
            ),
            r#""C:\Users\me\AppData\Local\Programs\Zed Dev\bin\zed.exe" --become-root-proxy C:\Users\me\AppData\Local\Zed\become_root\proxy.conf"#
        );
        assert!(!is_unquotable(Path::new(r"C:\Users\me\zed.exe")));
    }

    #[test]
    fn test_proxy_config() {
        let config = proxy_config(&options(), PUBLIC_KEY);
        assert_eq!(
            config.prompt,
            "Password of ops on 10.0.0.5 (for login and sudo):"
        );
        // Only the login itself is answered with the password, not a jump host.
        assert_eq!(config.login, "ops@10.0.0.5");
        let command = config
            .command
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        assert_eq!(command[0], "ssh");
        // A mistyped password is tried once, not three times.
        assert!(command.contains(&"NumberOfPasswordPrompts=1"));
        assert!(
            command.ends_with(&[
                "-o",
                "Compression=yes",
                "-p",
                "2222",
                "-l",
                "ops",
                "--",
                "10.0.0.5",
                remote_command(PUBLIC_KEY).as_str()
            ]),
            "{command:?}"
        );
        // The proxy reads its configuration line by line.
        assert!(config.serialize().is_ok());
    }

    // A command that does not parse would only show up as a failed connection.
    #[cfg(unix)]
    #[test]
    fn test_remote_command_is_valid_shell() {
        let command = remote_command(PUBLIC_KEY);
        assert!(command.contains(PUBLIC_KEY));
        let check = std::process::Command::new("/bin/sh")
            .args(["-n", "-c", &command])
            .output()
            .expect("running sh");
        assert!(
            check.status.success(),
            "{}\n{command}",
            String::from_utf8_lossy(&check.stderr)
        );
    }

    #[test]
    fn test_connections_stored_before_the_option_existed_are_still_read() {
        let mut stored = serde_json::to_value(SshConnectionOptions {
            host: "devbox".into(),
            username: Some("root".to_string()),
            ..Default::default()
        })
        .unwrap();
        assert!(
            stored
                .as_object_mut()
                .unwrap()
                .remove("become_root")
                .is_some()
        );

        let options: SshConnectionOptions = serde_json::from_value(stored).unwrap();
        assert!(!options.become_root);
        assert_eq!(options.username.as_deref(), Some("root"));
    }

    #[test]
    fn test_quote() {
        assert_eq!(quote("plain"), "'plain'");
        assert_eq!(quote("it's"), "'it'\\''s'");
    }
}
