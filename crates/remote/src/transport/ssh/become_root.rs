//! Working as root on a host where only an unprivileged user may log in.
//!
//! With `become_root` set on a connection, Zed logs in as the configured user,
//! starts a second `sshd` as root through `sudo`, and connects to that one with
//! a key of its own. To the rest of Zed this is an ordinary SSH connection as
//! root, so the terminal, tasks, port forwarding and uploads all work unchanged.
//!
//! The pieces:
//!   * a key pair kept in Zed's data directory, created on first use;
//!   * a script used as the `ProxyCommand` of the connection. It asks for the
//!     user's password once, through Zed's own prompt, and uses it both to log
//!     in and for `sudo`. The password is never written to a file, on either
//!     machine: it travels to the host on the standard input of the login;
//!   * on the host, the public key is added to `~/.zed_root_keys` of the login
//!     user, the only file the root `sshd` accepts keys from.

use super::SshConnectionOptions;
use anyhow::{Context as _, Result};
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

fn proxy_script_path(options: &SshConnectionOptions) -> PathBuf {
    let mut hasher = std::hash::DefaultHasher::new();
    options.host.to_string().hash(&mut hasher);
    options.username.hash(&mut hasher);
    options.port.hash(&mut hasher);
    options.args.hash(&mut hasher);
    options.connection_timeout.hash(&mut hasher);
    directory().join(format!("proxy-{:016x}.sh", hasher.finish()))
}

/// Arguments that make `ssh`, `scp` and `sftp` reach the host through the proxy
/// script and authenticate with Zed's key. They replace the arguments the user
/// gave for the connection, which are meant for the login and are passed to it
/// by the script.
pub(super) fn ssh_args(options: &SshConnectionOptions) -> Vec<String> {
    vec![
        "-o".to_string(),
        format!(
            "ProxyCommand={}",
            proxy_command(&proxy_script_path(options))
        ),
        "-i".to_string(),
        identity_path().to_string_lossy().into_owned(),
        "-o".to_string(),
        "IdentitiesOnly=yes".to_string(),
        "-o".to_string(),
        "PreferredAuthentications=publickey".to_string(),
    ]
}

/// `ssh` expands `%` tokens in a proxy command and then hands it to the user's
/// shell, whichever that is, so the path is quoted in a way every shell reads
/// alike.
fn proxy_command(script: &Path) -> String {
    format!(
        "/bin/sh \"{}\"",
        script.to_string_lossy().replace('%', "%%")
    )
}

