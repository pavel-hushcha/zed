//! The proxy between Zed and a host it works on as root after logging in as
//! another user (the `become_root` option of an SSH connection).
//!
//! `ssh` runs this program as the `ProxyCommand` of such a connection. It asks
//! for the password of the login once, through Zed's own prompt, logs in with
//! it, and sends it to the host as the first line of input, where `sudo` takes
//! it to start an sshd as root. Everything after that line is the connection
//! Zed makes to that sshd.
//!
//! The password is never written to a file. While the login runs, this program
//! also answers its password prompt, and passes every other question to Zed: a
//! new host key, the passphrase of a key, the password of a jump host.
//!
//! This is a program rather than a shell script so that it works alike on
//! macOS, Linux and Windows.

use std::{
    ffi::OsString,
    io::{self, Write as _},
    path::Path,
    process::Stdio,
};

/// The argument that makes Zed, or its CLI, run as the proxy. The path of the
/// file describing the connection follows it.
pub const PROXY_FLAG: &str = "--become-root-proxy";

const PASSWORD_VAR: &str = "ZED_BECOME_ROOT_PASSWORD";
const LOGIN_VAR: &str = "ZED_BECOME_ROOT_LOGIN";
const ASKPASS_VAR: &str = "ZED_BECOME_ROOT_ASKPASS";

/// What the proxy has to know about a connection. Nothing in it is secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyConfig {
    /// What to ask the user for.
    pub prompt: String,
    /// How ssh names the login in its password prompt, as in `ops@host`.
    pub login: String,
    /// The command that logs in and starts the root sshd, program first.
    pub command: Vec<String>,
}

impl ProxyConfig {
    /// One value per line: the prompt, the login, then the command.
    pub fn serialize(&self) -> io::Result<String> {
        let mut lines = vec![self.prompt.as_str(), self.login.as_str()];
        lines.extend(self.command.iter().map(String::as_str));
        if lines.iter().any(|line| line.contains(['\n', '\r'])) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a value of the proxy configuration spans several lines",
            ));
        }
        Ok(lines.join("\n"))
    }

    pub fn deserialize(text: &str) -> io::Result<Self> {
        let mut lines = text.split('\n').map(|line| line.to_string());
        let (Some(prompt), Some(login)) = (lines.next(), lines.next()) else {
            return Err(invalid_config());
        };
        let command = lines.collect::<Vec<_>>();
        if command.is_empty() {
            return Err(invalid_config());
        }
        Ok(Self {
            prompt,
            login,
            command,
        })
    }
}

fn invalid_config() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "the proxy configuration is incomplete",
    )
}

/// Runs as the proxy, or as the helper answering its login, when this process
/// was started as one of them, and does not return then. Has to be called
/// before anything else looks at the arguments or at the environment.
pub fn run_if_requested() {
    let mut arguments = std::env::args_os().skip(1);
    let first = arguments.next();
    if first.as_deref() == Some(PROXY_FLAG.as_ref()) {
        let code = match arguments.next() {
            Some(config_path) => report(run_proxy(Path::new(&config_path))),
            None => {
                eprintln!("zed: {PROXY_FLAG} needs the path of a configuration");
                1
            }
        };
        exit(code);
    }

    if let (Ok(password), Ok(login)) = (std::env::var(PASSWORD_VAR), std::env::var(LOGIN_VAR)) {
        let prompt = std::env::args_os().skip(1).collect::<Vec<_>>();
        exit(report(answer_prompt(&password, &login, prompt)));
    }
}

fn exit(code: i32) -> ! {
    io::stdout().flush().ok();
    std::process::exit(code)
}

fn report(result: io::Result<i32>) -> i32 {
    result.unwrap_or_else(|error| {
        eprintln!("zed: {error}");
        1
    })
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    // A process stopped by a signal has no code.
    status.code().unwrap_or(1)
}

