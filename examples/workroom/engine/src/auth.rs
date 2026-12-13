//! Workroom's browser and storage integration for wrev's native ChatGPT OAuth flow.
use anyhow::{Context, Result};
use std::{
    ffi::OsString,
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
};

#[path = "../../vendor/wrev/src/auth.rs"]
mod upstream;
pub use upstream::{access_token, login, logout, signed_in};

fn credential_directory(
    xdg_config_home: Option<OsString>,
    home: Option<OsString>,
) -> Result<PathBuf> {
    let xdg = xdg_config_home
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    let base = match xdg {
        Some(path) => path,
        None => PathBuf::from(home.context("HOME is not set")?).join(".config"),
    };
    Ok(base.join("workroom"))
}

fn open_browser(url: &str) -> Result<Child> {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    Command::new(opener)
        .arg(url)
        // The desktop stops the engine process group to cancel a task.
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Could not launch the system browser for ChatGPT sign-in")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_use_an_app_specific_directory() {
        let home = Some(OsString::from("/users/example"));
        assert_eq!(
            credential_directory(Some("/private/config".into()), home.clone()).unwrap(),
            PathBuf::from("/private/config/workroom"),
        );
        assert_eq!(
            credential_directory(Some("relative".into()), home).unwrap(),
            PathBuf::from("/users/example/.config/workroom"),
        );
    }
}
