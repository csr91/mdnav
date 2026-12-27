//! System clipboard access, shared by every copy action in mdnav.
//!
//! On Linux the clipboard has no storage of its own: the program that copied
//! serves the text, and it is gone once that program lets go of it. So on
//! Wayland copies go through `wl-copy`, which keeps serving the text even after
//! mdnav exits, and elsewhere the `arboard` handle is kept open (see [`HELD`]).

use std::sync::Mutex;

use zeroize::Zeroizing;

/// The open clipboard. Dropping it right after a copy loses the text on X11.
static HELD: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);

fn with_held<T>(
    action: impl FnOnce(&mut arboard::Clipboard) -> Result<T, arboard::Error>,
) -> Option<T> {
    let mut held = HELD.lock().unwrap_or_else(|err| err.into_inner());
    if held.is_none() {
        *held = arboard::Clipboard::new().ok();
    }
    action(held.as_mut()?).ok()
}

/// Copies `value`; `sensitive` flags it for clipboard managers on Wayland.
/// Returns whether the copy worked.
pub fn set(value: &str, sensitive: bool) -> bool {
    #[cfg(target_os = "linux")]
    if wayland::available() && wayland::copy(value, sensitive) {
        return true;
    }
    let _ = sensitive;
    with_held(|clipboard| clipboard.set_text(value)).is_some()
}

pub fn get() -> Option<Zeroizing<String>> {
    #[cfg(target_os = "linux")]
    if wayland::available() {
        if let Some(text) = wayland::paste() {
            return Some(text);
        }
    }
    with_held(|clipboard| clipboard.get_text()).map(Zeroizing::new)
}

pub fn clear() {
    #[cfg(target_os = "linux")]
    if wayland::available() && wayland::clear() {
        return;
    }
    let _ = with_held(|clipboard| clipboard.clear());
}

/// Closes the clipboard before exiting. On X11 this hands the text over to the
/// clipboard manager, if there is one; statics are never dropped on their own.
pub fn release() {
    HELD.lock().unwrap_or_else(|err| err.into_inner()).take();
}

#[cfg(target_os = "linux")]
mod wayland {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };

    use zeroize::Zeroizing;

    pub fn available() -> bool {
        std::env::var_os("WAYLAND_DISPLAY").is_some()
    }

    /// `--sensitive` is recent; older `wl-copy` rejects it, so retry bare.
    pub fn copy(value: &str, sensitive: bool) -> bool {
        (sensitive && run_copy(&["--sensitive"], value)) || run_copy(&[], value)
    }

    /// The value goes through stdin: an argument would be visible to
    /// every process on the machine.
    fn run_copy(args: &[&str], value: &str) -> bool {
        let Ok(mut child) = Command::new("wl-copy")
            .args(["--type", "text/plain"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        let wrote = child
            .stdin
            .take()
            .is_some_and(|mut stdin| stdin.write_all(value.as_bytes()).is_ok());
        let finished = child.wait().is_ok_and(|status| status.success());
        wrote && finished
    }

    pub fn paste() -> Option<Zeroizing<String>> {
        let output = Command::new("wl-paste")
            .arg("--no-newline")
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let bytes = Zeroizing::new(output.stdout);
        std::str::from_utf8(&bytes)
            .ok()
            .map(|text| Zeroizing::new(text.to_string()))
    }

    pub fn clear() -> bool {
        Command::new("wl-copy")
            .arg("--clear")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}