fn run_proxy(config_path: &Path) -> io::Result<i32> {
    let config = ProxyConfig::deserialize(&std::fs::read_to_string(config_path)?)?;
    let askpass = std::env::var_os("SSH_ASKPASS").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "there is no way to ask for the password",
        )
    })?;

    let answer = util::command::new_std_command(&askpass)
        .arg(&config.prompt)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()?;
    if !answer.status.success() {
        return Ok(1);
    }
    let password = String::from_utf8_lossy(&answer.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_string();

    let (program, arguments) = config.command.split_first().ok_or_else(invalid_config)?;
    let mut login = util::command::new_std_command(program)
        .args(arguments)
        .env(PASSWORD_VAR, &password)
        .env(LOGIN_VAR, &config.login)
        .env(ASKPASS_VAR, &askpass)
        // The login asks this program for its password, see `answer_prompt`.
        .env("SSH_ASKPASS", std::env::current_exe()?)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()?;

    let mut input = login
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("the login has no input"))?;
    // The first line the host receives is the password, for sudo.
    input.write_all(password.as_bytes())?;
    input.write_all(b"\n")?;
    input.flush()?;

    // Everything after it is Zed's connection. It is copied on a thread of its
    // own so that a login which fails is noticed at once: this process then
    // exits without waiting for input that will never be needed.
    std::thread::spawn(move || {
        io::copy(&mut io::stdin().lock(), &mut input).ok();
        // Dropping the input tells the host that the connection is over.
    });

    Ok(exit_code(login.wait()?))
}

/// Whether a question of ssh is the password prompt of the login, the only one
/// answered with the password the user gave.
fn is_login_password_prompt(prompt: &str, login: &str) -> bool {
    prompt.contains(login) && prompt.to_lowercase().contains("password")
}

fn answer_prompt(password: &str, login: &str, prompt: Vec<OsString>) -> io::Result<i32> {
    let text = prompt
        .iter()
        .map(|part| part.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    if is_login_password_prompt(&text, login) {
        let mut stdout = io::stdout().lock();
        stdout.write_all(password.as_bytes())?;
        stdout.write_all(b"\n")?;
        stdout.flush()?;
        return Ok(0);
    }

    let askpass = std::env::var_os(ASKPASS_VAR)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Zed's prompt is not known"))?;
    let status = util::command::new_std_command(askpass)
        .args(prompt)
        // Zed's prompt may be this very program, which must not take the
        // question for one of the login again.
        .env_remove(PASSWORD_VAR)
        .env_remove(LOGIN_VAR)
        .env_remove(ASKPASS_VAR)
        .status()?;
    Ok(exit_code(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_round_trip() {
        let config = ProxyConfig {
            prompt: "Password of ops on host (for login and sudo):".to_string(),
            login: "ops@host".to_string(),
            command: vec![
                "ssh".to_string(),
                "--".to_string(),
                "host".to_string(),
                "IFS= read -r line; printf '%s\\n' \"$line\"".to_string(),
            ],
        };
        let text = config.serialize().unwrap();
        assert_eq!(ProxyConfig::deserialize(&text).unwrap(), config);

        assert!(ProxyConfig::deserialize("only a prompt").is_err());
        assert!(ProxyConfig::deserialize("prompt\nlogin").is_err());
        assert!(
            ProxyConfig {
                command: vec!["ssh".to_string(), "two\nlines".to_string()],
                ..config
            }
            .serialize()
            .is_err()
        );
    }

    #[test]
    fn test_only_the_login_is_answered() {
        assert!(is_login_password_prompt(
            "ops@10.0.0.5's password: ",
            "ops@10.0.0.5"
        ));
        assert!(is_login_password_prompt(
            "(ops@10.0.0.5) Password: ",
            "ops@10.0.0.5"
        ));
        // A jump host, a key, a new host: these are for the user.
        assert!(!is_login_password_prompt(
            "jump@gate's password: ",
            "ops@10.0.0.5"
        ));
        assert!(!is_login_password_prompt(
            "Enter passphrase for key '/home/me/.ssh/id_ed25519': ",
            "ops@10.0.0.5"
        ));
        assert!(!is_login_password_prompt(
            "Are you sure you want to continue connecting (yes/no/[fingerprint])? ",
            "ops@10.0.0.5"
        ));
    }
}
