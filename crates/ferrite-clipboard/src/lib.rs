use std::{io::Write, sync::Mutex};

use crossterm::{clipboard::CopyToClipboard, execute};

#[derive(Default)]
struct LocalClipboard {
    primary: String,
    clipboard: String,
}

static LOCAL_CLIPBOARD: Mutex<LocalClipboard> = Mutex::new(LocalClipboard {
    primary: String::new(),
    clipboard: String::new(),
});

pub fn set_contents(text: impl Into<String>) -> Result<(), std::io::Error> {
    let text: String = text.into();
    if text.is_empty() {
        return Ok(());
    }

    #[cfg(windows)]
    {
        clipboard_win::set_clipboard(clipboard_win::formats::Unicode, content)?;
        return Ok(());
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    {
        let wayland = std::env::var_os("WAYLAND_DISPLAY");

        let cmd = if wayland.is_some() && which::which("wl-copy").is_ok() {
            let mut cmd = std::process::Command::new("wl-copy");
            cmd.args(["--type", "text/plain"]);
            cmd
        } else if which::which("xsel").is_ok() {
            let mut cmd = std::process::Command::new("xsel");
            cmd.args(["-i", "-b"]);
            cmd
        } else if which::which("xclip").is_ok() {
            let mut cmd = std::process::Command::new("xclip");
            cmd.args(["-i", "-b", "-selection", "clipboard"]);
            cmd
        } else if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
            return execute!(std::io::stdout(), CopyToClipboard::to_clipboard_from(&text));
        } else {
            LOCAL_CLIPBOARD.lock().unwrap().clipboard = text;
            return Ok(());
        };

        run_send_to_clipboard_command(cmd, text)
    }

    #[cfg(target_os = "macos")]
    {
        execute!(std::io::stdout(), CopyToClipboard::to_clipboard_from(text))
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd"
))]
pub fn set_primary(text: impl Into<String>) -> Result<(), std::io::Error> {
    let text: String = text.into();
    if text.is_empty() {
        return Ok(());
    }

    let wayland = std::env::var_os("WAYLAND_DISPLAY");

    let cmd = if wayland.is_some() && which::which("wl-copy").is_ok() {
        let mut cmd = std::process::Command::new("wl-copy");
        cmd.args(["-p", "--type", "text/plain"]);
        cmd
    } else if which::which("xsel").is_ok() {
        let mut cmd = std::process::Command::new("xsel");
        cmd.args(["-i"]);
        cmd
    } else if which::which("xclip").is_ok() {
        let mut cmd = std::process::Command::new("xclip");
        cmd.args(["-i"]);
        cmd
    } else if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        return execute!(
            std::io::stdout(),
            CopyToClipboard {
                content: &text,
                destination: crossterm::clipboard::ClipboardSelection(vec![
                    crossterm::clipboard::ClipboardType::Primary
                ])
            }
        );
    } else {
        LOCAL_CLIPBOARD.lock().unwrap().primary = text;
        return Ok(());
    };

    run_send_to_clipboard_command(cmd, text)
}

pub fn get_contents() -> Result<String, std::io::Error> {
    #[cfg(windows)]
    {
        return Ok(clipboard_win::get_clipboard(
            clipboard_win::formats::Unicode,
        )?);
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    {
        let wayland = std::env::var_os("WAYLAND_DISPLAY");

        let cmd = if wayland.is_some() && which::which("wl-paste").is_ok() {
            let mut cmd = std::process::Command::new("wl-paste");
            cmd.args(["-p", "--no-newline"]);
            cmd
        } else if which::which("xsel").is_ok() {
            let mut cmd = std::process::Command::new("xsel");
            cmd.args(["-o", "-b"]);
            cmd
        } else if which::which("xclip").is_ok() {
            let mut cmd = std::process::Command::new("xclip");
            cmd.args(["-o", "-selection", "clipboard"]);
            cmd
        } else {
            return Ok(LOCAL_CLIPBOARD.lock().unwrap().primary.clone());
        };

        run_copy_from_clipboard_command(cmd)
    }

    #[cfg(target_os = "macos")]
    {
        Ok(String::new())
    }
}

pub fn get_primary() -> Result<String, std::io::Error> {
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    {
        let wayland = std::env::var_os("WAYLAND_DISPLAY");

        let cmd = if wayland.is_some() && which::which("wl-paste").is_ok() {
            let mut cmd = std::process::Command::new("wl-paste");
            cmd.args(["-p", "--no-newline"]);
            cmd
        } else if which::which("xsel").is_ok() {
            let mut cmd = std::process::Command::new("xsel");
            cmd.args(["-o"]);
            cmd
        } else if which::which("xclip").is_ok() {
            let mut cmd = std::process::Command::new("xclip");
            cmd.args(["-o"]);
            cmd
        } else {
            return Ok(LOCAL_CLIPBOARD.lock().unwrap().primary.clone());
        };

        run_copy_from_clipboard_command(cmd)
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
