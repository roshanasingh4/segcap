//! Starting with Windows: one value under the current user's `Run` key.
//!
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` holds a command
//! line per program that Windows runs when this user signs in. It needs
//! no administrator rights and no service, and it shows up in the Startup
//! tab of Task Manager, where the user can switch it off; that switch is
//! kept in a different key (`StartupApproved`) that this module never
//! touches, so the user's choice there wins.
//!
//! The command carries [`AUTOSTART_ARG`]. A launch with it opens no
//! window: the app starts in the tray.

use std::path::Path;

/// Marks a launch by Windows at sign-in.
pub const AUTOSTART_ARG: &str = "--autostart";

/// The registry value's name under the `Run` key.
pub const RUN_VALUE: &str = "segcap";

/// The command line Windows is to run: the quoted path and the marker.
/// A Windows path cannot contain a quote, so quoting is all it needs.
pub fn run_command(exe: &Path) -> String {
    format!("\"{}\" {AUTOSTART_ARG}", exe.display())
}

/// Whether this process was started by Windows at sign-in, from its
/// arguments (without the program name).
pub fn is_autostart_launch<S: AsRef<str>>(args: impl IntoIterator<Item = S>) -> bool {
    args.into_iter().any(|a| a.as_ref() == AUTOSTART_ARG)
}

/// What to do to the `Run` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// It already is as wanted.
    Nothing,
    /// Write this command.
    Write(String),
    /// Remove the value.
    Remove,
}

/// What it takes to make the `Run` value match the setting. `current` is
/// the command stored now, if any. A value that names another path (the
/// app was moved or reinstalled elsewhere) is rewritten.
pub fn reconcile(wanted: bool, current: Option<&str>, exe: &Path) -> Change {
    match (wanted, current) {
        (false, None) => Change::Nothing,
        (false, Some(_)) => Change::Remove,
        (true, current) => {
            let command = run_command(exe);
            if current == Some(command.as_str()) {
                Change::Nothing
            } else {
                Change::Write(command)
            }
        }
    }
}

/// Makes the `Run` value of the current user match `wanted` for the
/// running executable. Does nothing on other platforms.
pub fn apply(wanted: bool) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    match reconcile(wanted, imp::read()?.as_deref(), &exe) {
        Change::Nothing => Ok(()),
        Change::Write(command) => imp::write(&command),
        Change::Remove => imp::remove(),
    }
}

/// The command stored in the `Run` value now, if any.
pub fn current() -> std::io::Result<Option<String>> {
    imp::read()
}

#[cfg(windows)]
mod imp {
    use super::RUN_VALUE;
    use std::io;
    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
    };

    const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");

    fn failed(what: &str, code: windows::Win32::Foundation::WIN32_ERROR) -> io::Error {
        io::Error::other(format!("{what}: Windows error {}", code.0))
    }

    pub fn read() -> io::Result<Option<String>> {
        let name = HSTRING::from(RUN_VALUE);
        // In bytes, including the terminating NUL. A command line is far
        // shorter than this; a longer value is not ours.
        let mut buf = vec![0u16; 2048];
        let mut bytes = (buf.len() * 2) as u32;
        // SAFETY: `buf` is valid for `bytes` bytes and outlives the call;
        // RRF_RT_REG_SZ makes the system NUL terminate what it returns.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                &name,
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status == ERROR_MORE_DATA {
            // Something else wrote a very long value under our name:
            // treat it as a command that is not ours, to be replaced.
            return Ok(Some(String::new()));
        }
        if status != ERROR_SUCCESS {
            return Err(failed("read the Run value", status));
        }
        let chars = (bytes as usize / 2).min(buf.len());
        let text = String::from_utf16_lossy(&buf[..chars]);
        Ok(Some(text.trim_end_matches('\0').to_string()))
    }

    pub fn write(command: &str) -> io::Result<()> {
        let name = HSTRING::from(RUN_VALUE);
        let wide: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is a NUL terminated UTF-16 string of the given
        // size in bytes and outlives the call.
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                &name,
                REG_SZ.0,
                Some(wide.as_ptr().cast()),
                (wide.len() * 2) as u32,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(failed("write the Run value", status));
        }
        Ok(())
    }

    pub fn remove() -> io::Result<()> {
        let name = HSTRING::from(RUN_VALUE);
        // SAFETY: plain call with valid strings.
        let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, &name) };
        if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
            return Err(failed("remove the Run value", status));
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod imp {
    use std::io;

    pub fn read() -> io::Result<Option<String>> {
        Ok(None)
    }

    pub fn write(_command: &str) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "starting with the system is only available on Windows",
        ))
    }

    pub fn remove() -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_command_quotes_the_path_and_carries_the_marker() {
        let exe = PathBuf::from(r"C:\Users\Ada Lovelace\AppData\Local\segcap\segcap-app.exe");
        let command = run_command(&exe);
        assert_eq!(
            command,
            r#""C:\Users\Ada Lovelace\AppData\Local\segcap\segcap-app.exe" --autostart"#
        );
    }

    #[test]
    fn only_the_marker_makes_an_autostart_launch() {
        assert!(is_autostart_launch(["--autostart"]));
        assert!(is_autostart_launch(["--foo", "--autostart"]));
        assert!(!is_autostart_launch(["--version"]));
        assert!(!is_autostart_launch(["autostart"]));
        assert!(!is_autostart_launch(Vec::<String>::new()));
    }

    #[test]
    fn reconcile_writes_removes_or_leaves_alone() {
        let exe = PathBuf::from(r"C:\segcap\segcap-app.exe");
        let ours = run_command(&exe);
        assert_eq!(reconcile(false, None, &exe), Change::Nothing);
        assert_eq!(reconcile(false, Some(&ours), &exe), Change::Remove);
        assert_eq!(reconcile(true, Some(&ours), &exe), Change::Nothing);
        assert_eq!(reconcile(true, None, &exe), Change::Write(ours.clone()));
        // Moved or reinstalled elsewhere: the value follows.
        assert_eq!(
            reconcile(true, Some(r#""D:\old\segcap-app.exe" --autostart"#), &exe),
            Change::Write(ours)
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn other_platforms_have_nothing_to_remove_and_cannot_enable() {
        assert_eq!(current().unwrap(), None);
        assert!(apply(false).is_ok());
        assert!(apply(true).is_err());
    }
}