/// Creates the key pair if there is none yet and writes the proxy script of
/// this connection. Has to run before the connection is opened.
pub(super) async fn prepare(options: &SshConnectionOptions) -> Result<()> {
    if cfg!(windows) {
        anyhow::bail!("`become_root` is not supported when Zed runs on Windows");
    }

    let script_path = proxy_script_path(options);
    if script_path
        .to_string_lossy()
        .contains(['"', '$', '`', '\\', '\n'])
    {
        anyhow::bail!(
            "`become_root` cannot be used: the path {script_path:?} has characters a shell treats specially"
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

    smol::fs::write(&script_path, proxy_script(options, public_key))
        .await
        .with_context(|| format!("writing {script_path:?}"))?;
    set_mode(&script_path, 0o700).await?;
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

/// The script `ssh` runs as its proxy command, on this machine.
fn proxy_script(options: &SshConnectionOptions, public_key: &str) -> String {
    let host = options.host.to_string();
    let prompt = match &options.username {
        Some(username) => format!("Password of {username} on {host} (for login and sudo):"),
        None => format!("Your password on {host} (for login and sudo):"),
    };

    // How ssh names the login in its password prompt: `ops@host's password:`.
    let login_name = match &options.username {
        Some(username) => format!("{username}@{host}"),
        None => format!("@{host}"),
    };

    let mut login = vec![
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
    ];
    login.extend(options.args.iter().flatten().cloned());
    if let Some(timeout) = options.connection_timeout {
        login.extend(["-o".to_string(), format!("ConnectTimeout={timeout}")]);
    }
    if let Some(port) = options.port {
        login.extend(["-p".to_string(), port.to_string()]);
    }
    if let Some(username) = &options.username {
        login.extend(["-l".to_string(), username.clone()]);
    }
    login.extend(["--".to_string(), host, remote_command(public_key)]);
    let login = login
        .iter()
        .map(|argument| quote(argument))
        .collect::<Vec<_>>()
        .join(" ");

    format!(
        r#"#!/bin/sh
# Written by Zed, and written again on every connection: do not edit.
# Logs in to the host and starts an sshd as root there, for Zed to connect to.

if [ -z "${{SSH_ASKPASS:-}}" ]; then
    echo "zed: there is no way to ask for the password" >&2
    exit 1
fi
password=$("$SSH_ASKPASS" {prompt}) || exit 1

# Answers the password prompt of the login with the password just asked for,
# and passes every other question to Zed: a new host key, the passphrase of a
# key, the password of a jump host on the way.
askpass=$(mktemp "${{TMPDIR:-/tmp}}/zed-become-root.XXXXXX") || exit 1
input="$askpass.input"
feeder=
cleanup() {{
    [ -z "$feeder" ] || kill "$feeder" 2>/dev/null
    rm -f "$askpass" "$input"
}}
trap cleanup EXIT
trap 'exit 129' HUP INT TERM
cat > "$askpass" <<'ZED_BECOME_ROOT_EOF'
#!/bin/sh
case "$1" in
    *"$ZED_BECOME_ROOT_LOGIN"*[Pp]assword*) printf '%s\n' "$ZED_BECOME_ROOT_PASSWORD" ;;
    *) exec "$ZED_BECOME_ROOT_ASKPASS" "$@" ;;
esac
ZED_BECOME_ROOT_EOF
chmod 700 "$askpass"

# The first line the host receives is the password, for sudo. Everything after
# it is the connection Zed makes to the root sshd. The two are joined by a
# process of their own, stopped as soon as the login ends: in a pipeline it
# would keep waiting for input after a failed login, and Zed with it.
mkfifo -m 600 "$input" || exit 1
exec 3<&0
{{ printf '%s\n' "$password"; exec cat <&3; }} > "$input" &
feeder=$!
exec 3<&-

ZED_BECOME_ROOT_PASSWORD="$password" ZED_BECOME_ROOT_ASKPASS="$SSH_ASKPASS" \
    ZED_BECOME_ROOT_LOGIN={login_name} \
    SSH_ASKPASS="$askpass" SSH_ASKPASS_REQUIRE=force \
    {login} < "$input"
"#,
        prompt = quote(&prompt),
        login_name = quote(&login_name),
    )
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
            .expect("the connection should go through the proxy script");
        assert!(proxy.starts_with("ProxyCommand=/bin/sh \""), "{proxy}");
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

    #[test]
    fn test_proxy_command_survives_ssh_and_the_shell() {
        assert_eq!(
            proxy_command(Path::new(
                "/Users/me/Library/Application Support/Zed/100%/proxy.sh"
            )),
            "/bin/sh \"/Users/me/Library/Application Support/Zed/100%%/proxy.sh\""
        );
    }

    #[test]
    fn test_proxy_script() {
        let script = proxy_script(&options(), PUBLIC_KEY);
        assert!(script.starts_with("#!/bin/sh\n"));
        assert!(script.contains("'Password of ops on 10.0.0.5 (for login and sudo):'"));
        assert!(
            script.contains("'-o' 'Compression=yes' '-p' '2222' '-l' 'ops' '--' '10.0.0.5' '"),
            "{script}"
        );
        assert!(script.contains(PUBLIC_KEY));
        // Only the login itself is answered with the password, not a jump host.
        assert!(script.contains("ZED_BECOME_ROOT_LOGIN='ops@10.0.0.5'"));
        // The password is only ever held in variables.
        assert!(!script.contains("echo \"$password\" >"));

        // A script that does not parse would only show up as a failed connection.
        for text in [script, remote_command(PUBLIC_KEY)] {
            let check = std::process::Command::new("/bin/sh")
                .args(["-n", "-c", &text])
                .output()
                .expect("running sh");
            assert!(
                check.status.success(),
                "{}\n{text}",
                String::from_utf8_lossy(&check.stderr)
            );
        }
    }

    #[test]
    fn test_quote() {
        assert_eq!(quote("plain"), "'plain'");
        assert_eq!(quote("it's"), "'it'\\''s'");
    }
}
