//! Starts the tray at login through an XDG autostart entry in the user's own config.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

const ENTRY: &str = include_str!("../../../pkg/blackshark-tray.desktop");

/// `~/.config/autostart/blackshark-tray.desktop`, the same file the README used to suggest.
fn entry_path() -> Result<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .context("HOME is not set")?;
    Ok(config.join("autostart/blackshark-tray.desktop"))
}

pub fn is_enabled() -> bool {
    entry_path().is_ok_and(|path| entry_enabled(&path))
}

fn entry_enabled(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|text| {
        !text
            .lines()
            .any(|l| ["Hidden=true", "X-GNOME-Autostart-enabled=false"].contains(&l.trim()))
    })
}

pub fn set_enabled(enabled: bool) -> Result<()> {
    let path = entry_path()?;
    if enabled {
        // The tray is installed next to the GUI.
        let tray = std::env::current_exe()?.with_file_name("blackshark-tray");
        write_entry(&path, &tray)?;
        eprintln!("blackshark-gui: created {}", path.display());
    } else {
        std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        eprintln!("blackshark-gui: removed {}", path.display());
    }
    Ok(())
}

fn write_entry(path: &Path, tray: &Path) -> Result<()> {
    anyhow::ensure!(tray.exists(), "{} not found", tray.display());
    let tray = tray.to_str().context("install path is not UTF-8")?;
    std::fs::create_dir_all(path.parent().context("no parent directory")?)?;
    // A full path, because ~/.local/bin is not always on PATH at login.
    let text = ENTRY.replace(
        "Exec=blackshark-tray",
        &format!("Exec={}", quote_exec(tray)),
    );
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

/// Quote a path for the Exec key of a desktop entry, if it needs it.
fn quote_exec(path: &str) -> String {
    let path = path.replace('%', "%%");
    if path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+%".contains(c))
    {
        return path;
    }
    // Backslashes are escaped twice: for the quoting, and for the key's string type.
    let mut quoted = String::from('"');
    for c in path.chars() {
        match c {
            '\\' => quoted.push_str(r"\\\\"),
            '"' | '`' | '$' => quoted.extend([r"\\", c.encode_utf8(&mut [0; 4])]),
            _ => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_starts_the_installed_tray() {
        let dir = std::env::temp_dir().join(format!("blackshark-autostart-{}", std::process::id()));
        let entry = dir.join("autostart/blackshark-tray.desktop");
        let tray = dir.join("blackshark-tray");

        assert!(!entry_enabled(&entry));
        assert!(write_entry(&entry, &tray).is_err(), "no such program");
        assert!(!entry.exists());

        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&tray, "").unwrap();
        write_entry(&entry, &tray).unwrap();
        assert!(entry_enabled(&entry));
        let text = std::fs::read_to_string(&entry).unwrap();
        assert!(text.contains(&format!("\nExec={}\n", tray.display())));

        std::fs::write(&entry, text.replace("Hidden=false", "Hidden=true")).unwrap();
        assert!(!entry_enabled(&entry), "turned off elsewhere");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unusual_paths_are_quoted() {
        assert_eq!(quote_exec("/home/a/.local/bin/x"), "/home/a/.local/bin/x");
        assert_eq!(quote_exec("/home/a b/x"), r#""/home/a b/x""#);
        assert_eq!(quote_exec("/a%b/$x"), r#""/a%%b/\\$x""#);
    }
}
