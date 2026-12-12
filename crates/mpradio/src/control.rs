//! Control FIFO: `echo next > /run/mpradio/ctl`.

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::mpsc::Sender;

use anyhow::{Context, Result};

use crate::engine::{Command, Event};

pub fn parse(line: &str) -> Option<Command> {
    let mut words = line.split_whitespace();
    let cmd = words.next()?.to_ascii_lowercase();
    Some(match cmd.as_str() {
        "next" | "skip" => Command::Next,
        "previous" | "prev" => Command::Previous,
        "pause" => Command::Pause,
        "resume" | "play" => Command::Resume,
        "toggle" => Command::TogglePause,
        "rescan" => Command::Rescan,
        "reload" => Command::Reload,
        "frequency" | "freq" => Command::SetFrequency(words.next()?.parse().ok()?),
        "check-update" => Command::CheckUpdate,
        "update" => Command::InstallUpdate,
        "restart" => Command::Restart,
        "poweroff" | "shutdown" => Command::Poweroff,
        "reboot" => Command::Reboot,
        _ => return None,
    })
}

/// Create the FIFO and forward every command written to it.
pub fn spawn(path: &Path, tx: Sender<Event>) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(path);
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    // SAFETY: valid NUL-terminated path.
    if unsafe { libc::mkfifo(c.as_ptr(), 0o620) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("mkfifo {}", path.display()));
    }
    // Opened read+write: we are also a writer, so readers never see EOF.
    let fifo = OpenOptions::new().read(true).write(true).open(path)?;
    std::thread::Builder::new().name("control".into()).spawn(move || {
        for line in BufReader::new(fifo).lines() {
            let Ok(line) = line else { break };
            match parse(&line) {
                Some(cmd) => {
                    log::info!("control: {cmd:?}");
                    if tx.send(Event::Command(cmd)).is_err() {
                        break;
                    }
                }
                None if line.trim().is_empty() => {}
                None => log::warn!("control: unknown command {line:?}"),
            }
        }
    })?;
    Ok(())
}

/// Client side (`mpradio ctl next`).
pub fn send(path: &Path, command: &str) -> Result<()> {
    if parse(command).is_none() {
        anyhow::bail!("unknown command: {command}");
    }
    let mut f = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("{} (is mpradio running?)", path.display()))?;
    f.write_all(format!("{command}\n").as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands() {
        assert_eq!(parse("next\n"), Some(Command::Next));
        assert_eq!(parse("  PREVIOUS "), Some(Command::Previous));
        assert_eq!(parse("freq 101.5"), Some(Command::SetFrequency(101.5)));
        assert_eq!(parse("freq"), None);
        assert_eq!(parse("rm -rf /"), None);
    }
}
