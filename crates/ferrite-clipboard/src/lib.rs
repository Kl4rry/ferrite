use std::{io::Write, sync::Mutex};

use arboard::Clipboard;
use crossterm::{clipboard::CopyToClipboard, execute};

pub enum ClipboardKind {
    Terminal,
    System,
    Local,
}

enum ClipboardState {
    Terminal(Clipboard), // System clipboard is used to paste
    System(Clipboard),
    Local(LocalClipboard),
    Wayland,
    Nop,
}

#[derive(Default)]
struct LocalClipboard {
    primary: String,
    system: String,
}

static CLIPBOARD: Mutex<ClipboardState> = Mutex::new(ClipboardState::Nop);

pub fn init(kind: ClipboardKind) {
    match kind {
        ClipboardKind::Terminal => {
            #[cfg(any(
                target_os = "linux",
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd"
            ))]
            {
                let wayland = std::env::var_os("WAYLAND_DISPLAY");

                if wayland.is_some()
                    && which::which("wl-copy").is_ok()
                    && which::which("wl-paste").is_ok()
                {
                    *CLIPBOARD.lock().unwrap() = ClipboardState::Wayland;
                    return;
                }
            }

            *CLIPBOARD.lock().unwrap() = match Clipboard::new() {
                Ok(clipboard) => ClipboardState::Terminal(clipboard),
                Err(err) => {
                    tracing::error!("{err}");
                    ClipboardState::Local(LocalClipboard::default())
                }
            };
        }
        ClipboardKind::System => {
            #[cfg(any(
                target_os = "linux",
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd"
            ))]
            {
                let wayland = std::env::var_os("WAYLAND_DISPLAY");

                if wayland.is_some()
                    && which::which("wl-copy").is_ok()
                    && which::which("wl-paste").is_ok()
                {
                    *CLIPBOARD.lock().unwrap() = ClipboardState::Wayland;
                    return;
                }
            }

            *CLIPBOARD.lock().unwrap() = match Clipboard::new() {
                Ok(clipboard) => ClipboardState::System(clipboard),
                Err(err) => {
                    tracing::error!("{err}");
                    ClipboardState::Local(LocalClipboard::default())
                }
            };
        }
        ClipboardKind::Local => {
            *CLIPBOARD.lock().unwrap() = ClipboardState::Local(LocalClipboard::default());
        }
    }
}

pub fn uninit() {
    *CLIPBOARD.lock().unwrap() = ClipboardState::Nop;
}

pub fn set_contents(text: impl Into<String>) -> Result<(), std::io::Error> {
    let text: String = text.into();
    let mut guard = CLIPBOARD.lock().unwrap();
    match &mut *guard {
        ClipboardState::Terminal(_) => {
            if let Err(err) = execute!(std::io::stdout(), CopyToClipboard::to_clipboard_from(text))
            {
                tracing::error!("{err}");
            }
        }
        ClipboardState::System(clipboard) => {
            if let Err(err) = clipboard.set_text(&text) {
                tracing::error!("{err}");
            }
        }
        ClipboardState::Local(local) => local.system = text,
        ClipboardState::Wayland => {
            let mut cmd = std::process::Command::new("wl-copy");
            cmd.args(["--type", "text/plain"]);
            run_send_to_clipboard_command(cmd, text)?;
        }
        ClipboardState::Nop => (),
    }

    Ok(())
}

pub fn get_contents() -> Result<String, std::io::Error> {
    let mut guard = CLIPBOARD.lock().unwrap();
    Ok(match &mut *guard {
        ClipboardState::Terminal(clipboard) => {
            clipboard.get_text().map_err(std::io::Error::other)?
        }
        ClipboardState::System(clipboard) => clipboard.get_text().map_err(std::io::Error::other)?,
        ClipboardState::Wayland => {
            let mut cmd = std::process::Command::new("wl-paste");
            cmd.args(["--no-newline"]);
            run_copy_from_clipboard_command(cmd)?
        }
        ClipboardState::Local(local) => local.system.clone(),
        ClipboardState::Nop => String::new(),
    })
}

#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd"
))]
pub fn set_primary(text: impl Into<String>) -> Result<(), std::io::Error> {
    use arboard::{LinuxClipboardKind, SetExtLinux};
    let text: String = text.into();
    let mut guard = CLIPBOARD.lock().unwrap();
    match &mut *guard {
        ClipboardState::Terminal(_) => {
            if let Err(err) = execute!(std::io::stdout(), CopyToClipboard::to_primary_from(text)) {
                tracing::error!("{err}");
            }
        }
        ClipboardState::System(clipboard) => {
            if let Err(err) = clipboard
                .set()
                .clipboard(LinuxClipboardKind::Primary)
                .text(text)
            {
                tracing::error!("{err}");
            }
        }
        ClipboardState::Wayland => {
            // TODO: this does not work for some reason when we already have a wayland window
            // uncomment this when we have switch to new winit with clipboard support
            //let mut cmd = std::process::Command::new("wl-copy");
            //cmd.args(["-p", "--type", "text/plain"]);
            //run_send_to_clipboard_command(cmd, text)?;
        }
        ClipboardState::Local(local) => local.system = text,
        ClipboardState::Nop => (),
    }

    Ok(())
}

pub fn get_primary() -> Result<String, std::io::Error> {
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    {
        use arboard::{GetExtLinux, LinuxClipboardKind};
        let mut guard = CLIPBOARD.lock().unwrap();
        Ok(match &mut *guard {
            ClipboardState::Terminal(clipboard) => clipboard
                .get()
                .clipboard(LinuxClipboardKind::Primary)
                .text()
                .map_err(std::io::Error::other)?,
            ClipboardState::System(clipboard) => clipboard
                .get()
                .clipboard(LinuxClipboardKind::Primary)
                .text()
                .map_err(std::io::Error::other)?,
            ClipboardState::Wayland => {
                let mut cmd = std::process::Command::new("wl-paste");
                cmd.args(["-p", "--no-newline"]);
                run_copy_from_clipboard_command(cmd)?
            }
            ClipboardState::Local(local) => local.primary.clone(),
            ClipboardState::Nop => String::new(),
        })
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    Ok(String::new())
}

fn run_send_to_clipboard_command(
    mut cmd: std::process::Command,
    text: String,
) -> Result<(), std::io::Error> {
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::null());
    cmd.stderr(std::process::Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        unsafe {
            cmd.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
    }

    let mut child = cmd.spawn()?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())?;
        stdin.flush()?;
    };

    let output = child.wait_with_output()?;

    if !output.status.success() {
        tracing::error!("Clipboard exit status: {:?}", output.status.code());
    }

    Ok(())
}

fn run_copy_from_clipboard_command(
    mut cmd: std::process::Command,
) -> Result<String, std::io::Error> {
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        unsafe {
            cmd.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
    }

    let child = cmd.spawn()?;
    let output = child.wait_with_output()?;

    if !output.status.success() {
        tracing::error!("Clipboard exit status: {:?}", output.status.code());
    }

    Ok(String::from_utf8_lossy(&output.stdout).into())
}
